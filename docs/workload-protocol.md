# Workload protocol

The contract between the ledger (`infernix-workload`), worker
(`infernix-workerd`), and adapters. The original interface freeze is in
`canix/docs/src/planning/2026-11-13-animation-interfaces.md`; this page covers
the current protocol for generation delivery.

## Ledger states

`pending → leased → succeeded → (delivered)`, or `failed` / `cancelled`.

| Column | Meaning |
| --- | --- |
| `cancel_requested_at` | `CANCEL` ran; a leased job keeps its state until the worker confirms. |
| `delivered_at` | Set by `MARK_DELIVERED` after every artifact was accepted by the hub. |
| `not_before` | Retry delay applied by a busy release; `CLAIM` ignores the row until then. |
| `busy_releases` | Count of busy releases; the ledger fails the job as `resource_busy` past the worker's budget. |

`CANCEL` cancels a `pending` job immediately, flags a `leased` job, and leaves
terminal jobs alone. The ledger never reclaims a flagged job; at lease expiry
it marks the job `cancelled` without worker confirmation.

`RELEASE_BUSY` returns a leased job to `pending` with `attempts = attempts - 1`
and a short `not_before` delay: the busy attempt didn't run. After
`max_busy_releases` releases the job fails with `resource_busy`.
`RELEASE_PREEMPTED` restores the attempt and applies the delay without charging
the busy budget, so a flapping host probe can't exhaust it. With a cancel flag,
either release or a normal failure resolves the job to `cancelled`.

`COMPLETE` atomically rejects a set `cancel_requested_at`; the worker runs
`CONFIRM_CANCELLED` instead of uploading. Both `COMPLETE` and `HEARTBEAT`
require `lease_expires_at > now()` even before another worker takes over.

`MARK_DELIVERED` checks the completing worker, not its boot ID. A restarted
worker can finish delivery; uploads are idempotent.

Additive migrations (`ADD COLUMN IF NOT EXISTS`) upgrade the ledger in place.

## Shared PostgreSQL client

`infernix-workerd` and the hub pack share the async
`infernix_workload::postgres::WorkloadClient` from `infernix-workload`'s
`postgres` feature:

```rust
WorkloadClient::connect(config: &str) -> Result<Self, PgError>
client.migrate().await
client.register_worker(&WorkerProfile).await
client.drain_worker(&WorkerId, boot_id).await -> bool
client.worker_heartbeat(&WorkerId, boot_id).await -> bool
client.enqueue(&JobSpec).await -> EnqueueOutcome
client.claim(&WorkerId, boot_id, &[String], &[(String, String)], Duration).await -> Option<ClaimedJob>
client.heartbeat(&Lease, Duration).await -> HeartbeatOutcome
client.complete(&Lease, &Value).await -> bool
client.fail(&Lease, &str).await -> Option<JobState>
client.cancel(&JobId).await -> Option<CancelOutcome>
client.confirm_cancelled(&Lease).await -> bool
client.release_busy(&Lease, not_before, max_busy_releases).await -> Option<BusyReleaseOutcome>
client.mark_delivered(&JobId, &WorkerId).await -> bool
client.mark_delivery_failed(&JobId, &WorkerId, reason).await -> bool
client.status(&JobId).await -> Option<JobStatus>
client.find(workload, queue, &InputFingerprint).await -> Option<JobStatus>
client.undelivered_succeeded(&WorkerId).await -> Vec<JobStatus>
```

`InMemoryQueue` mirrors every transition for unit tests.

## Envelope v2 (worker → adapter stdin, one JSON object)

```json
{
  "protocolVersion": 2,
  "workload": "animation",
  "queue": "asset",
  "jobId": "…",
  "leaseToken": "…",
  "attempt": 1,
  "inputFingerprint": "…",
  "stagingDirectory": "/…/staging/<jobId>/<attempt>",
  "outputDirectory": "/…/staging/<jobId>/<attempt>/out",
  "cancelPath": "/…/staging/<jobId>/<attempt>/CANCEL",
  "payload": {
    "stage": "asset",
    "operation": "tts",
    "generationRequestId": "<uuid>",
    "hubUrl": "http://…",
    "profile": {},
    "inputs": [],
    "params": {},
    "seed": 0
  }
}
```

The worker exports `INFERNIX_WORKLOAD_STAGING_DIRECTORY`,
`INFERNIX_WORKLOAD_OUTPUT_DIRECTORY`, and `INFERNIX_STAGING_ROOT`. Persistent
caches must not overlap the staging root. The envelope never carries a hub token;
adapters fetch inputs using their own token from `INFERNIX_HUB_TOKEN_FILE`.

Write outputs only under `outputDirectory`. On exit 0, print exactly one result:

