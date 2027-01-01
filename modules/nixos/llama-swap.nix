{
  config,
  lib,
  pkgs,
  infernixBleedingNixpkgs,
  ...
}: let
  inherit
    (lib)
    mkEnableOption
    mkOption
    mkIf
    types
    mapAttrsToList
    concatStringsSep
    getExe'
    getExe
    optional
    optionalString
    flatten
    ;
  cfg = config.services.infernix.llama-swap;
  modelLock = import ../../lib/model-lock.nix {inherit lib pkgs;};
  gpuGate = import ../../lib/gpu-gate.nix {inherit lib pkgs;};
  # A host that imports llama-swap without the workload-fabric module has no
  # gate; the default keeps the rendered command byte-identical.
  gpuGateCfg =
    lib.attrByPath ["services" "infernix" "gpuGate"] {
      enable = false;
      device = "";
    }
    config;

  # NB: gpuCfg, llama-cpp, llama-server, mkModelCmd, and downloadFiles all
  # depend on services.infernix.gpu.* (which is null when nothing's enabled)
  # or on per-model attrs. They are computed inside `config = mkIf cfg.enable`
  # below, so a host that imports infernix without enabling llama-swap never
  # forces those references — even when an option-tree walker (agenix-rekey,
  # nix flake check) traverses this module.

  draftSubmodule = types.submodule {
    options = {
      file = mkOption {
        type = types.str;
        description = "GGUF filename for the draft model.";
      };

      repo = mkOption {
        type = types.str;
        description = "HuggingFace repo for the draft model.";
      };

      draftMax = mkOption {
        type = types.int;
        default = 16;
        description = "Maximum speculative decoding tokens.";
      };

      draftMin = mkOption {
        type = types.int;
        default = 2;
        description = "Minimum speculative decoding tokens.";
      };

      nGpuLayers = mkOption {
        type = types.int;
        default = 99;
        description = "GPU layers for draft model.";
      };
    };
  };

  artifactSubmodule = types.submodule {
    options = {
      file = mkOption {
        type = types.str;
        description = "GGUF artifact filename.";
      };

      repo = mkOption {
        type = types.str;
        description = "HuggingFace repo for this artifact.";
      };

      sha256 = mkOption {
        type = types.nullOr (types.strMatching "[0-9a-fA-F]{64}");
        default = null;
        description = "Verify this digest before accepting a cached or downloaded artifact.";
      };
    };
  };

  modelSubmodule = types.submodule {
    options = {
      file = mkOption {
        type = types.str;
        description = "GGUF filename.";
      };

      repo = mkOption {
        type = types.str;
        description = "HuggingFace repo (e.g. unsloth/Qwen3-Coder-Next-GGUF).";
      };

      ctxSize = mkOption {
        type = types.int;
        description = "Context window size.";
      };

      aliases = mkOption {
        type = types.listOf types.str;
        default = [];
        description = "Model aliases for the llama-swap API.";
      };

      ttl = mkOption {
        type = types.int;
        default = 300;
        description = "Time-to-live in seconds before model is unloaded.";
      };

      extraArgs = mkOption {
        type = types.listOf types.str;
        default = [];
        description = "Additional CLI args appended to the llama-server command.";
      };

      extraFiles = mkOption {
        type = types.listOf artifactSubmodule;
        default = [];
        description = ''
          Additional GGUF artifacts required by this model, such as VLM
          mmproj files. These are downloaded with the model and protected
          from autoCleanup.
        '';
      };

      draft = mkOption {
        type = types.nullOr draftSubmodule;
        default = null;
        description = "Optional speculative decoding draft model.";
      };
    };
  };
