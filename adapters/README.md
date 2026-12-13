# Animation worker adapters

Each Python adapter reads one infernix worker envelope v2 on stdin, runs one
operation, and prints exactly one result object on stdout. The frozen contract
is in `docs/src/planning/2026-11-13-animation-interfaces.md` in Canix:
sections 2 (envelope, exit codes), 4 (device gate and GPU guards),
5 (model profile) and 6 (content fingerprint).

GPU adapters check the device before loading and hold its gate for the job.
A runtime mismatch returns a typed error, never a CPU fallback.

| Directory | Operation | Worker | State |
| --- | --- | --- | --- |
| `common/` | — (shared runtime) | both | tested |
| `assemble/` | `assemble` | CPU | tested |
| `qwen3-tts/` | `tts` | atlas (ROCm), Intel XPU worker | hardware-tested (ROCm) |
| `flux2-klein/` | `image` | atlas (ROCm) | hardware-tested |
| `sam2/` | `mask` | atlas (ROCm), Intel XPU worker | hardware-tested (ROCm) |
| `blender-cycles-hip/` | `render_preview` / `render_final` | atlas (HIP), nomad (OPTIX) | hardware-tested (preview fixture) |
| `triposg/` | `geometry` | nomad (CUDA) | see evidence table |
| `kimodo/` | `motion` | atlas (ROCm) | hardware-tested (encoder fetched from a hash-verified mirror) |
| `audio2face/` | `face` | nomad (CUDA) | **blocked, not built** |

[`qwen-image-edit-streaming/`](qwen-image-edit-streaming/README.md) runs locally:
no worker envelope v2 or workload fabric registration.

`profile.example.json` describes model and execution settings, including
the pinned revision and measured or expected device for models with weights.
A resolved profile must name the provisioned weights:

```json
"checkpoint": {
  "repo": "…", "revision": "<40-hex commit>",
  "localPath": "/path/to/weights",
  "files": [ { "path": "model.safetensors", "sha256": "<64-hex>" } ]
}
```

`checkpoint.py` enforces the pin. Adapters ignore payload `modelPath`, so jobs
cannot redirect the load:

- Remote `revision` must be a full 40-hex commit SHA. A branch (`main`), tag
  (`v5.2.3`), or short SHA is `invalid_input` (14).
- A `localPath` requires at least one `files` entry and matching sha256 for
  every entry; otherwise it is `invalid_input`. Single-file
  `checkpoint.localPath` needs a matching entry.
- Directories cannot contain undeclared weights
  (`*.safetensors|*.bin|*.pt|*.pth|*.ckpt|*.gguf`). The walk follows symlinked
  directories and hashes resolved files (e.g. Hugging Face's
  `snapshots/<sha>/model.safetensors` → `blobs/<sha>`).
- The recursive walk also finds every `*.index.json`, including through
  directory symlinks. Declare shards by the paths the index names, relative
  to its directory. An index cannot point to `../../outside.safetensors`;
  a `blobs/<sha>` link must stay inside the snapshot's repository cache.

## `common/` — the shared runtime (`infernix_adapter`)

| Module | Contract |
| --- | --- |
| `envelope.py` | envelope v2 parse and validation (exit 14 on a bad envelope) |
| `exits.py` | typed exit codes 10/11/12/13/14/15 and OOM classification |
| `gpu.py` | device gate (`flock`, bounded wait, exit 10), llama-swap unload, `ensure_device` (free-VRAM admission), `assert_gpu`, `assert_on_gpu` |
| `threads.py` | `OMP_NUM_THREADS` / `MKL_NUM_THREADS` / `torch.set_num_threads` = `cpuThreads` |
| `telemetry.py` | 1 s sampler: amdgpu sysfs or `nvidia-smi`; peak VRAM/temp/power, GPU-busy seconds, CPU seconds, peak RSS |
| `hub.py` | `GET {hubUrl}/v1/assets/{id}/content` with the `INFERNIX_HUB_TOKEN_FILE` token, sha256 verified per input |
| `fingerprint.py` | section-6 content fingerprint (canonical JSON, sha256), including every runtime identity the adapter reports |
| `cache.py` | `<cacheRoot>/<fp>/manifest.json` + files; a hit re-verifies every sha256 before copying; a corrupt entry is deleted and recomputed |
| `cancel.py` | cancel-file poll (1 s) and SIGTERM → exit 15 |
| `result.py` | artifact manifest, realpath/O_NOFOLLOW output paths (a symlink is refused) and the single-object stdout printer |
| `runner.py` | the pipeline: parse → thread bounds → `assert_gpu` → runtime identity → fingerprint → cache → gate → `ensure_device` → sampler → operation → cache store → result |

Environment knobs (all have production defaults):

| Variable | Default | Purpose |
| --- | --- | --- |
| `INFERNIX_GPU_LOCK_DIR` | `/run/infernix/gpu` | per-device lock directory |
| `INFERNIX_GPU_GATE_TIMEOUT` | `600` | gate wait in seconds before exit 10 |
| `INFERNIX_ADAPTER_CACHE_DIR` | `/var/cache/infernix/animation` | content cache |
| `INFERNIX_HUB_TOKEN_FILE` | — | file holding the hub bearer token |
| `INFERNIX_FRAMES_ROOT` | `$INFERNIX_ADAPTER_CACHE_DIR/frames` | persistent Blender frame root (params/profile `framesRoot` wins) |
| `INFERNIX_STAGING_ROOT` | — | workerd's staging root, which `framesRoot` must not overlap |

