{
  config,
  lib,
  ...
}: let
  inherit (lib) mkEnableOption mkIf mkMerge mkOption types;
  cfg = config.services.infernix.fleet;
  catalog = import ../../lib/model-catalog.nix {inherit lib;};

  modelSubmodule = types.submodule {
    imports = [catalog.backendOptions];
    options = {
      name = mkOption {
        type = types.str;
        description = "Backend model name sent to the upstream model server.";
      };

      aliases = mkOption {
        type = types.listOf types.str;
        default = [];
        description = "Additional public model names accepted by the load balancer.";
      };

      capabilities = mkOption {
        type = types.listOf (types.enum ["chat" "vision" "embeddings" "rerank"]);
        default = [];
        description = "Model capabilities exposed through the Infernix load balancer.";
      };

      revision = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Optional model revision pinned for this fleet model.";
      };

      quantization = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Optional quantization tag pinned for this fleet model.";
      };

      supportsVisionInput = mkOption {
        type = types.bool;
        default = false;
        description = "Whether this fleet model is qualified to serve multimodal image inputs.";
      };

      pinnedProjectorSha256 = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Pinned 64-hex SHA-256 digest required for llama-server vision models.";
      };

      embeddingDimensions = mkOption {
        type = types.nullOr types.ints.positive;
        default = null;
        description = "Optional fixed output vector dimensionality for embedding models.";
      };

      rerankSupported = mkOption {
        type = types.bool;
        default = false;
        description = "Whether this fleet model explicitly supports rerank requests.";
      };
    };
  };

  nodeSubmodule = types.submodule {
    options = {
      address = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Address for the GPU backend host. Prefer this over the legacy lanIp field so direct-link and VPN addresses are not mislabeled as LAN.";
      };

      lanIp = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "LAN IP address for the GPU backend host.";
      };

      modelPort = mkOption {
        type = types.port;
        default = 8013;
        description = "OpenAI-compatible backend model server port.";
      };

      nodePort = mkOption {
        type = types.port;
        default = 8020;
        description = "Infernix node health/control endpoint port.";
      };

      priority = mkOption {
        type = types.ints.unsigned;
        default = 100;
        description = "Lower values are preferred by the load balancer.";
      };

      weight = mkOption {
        type = types.ints.positive;
        default = 1;
        description = "Load-balancer tie-breaker weight.";
      };

      maxInFlight = mkOption {
        type = types.ints.positive;
        default = 1;
        description = "Maximum concurrent proxied requests for this backend.";
      };

      units = mkOption {
        type = types.listOf types.str;
        default = ["llama-swap.service"];
        description = "Interactive/core systemd units controlled by infernix-nodectl off/on on this node (never stopped by batch-only holds).";
      };

      batchUnits = mkOption {
        type = types.listOf types.str;
        default = [];
        description = "Batch/background systemd units paused by `infernix-nodectl hold acquire <owner>` on this node.";
      };

      healthUnits = mkOption {
        type = types.nullOr (types.listOf types.str);
        default = null;
        description = "Systemd units required for node /healthz to report healthy. Defaults to `units` when null; set explicitly when some lifecycle units (e.g. optional backends) must not gate node health.";
      };

      models = mkOption {
        type = types.attrsOf modelSubmodule;
        default = {};
        description = "Models this backend is allowed to serve.";
      };
    };
  };

  nodeAddress = _name: node:
    if node.address != null
    then node.address
    else node.lanIp;

  lbBackends =
    lib.mapAttrs (name: node: {
      baseUrl = "http://${nodeAddress name node}:${toString node.modelPort}";
      healthUrl = "http://${nodeAddress name node}:${toString node.nodePort}/healthz";
      inherit (node) priority weight maxInFlight models;
    })
    cfg.nodes;

  localNode =
    if cfg.localNodeName == null
    then null
    else cfg.nodes.${cfg.localNodeName};
in {
  options.services.infernix.fleet = {
    nodes = mkOption {
      type = types.attrsOf nodeSubmodule;
      default = {};
      description = "Declarative GPU backend fleet inventory.";
    };

    localNodeName = mkOption {
      type = types.nullOr types.str;
      default = null;
      description = "Name of the fleet node represented by this host.";
    };

    loadBalancer = {
      enable = mkEnableOption "generation of services.infernix.loadBalancer.backends from the fleet";

      host = mkOption {
        type = types.str;
        default = "192.168.178.31";
        description = "Address where the generated load balancer binds.";
      };

      port = mkOption {
        type = types.port;
        default = 8014;
        description = "Port where the generated load balancer binds.";
      };

      openFirewallInterfaces = mkOption {
        type = types.listOf types.str;
        default = [];
        description = "Interfaces where the generated load-balancer port is opened.";
      };
    };
  };

  config = mkMerge [
    {
      assertions =
        [
          {
            assertion = cfg.localNodeName == null || builtins.hasAttr cfg.localNodeName cfg.nodes;
            message = "services.infernix.fleet.localNodeName must refer to a key in services.infernix.fleet.nodes.";
          }
        ]
        ++ lib.mapAttrsToList (name: node: {
          assertion = nodeAddress name node != null;
          message = "services.infernix.fleet.nodes.${name} must set address or legacy lanIp.";
        })
        cfg.nodes
        ++ catalog.modelAssertions "services.infernix.fleet.nodes" cfg.nodes;
    }

    (mkIf cfg.loadBalancer.enable {
      services.infernix.loadBalancer = {
        enable = true;
        inherit (cfg.loadBalancer) host port openFirewallInterfaces;
        backends = lbBackends;
      };
    })

    (mkIf (cfg.localNodeName != null) {
      services.infernix.node = {
        enable = true;
        host = nodeAddress cfg.localNodeName localNode;
        port = localNode.nodePort;
        inherit (localNode) units;
        inherit (localNode) batchUnits;
        inherit (localNode) healthUnits;
      };
    })
  ];
}