```json
{
  "artifacts": [
    {"source": "audio", "path": "out/line.wav", "sha256": "<hex>", "mime": "audio/wav", "size": 123}
  ],
  "contentFingerprint": "<hex>",
  "cacheHit": false,
  "telemetry": {"peakVramBytes": 0, "gpuSeconds": 0.0, "cpuSeconds": 0.0, "peakRssBytes": 0, "maxTempC": 0, "maxPowerW": 0, "device": "…", "backend": "rocm"},
  "validation": {"state": "ok", "findings": []}
}
```

Each artifact is at most 256 MiB. Its `path` is relative to `stagingDirectory`;
its `source` is unique and matches `[a-z0-9][a-z0-9_.-]{0,62}`.
Required fields: `contentFingerprint` (64 lowercase hex), `cacheHit` (bool),
`validation` (`state` of `ok|warn|fail`, `findings` array), and `telemetry`
(object). Extra keys are allowed.

Telemetry requires `peakVramBytes` and `peakRssBytes` (u64), `gpuSeconds` and
`cpuSeconds` (numbers ≥ 0), `maxTempC` and `maxPowerW` (number or null),
`device` (non-empty string), and `backend` (`rocm`, `cuda`, or `cpu`).
The worker fails the job with `invalid_result:<code>` for missing or
wrongly typed fields, or artifacts that are missing, symlinked, outside
staging, or don't match the declared size or sha256.

The hub reads `telemetry` verbatim from the ledger result, not worker logs.
The shared Python runtime counts user and system CPU time for the adapter and
its reaped subprocesses during the run. `peakRssBytes` is the largest
per-process peak, not the process tree's combined resident memory.

## Exit codes

| Code | Meaning | Worker action |
| --- | --- | --- |
| 0 | ok | fenced `complete`, upload, `MARK_DELIVERED` |
| 10 | `resource_busy` | `RELEASE_BUSY` |
| 11 | `gpu_unavailable` | fail |
| 12 | `oom` | fail |
| 13 | `backend_mismatch` | fail |
| 14 | `invalid_input` | fail |
| 15 | `cancelled` | `CONFIRM_CANCELLED` |
| other | error | fail (retry while attempts remain) |

## Cancellation

On a cancellation heartbeat, the worker writes the attempt's `CANCEL` file,
sends `SIGTERM` to the process group, waits `worker.cancel_grace_secs`
(default 30 s), then sends `SIGKILL`. It polls `kill(-pgid, 0)` until ESRCH
proves the group is gone, including any descendants that ignored `SIGTERM`,
before `CONFIRM_CANCELLED`. If a process survives `SIGKILL` (e.g. D-state),
the worker retries the signal. It renews the lease on each heartbeat during the
grace period and on every kill-wait iteration so a long wait won't expire a
lease it still owns (even when the lease is shorter than the wait). A completion rejected because of cancellation takes the same termination
and ESRCH path. If confirmation is fenced out, the new lease owner takes over.

## Delivery

After the fenced `complete` is accepted, the worker uploads every artifact:

```
POST {hubUrl}/v1/generations/{generationRequestId}/artifacts
authorization: Bearer <procedure token>
x-artifact-source: <source>
content-type: <mime>
x-sha256: <hex>
<raw body>
```

`200` and identical `409` replays count as accepted. The result stores
`delivery: {hubUrl, generationRequestId}` for recovery. With no declared
artifacts, accepted completion marks the job delivered immediately.

On startup and periodically, the worker finishes delivery of its own
undelivered `succeeded` jobs from retained staging. After a failed pass it
backs off exponentially from `worker.delivery_retry_secs` (default 30 s)
to a 10 minute cap. Missing staging fails the job as `staging_lost`.
The worker removes staging only after delivery; cancelled jobs are never
delivered and keep staging for inspection.

## CLI

```
infernix-workerd --config <file> migrate
infernix-workerd --config <file> worker [--once]
infernix-workerd --config <file> drain
infernix-workerd --config <file> enqueue --workload … --queue … --input-fingerprint … --payload …
infernix-workerd --config <file> status <job-id>     # JobStatus JSON
infernix-workerd --config <file> cancel <job-id>     # {jobId, previousState, state, cancelRequestedAt, deferred}
```

`cancel` reports `deferred: true` while a leased job is waiting for worker
confirmation.

## Worker configuration

```toml
[worker]
id = "atlas"
capabilities = ["gpu:atlas-7900xtx"]
gpu_device = "atlas-7900xtx"    # also advertised as gpu:<device>
concurrency = 1
lease_duration_secs = 900
heartbeat_interval_secs = 30
poll_interval_secs = 5
delivery_retry_secs = 30        # base delay for retained-delivery retries
staging_root = "/var/lib/infernix-workload/staging"
cancel_grace_secs = 30          # SIGTERM → SIGKILL grace
max_busy_releases = 30
busy_retry_delay_secs = 30
# hub_url = "http://…"          # fallback when the payload carries no hubUrl

[[adapters]]
workload = "animation"
queues = ["asset"]
profiles = ["sam2-1-hiera-small-rocm"]   # job `profile:<id>` requirements
command = "/run/current-system/sw/bin/animation-adapter"
artifacts = true               # validate result.artifacts and deliver them
```

