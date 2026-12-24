{
  config,
  infernixSelf,
  lib,
  pkgs,
  ...
}: let
  inherit (lib) mkEnableOption mkIf mkOption types;
  cfg = config.services.infernix.loadBalancer;

  modelSubmodule = types.submodule {
    options = {
      name = mkOption {
        type = types.str;
        description = "Backend model name sent to the upstream OpenAI-compatible server.";
      };

      aliases = mkOption {
        type = types.listOf types.str;
        default = [];
        description = "Additional public model names accepted by the load balancer.";
      };

      capabilities = mkOption {
        type = types.listOf (types.enum ["chat" "vision" "embeddings" "rerank"]);
        default = [];
        description = "OpenAI API capabilities this backend model can serve.";
      };

      revision = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Optional model revision pinned for this backend model.";
      };

      quantization = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Optional quantization tag pinned for this backend model.";
      };

      supportsVisionInput = mkOption {
        type = types.bool;
        default = false;
        description = "Whether this backend model is qualified to serve multimodal image inputs.";
      };

      pinnedProjectorSha256 = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Pinned 64-hex SHA-256 digest of the multimodal projector required for vision requests.";
      };

      embeddingDimensions = mkOption {
        type = types.nullOr types.ints.positive;
        default = null;
        description = "Optional fixed output vector dimensionality for embedding models.";
      };

      rerankSupported = mkOption {
        type = types.bool;
        default = false;
        description = "Whether this backend model explicitly supports rerank requests.";
      };
    };
  };

  backendSubmodule = types.submodule {
    options = {
      baseUrl = mkOption {
        type = types.str;
        example = "http://192.168.178.29:8013";
        description = "Base URL for the backend OpenAI-compatible model server.";
      };

      healthUrl = mkOption {
        type = types.str;
        example = "http://192.168.178.29:8020/healthz";
        description = "Health URL for the host-local infernix node service.";
      };

      priority = mkOption {
        type = types.ints.unsigned;
        default = 100;
        description = "Lower values win among local backends before in-flight load tie-breaking. Local capacity always precedes cluster backends.";
      };

      weight = mkOption {
        type = types.ints.positive;
        default = 1;
        description = "Tie-breaker weight; larger values win after priority and in-flight count.";
      };

      maxInFlight = mkOption {
        type = types.ints.positive;
        default = 1;
        description = "Maximum concurrent proxied requests for this backend.";
      };

      models = mkOption {
        type = types.attrsOf modelSubmodule;
        default = {};
        description = "Models this backend is allowed to serve.";
      };
    };
  };

  toml = pkgs.formats.toml {};
  configFile = toml.generate "infernix-lb.toml" ({
      listen = {
        inherit (cfg) host port;
      };
      request_timeout_secs = cfg.requestTimeoutSecs;
      backends =
        (lib.mapAttrsToList (id: backend: {
            inherit id;
            base_url = backend.baseUrl;
            health_url = backend.healthUrl;
            inherit (backend) priority weight;
            max_in_flight = backend.maxInFlight;
            models =
              lib.mapAttrsToList (modelId: model:
                {
                  id = modelId;
                  inherit (model) name aliases capabilities;
                }
                // lib.optionalAttrs (model.revision != null) {
                  inherit (model) revision;
                }
                // lib.optionalAttrs (model.quantization != null) {
                  inherit (model) quantization;
                }
                // lib.optionalAttrs model.supportsVisionInput {
                  supports_vision_input = true;
                }
                // lib.optionalAttrs (model.pinnedProjectorSha256 != null) {
                  pinned_projector_sha256 = model.pinnedProjectorSha256;
                }
                // lib.optionalAttrs (model.embeddingDimensions != null) {
                  embedding_dimensions = model.embeddingDimensions;
                }
                // lib.optionalAttrs model.rerankSupported {
                  rerank_supported = true;
                })
              backend.models;
          })
          cfg.backends)
        ++ lib.optionals (cfg.cluster != null) cfg.cluster.backends;
    }
    // lib.optionalAttrs (cfg.cluster != null) {
      inherit (cfg.cluster) hub;
    });
in {
  options.services.infernix.loadBalancer = {
    enable = mkEnableOption "Infernix OpenAI-compatible model load balancer";

    package = mkOption {
      type = types.package;
      default = infernixSelf.packages.${pkgs.stdenv.hostPlatform.system}.infernix-lb;
      defaultText = lib.literalExpression "inputs.infernix.packages.<system>.infernix-lb";
      description = "infernix-lb package to run.";
    };

    host = mkOption {
      type = types.str;
      default = "192.168.178.31";
      description = "Address to bind the load balancer to.";
    };

    port = mkOption {
      type = types.port;
      default = 8014;
      description = "Port to bind the load balancer to.";
    };

    requestTimeoutSecs = mkOption {
      type = types.ints.positive;
      default = 300;
      description = "Backend request timeout in seconds.";
    };

    backends = mkOption {
      type = types.attrsOf backendSubmodule;
      default = {};
      description = "Backend GPU hosts and their model capabilities.";
    };

    cluster = mkOption {
      default = null;
      description = "Optional cluster-only TOML entries and runtime credentials for the Hub and serving endpoints.";
      type = types.nullOr (types.submodule {
        options = {
          hub = mkOption {inherit (toml) type;};
          backends = mkOption {type = types.listOf toml.type;};
          credentials = mkOption {
            type = types.attrsOf (types.strMatching "/run/[^[:space:]]+");
            description = "Aliases to runtime paths. Reference URL credentials as credential:alias in the cluster configuration.";
          };
        };
      });
    };

    openFirewallInterfaces = mkOption {
      type = types.listOf types.str;
      default = [];
      example = ["end0"];
      description = "Network interfaces where the load-balancer TCP port is opened.";
    };
  };

  config = mkIf cfg.enable {
    assertions =
      lib.concatLists (
        lib.mapAttrsToList (
          backendId: backend:
            lib.mapAttrsToList (modelId: model: {
              assertion =
                !(builtins.elem "vision" model.capabilities)
                || (
                  model.supportsVisionInput
                  && model.pinnedProjectorSha256 != null
                  && builtins.match "[0-9a-fA-F]{64}" model.pinnedProjectorSha256 != null
                );
              message = "services.infernix.loadBalancer.backends.${backendId}.models.${modelId} declares capability \"vision\" without supportsVisionInput = true and a 64-hex pinnedProjectorSha256.";
            })
            backend.models
        )
        cfg.backends
      )
      ++ lib.optional (cfg.cluster != null) {
        assertion =
          cfg.cluster.backends
          != []
          && lib.all (backend: backend ? cluster && (backend.priority or 0) > 30) cfg.cluster.backends;
        message = "Cluster backends must specify a deployment and a priority above 30.";
      };

    systemd.services.infernix-lb = {
      description = "Infernix OpenAI-compatible GPU load balancer";
      after = ["network-online.target"];
      wants = ["network-online.target"];
      wantedBy = ["multi-user.target"];
      serviceConfig = {
        ExecStart = "${cfg.package}/bin/infernix-lb --config ${configFile}";
        LoadCredential =
          lib.optionals (cfg.cluster != null)
          (lib.mapAttrsToList (name: path: "${name}:${path}") cfg.cluster.credentials);
        DynamicUser = true;
        Restart = "on-failure";
        RestartSec = 5;
        NoNewPrivileges = true;
        ProtectHome = true;
        ProtectSystem = "strict";
        PrivateTmp = true;
      };
    };

    networking.firewall.interfaces = lib.genAttrs cfg.openFirewallInterfaces (_: {
      allowedTCPPorts = [cfg.port];
    });
  };
}