`assert_gpu` checks `deviceMatch` against the driver's name and `gcnArchName`.
PyTorch on ROCm 7.2 reports atlas's RX 7900 XTX as `AMD Radeon Graphics`
(`gcnArchName gfx1100`), so atlas matches `gfx1100`. Nomad matches the marketing
name (`4090`). Adapters load onto the recorded index (`device_index()` /
`device_string()`); `assert_on_gpu` rejects tensors on another GPU.

The Intel Arc A770 worker (16 GiB, i915, PCI `8086:56a0`) uses `xpu` exclusively through
PyTorch's XPU API. `torch.xpu` must be present and available. With no arch
alias, `torch.xpu.get_device_name()` supplies the entire identity:
`Intel(R) Arc(TM) A770 Graphics` matches `A770`. Admission requires
`torch.xpu.mem_get_info()`; without it, exit `gpu_unavailable` (11), since
allocator reservations cannot see the desktop or other jobs. Peak telemetry
uses `torch.xpu.max_memory_reserved()`. No CPU fallback; the worker's separate
admission gate keeps jobs off the shared desktop when its GPU is in use.

XPU telemetry samples per-process `/proc/self/fdinfo/*` every 1 s without
privileges. For `drm-driver` = `i915`, key on `(drm-pdev, drm-client-id)` rather than the
fd number, so two descriptors of one client count once and an fd number reused
by another DRM client starts a fresh baseline. Track client
high-water marks so regressing counters are not counted twice. Sum clients
per engine, then take the maximum `Δns / capacity` across engines per sample
(`drm-engine-capacity-<engine>`, default 1) for GPU-busy wall time across
overlapping or multi-instance engines. Start and `stop()` snapshots catch
between-tick work, even sub-second inference on an observed client. Work
before a DRM client's first observation is invisible, including work by a
short-lived client between ticks. `drm-resident-local0` measures resident
device memory; temperature and power stay 0 (i915 requires root).
Level Zero's `UR_RESULT_ERROR_OUT_OF_DEVICE_MEMORY` and XPU "out of memory" map
to exit 12.

`device` is the section-5 ID `gpu:<host>-<card>`; drop the prefix for the lock.
`gpu:atlas-7900xtx` holds `/run/infernix/gpu/atlas-7900xtx.lock`, the inode owned
by the Canix `lib/gpu-gate.nix` tmpfiles rule for `gpuDevice = "atlas-7900xtx"`.
Adapters open it read-only, never create or unlink it (`ProtectSystem=strict`
makes `/run` read-only).

`runner.run` reserves fd 1 for workerd's single JSON result. It redirects handler
and library output (including C `printf`) to stderr during the operation and
flushes stdio and libc buffers before restoring fd 1.

The fingerprint includes runtime identity: Blender's parsed `blender --version`
or TripoSG's verified `HEAD` plus patch sha256 (verification below). Unreadable
identity or unpinned source is `invalid_input` (14), never hashed as null.

### Tests

```sh
cd adapters/common
uv run python -m unittest discover -s tests -p '*_test.py'
```

The documented 113-test run needed no GPU or model. Coverage includes:

- Exit 13 for CPU-only torch, a helper on CPU (even after generation), or
  wrong GPU index; exit 12 for `torch.OutOfMemoryError`, HIP or XPU "out of
  memory", and `UR_RESULT_ERROR_OUT_OF_DEVICE_MEMORY`; exit 10 on gate timeout
  without running the handler; exit 15 on cancel file.
- Read-only gate inode; Python, fd-level and buffered libc `printf` kept out
  of the result; output traversal, realpath escapes and symlinks (`O_NOFOLLOW`).
- Stable fingerprints that vary with params, seed, inputs, profile, checkpoint
  revision and runtime (installed package, torch, HIP, CUDA, XPU, renderer
  version or source commit); null identity rejected. Cache corruption/missing
  files force recomputation; hits restore stored validation.
- Full SHA, local file and directory pins: reject branch/tag/short SHA, undeclared
  weights/files/shards, checkpoint escapes and absolute or `..` shard names
  before normalization. Accept Hugging Face `../../blobs/<sha>` links; reject
  links outside the repository cache and reject invalid weight indexes even
  behind directory symlinks.
- XPU without an Intel card: selection/mismatch, `mem_get_info` and fail-closed
  behavior without it, client-keyed i915 fdinfo, fd dedupe/reuse, regressing
  counters, capacity/overlap, `stop()` snapshot and allocator peak merge.

Per-adapter suites use the adapter's own environment. The `assemble` tests
require FFmpeg and fontconfig; the GPU suites use their worker's model libraries:

```sh
cd adapters/<adapter>
uv run python -m unittest discover -s tests -p '*_test.py'
```

With `blender` and `/dev/kfd`, `blender-cycles-hip` tests that `render_init`
stays registered and applies after loading a second `.blend`.

## Hardware evidence

GPU runs on 2026-11-13 used the stub hub below and
`systemd-run --user -p MemoryMax=24G -p MemorySwapMax=0 --wait --pipe`.
Peak VRAM is `mem_info_vram_used`, including the desktop (~4 GiB on atlas).
The Intel XPU worker instead merges process `drm-resident-local0` with
`torch.xpu.max_memory_reserved()`, excluding the desktop.

On the shared Intel XPU worker, `loginctl list-sessions` must show no interactive
user session on `seat0` except the greeter. The worker enforces this for the
configured desktop users in production; the harness runs checked before launch.

