{lib}: let
  inherit (lib) attrValues filterAttrs mapAttrs optionalAttrs removeAttrs replaceStrings;
  contract = import ./vllm-contract.nix;
  backendOf = model: model.backend or contract.defaultBackend;
  modeOf = model: model.visionMode or contract.defaultVisionMode.${backendOf model};

  validModel = model: let
    backend = backendOf model;
    pin = model.pinnedProjectorSha256 or null;
  in
    builtins.elem backend contract.backendKinds
    && modeOf model == contract.defaultVisionMode.${backend}
    && (backend == "vllm" -> pin == null && (model.projector or null) == null)
    && (builtins.elem "vision" (model.capabilities or [])
      -> (
        (model.supportsVisionInput or false)
        && (backend == "vllm" || (pin != null && builtins.match "[0-9a-fA-F]{64}" pin != null))
      ));

  checkedModel = render: name: model:
    assert lib.assertMsg (validModel model) "Invalid backend, vision mode or projector for model ${name}.";
      render name model;

  stripPkl = attrs:
    if builtins.isAttrs attrs
    then removeAttrs attrs ["__pkl_class"]
    else attrs;

  modelsOf = catalog: catalog.models or {};

  modelsForHost = catalog: host:
    filterAttrs (_: model: (model.host or null) == host) (modelsOf catalog);

  renderArg = modelsDir: arg:
    replaceStrings ["{modelsDir}"] [(toString modelsDir)] arg;

  renderLlamaSwapModel = modelsDir: name: model: let
    cleaned = stripPkl model;
    extraArgs = map (renderArg modelsDir) (cleaned.extraArgs or []);
    projector = builtins.match ".* (--mmproj|-mm)(=| )(([^ ]*/)?mmproj[^ /]*[.]gguf) .*" " ${lib.concatStringsSep " " extraArgs} ";
    pin = cleaned.pinnedProjectorSha256 or null;
    isProjector = entry: projector != null && "${toString modelsDir}/${entry.file}" == builtins.elemAt projector 2;
    files = map stripPkl (cleaned.extraFiles or []);
    projectors = builtins.filter isProjector files;
    hasProjector =
      builtins.length projectors == 1
      && (let
        digest = (builtins.head projectors).sha256 or null;
      in
        digest == null || lib.toLower digest == lib.toLower pin);
    # Older catalogs pin the projector only at model level.
    extraFiles = map (entry: entry // optionalAttrs (pin != null && isProjector entry) {sha256 = pin;}) files;
  in
    assert lib.assertMsg (!(builtins.elem "vision" (model.capabilities or [])) || hasProjector) "Vision model ${name} requires --mmproj pointing to a declared mmproj*.gguf in extraFiles.";
      {
        inherit (cleaned) repo;
        inherit (cleaned) file;
        inherit (cleaned) ctxSize;
        ttl = cleaned.ttl or 300;
        aliases = cleaned.aliases or [];
        inherit extraArgs extraFiles;
      }
      // optionalAttrs (cleaned ? draft && cleaned.draft != null) {
        draft = stripPkl cleaned.draft;
      };

  hasLlamaSwapPayload = model:
    backendOf model == "llama-server" && model ? repo && model ? file && model ? ctxSize;

  renderVllmLocalModel = rootDir: name: model: let
    inherit (model) snapshot;
    servedName = model.name or name;
    revision = model.revision or null;
    id = servedName + lib.optionalString (revision != null && revision != "") "@${revision}";
  in
    assert lib.assertMsg (contract.validVisionProfile model) "Invalid native vLLM snapshot for ${name}.";
      lib.filterAttrs (_: value: value != null) (removeAttrs (stripPkl snapshot) ["repo" "rev" "files"])
      // {
        inherit id;
        snapshotDir = "${lib.removeSuffix "/" (toString rootDir)}/${name}/${snapshot.rev}";
        manifest = {
          schemaVersion = 1;
          modelId = name;
          inherit (snapshot) repo rev;
          files = map (entry: {inherit (entry) file sizeBytes sha256;}) snapshot.files;
        };
        # The supervisor can accept fleet selectors before expanding them to id.
        aliases = lib.remove id (lib.unique ([name servedName] ++ (model.aliases or []) ++ (model.fleetAliases or [])));
        ttlSeconds = model.ttl or contract.localArbitrationContract.idleTtlSeconds;
      };

  renderFleetModel = name: model:
    {
      name = model.name or name;
      backend = backendOf model;
      visionMode = modeOf model;
      aliases = model.fleetAliases or (model.aliases or []);
      capabilities = model.capabilities or [];
    }
    // optionalAttrs (model ? revision && model.revision != null) {
      inherit (model) revision;
    }
    // optionalAttrs (model ? quantization && model.quantization != null) {
      inherit (model) quantization;
    }
    // optionalAttrs (model ? supportsVisionInput && model.supportsVisionInput != null) {
      inherit (model) supportsVisionInput;
    }
    // optionalAttrs (model ? pinnedProjectorSha256 && model.pinnedProjectorSha256 != null) {
      inherit (model) pinnedProjectorSha256;
    }
    // optionalAttrs (model ? embeddingDimensions && model.embeddingDimensions != null) {
      inherit (model) embeddingDimensions;
    }
    // optionalAttrs (model ? rerankSupported && model.rerankSupported != null) {
      inherit (model) rerankSupported;
    };

  resolveEndpointModel = catalog: spec: let
    modelName = spec.model;
    model = (modelsOf catalog).${modelName} or {};
  in {
    name = spec.name or (model.name or modelName);
    ctxSize = spec.ctxSize or model.ctxSize;
  };
