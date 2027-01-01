{
  config,
  lib,
  options,
  pkgs,
  ...
}: let
  inherit (lib) mkOption types;
  inherit (import ../../lib/vllm-contract.nix) localArbitrationContract hfSnapshotContract isHfSnapshotSpec;
  contract = localArbitrationContract;
  cfg = config.services.infernix.vllmLocal;
  gpu = config.services.infernix.gpu or {};
  llama = config.services.infernix.llama-swap or {};
  paired = llama.enable or false;
  gpuLib = import ../../lib/gpu.nix {inherit lib;};
  gpuGate = import ../../lib/gpu-gate.nix {inherit lib pkgs;};
  device = config.services.infernix.gpuGate.device or config.networking.hostName;
  modelLock = import ../../lib/model-lock.nix {inherit lib pkgs;};
  defaultUser = "infernix-vllm";
  modelType = types.submodule ({name, ...}: {
    options = {
      id = mkOption {
        type = types.nonEmptyStr;
        default = name;
        description = "Canonical served model name.";
      };
      aliases = mkOption {
        type = types.listOf types.nonEmptyStr;
        default = [];
      };
      snapshotDir = mkOption {
        type = types.str;
        description = "Absolute runtime path to <destDir>/<modelId>/<rev>, published with COMPLETE.json.";
      };
      manifest = mkOption {
        type = types.nullOr (types.attrsOf (pkgs.formats.json {}).type);
        default = null;
        description = "Pinned COMPLETE.json, required unless the matching local modelFetch job supplies it.";
      };
      maxModelLen = mkOption {type = types.ints.positive;};
      gpuMemoryUtilization = mkOption {
        type = types.addCheck types.float (n: n > 0.1 && n <= 0.95);
      };
      ttlSeconds = mkOption {
        type = types.ints.positive;
        default = contract.idleTtlSeconds;
      };
      startupTimeoutSeconds = mkOption {
        type = types.ints.positive;
        default = contract.startupTimeoutSeconds;
      };
      enforceEager = mkOption {
        type = types.bool;
        default = false;
      };
      quantization = mkOption {
        type = types.nullOr types.nonEmptyStr;
        default = null;
      };
      limitMmPerPrompt = mkOption {
        type = types.nullOr (types.attrsOf types.ints.unsigned);
        default = null;
      };
      mmProcessorKwargs = mkOption {
        type = types.nullOr (types.attrsOf (pkgs.formats.json {}).type);
        default = null;
      };
      toolCallParser = mkOption {
        type = types.nullOr types.nonEmptyStr;
        default = null;
      };
      extraArgs = mkOption {
        type = types.listOf types.str;
        default = [];
        description = "Additional vllm serve arguments, one token per element.";
      };
    };
  });
  models = builtins.attrValues cfg.models;
  names = lib.concatMap (model: [model.id] ++ model.aliases) models;
  rootOf = model: builtins.dirOf (builtins.dirOf model.snapshotDir);
  validPath = path:
    builtins.match "/[^/[:space:]]+(/[^/[:space:]]+)*" path != null
    && !lib.any (part: part == "." || part == "..") (lib.splitString "/" path);

  # Reuse the producer's pins and lock when the host declares a matching job.
  fetchJobs = builtins.attrValues (config.services.infernix.modelFetch.jobs or {});
  jobs = builtins.filter (job: job.kind == "hf-snapshot") fetchJobs;
  jobsByDir = builtins.groupBy (job: "${toString job.destDir}/${job.modelId}/${job.rev}") jobs;
  jobManifest = job: {
    schemaVersion = 1;
    inherit (job) repo modelId rev files;
  };
  renderModel = model: let
    matches = jobsByDir.${model.snapshotDir} or [];
    manifest =
      if matches == []
      then model.manifest
      else jobManifest (builtins.head matches);
  in
    model // {inherit manifest;};