in {
  options.services.infernix.llama-swap = {
    enable = mkEnableOption "llama-swap model orchestrator";

    host = mkOption {
      type = types.str;
      default = "0.0.0.0";
      description = "Address to bind llama-swap to.";
    };

    port = mkOption {
      type = types.port;
      default = 8013;
      description = "llama-swap API port.";
    };

    modelsDir = mkOption {
      type = types.path;
      description = "Directory where GGUF model files are stored.";
    };

    lockPath = mkOption {
      type = types.str;
      default = "${toString cfg.modelsDir}.doty-lock";
      description = "Directory-wide persistent model lock shared by download, serve and cleanup.";
    };

    autoCleanup = mkOption {
      type = types.bool;
      default = true;
      description = "Remove GGUF files from modelsDir not referenced by the current configuration.";
    };

    hfTokenPath = mkOption {
      type = types.nullOr types.path;
      default = null;
      description = "Path to file containing HuggingFace API token for model downloads.";
    };

    logLevel = mkOption {
      type = types.str;
      default = "info";
      description = "llama-swap log level.";
    };

    healthCheckTimeout = mkOption {
      type = types.int;
      default = 120;
      description = "Health check timeout in seconds.";
    };

    commonArgs = mkOption {
      type = types.listOf types.str;
      default = [];
      example = [
        "--n-gpu-layers all"
        "--flash-attn on"
        "--cache-type-k q8_0"
        "--cache-type-v q8_0"
        "--jinja"
        "--no-context-shift"
        "--no-webui"
        "--mlock"
        "--metrics"
      ];
      description = ''
        Flags appended to every llama-server model command, after
        --ctx-size and before per-model extraArgs. Use this for
        deployment-wide tuning (GPU offload, KV-cache quantisation,
        flash attention, etc). Left empty by default — infernix is
        vendor- and hardware-agnostic, so the downstream deployment
        picks the flags appropriate to its hosts.
      '';
    };

    llamaCpp = {
      package = mkOption {
        type = types.nullOr types.package;
        default = null;
        example = lib.literalExpression "pkgs.llama-cpp-vulkan";
        description = ''
          Explicit llama-cpp package to use. When set, bypasses the
          vendor-driven `bleedingPkgs.llama-cpp` selection and the
          `hardwareOptimization` / `flashAttention` / `extraCmakeFlags`
          override path entirely. Useful for swapping in a Hydra-cached
          backend variant (e.g. `llama-cpp-vulkan` on hosts whose
          GPU-vendor variant isn't published to a binary cache).
        '';
      };

      extraCmakeFlags = mkOption {
        type = types.listOf types.str;
        default = [];
        description = "Additional CMake flags for the llama-cpp build.";
      };

      hardwareOptimization = mkOption {
        type = types.nullOr types.attrs;
        default = null;
        example = lib.literalExpression "crossbow.lib.hardwareProfiles.znver4";
        description = ''
          Crossbow-shaped hardware profile (or any attrset exposing
          `.platform.gcc.arch` / `.platform.gcc.tune`) injected into
          llama-cpp's CMake C/C++ flags as `-march`/`-mtune`. Null leaves
          the upstream llama-cpp binary untouched so it can be substituted
          from the nix binary cache; setting it forces a from-source
          rebuild. Pass `inputs.crossbow.lib.hardwareProfiles.<name>`
          from the consuming flake — infernix intentionally doesn't take
          crossbow as a hard dep.
        '';
      };

      flashAttention = {
        allQuants = mkOption {
          type = types.bool;
          default = false;
          description = ''
            Enable GGML_HIP_FA_ALL_QUANTS for flash attention on all KV
            cache quant types (AMD only). Forces a from-source llama-cpp
            rebuild during nixos-rebuild.
          '';
        };
      };
    };

    models = mkOption {
      type = types.attrsOf modelSubmodule;
      default = {};
      description = "Model definitions for llama-swap.";
    };

    groups = mkOption {
      type = types.attrsOf (types.submodule {
        options = {
          swap = mkOption {
            type = types.bool;
            default = true;
            description = "Allow only one model in this group to run at a time.";
          };

          exclusive = mkOption {
            type = types.bool;
            default = true;
            description = "Unload other non-persistent groups when loading a member of this group.";
          };

          persistent = mkOption {
            type = types.bool;
            default = false;
            description = "Prevent other groups from unloading members of this group.";
          };

          members = mkOption {
            type = types.listOf types.str;
            default = [];
            description = "Model names belonging to this llama-swap group.";
          };
        };
      });
      default = {};
      description = "Optional llama-swap model groups for VRAM exclusivity and swapping.";
    };

    openFirewall = mkOption {
      type = types.bool;
      default = true;
      description = "Whether to open firewall ports for llama-swap.";
    };

    observeProxy = {
      enable = mkEnableOption "passive Stage 1a ingress and streaming token-timestamp proxy in front of llama-swap";

      upstreamPort = mkOption {
        type = types.port;
        default = 18013;
        description = "Internal loopback port where llama-swap listens when observeProxy is enabled.";
      };

      logDir = mkOption {
        type = types.str;
        default = "/var/log/infernix-llama-swap-observe";
        description = "Directory for daily rotating proxy-ingress-YYYY-MM-DD.ndjson traces.";
      };

      statusPath = mkOption {
        type = types.str;
        default = "/run/infernix-llama-swap-observe/status.json";
        description = "Atomic liveness heartbeat JSON path updated every 1s.";
      };

      coldLoadThresholdMs = mkOption {
        type = types.ints.positive;
        default = 1500;
        description = "Header-wait threshold (ms) classifying a request as a queued cold model load.";
      };

      group = mkOption {
        type = types.str;
        default = "users";
        description = "Group allowed read-only access to daily proxy-ingress NDJSON traces.";
      };

      modelGates = mkOption {
        type = types.attrsOf (types.submodule {
          options = {
            canonicalModel = mkOption {
              type = types.nullOr types.str;
              default = null;
              description = "Canonical llama-swap model ID (defaults to attribute name) used to check /running.";
            };

            aliases = mkOption {
              type = types.listOf types.str;
              default = [];
              description = "Additional model alias strings subject to this gate.";
            };

            holdPaths = mkOption {
              type = types.listOf types.str;
              default = [];
              example = ["/run/infernix-node/holds/gamemode"];
              description = "File paths whose presence denies dispatch with HTTP 503 (X-Should-Retry: false).";
            };

            gpuLockPath = mkOption {
              type = types.nullOr types.str;
              default = null;
              example = "/run/infernix/gpu/atlas-7900xtx.lock";
              description = "Shared GPU gate lock probed non-blocking; an exclusive holder triggers immediate HTTP 503.";
            };

            drmPciAddress = mkOption {
              type = types.nullOr types.str;
              default = null;
              example = "0000:03:00.0";
              description = "PCI slot address of the DRM GPU inspected for live free VRAM.";
            };

            minFreeVramMiB = mkOption {
              type = types.nullOr types.ints.positive;
              default = null;
              description = "Minimum effective free VRAM (MiB) required to cold-load this model.";
            };

            evictableProcessNames = mkOption {
              type = types.listOf types.str;
              default = ["llama-server"];
              description = "Process names whose DRM VRAM residency is treated as evictable when checking cold-load headroom.";
            };
          };
        });
        default = {};
        description = "Optional per-model pre-dispatch availability gates returning fast HTTP 503 + X-Should-Retry: false so clients can fail over immediately.";
      };
    };

    exclusiveUnits = mkOption {
      type = types.listOf types.str;
      default = [];
      example = ["infernix-colibri-kat-coder.service"];
      description = ''
        Systemd units that must not be active for llama-swap to start.
        Same fail-closed ExecCondition mechanism as the Colibri profiles
        (unqueryable or not-loaded peers refuse the start): refusal skips
        the start without failing boot, switch, or nodectl resume, and
        nothing is ever stopped or killed. Declare both directions of
        every exclusive pair.
      '';
    };
  };

  config = mkIf cfg.enable (let
    gpuCfg = config.services.infernix.gpu;
    gpuLib = import ../../lib/gpu.nix {inherit lib;};

    # Re-import the locked nixos-unstable nixpkgs with the consumer's GPU config
    # so llama-cpp picks up rocmSupport / cudaSupport.
    bleedingPkgs = gpuLib.mkBleedingPkgs {
      bleedingNixpkgs = infernixBleedingNixpkgs;
      sourcePkgs = gpuCfg.pkgs;
    };

    llama-cpp =
      if cfg.llamaCpp.package != null
      then cfg.llamaCpp.package
      else if gpuCfg.vendor == "intel"
      then bleedingPkgs.llama-cpp-vulkan
      else
        gpuLib.overrideLlamaCpp {
          inherit (gpuCfg) vendor;
          pkgs = bleedingPkgs;
          hardwareOptimization = cfg.llamaCpp.hardwareOptimization;
          extraCmakeFlags = cfg.llamaCpp.extraCmakeFlags;
          flashAttention = cfg.llamaCpp.flashAttention;
        };
    llama-server = getExe' llama-cpp "llama-server";

    mkModelCmd = _name: model: let
      draftArgs =
        optional (model.draft != null) "-md ${cfg.modelsDir}/${model.draft.file}"
        ++ optional (model.draft != null) "--draft-max ${toString model.draft.draftMax}"
        ++ optional (model.draft != null) "--draft-min ${toString model.draft.draftMin}"
        ++ optional (model.draft != null) "-ngld ${toString model.draft.nGpuLayers}";
    in
      concatStringsSep " " ([
          (lib.escapeShellArgs (modelLock.command true cfg.lockPath))
          llama-server
          "--port \${PORT}"
          "-m ${cfg.modelsDir}/${model.file}"
        ]
        ++ draftArgs
        ++ [
          "--ctx-size ${toString model.ctxSize}"
        ]
        ++ cfg.commonArgs
        ++ model.extraArgs);

    # Collect all files that need downloading (main models + auxiliary artifacts + draft models)
    downloadFiles = flatten (mapAttrsToList (_name: model:
      [{inherit (model) repo file;}]
      ++ model.extraFiles
      ++ optional (model.draft != null) {inherit (model.draft) repo file;})
    cfg.models);

    expectedFiles = map (f: f.file) downloadFiles;
    expectedFilesManifest =
      pkgs.writeText "infernix-expected-model-files" "${concatStringsSep "\n" expectedFiles}\n";

    observeProxyGatesFile =
      if cfg.observeProxy.modelGates == {}
      then null
      else
        pkgs.writeText "infernix-observe-proxy-gates.json" (builtins.toJSON {
          models = lib.mapAttrs (name: gate: let
            canonical =
              if gate.canonicalModel != null
              then gate.canonicalModel
              else name;
          in {
            canonical_model = canonical;
            aliases = lib.unique (gate.aliases ++ (cfg.models.${canonical}.aliases or []));
            hold_paths = gate.holdPaths;
            gpu_lock_path = gate.gpuLockPath;
            drm_pci_address = gate.drmPciAddress;
            min_free_vram_mib = gate.minFreeVramMiB;
            evictable_process_names = gate.evictableProcessNames;
          })
          cfg.observeProxy.modelGates;
        });
  in {
    systemd.tmpfiles.rules = [(modelLock.anchor cfg.lockPath)];
    services.llama-swap = {
      enable = true;
      package = bleedingPkgs.llama-swap;
      listenAddress =
        if cfg.observeProxy.enable
        then "127.0.0.1"
        else cfg.host;
      port =
        if cfg.observeProxy.enable
        then cfg.observeProxy.upstreamPort
        else cfg.port;

      settings =
        {
          inherit (cfg) logLevel;
          inherit (cfg) healthCheckTimeout;

          models =
            lib.mapAttrs (name: model: {
              cmd = gpuGate.wrap {
                inherit (gpuGateCfg) enable device;
                command = mkModelCmd name model;
              };
              inherit (model) ttl aliases;
            })
            cfg.models;
        }
        // lib.optionalAttrs (cfg.groups != {}) {
          groups =
            lib.mapAttrs (_name: group: {
              inherit (group) swap exclusive persistent members;
            })
            cfg.groups;
        };
    };

    # A failed pin check must block startup, not just fail a wanted unit.
    systemd.services.llama-swap.requires =
      lib.optional (lib.any (f: (f.sha256 or null) != null) downloadFiles) "infernix-download.service";

    # GPU-specific systemd overrides
    systemd.services.llama-swap.serviceConfig =
      (gpuLib.systemdGpuOverrides {
        inherit (gpuCfg) vendor;
        inherit (gpuCfg) visibleDevices;
        inherit (gpuCfg) amd;
      })
      // {
        ReadOnlyPaths = [cfg.modelsDir];
        ExecCondition = (import ../../lib/exclusive-units.nix {inherit lib;}).mkExclusiveCondition pkgs cfg.exclusiveUnits;
      };

    # Model download service
    systemd.services.infernix-download = let
      curl = getExe pkgs.curl;
      authHeader =
        if cfg.hfTokenPath != null
        then ''-H "Authorization: Bearer $(cat ${cfg.hfTokenPath})"''
        else "";
      hfDownload = {
        repo,
        file,
        sha256 ? null,
      }: ''
        dest=${lib.escapeShellArg "${cfg.modelsDir}/${file}"}
        src="$dest"
        if [ ! -f "$dest" ]; then
          echo ${lib.escapeShellArg "Downloading ${file} from ${repo}"}
          src=$(mktemp "$dest.XXXXXXXX")
          trap 'rm -f -- "$src"' EXIT
          ${curl} -L --fail --progress-bar \
            ${authHeader} \
            -o "$src" \
            ${lib.escapeShellArg "https://huggingface.co/${repo}/resolve/main/${file}"}
        fi
        ${optionalString (sha256 != null) ''
          if ! printf '%s  %s\n' ${lib.toLower sha256} "$src" | ${pkgs.coreutils}/bin/sha256sum --check --status; then
            echo "SHA-256 mismatch: $dest" >&2
            exit 1
          fi
        ''}
        if [ "$src" != "$dest" ]; then
          chmod 0644 "$src"
          mv -T -- "$src" "$dest"
          trap - EXIT
        fi
      '';
    in {
      description = "Download GGUF models for infernix llama-swap";
      wants = ["network-online.target"];
      after = ["network-online.target"];
      wantedBy = ["llama-swap.service"];
      before = ["llama-swap.service"];
      restartTriggers = [expectedFilesManifest];
      serviceConfig = {
        Type = "oneshot";
        RemainAfterExit = true;
      };
      script = ''
        # Download/autoCleanup hold the same inode as all llama-server children.
        # util-linux flock retains this descriptor in every subprocess.
        exec 9<>${lib.escapeShellArg cfg.lockPath}
        ${lib.getExe' pkgs.util-linux "flock"} --exclusive --nonblock 9
        mkdir -p "${cfg.modelsDir}"
        ${optionalString cfg.autoCleanup ''
          # Remove GGUF files no longer declared in the flake
          declare -A expected_files
          ${concatStringsSep "\n" (map (f: ''expected_files["${f}"]=1'') expectedFiles)}
          for f in "${cfg.modelsDir}"/*.gguf; do
            [ -e "$f" ] || continue
            basename="$(basename "$f")"
            if [[ -z "''${expected_files[$basename]+x}" ]]; then
              echo "Removing stale model: $basename"
              rm -f "$f"
            fi
          done
        ''}
        ${concatStringsSep "\n" (map hfDownload downloadFiles)}
      '';
    };

    # Passive Stage 1a ingress + streaming token-timestamp proxy in front of llama-swap.
    systemd.services.llama-swap-observe-proxy = mkIf cfg.observeProxy.enable {
      description = "Stage 1a passive ingress and streaming token-timestamp proxy for llama-swap";
      after = ["network-online.target" "llama-swap.service"];
      wants = ["llama-swap.service"];
      wantedBy = ["multi-user.target"];
      serviceConfig = {
        Type = "simple";
        ExecStart = "${pkgs.python3}/bin/python3 ${../../lib/llama-swap-observe-proxy.py} --listen-host ${cfg.host} --listen-port ${toString cfg.port} --upstream-host 127.0.0.1 --upstream-port ${toString cfg.observeProxy.upstreamPort} --log-dir ${cfg.observeProxy.logDir} --status-path ${cfg.observeProxy.statusPath} --cold-load-threshold-ms ${toString cfg.observeProxy.coldLoadThresholdMs}${optionalString (observeProxyGatesFile != null) " --gates-config ${observeProxyGatesFile}"}";
        Restart = "always";
        RestartSec = 2;
        User = "root";
        Group = cfg.observeProxy.group;
        UMask = "0027";
        LogsDirectory = "infernix-llama-swap-observe";
        LogsDirectoryMode = "0750";
        RuntimeDirectory = "infernix-llama-swap-observe";
        RuntimeDirectoryMode = "0755";
        RuntimeDirectoryPreserve = "yes";
        # A 32 MiB JSON source can widen to four bytes per character while
        # decoding, in addition to the request, parsed strings and grammar rewrite.
        MemoryMax = "512M";
        MemorySwapMax = 0;
        NoNewPrivileges = true;
        ProtectHome = true;
        ProtectSystem = "strict";
        ProtectKernelTunables = true;
        ProtectControlGroups = true;
        PrivateTmp = true;
      };
    };

    networking.firewall.allowedTCPPorts = mkIf cfg.openFirewall [cfg.port];
  });
}