in {
  backendOptions = {config, ...}: {
    options = {
      backend = lib.mkOption {
        type = lib.types.enum contract.backendKinds;
        default = contract.defaultBackend;
        description = "Inference engine serving this model.";
      };
      visionMode = lib.mkOption {
        type = lib.types.enum contract.visionModes;
        default = contract.defaultVisionMode.${config.backend};
        defaultText = lib.literalExpression ''if config.backend == "vllm" then "native" else "external-mmproj"'';
        description = "How the engine handles image inputs.";
      };
    };
  };

  modelAssertions = prefix: backends:
    lib.concatLists (lib.mapAttrsToList (id: backend:
        lib.mapAttrsToList (name: model: {
          assertion = validModel model;
          message = "${prefix}.${id}.models.${name}: vision requires supportsVisionInput; use llama-server/external-mmproj with a 64-hex pinnedProjectorSha256 or vllm/native without a projector.";
        })
        backend.models)
      backends);

  mkLlamaSwapModels = {
    catalog,
    host,
    modelsDir,
  }:
    mapAttrs (checkedModel (renderLlamaSwapModel modelsDir))
    (filterAttrs (_: hasLlamaSwapPayload) (modelsForHost catalog host));

  mkVllmLocalModels = {
    catalog,
    host,
    rootDir,
  }:
    mapAttrs (renderVllmLocalModel rootDir)
    (filterAttrs (_: model: backendOf model == "vllm" && (model.enabled or true)) (modelsForHost catalog host));

  mkFleetModels = {
    catalog,
    host,
  }:
    mapAttrs (checkedModel renderFleetModel)
    (filterAttrs (_: model: model ? capabilities && (model.enabled or true) && (model.routeEligible or true)) (modelsForHost catalog host));

  mkHmEndpointModels = {
    catalog,
    endpoint,
  }:
    mapAttrs
    (_name: spec:
      (resolveEndpointModel catalog spec)
      // optionalAttrs ((catalog.models.${spec.model} or {}) ? capabilities) {
        capabilities = catalog.models.${spec.model}.capabilities;
      })
    (catalog.homeManager.endpoints.${endpoint}.models or {});

  mkProbeSpecs = {
    catalog,
    host,
  }:
    catalog.probes.${host} or {};

  modelNamesForHost = {
    catalog,
    host,
  }:
    map (model: model.name or null) (attrValues (modelsForHost catalog host));
}
