# infernix

<!-- simit:badges:start -->

![CI](https://img.shields.io/badge/CI-managed-2088ff) [![Nix](https://img.shields.io/badge/Nix-drift-5277c3)](flake.nix) [![crates.io](https://img.shields.io/badge/crates.io-publishable-f46623)](https://crates.io/crates/infernix-image-run) ![artifacts](https://img.shields.io/badge/artifacts-configured-2ea44f)

<!-- simit:badges:end -->

`infernix` manages self-hosted AI/ML inference on NixOS: Ollama and llama-swap
(llama.cpp) for LLMs, ComfyUI for diffusion, and Qdrant and SurrealDB for
vector storage. The `services.infernix.*` modules
share a GPU setting for switching between AMD/ROCm, NVIDIA/CUDA, and CPU in
one line. Home Manager turns local endpoints into Goose defaults/providers and
[yeeHaw](https://codeberg.org/caniko/yeehaw) steeds.

For queued jobs, see [docs/workload-protocol.md](docs/workload-protocol.md)
and the adapter inventory in [adapters/README.md](adapters/README.md).

## What it provides

NixOS modules (`nixosModules.default`):

- **`services.infernix.gpu`** — shared vendor setting (`amd` / `nvidia` / `cpu`),
  `HSA_OVERRIDE_GFX_VERSION`, device masking, and `pkgs` passthrough for
  `rocmSupport`/`cudaSupport`.
- **`services.infernix.ollama`** — GPU-aware `services.ollama` packages,
  host/port, model preloading, and firewall rules.
- **`services.infernix.llama-swap`** — switches `llama-server` models. Supports
  draft models for speculative decoding, automatic Hugging Face GGUF downloads
  via `infernix-download`, per-model TTL and extra CLI args, flash-attention
  all-quants, and CPU tuning.
- **`services.infernix.comfyui`** — ComfyUI diffusion interface with
  GPU-aware defaults, device masking, state/model directories, extra model
  paths, and per-interface firewall rules. `proxy.listenStreams` fronts
  loopback ComfyUI with a socket-activated proxy. With `proxy.onDemand`, the
  first connection starts ComfyUI; both stop after `proxy.idleExit`, freeing
  VRAM.
- **`services.infernix.modelFetch.jobs`** — manual-only
  `model-fetch-<name>` oneshots download a pinned Hugging Face revision,
  verify sizes and sha256, and publish files and a ready manifest atomically.
  Reruns skip when both verify.
- **`services.infernix.qdrant`** — vector database with HTTP/gRPC ports,
  storage and snapshot paths, and firewall rules.
- **`services.infernix.surrealdb`** — multi-model database with
  `backend = "surrealkv" | "rocksdb" | "memory"` (default SurrealKV), a raw
  `dbPath` override, structured root auth, extra CLI flags, and firewall rules.
- **`services.infernix.fleet`** — GPU backends for the generated load balancer
  and node control service. Set `address` to dial the backend; `lanIp` is a
  compatibility alias.

### Inference packages

All packages, including `ollama`, `llama-cpp`, and `llama-swap`, use one
`nixos-unstable` input. GPU-aware packages reuse your `services.infernix.gpu.pkgs`
configuration (`rocmSupport`, `cudaSupport`, `allowUnfree`, and other settings)
without adding a channel.

Colibri is no longer a flake dependency, and `colibri-hip` and `colibri-cuda`
outputs are retired. To use it, pin your own engine in
`services.infernix.colibri.package`; `lib.colibriPackaging.mkColibriGpu` and
module validation still work. llama-swap alone needs no Colibri source or toolchain.

Home-manager modules (`homeModules.default`):

- **`services.infernix.modelProviders`** — shared provider/model catalog for
  opt-in OpenCode and Claude Code modules.
- **`services.infernix.endpoints`** — declare each reachable local backend once:
  type, URL, models with context size, and optional contention metadata.
- **`services.infernix.ollama` aliases** — generate `ollama-load-<model>` and
  `ollama-unload-<model>` from Ollama endpoints.
- **`services.infernix.goose`** — read-only Goose providers and defaults from
  local endpoints, ready to wire into `programs.goose.*`.
- **`services.infernix.yeehaw`** — generates read-only
  `services.infernix.yeehaw.generatedSteeds` from `endpoints`. Wire it into
  `programs.yh.steeds` per user (see Quick start): `sharedModules` applies to
  everyone, and even `mkIf` type-checks the option for users without yeeHaw.
- **`services.infernix.ponytail`** — installs the pinned Ponytail runtime and
  wires hooks/plugins plus instruction and skill fallbacks for harnesses in
  either Ponytail's portability matrix or Infernix's registry. Local,
  idempotent activation preserves existing JSON and instructions without an
  interactive installer. `registeredHarnesses` and `adapterStatus` are read-only.
  Leave `defaultMode` null to preserve the user's default; set it to manage
  Ponytail's persisted default with Infernix.
- **`services.infernix.harnesses`** — shared registry for integrations such
  as MCP, with a probe command and optional adapter metadata per entry. The
  default `mode = "auto"` checks the Home Manager profile and activation `PATH`.
  Use `force` for GUI or config-only clients and `off` to skip integration
  without uninstalling. Read the plan at `services.infernix.harnessRegistry.plan`.
  Fleetix renders and reconciles MCP, records ownership in
  `$XDG_STATE_HOME/fleetix/mcp.json`, and reports configured/skipped harnesses
  at activation. `harnessRegistry.statusFile` is deprecated.

Infernix owns Ponytail's pin, adapters, and native hook/plugin installation.
Skillnet owns authored skills, materialised views, and usage storage; canix
owns user/host opt-in. Don't copy Ponytail into Skillnet or put per-harness
installation policy in canix.

### Harness auto-configuration

The default module imports `fleetix.homeModules.mcp`. Use `fleetix.mcp` for
new integrations; generic adapters don't need OpenPencil.
`services.infernix.mcp.servers` and harness `auto`/`force`/`off` remain
compatibility shims. For new integrations:

```nix
{
  imports = [ infernix.homeModules.default ];
  fleetix.mcp = {
    enable = true;
    harnesses.codex.enable = true;
    harnesses.omp.enable = true;
    servers.graph.url = "http://localhost:8781/mcp";
  };
}
```

`services.infernix.mcp.servers.<name>.harnesses = null` (default) considers all
registered adapters; a list narrows the candidates. Each follows its registry
mode. Missing `auto` clients are reported as skipped, not errors, and get no
empty config. Switch Home Manager again after installing a client. Removing a
configured client prunes only owned entries.

Fleetix offers native, managed-entry merge (strict JSON/TOML), and export
delivery. Declarative destinations require native or export. Nix consumers use
`fleetix.mcp.rendered` or the pure `fleetix.lib.mcp.renderServers` API. See
Fleetix's `MCP.md` for capabilities, ownership conflicts, secret references,
migration adoption, and cleanup.

Additional opt-in Home Manager modules:

- **`homeModules.openpencil`** — registers the legacy OpenPencil MCP server
  through Fleetix's independent harness catalogue.
- **`homeModules.opencode`** — writes OpenCode's provider/model settings from
  the shared catalog.
- **`homeModules.claude-code`** — installs Claude Code and Claude Code Router,
  starts the loopback gateway, and exposes Codex through `/model codex,default`.
  The Codex provider runs `codex exec` directly; it does not use MCP or ACP.
- **`homeModules.goose`** and **`homeModules.yeehaw`** — wire the generated
  settings when you also import the corresponding upstream Home Manager module.

## Quick start

```nix
{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    home-manager.url = "github:nix-community/home-manager";
    infernix.url = "github:caniko/infernix";
  };

  outputs = {nixpkgs, home-manager, infernix, ...}: {
    nixosConfigurations.atlas = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux";
      modules = [
        infernix.nixosModules.default
        ({pkgs, ...}: {
          services.infernix.gpu = {
            vendor = "amd";
            pkgs = pkgs;          # pass a pkgs with rocmSupport = true
            amd.gfxVersion = "11.0.0";
          };

          services.infernix.ollama = {
            enable = true;
            loadModels = ["gemma4:31b-it-q4_K_M"];
          };

          services.infernix.llama-swap = {
            enable = true;
            modelsDir = "/var/lib/llama-models";
            hfTokenPath = "/run/secrets/hf-token";
            models.coder = {
              repo = "unsloth/Qwen3-Coder-Next-GGUF";
              file = "Qwen3-Coder-Next-Q4_K_M.gguf";
              ctxSize = 65536;
            };
          };

          services.infernix.comfyui = {
            enable = true;
            host = "0.0.0.0";
            modelsDir = "/var/lib/comfyui/models";
          };

          services.infernix.qdrant.enable = true;
          services.infernix.surrealdb = {
            enable = true;
            # Optional: defaults to "surrealkv".
            backend = "surrealkv";
            auth = {
              enable = true;
              password = "replace-me";
            };
          };

        })
      ];
    };

    homeConfigurations."can@atlas" = home-manager.lib.homeManagerConfiguration {
      modules = [
        infernix.homeModules.default
        infernix.homeModules.yeehaw
        ({config, ...}: {
          services.infernix.endpoints = {
            local-ollama = {
              type = "ollama";
              url = "http://localhost:11434";
              models.gemma4.name = "gemma4:31b-it-q4_K_M";
            };

            local-llama-swap = {
              type = "llama-swap";
              url = "http://localhost:8013";
              models.coder = {
                name = "qwen3-coder-next";
                ctxSize = 65536;
                blockingGroup = "local-gpu";
              };
            };
          };

          services.infernix.goose = {
            enable = true;
            defaultEndpoint = "local-llama-swap";
            defaultModel = "coder";
          };

          services.infernix.yeehaw.enable = true;
        })
      ];
    };
  };
}
```

With the upstream modules imported, `infernix.homeModules.goose` writes
`programs.goose.*` from `services.infernix.goose.*`, and
`infernix.homeModules.yeehaw` writes `programs.yh.steeds` from
`services.infernix.yeehaw.generatedSteeds`.

To enable Ponytail's shared guidance and harness adapters:

```nix
services.infernix.ponytail = {
  enable = true;
  # Optional: default is every supported Infernix/Ponytail harness.
  # harnesses = [ "codex" "opencode" "claude" ];
  # Optional: null leaves ~/.config/ponytail/config.json untouched.
  # defaultMode = "full";
};
```

Native JavaScript adapters use Nix-provided Node. Clients that only support
project-local rules get upstream assets in the stable runtime directory and
report `scope = "project-only"`; Infernix doesn't edit arbitrary project checkouts.

## GPU configuration

Pass nixpkgs with the GPU support flag already set to `services.infernix.gpu.pkgs`:
for example, `import nixpkgs { config.rocmSupport = true; ... }` or
`pkgsPrimaryGpu` from [canix](https://codeberg.org/caniko/canix). On AMD,
usually set `amd.gfxVersion` (`"11.0.0"` for gfx1100); optionally set
`amd.cpuArch` to pass a flag like `-march=znver4` to the llama.cpp build.

`visibleDevices` masks devices per systemd unit with `ROCR_VISIBLE_DEVICES` /
`CUDA_VISIBLE_DEVICES`, so you can keep a second GPU free for other work.

## Model downloads

Before `llama-swap.service` starts, the `infernix-download` systemd oneshot uses
`curl` to fetch missing Hugging Face `repo`/`file` pairs into `modelsDir`, for
main and draft models alike. For gated repos, set `hfTokenPath` to a Hugging
Face token file, usually a sops-nix or agenix secret.

## Status

The module API is early and may change without deprecation warnings.

## CI

GitHub Actions runs Simit-generated Nix package and module-check builds on
qualifying branch pushes and pull requests, and runs the native Nix prebuild on
`trunk` pushes, `simit/update/**` pushes, and pull requests.

## License

Dual-licensed under either of

- MIT license ([LICENSE-MIT](LICENSE-MIT) or
  https://opensource.org/licenses/MIT)
- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or
  https://www.apache.org/licenses/LICENSE-2.0)

at your option.
