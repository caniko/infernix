{lib}: let
  inherit (lib) attrValues filterAttrs mapAttrs optionalAttrs removeAttrs replaceStrings;

  stripPkl = attrs:
    if builtins.isAttrs attrs
    then removeAttrs attrs ["__pkl_class"]
    else attrs;

  modelsOf = catalog: catalog.models or {};

  modelsForHost = catalog: host:
    filterAttrs (_: model: (model.host or null) == host) (modelsOf catalog);

  renderArg = modelsDir: arg:
    replaceStrings ["{modelsDir}"] [(toString modelsDir)] arg;

  renderLlamaSwapModel = modelsDir: _name: model: let
    cleaned = stripPkl model;
  in
    {
      inherit (cleaned) repo;
      inherit (cleaned) file;
      inherit (cleaned) ctxSize;
      ttl = cleaned.ttl or 300;
      aliases = cleaned.aliases or [];
      extraArgs = map (renderArg modelsDir) (cleaned.extraArgs or []);
      extraFiles = map stripPkl (cleaned.extraFiles or []);
    }
    // optionalAttrs (cleaned ? draft && cleaned.draft != null) {
      draft = stripPkl cleaned.draft;
    };

  hasLlamaSwapPayload = model:
    model ? repo && model ? file && model ? ctxSize;

  renderFleetModel = name: model:
    {
      name = model.name or name;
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
  mkLlamaSwapModels = {
    catalog,
    host,
    modelsDir,
  }:
    mapAttrs (renderLlamaSwapModel modelsDir)
    (filterAttrs (_: hasLlamaSwapPayload) (modelsForHost catalog host));

  mkFleetModels = {
    catalog,
    host,
  }:
    mapAttrs renderFleetModel
    (filterAttrs (_: model: model ? capabilities) (modelsForHost catalog host));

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