Before each run, `gamemoded -s` returned `gamemode is inactive` and no Steam
game process existed; the game guard skipped none. Atlas was running a
CPU-only headless game auto-play tournament, consistent with
VRAM/frames (FLUX peaked at 22.2 GiB, including the desktop's 4 GiB).

| Adapter | Host / device | Operation | Wall | Peak VRAM | GPU s | CPU s | Max °C | Max W | Result |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `qwen3-tts` | atlas `gfx1100` | 1 line → 24 kHz wav | 29.88 s | 6.47 GiB | 14.49 | 25.78 | 49 | 249 | `hardware-tested` |
| `qwen3-tts` (cache) | atlas | same content again | 2.56 s | 0 | 0 | 2.60 | — | — | verified hit |
| `flux2-klein` | atlas `gfx1100` | 1024², 4 steps, bf16 | 30.44 s | 22.2 GiB | 5.40 | 26.45 | 44 | 265 | `hardware-tested` |
| `sam2` | atlas `gfx1100` | 512², 1 point | 11.15 s | 1.59 GiB | 0.42 | 10.31 | 37 | 45 | `hardware-tested` |
| `blender-cycles-hip` | atlas HIP + VCN | 3 frames 160×120 + HEVC VAAPI | 4.09 s | 1.43 GiB | 0.10 | 0.06 | 39 | 38 | `hardware-tested` (fixture operation) |
| `triposg` | nomad 4090 Laptop | 1024² image + SAM mask → GLB | 188.32 s | 12.0 GiB | 179.26 | 188.22 | 88 | 81 | `hardware-tested` (hierarchical decoder, fp32) |
| `qwen3-tts` | Intel Arc `A770` | 1 line → 24 kHz wav | — | — | — | — | — | not run: admission gate closed |
| `sam2` | Intel Arc `A770` | 512², 1 point | — | — | — | — | — | not run: admission gate closed |
| `kimodo` | atlas `gfx1100` | 4 s prompt → BVH, 100 steps | 54.70 s | 17.85 GiB | 5.35 | 51.10 | 43 | 219 | `hardware-tested` |

When setting `peakVramGib`, distinguish device-wide peaks from job usage:

- FLUX.2 settles at 14.93 GB after `.to("cuda")`; ~22 GiB includes the copy
  transient and desktop. Budget 16 GiB for the pipeline plus room for the move.
- qwen3-tts: 47.46 s cold (ROCm kernel build), ~30 s warm.
- Blender's `peakVramBytes` is device-wide, not the delta for a small 160×120
  8-sample Cycles smoke fixture.
- TripoSG: FLUX mug (extents 1.91 × 1.44 × 1.21 m, 981k vertices, 1.96M
  faces, 188 s); red SAM fixture (390k vertices, 143 s). The featureless
  circle has no depth cue and produced a **flat disc** (Z extent 0.045):
  pipeline smoke test, not geometry evidence. Both peaked at 12.0 GiB
  (within the ≤13 GiB gate). Neither run certifies mesh quality (Phase C).
- Nomad's laptop 4090 hit 88 °C at 81 W in 3 minutes. Thermal headroom, not
  VRAM, limits long TripoSG jobs there.
- **Intel XPU: no hardware evidence.** Both adapters import and weights are
  downloaded (`torch==2.14.1+xpu`, `torchvision==0.29.1+xpu`,
  `torchaudio==2.11.0+xpu`), but `loginctl` found an interactive session with
  `Active=yes` on `seat0` every time. Without the driver path, `torch.xpu.is_available()`
  found no devices. The run command sets `LD_LIBRARY_PATH=/run/opengl-driver/lib`
  for NixOS's `libze_loader` and `libze_intel_gpu`. Mode 0666 makes
  `/dev/dri/renderD128` accessible even though `can` is not in `render`/`video`.
  Profiles stay `documented` until a real run is recorded here.
- Kimodo's 2026-11-13 run with LLM2Vec and the pinned Llama 3 mirror snapshot
  turned "a person walks forward and waves" (4 s) into a 270 KB BVH:
  120 frames at 30 fps on `somaskel77`, validation `ok`. The desktop used
  ~1.8 GB, so Atlas's foreign VRAM limit must leave about 16.2 GiB free.

### Reproduce

`harness/run_job.py` runs the unmodified adapter under the cgroup ceiling
with a fake envelope, placeholder token and **stub hub** (`python -m http.server`)
serving declared inputs at `<hub>/v1/assets/<assetId>/content`.

`$ANIM_ROOT` is the model root (`$ANIM_ROOT/.venvs/<adapter>`, `weights/`,
`cache/`, `locks/`, `runs/`):

```sh
export ANIM_ROOT=/data/nvme0/models/animation     # atlas (see "Model roots" below)
export ADAPTERS=/path/to/infernix/adapters
```

qwen3-tts:

```sh
$ANIM_ROOT/.venvs/qwen3-tts/bin/python harness/run_job.py \
  --adapter $ADAPTERS/qwen3-tts --python $ANIM_ROOT/.venvs/qwen3-tts/bin/python \
  --profile $ADAPTERS/qwen3-tts/profile.example.json --memory-max 24G \
  --workdir $ANIM_ROOT/runs/qwen3-tts-1 --cache-root $ANIM_ROOT/cache --lock-root $ANIM_ROOT/locks \
  --params '{"text":"Maybe Bob brought my mug.","speaker":"Vivian","language":"English"}'
```

flux2-klein:

```sh
$ANIM_ROOT/.venvs/flux2-klein/bin/python harness/run_job.py \
  --adapter $ADAPTERS/flux2-klein --python $ANIM_ROOT/.venvs/flux2-klein/bin/python \
  --profile $ADAPTERS/flux2-klein/profile.example.json --memory-max 24G \
  --workdir $ANIM_ROOT/runs/flux2-klein-1 --cache-root $ANIM_ROOT/cache --lock-root $ANIM_ROOT/locks \
  --params '{"prompt":"a painterly ceramic mug on a wooden table, soft window light, gouache texture",
             "steps":4,"width":1024,"height":1024}'
```

sam2:

```sh
$ANIM_ROOT/.venvs/sam2/bin/python harness/run_job.py \
  --adapter $ADAPTERS/sam2 --python $ANIM_ROOT/.venvs/sam2/bin/python \
  --profile $ADAPTERS/sam2/profile.example.json --memory-max 24G \
  --workdir $ANIM_ROOT/runs/sam2-1 --cache-root $ANIM_ROOT/cache --lock-root $ANIM_ROOT/locks \
  --input image=$ANIM_ROOT/fixtures/sam-input.png \
  --params '{"pointCoords":[[260,270]],"pointLabels":[1],"imageMime":"image/png"}'
```

blender-cycles-hip (atlas; uses the adapter's smoke script in place of a
studio-pipeline operation):

```sh
INFERNIX_FFMPEG=/nix/store/8280gf6l76z9gqb1hwk3c29ivskspjl2-ffmpeg-9.0.2-bin/bin/ffmpeg \
INFERNIX_VAAPI_DEVICE=/dev/dri/renderD128 \
$ANIM_ROOT/.venvs/blender-cycles-hip/bin/python harness/run_job.py \
  --adapter $ADAPTERS/blender-cycles-hip --python $ANIM_ROOT/.venvs/blender-cycles-hip/bin/python \
  --profile $ADAPTERS/blender-cycles-hip/profile.example.json --memory-max 24G \
  --workdir $ANIM_ROOT/runs/blender-1 --cache-root $ANIM_ROOT/cache --lock-root $ANIM_ROOT/locks \
  --params '{"blenderScript":"'$ADAPTERS'/blender-cycles-hip/fixtures/minimal_render.py",
             "frameStart":1,"frameEnd":3,"fps":24,"outputName":"preview.mp4"}'
```

triposg (nomad, over ssh): the venv's torch needs
`LD_LIBRARY_PATH=/run/opengl-driver/lib` for the NixOS driver; apply all
patches in `triposg/patches/`:

```sh
export NOMAD_ROOT=/data/models/animation        # nomad model root
ssh can@lnomad "LD_LIBRARY_PATH=/run/opengl-driver/lib \
  INFERNIX_TRIPOSG_CODE=$NOMAD_ROOT/code/TripoSG \
  $NOMAD_ROOT/.venvs/triposg/bin/python $NOMAD_ROOT/harness/run_job.py \
  --adapter $NOMAD_ROOT/adapters/triposg --python $NOMAD_ROOT/.venvs/triposg/bin/python \
  --profile $NOMAD_ROOT/adapters/triposg/profile.example.json --memory-max 24G \
  --workdir $NOMAD_ROOT/runs/triposg-mug --cache-root $NOMAD_ROOT/runs/triposg-mug/cache \
  --lock-root $NOMAD_ROOT/locks \
  --input image=$NOMAD_ROOT/fixtures/mug.png --input mask=$NOMAD_ROOT/fixtures/mug-mask.png \
  --params '{\"imageMime\":\"image/png\",\"maskMime\":\"image/png\",\"steps\":40,
             \"numTokens\":2048,\"decoder\":\"hierarchical\"}'"
```

Intel XPU worker (over SSH): set `LD_LIBRARY_PATH` so Level Zero can find the
NixOS driver. Set `XPU_ROOT` to the provisioned model root and `WORKER_USER` to
the account that runs the adapter. Before running sam2, set `localPath` to the
downloaded `.pt` and add its sha256 to `files`.

```sh
export XPU_ROOT=/path/to/infernix-xpu
export WORKER_USER=infernix  # replace with the configured worker account
export XPU_ADAPTERS=$XPU_ROOT/adapters
export LD_LIBRARY_PATH=/run/opengl-driver/lib

sudo -u "$WORKER_USER" $XPU_ROOT/.venvs/qwen3-tts/bin/python $XPU_ROOT/harness/run_job.py \
  --adapter $XPU_ADAPTERS/qwen3-tts --python $XPU_ROOT/.venvs/qwen3-tts/bin/python \
  --profile $XPU_ADAPTERS/qwen3-tts/profile.xpu.example.json --memory-max 12G \
  --workdir $XPU_ROOT/runs/qwen3-tts-xpu-1 --cache-root $XPU_ROOT/cache \
  --lock-root $XPU_ROOT/locks \
  --params '{"text":"Maybe Bob brought my mug.","speaker":"Vivian","language":"English"}'

sudo -u "$WORKER_USER" $XPU_ROOT/.venvs/sam2/bin/python $XPU_ROOT/harness/run_job.py \
  --adapter $XPU_ADAPTERS/sam2 --python $XPU_ROOT/.venvs/sam2/bin/python \
  --profile $XPU_ROOT/runs/sam2-xpu-1/profile.json --memory-max 12G \
  --workdir $XPU_ROOT/runs/sam2-xpu-1 --cache-root $XPU_ROOT/cache \
  --lock-root $XPU_ROOT/locks --input image=$XPU_ROOT/fixtures/sam-input.png \
  --params '{"pointCoords":[[260,270]],"pointLabels":[1],"imageMime":"image/png"}'
```

kimodo (atlas): provision and pin the gated encoder first; point
`checkpoint.localPath` and `helpers[0].localPath` at the provisioned paths:

```sh
export DEV_ROOT=/data/nvme0/models/animation-dev
$DEV_ROOT/.venvs/kimodo/bin/python harness/run_job.py \
  --adapter $ADAPTERS/kimodo --python $DEV_ROOT/.venvs/kimodo/bin/python \
  --profile $ADAPTERS/kimodo/profile.example.json --memory-max 24G \
  --workdir $DEV_ROOT/runs/kimodo-1 --cache-root $DEV_ROOT/cache --lock-root $DEV_ROOT/locks \
  --params '{"prompt":"a person walks forward and waves","durationSeconds":4.0}'
```

### Environment build

atlas (ROCm, PyTorch 2.14.1+rocm7.2, python 3.12):

```sh
uv venv --python 3.12 $ANIM_ROOT/.venvs/<adapter>
uv pip install --python $ANIM_ROOT/.venvs/<adapter>/bin/python \
  --index-strategy unsafe-best-match \
  --index-url https://download.pytorch.org/whl/rocm7.2 \
  --extra-index-url https://pypi.org/simple \
  "torch==2.14.1+rocm7.2" "torchvision==0.29.1+rocm7.2" "torchaudio==2.11.0+rocm7.2"
uv pip install --python $ANIM_ROOT/.venvs/<adapter>/bin/python -e $ADAPTERS/common
```

Use `--index-strategy unsafe-best-match`: PyPI also publishes `torch` and has
`triton-rocm` 3.8; the ROCm index has an old rc. Set `CC` explicitly for Triton's
first kernel build; a transient `systemd-run` unit does not inherit it:

```sh
CC=/nix/store/3d1c302vw7kc8a5vknhmn34c0pd7zm6m-gcc-wrapper-15.3.0/bin/gcc
```

nomad (CUDA 12.6 wheels on a CUDA 13.2 driver, python 3.12):

```sh
uv pip install --python $V --index-strategy unsafe-best-match \
  --index-url https://download.pytorch.org/whl/cu126 --extra-index-url https://pypi.org/simple \
  "torch==2.14.1+cu126" "torchvision==0.29.1+cu126" "torchaudio==2.11.0+cu126"
```

Intel XPU worker (Python 3.12): sync each adapter's frozen `<adapter>/xpu/`
project; leave the default ROCm lock untouched:

```sh
export XPU_ROOT=/path/to/infernix-xpu
UV_PROJECT_ENVIRONMENT=$XPU_ROOT/.venvs/<adapter> \
  uv sync --frozen --project $ADAPTERS/<adapter>/xpu --python 3.12
```

sam2's `git+https` dependency requires `git` on `PATH`
(on NixOS: `nix shell nixpkgs#uv nixpkgs#git -c uv sync …`).

The XPU lock pins `torch==2.14.1+xpu`, `torchvision==0.29.1+xpu` and
`torchaudio==2.11.0+xpu` from `https://download.pytorch.org/whl/xpu`. On NixOS
the wheels still need the system Level Zero loader and Intel GPU driver:

```sh
LD_LIBRARY_PATH=/run/opengl-driver/lib
```

Ungated Apache-2.0 / MIT weights only. Provision Kimodo's gated text encoder
separately below:

```sh
python -c "from huggingface_hub import snapshot_download as d; d(repo_id='Qwen/Qwen3-TTS-12Hz-0.6B-CustomVoice', local_dir='$ANIM_ROOT/weights/qwen3-tts-0.6b-customvoice')"
python -c "from huggingface_hub import snapshot_download as d; d(repo_id='black-forest-labs/FLUX.2-klein-4B', local_dir='$ANIM_ROOT/weights/flux2-klein-4b')"
python -c "from huggingface_hub import snapshot_download as d; d(repo_id='facebook/sam2.1-hiera-small', local_dir='$ANIM_ROOT/weights/sam2.1-hiera-small')"
python -c "from huggingface_hub import snapshot_download as d; d(repo_id='VAST-AI/TripoSG', local_dir='$ANIM_ROOT/weights/triposg')"
```

Installing `kimodo` builds `motion_correction` (C++17 pybind11, foot-skate
post-processing, no CUDA). Put `cmake`, `make` and a C++17 compiler on `PATH`:

```sh
uv sync --frozen --project $ADAPTERS/kimodo     # UV_PROJECT_ENVIRONMENT=<venv>
export HF_HOME=$DEV_ROOT/kimodo/hf-cache HF_TOKEN="$(cat $XDG_RUNTIME_DIR/agenix/can_hugging_face)"
python - <<'PY'
from pathlib import Path
from huggingface_hub import snapshot_download

# Kimodo's own weights are a plain directory: upstream names a checkpoint folder
# after the model, so the directory name is load-bearing.
snapshot_download(
    "nvidia/Kimodo-SOMA-RP-v1.2",
    revision="0e3c89024d896064b6851201373f7834784a386b",
    local_dir="/data/nvme0/models/animation-dev/kimodo/weights/Kimodo-SOMA-RP-v1.2",
)
# The adapter loads the encoder by snapshot path, never by repo id, so the cache
# only has to hold the pinned snapshots; refs/main must match the pin byte for
# byte.
for repo, revision in [
    ("McGill-NLP/LLM2Vec-Meta-Llama-3-8B-Instruct-mntp", "31474e395ada192e8ed1586db6be79fb3b70c9c0"),
    ("McGill-NLP/LLM2Vec-Meta-Llama-3-8B-Instruct-mntp-supervised", "baa8ebf04a1c2500e61288e7dad65e8ae42601a7"),
]:
    path = Path(snapshot_download(repo, revision=revision, ignore_patterns=["original/*"]))
    ref = path.parents[1] / "refs" / "main"
    ref.parent.mkdir(parents=True, exist_ok=True)
    ref.write_text(revision)
PY
```

The LLM2Vec downloads above are ungated. The worker account cannot fetch the
gated Llama 3 base: fetch the ten declared loader files via
`helpers[0].checkpoints[0].mirror`, check each sha256, then move them to
`hub/models--meta-llama--Meta-Llama-3-8B-Instruct/snapshots/8afb486c…/`.
Write only the pinned revision to `refs/main`. Canix's provisioning unit
performs the same steps from the profile.

Empty declarations, missing or different files, and undeclared snapshot
files fail closed with exit 14 naming the checkpoint. Declare `config.yaml`
too: it instantiates classes and selects weight paths.

### Per-adapter notes

**assemble.** CPU-only. Requires FFmpeg 8+ (`drawtext`, `loudnorm`, `libx264`,
AAC, MP4 muxer `empty_hdlr_name`), `ffprobe`, and `fc-match` with a sans-serif
font. Run `uv sync --locked` in `adapters/assemble`, then register `assemble-cpu`:

```toml
[[adapters]]
workload = "animation"
queues = ["assemble"]
profiles = ["assemble-cpu"]
artifacts = true
command = "/path/to/venv/bin/python"
args = ["/path/to/adapters/assemble/adapter.py"]
```

Submit with `profile:assemble-cpu`, `payload.operation` = `assemble`, and
[`profile.example.json`](assemble/profile.example.json) in `payload.profile`.
Declare each `payload.inputs` asset by ID and SHA-256: exact edit JSON bytes
(`role: manifest`, `mime: application/json`), WAVs (`role: wav`), rendered MP4s
(`role: shot`). Order turns in the manifest, not the envelope: reordering
changes its hash and the cache key.

- `turns`: `{wav_sha256, speaker_id, caption, offset_ms}` in order. Offsets
  start at the previous turn's end (timeline zero for the first). Negative
  offsets mix overlaps; the later active turn wins caption and highlight.
  Optional `cut` sets `start_ms` and/or `end_ms` on the uncut timeline.
- `speakers` maps IDs to `{label, color}`. `visual` is `{kind: "plain", color}`,
  `{kind: "tiles", tiles: [{speaker_id}, ...]}` (1–4, labels and colors from
  `speakers`), or `{kind: "shots", shots: [{shot_sha256}, ...]}` (up to 16).
  Shots play in order from zero, mute source audio, and hold the last frame
  if shorter than the edit. `profile.limits.maxInputSeconds` caps each shot
  and their sum. Colors are `#rrggbb`.
- Require `params.badge`; `width`, `height`, `fps` default to 1080×1920 at
  30 fps. Output one fast-start H.264/AAC MP4. Normalize dialogue before adding
  generated room tone; use one pass if measurements fall outside FFmpeg's
  two-pass range. Report decoded AAC in `validation.loudness` (`integratedLufs`,
  `truePeakDbtp`); warn if unmeasurable, outside −14 ±1 LUFS, or above −1 dBTP.
  Room-tone-only cuts stay quiet.

**qwen3-tts.** Fixed `attn_implementation="sdpa"` (FlashAttention-2 is
CUDA-only). `device_map` uses the `assert_gpu` index (`cuda:<n>` on ROCm/CUDA,
`xpu:<n>` on Intel XPU). The adapter runs bf16 inference, checks GPU placement of
the speech tokenizer (`model.model.
speech_tokenizer.model`), and emits mono 16-bit WAV at the model rate. `params`: `text`,
`speaker` (required), `language`, `instruct`, `temperature`, `topK`, `topP`,
`maxNewTokens`, `outputName`. The runner seeds sampling with `payload.seed` so
identical envelopes reproduce identical audio (two identical runs produced
matching audio sha256).

**flux2-klein.** diffusers 0.43 `Flux2KleinPipeline`, bf16, all on GPU.
Only `black-forest-labs/FLUX.2-klein-4B` is allowed (9B and `dev` are FLUX
Non-Commercial: exit 13). The adapter loads the profile pin or a hash-matching
local copy without `enable_model_cpu_offload` and checks GPU placement after
load and generation to catch offload hooks. `params`: `prompt` (required),
`steps` (default 4), `guidanceScale` (1.0), `width`/`height` (1024), `outputName`.

**sam2.** SAM 2.1 hiera-small image predictor. `apply_postprocessing=False`
avoids the CUDA extension on ROCm and XPU; autocast follows `cuda`/`xpu`.
Missing or mismatched pinned `.pt` at `checkpoint.localPath` fails before
`build_sam2`, never falling back to random weights. Mask from
`params.pointCoords` / `pointLabels` / `box`, not background removal. Outputs
`mask.png` (mode `L`) and `mask.json` (score and prompt).

**blender-cycles-hip.** Runs a studio-pipeline `blender/operations` script headless:

```
blender --background --factory-startup --python-exit-code 13 \
  --python-expr <guard> --python <params.blenderScript> --python-expr <verify>
```

The guard sets `compute_device_type` to profile `HIP`/`OPTIX`, enables only
those devices, and sets `scene.cycles.device = "GPU"`, OIDN denoise and
`denoising_use_gpu` (required property). It prints a marker or raises.
The `@bpy.app.handlers.persistent` `render_init` hook survives a new `.blend`
and reapplies the guard before render, rejecting non-Cycles scenes. Afterward,
verify rechecks engine/device/denoise/device name on the rendered scene.
Classify OOM first (`oom`, exit 12, even if Blender exits 13); a missing marker
is `backend_mismatch` (13), other failures ordinary errors.

The operation receives its inputs through the environment (`INFERNIX_BLENDER_ARGS`
JSON, `INFERNIX_STAGING_DIR`, `INFERNIX_FRAMES_DIR`, `INFERNIX_FRAME_START`,
`INFERNIX_FRAME_END`, `INFERNIX_FPS`) and writes `####.png` frames. The adapter
encodes the master with `ffmpeg -c:v hevc_vaapi` (atlas, `INFERNIX_VAAPI_DEVICE`
render node) or `hevc_nvenc` (nomad). Only the master and `frames.json` locator
(per-frame sha256) are artifacts. Frames persist by fingerprint and are reused
only if every sha256 matches. Root precedence: `params.framesRoot`, profile
`framesRoot`, `INFERNIX_FRAMES_ROOT`, `$INFERNIX_ADAPTER_CACHE_DIR/frames`.
Reject roots inside, equal to, or above attempt staging or `INFERNIX_STAGING_ROOT`
after `realpath` comparison (`invalid_input`, 14). `cpuPolicy: permitted`
(in practice `authoring`) skips the GPU guard, frames and encode.

**triposg.** Upstream has no `pyproject.toml`. The adapter pins dependencies
in its own pyproject, adds `$INFERNIX_TRIPOSG_CODE` to `sys.path` and loads
weights from local files only. It blocks `briarmbg` and `briaai` imports.

Supply a separate mask (`role: mask`) or a PNG with a transparent background
and a nonempty foreground. The adapter crops to the mask and composites onto
white. A separate mask takes precedence over alpha. If you set `maskRole`,
the named input must exist.

Verify `$INFERNIX_TRIPOSG_CODE` before hashing: `git rev-parse HEAD` must equal
`code.commit`. Build the expected tree in a throwaway worktree of the same
repo (`git worktree add --detach`, then `git apply` each patch in order).
Both `git diff --binary HEAD` and `git status --porcelain` must match that
tree's outputs byte for byte.
Only the exact checkout can reuse cache with identity
`<head>+patches:<sha256 of the concatenated patches>`. Four patches in
`triposg/patches/` make fc5c409 runnable:

1. Load `diso` lazily: only flash uses `DiffDMC`, and building the sdist
   requires the CUDA toolkit.
2. and 3. Replace `from diffusers.models.normalization import LayerNorm` in
   the VAE and transformer (no diffusers release exports it) with
   `torch.nn.LayerNorm`. Output norm eps changes from `FP32LayerNorm`'s
   1e-6 to 1e-5: geometry is from patched TripoSG, not an upstream-certified build.
4. Cast the VAE's positional embeddings back to the decoder dtype. Otherwise
   the frequency buffer promotes queries to FP32 even with FP16 weights.

`params.decoder`: `flash` (upstream default, needs `diso`) or `hierarchical`
(`skimage` marching cubes on CPU for mesh extraction, not inference). The
adapter records the decoder and precision in `geometry.json` and reports
hierarchical decoding in `validation.findings`. Nomad lacks a CUDA toolkit;
select `hierarchical` explicitly. The measurements above used FP32.

**kimodo.** Kimodo-SOMA-RP-v1.2 generates motion on reduced SOMA `somaskel30`
and exports `somaskel77`. Use the low-level API, not the CLI, with SOMA defaults:

```python
model([prompt], [frames], num_denoising_steps=100, multi_prompt=True,
      num_samples=1, post_processing=True, return_numpy=True)
```

`post_processing=True` runs CPU `motion_correction` (foot-skate cleanup).
The adapter checks `params` before model construction (exit 14 on failure):

- `prompt`: required, ≤1000 characters.
- `durationSeconds`: finite, default 4, bounded by `limits.maxOutputSeconds`
  and `limits.maxFrames` at 30 fps.
- `diffusionSteps`: 1–1000, default 100. `outputName`: default `motion.bvh`,
  checked for traversal. The runner applies `payload.seed` (0–2³²−1) before load.

One BVH (`application/x-bvh`): somaskel77 hierarchy, root translation, per-joint
ZYX local rotations, `Frame Time: 1/30`, offsets and root motion in centimetres
(metres × 100, BONES-SEED), and T-pose rest pose (`standard_tpose=True`) for
Blender retargeting. Maximum 10 s (300 frames at 30 fps).

`checkpoint.localPath` must be a local directory named `Kimodo-SOMA-RP-v1.2`
(upstream uses `CHECKPOINT_DIR/<display name>`). Remote-only or misnamed is
`invalid_input`, never an unpinned download. `pinned_source` verifies every
declared sha256, rejects undeclared weights, and requires every indexed shard
to be declared: paths resolve relative to their index, `blobs/<sha>` links stay
in the repository cache, and absolute or `..` shard paths exit 14 before
normalization (Transformers joins the raw path to the index directory).

Stage declared files from the checkpoint and three encoder snapshots under
`$INFERNIX_ADAPTER_CACHE_DIR/kimodo-staging/<sha256 of every pin>/`. Reflink or
copy bytes, never hardlink; hash again to catch source changes after verification.
The tree contains only declared files (no symlinks or extras), all read-only,
including rewritten configs. Publish by renaming a complete temporary tree so
concurrent jobs never see partial contents. Rehash against the manifest before
reuse; rebuild on tampering. Load with the staging tree as the working directory.

Read declared `config.yaml` once from staging. OmegaConf's YAML loader preserves
its types and rejects duplicate keys (exit 14). Hydra instantiates only the
checked config; upstream does not reread it. Rewrite `checkpoint_dir` to the
staging root. Reject other `${...}` interpolation, including escaped
`\${oc.env:…}` and defaulted `${oc.select:checkpoint_dir,…}`. Each `_target_`
must be one of `kimodo.model.Kimodo`,
`kimodo.model.twostage_denoiser.TwostageDenoiser`,
`kimodo.motion_rep.KimodoMotionRep`, `kimodo.skeleton.SOMASkeleton30`. Confine all
string leaves (including `folder`, `stats.folder`, `_args_` and new fields):
pin internal paths to published absolute paths; reject absolute, escaping or
missing paths with exit 14.

LLM2Vec uses gated Meta-Llama-3-8B-Instruct (8B) and two LoRAs. Pin all three
snapshots with full 40-hex revisions in `helpers[0].checkpoints`; declare and
verify every file in each snapshot under the `helpers[0].localPath` Hugging Face
cache (weights, shard index, config.json, adapter_config.json, tokenizer files,
and generation_config). At the cache level, allow only those three repos and
require `refs/main` to match byte for byte (no newline or case folding).

Load everything by staged path; never pass repo IDs to `from_pretrained`.
Attach and merge mntp into the base before attaching mntp-supervised, in
training order. PEFT warnings for missing or unexpected keys at either attach
or reuse of the default adapter name exit 14. Rewrite `adapter_config.json`
to point to the staged base. Confine `*_file`, `*_path`, `*_dir`,
`*name_or_path`, and `auto_map` config entries to staging: an external
`tokenizer_file` is exit 14; internal paths are pinned. Vocabulary, merges
and added tokens are data, so `/ /` is a valid merge.

Set `HF_HOME` and `HF_HUB_CACHE` to empty staging dirs, set `HF_HUB_OFFLINE=1`
and `TRANSFORMERS_OFFLINE=1`, clear `TEXT_ENCODERS_DIR` and `CHECKPOINT_DIR`,
and pin `TEXT_ENCODER_DEVICE` to the selected GPU (never `TEXT_ENCODER_DEVICE=cpu`).
Check frames against config `fps` before model load. Cache identity includes
the installed `kimodo` PEP 610 commit, three encoder pins, staging key (bump
`STAGING_VERSION` for rewrite changes) and encoder assembly version (bump
`ENCODER_ASSEMBLY_VERSION` for LoRA stacking changes).

ROCm: no CUDA-only code; Kimodo uses PyTorch and one CPU C++ extension.
`torch.backends.cuda` TF32 and `torch.backends.cudnn` flags in `kimodo/tools.py`
also exist on ROCm. Atlas `torch 2.14.1+rocm7.2` / `gfx1100` loaded the pin,
ran 100 steps and exported BVH. The denoiser uses checkpoint fp32 (1.15 GiB
allocator peak); profile `bf16` is the upstream encoder dtype. The README's
~17 GiB comes from the 8B text encoder.

**kokoro-rhubarb.** Approve speech before submitting lip sync:

- `tts`: GPU Kokoro-82M with `params.text`, optional `params.voice` (default
  `af_bella`). IDs match `[a-z]{2}_[a-z0-9]+` and require a hash-pinned
  `voices/<id>.pt` in local `checkpoint.files`. Reject undeclared IDs and
  prefixes other than American (`a`) or British (`b`) English before load.
  Misaki English G2P uses CPU spaCy `en_core_web_sm` 3.8.0; the schema allows
  this learned tagger as an `onGpu: false` helper for Kokoro alone. Pin its
  wheel by URL in `pyproject.toml` and hash in `uv.lock`. Refuse runtime downloads.
- `face`: the adapter verifies the approved WAV sha256 (refusing a mismatch),
  runs Rhubarb (`INFERNIX_RHUBARB`, the second named CPU exception), and merges
  `mouth_A`…`mouth_H` and `mouth_X` curves into the input motion bundle. Two
  keys per cue boundary preserve steps under linear resampling.

**audio2face.** Scaffold only. Its `README.md` has SDK build steps (CUDA
12.8–12.9, TensorRT 10.13–<11, Python 3.8–3.10 for model scripts) and the
retarget blocker. The `blocked` profile exits 13 with build steps rather
than waiting on a missing TensorRT engine.

## Blockers and deviations

- **Kimodo mirror.** `meta-llama/Meta-Llama-3-8B-Instruct` returned 403 for
  `can_hugging_face` (`canik0`) despite licence acceptance. Keep Meta's
  `8afb486c` and hashes; `NousResearch/Meta-Llama-3-8B-Instruct@53346005` is only
  transport. Four shard sha256s reproduce Meta's LFS pointer blob IDs
  (`69e1a87`, `3a8b51f`, `706b3a1`, `280b920`, visible without access); the
  six other loader files have identical Git blobs. Drop the mirror once
  authorized, not the hashes.
- **Model roots.** `/data/nvme0/models` (atlas) and `/data/models` (nomad) are
  root-owned. The hardware runs used temporary writable roots while provisioning
  requests for `/data/nvme0/models/animation` and `/data/models/animation` were
  pending. Kimodo likewise uses a temporary development root pending a separate
  request for `/data/nvme0/models/animation-dev`. Until the final directories
  are provisioned, set `$ANIM_ROOT` and `$DEV_ROOT` to the temporary roots on
  their respective workers, and set each run profile's `localPath` entries to
  match. Keep each temporary root on the same filesystem as its final path so
  the move is a rename. Example profiles name the final paths.
- **Nomad `diso`.** The sdist needs a CUDA toolkit, absent on this worker.
  TripoSG uses hierarchical (skimage); selecting flash without `diso` is
  `invalid_input`. Build with Nix `cuda_nvcc` + gcc, `--no-build-isolation`,
  to restore flash.
- **Python formatting.** `treefmt` is harbor-rs's rustfmt-only module; no
  `treefmt.toml` or Python formatter. Hand-format to 100 columns.
- **ROCm locks.** Use committed `uv.lock` files. Only `uv lock` needs
  `--index-strategy unsafe-best-match` when re-locking.