in {
  options.services.infernix.vllmLocal = {
    enable = lib.mkEnableOption "on-demand offline vLLM serving";
    package = mkOption {
      type = types.package;
      description = "Host GPU build of vLLM providing bin/vllm.";
    };
    listenAddress = mkOption {
      type = types.nonEmptyStr;
      default = contract.internalHost;
    };
    port = mkOption {
      type = types.port;
      default = contract.vllmLocalPort;
    };
    childPort = mkOption {
      type = types.port;
      default = contract.vllmLocalPort + 1;
    };
    models = mkOption {
      type = types.attrsOf modelType;
      default = {};
      description = "Local profiles keyed by served model name.";
    };
    environment = mkOption {
      type = types.attrsOf types.str;
      default = {};
      description = "GPU/runtime environment. Offline settings take precedence.";
    };
    gpuLockPath = mkOption {
      type = types.str;
      default = config.services.infernix.gpuGate.lockPath or (gpuGate.lockPath device);
      defaultText = lib.literalExpression "config.services.infernix.gpuGate.lockPath";
      description = "Persistent shared device gate inode.";
    };
    modelLockPath = mkOption {
      type = types.nullOr types.str;
      default =
        if models == []
        then null
        else "${rootOf (builtins.head models)}.doty-lock";
      defaultText = lib.literalExpression ''"<destDir>.doty-lock"'';
      description = "One persistent Doty lock shared with every snapshot publisher.";
    };
    memoryHigh = mkOption {
      type = types.str;
      default = "24G";
    };
    memoryMax = mkOption {
      type = types.str;
      default = "28G";
    };
    user = mkOption {
      type = types.str;
      default = defaultUser;
    };
    group = mkOption {
      type = types.str;
      default = defaultUser;
    };
    extraGroups = mkOption {
      type = types.listOf types.str;
      default = ["video" "render"];
    };
  };

  config = lib.mkIf cfg.enable (let
    scripts = builtins.path {
      name = "infernix-vllm";
      path = ../../lib;
      filter = path: _: builtins.elem (baseNameOf path) ["model-lock.py" "infernix-vllm-supervisor.py"];
    };
    settings = pkgs.writeText "infernix-vllm-local.json" (builtins.toJSON {
      inherit (cfg) listenAddress port childPort gpuLockPath modelLockPath;
      inherit (contract) unloadTimeoutSeconds;
      vllmBin = lib.getExe' cfg.package "vllm";
      models = map renderModel models;
    });
    overrides = lib.optionalAttrs ((gpu.vendor or null) != null) (gpuLib.systemdGpuOverrides {
      inherit (gpu) vendor visibleDevices amd;
    });
  in {
    assertions = [
      {
        assertion = models != [] && lib.allUnique names;
        message = "vllmLocal needs profiles with unique, non-overlapping IDs and aliases.";
      }
      {
        assertion =
          lib.all (model: validPath model.snapshotDir && rootOf model != "/") models
          && builtins.length (lib.unique (map rootOf models)) == 1;
        message = "vllmLocal needs normalized absolute <destDir>/<modelId>/<rev> paths under one destDir.";
      }
      {
        assertion =
          validPath cfg.gpuLockPath
          && cfg.modelLockPath != null
          && validPath cfg.modelLockPath
          && cfg.gpuLockPath != cfg.modelLockPath;
        message = "vllmLocal requires distinct absolute GPU and model lock paths.";
      }
      {
        assertion = lib.all (model: let
          matches = jobsByDir.${model.snapshotDir} or [];
          job = builtins.head matches;
          inherit (renderModel model) manifest;
        in
          manifest != null
          && (manifest.schemaVersion or null) == 1
          && (manifest.modelId or null) == baseNameOf (dirOf model.snapshotDir)
          && (manifest.rev or null) == baseNameOf model.snapshotDir
          && isHfSnapshotSpec (manifest // {inherit (model) maxModelLen gpuMemoryUtilization;})
          && (matches == []
            || (builtins.length matches == 1 && job.lockPath == cfg.modelLockPath
              && (model.manifest == null || model.manifest == manifest)))) models;
        message = "vllmLocal needs an explicit pinned snapshot or a matching modelFetch publisher, lock and manifest.";
      }
      {
        assertion = cfg.port != cfg.childPort;
        message = "vllmLocal port and childPort must differ.";
      }
      {
        assertion =
          !paired
          || (llama.observeProxy.enable && config.services.infernix.gpuGate.enable
            && cfg.gpuLockPath == config.services.infernix.gpuGate.lockPath);
        message = "Running llama-swap with vllmLocal requires the observe proxy and one shared GPU gate.";
      }
      {
        assertion = !paired || lib.allUnique [llama.port llama.observeProxy.upstreamPort cfg.port cfg.childPort];
        message = "The public proxy, llama-swap, vllmLocal and its child need distinct ports.";
      }
      {
        assertion = !paired || lib.all (name: !(builtins.elem name names))
          (lib.concatLists (lib.mapAttrsToList (id: model: [id] ++ model.aliases) llama.models));
        message = "llama-swap and vllmLocal cannot share served IDs or aliases.";
      }
    ];
    users.groups.${defaultUser} = lib.mkIf (cfg.group == defaultUser) {};
    users.users.${defaultUser} = lib.mkIf (cfg.user == defaultUser) {
      isSystemUser = true;
      inherit (cfg) group;
    };
    systemd.tmpfiles.rules =
      lib.optional (!lib.any (job: job.lockPath == cfg.modelLockPath) fetchJobs) (modelLock.anchor cfg.modelLockPath)
      ++ [
        (
          if cfg.gpuLockPath == gpuGate.lockPath device
          then gpuGate.tmpfilesRule device
          else "f ${cfg.gpuLockPath} 0660 root render -"
        )
      ];

    # Pairing must work even when this host does not run the fleet node agent.
    services.infernix = lib.optionalAttrs (options.services.infernix ? llama-swap) (lib.mkIf paired {
      llama-swap.observeProxy.enable = lib.mkDefault true;
      gpuGate.enable = lib.mkDefault true;
    });
    systemd.services.llama-swap-observe-proxy = lib.mkIf paired {
      environment.INFERNIX_VLLM_ROUTES = let
        host =
          if lib.hasInfix ":" cfg.listenAddress
          then "[${cfg.listenAddress}]"
          else cfg.listenAddress;
      in
        builtins.toJSON {
          vllmUpstream = "http://${host}:${toString cfg.port}";
          vllmModels = builtins.listToAttrs (map (model: lib.nameValuePair model.id model.aliases) models);
          llamaModels = lib.mapAttrs (_: model: model.aliases) llama.models;
          inherit (cfg) gpuLockPath;
        };
    };
    systemd.services.infernix-vllm-local = {
      description = "Infernix local vLLM supervisor";
      wantedBy = ["multi-user.target"];
      environment = {HOME = "/var/cache/infernix-vllm-local";} // cfg.environment // hfSnapshotContract.offlineEnv;
      serviceConfig = overrides // {
        Type = "exec";
        ExecStart = "${lib.getExe' pkgs.python3 "python3"} ${scripts}/infernix-vllm-supervisor.py --config ${settings}";
        User = cfg.user;
        Group = cfg.group;
        SupplementaryGroups = cfg.extraGroups;
        CacheDirectory = "infernix-vllm-local";
        Restart = "on-failure";
        RestartSec = 2;
        KillMode = "control-group";
        TimeoutStopSec = contract.unloadTimeoutSeconds + 5;
        MemoryHigh = cfg.memoryHigh;
        MemoryMax = cfg.memoryMax;
        MemorySwapMax = 0;
        MemoryZSwapMax = 0;
        LimitMEMLOCK = 0;
        UMask = "0027";
        NoNewPrivileges = true;
        ProtectHome = true;
        ProtectSystem = "strict";
        ProtectKernelTunables = true;
        ProtectControlGroups = true;
        PrivateTmp = true;
        IPAddressDeny = "any";
        IPAddressAllow = "localhost";
      };
    };
  });
}