Workers claim with configured labels, `gpu:<gpu_device>`, and one
`profile:<id>` per adapter profile. The job's single `profile:<id>` selects
the adapter, not its position in the file. A claimed job without a match
fails as `invalid_input`; duplicate `(workload, queue, profile)` entries
are a configuration error.

`services.infernix.workloadFabric` renders this file and runs the worker as
`infernix-worker` with `MemoryMax`, `CPUQuota`, `TasksMax`, read-write access
limited to staging, cache and model directories, the hub token as a systemd
credential, and the device-gate lock (`/run/infernix/gpu/<device>.lock`, group
`render`, mode 0660).

## PostgreSQL ledger setup

On the ledger host, enable `services.infernix.workloadFabric.postgres` and
`services.postgresql.enable`; no local worker is required.
`postgresql-setup.service` creates `infernix_workload`, owned by
`infernix-worker`, and reconciles grants in `public`. If you override
`database`, `ownerRole`, or `schema`, match the connection and migration search
path. Migrate as `ownerRole` so new objects inherit default grants.

For existing ledgers, setup updates database ownership and grants `USAGE`
and `CREATE` on the schema to `ownerRole`, but leaves table ownership alone.
Before migrating, match `ownerRole` to the table owner or transfer table
ownership to `ownerRole`.

Each `workers.<name>` gets login `infernix_workload_<name>` unless `role`
overrides it. Set `passwordFile` to a runtime path outside the Nix store
readable by `postgres`. Setup strips one trailing newline, fails on empty
passwords, warns and skips unreadable files, and leaves passwords unchanged for
null paths. `extraGrantRoles` covers existing roles (e.g. peer-authenticated
clients); setup warns and defers missing roles without creating them.

List each non-owner batch controller login in `controllerRoles`. Setup creates
`infernix_workload_workers` as `ownerRole` if needed and grants those logins
`DELETE` on that table only. Use a separate login for worker pods.

For a TLS-only remote ledger, set `animationWorker.databaseSslMode = "require"`.
The worker connects directly and verifies the server name against the host's
trusted CAs. The default `disable` uses a plaintext proxy for remote hosts.

Grants cover schema usage, table select/insert/update, and sequence usage/select
on existing objects and on future objects created by `ownerRole`. Removing an
entry neither
revokes grants nor drops roles. The host sets PostgreSQL authentication,
listener, and firewall policy. Rerun `postgresql-setup.service` for password
rotations or deferred grants.

## GPU admission

A host-specific probe lets a shared desktop refuse or return GPU work while
its owner uses it. The worker decides from the exit status alone:

```toml
[worker.admission]
command = ["/nix/store/…/bin/canix", "host", "gpu-admission", "check", "--device", "murph-a770"]
recheck_secs = 15      # reuse one verdict for at most this long (default 15)
timeout_secs = 10      # a slower probe is a deny (default 10)
preempt = true         # stop a running adapter when the verdict flips (default false)
```

Exit 0 admits. Nonzero exit, signal, timeout (which kills the probe), or spawn
failure denies. The worker logs the initial verdict and changes only, using
the first non-empty stdout line or falling back to stderr, capped at 300
characters.

The worker caches verdicts for `recheck_secs`. A deny stops claims, not
delivery recovery or joins of finished jobs; the poll interval still bounds
the loop. Before probing for new work, the worker checks for eligible jobs.
Empty queues, another adapter's work, delayed retries, and fenced workers
skip the probe, so it can wake the GPU on demand. The check reserves nothing
and spends no attempt. The fenced claim rechecks eligibility after admission.
The worker cleans up expired terminal leases without probing.

With `preempt = true`, a transition to deny during a running attempt writes
`CANCEL`, sends `SIGTERM` to the group, then `SIGKILL` after
`worker.cancel_grace_secs`. The probe runs alongside the heartbeat, so
`heartbeat_interval_secs + admission.timeout_secs` must be below
`lease_duration_secs`. Whatever exit code the adapter reports, the worker waits
for the group to empty before deciding the job. It removes `CANCEL` before
`RELEASE_PREEMPTED` because retries reuse the same attempt directory. The job
returns to `pending` without spending an attempt or charging `max_busy_releases`;
`busy_retry_delay_secs` delays the next claim.
An adapter that exits 0 before the signal lands completes normally; a ledger
cancellation observed first follows the usual cancellation path.

Omit `[worker.admission]` to disable host admission.
