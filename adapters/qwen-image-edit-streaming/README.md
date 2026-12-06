# Qwen Image Edit 2511 streaming

Standalone CLI (no direct worker or Hub registration): one JSON job on stdin,
one verified PNG on disk, one JSON receipt on stdout. Use a **fresh process
per output**: pilot allocator cleanup left ROCm memory allocated. Nomad CUDA
(RTX 4090 Laptop, 16 GiB) passed six attended qualification runs (calibrating the
12 GiB free-VRAM floor): 5,986 MiB peak VRAM, 19.7 GiB peak cgroup, 1.63 GiB anon,
15,945 MiB idle free VRAM. Advertise CUDA only after the uninterrupted 20-slot
production-lease gate.

## Provision

Provision with Python 3.12 on Linux x86-64, outside the rendering service:

```sh
UV_PROJECT_ENVIRONMENT=/path/to/qwen-rocm-venv uv sync --frozen --project .
UV_PROJECT_ENVIRONMENT=/path/to/qwen-cuda-venv uv sync --frozen --project cuda
```

Locks pin ROCm 7.2 and CUDA 12.6 wheels, respectively. On NixOS, pass host
driver and C++ runtime library paths to the venv. Triton JIT needs a working
host C toolchain. No `uv`, Hugging Face requests, or fallback during rendering.

Verify every size and SHA-256 in [`models.json`](models.json), then publish the
three revision-addressed directories read-only with Canix-style `ready.json`:
`schemaVersion: 1`, `repo`, `rev`, `totalBytes`, and exact pinned `files`
(`name`, `sizeBytes`, `sha256`). Deny the renderer write access to files and
directories. Runtime checks records, sizes, and permissions and hashes
non-weight files and separate Lightning weights. Large weights rely on verified
`ready.json` and read-only storage, not rehashing. The official snapshot
contains only listed loader files and `ready.json`: no symlink farm, duplicate
transformer, or Comfy encoder/VAE substitutes.

## Run

Use private, isolated staging, bare PNG filenames, and trusted local backend
and model settings. v1 takes one ordered anchor (≤16 MiB, ≤4 megapixels,
aspect 1:4 to 4:1) and writes one new 1024² PNG. Seeds are integers 0 through
2³²−1. Use valid UTF-8 without Qwen `<|...|>` tokens or control characters
except tabs and newlines.

```json
{
  "images": [{"path": "anchor.png", "sha256": "<64 lowercase hex digits>"}],
  "instruction": "Make the shapes darker.",
  "seed": 4101,
  "steps": 4,
  "size": [1024, 1024],
  "lora": {"id": "lightning-4step-bf16", "strength": 1},
  "output": "edit.png"
}
```

```sh
/path/to/venv/bin/python adapter.py --staging /path/to/staging --backend rocm \
  --denoiser /path/to/denoiser/<revision> --snapshot /path/to/snapshot/<revision> \
  --lightning /path/to/lightning/<revision> < /path/to/staging/job.json
```

Run only in a dedicated, supervised cgroup. Admission checks `MemoryHigh`
and `MemoryMax` at 24 GiB, `MemorySwapMax=0`, live `MemAvailable ≥ 40 GiB`,
full memory PSI avg10 `<5%`, native BF16, and minimum free VRAM on the selected
card: 21 GiB on Atlas ROCm (lower of HIP and device-wide amdgpu readings)
or 12 GiB on Nomad CUDA (calibrated across the six attended runs above). Acquire
the device lease before invoking the standalone CLI (it does not acquire one);
the caller also owns the independent watchdog, cancellation, and exit verification.

For attended Atlas qualification, set `LD_LIBRARY_PATH`, `XDG_CACHE_HOME`,
and `MIOPEN_CUSTOM_CACHE_DIR`.
`tests/atlas-smoke.sh run LABEL STAGING VENV_PYTHON` takes three model
arguments, reads `STAGING/job.json`, holds the existing GPU lock exclusively
and a serial mutex, and refuses active ComfyUI or another lock holder.
It stops the worker below 16 GiB available RAM, at full PSI avg10 ≥10%, or
if the independent systemd watchdog dies. Use fresh staging and label for
process two; caches may stay warm. See `samples.tsv` and worker/guard logs.
Require a fresh four-update render receipt and matching PNG SHA-256.

Recipe: BF16, CFG 1 without a negative branch, model-only unfused Lightning
at strength 1, four flow-matching Euler updates (shift 3, sigmas
`1 → 0.9 → 0.75 → 0.5 → 0`). The [Diffusers 0.43.0 group hook][hooks]
streams one denoiser block (owned CPU tensor, blocking H2D), then restores
original mapped views without D2H. At 19 GiB cgroup usage, only denoiser file
pages get reclaim advice. The encoder is released before reference VAE encode.
CUDA streams text layers to fit smaller devices; no model layers run on CPU.

Receipts record recipe, model pins, input and output digests, runtime,
phase/step timings, cgroup and allocator peaks, and cgroup event counters.
Receipts omit prompts; PNGs omit metadata. `provisioned_sha256` comes from
`ready.json`, not runtime hashing.
`--dry-run --staging DIR` checks JSON, PNG input, and destination without GPU
or weights; it reports pinned `expected_sha256` but no render.
Input/manifest errors exit 14; resource admission 10, GPU unavailable 11,
GPU OOM 12, backend mismatch 13.

```sh
uv run --frozen python -m unittest discover -s tests -p '*_test.py'
```

[hooks]: https://github.com/huggingface/diffusers/blob/v0.43.0/src/diffusers/hooks/group_offloading.py
