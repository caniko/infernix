# Pure data for the fetcher, local supervisor, observed proxy and load balancer.
# Import directly; the predicates below operate on normalized catalog data.
let
  backendKinds = ["llama-server" "vllm"];
  defaultBackend = "llama-server";
  visionModes = ["external-mmproj" "native"];
  defaultVisionMode = {
    llama-server = "external-mmproj";
    vllm = "native";
  };

  hfSnapshotContract = {
    directory = "<rootDir>/<modelId>/<rev>";
    manifestName = "COMPLETE.json";
    manifestFields = ["repo" "rev" "files"];
    fileFields = ["file" "sizeBytes" "sha256"];
    # Under the snapshot lock, invalidate any old marker before mutation. Check
    # every path component without following links, including the marker itself.
    # Verify the exact file set, sizes, digests and index shard references before
    # atomic marker rename. Readers must match the marker to the pinned manifest.
    allowSymlinks = false;
    publishMarkerAtomicallyLast = true;
    offlineEnv = {
      HF_HUB_OFFLINE = "1";
      TRANSFORMERS_OFFLINE = "1";
      VLLM_NO_USAGE_STATS = "1";
    };
  };

  matches = pattern: value: builtins.isString value && builtins.match pattern value != null;
  sha256Hex = matches "[0-9a-f]{64}";
  positive = value: builtins.isInt value && value > 0;
  relativeFile = file:
    matches "[A-Za-z0-9._-]+(/[A-Za-z0-9._-]+)*" file
    && !matches ".*[.][.].*" file
    && !matches "(.*/)?[.](/.*)?" file
    && !matches "COMPLETE[.]json(/.*)?" file;

  isHfSnapshotFile = entry:
    builtins.isAttrs entry
    && relativeFile (entry.file or null)
    && positive (entry.sizeBytes or null)
    && sha256Hex (entry.sha256 or null);

  validWeights = files: let
    paths = map (entry: entry.file) files;
    byPath = builtins.groupBy (path: path) paths;
    hasFileAncestor = path: let
      parent = builtins.dirOf path;
    in
      parent != "." && (builtins.hasAttr parent byPath || hasFileAncestor parent);
    weights = builtins.filter (matches ".+[.]safetensors") paths;
  in
    builtins.isList files
    && builtins.all isHfSnapshotFile files
    && builtins.all (path: builtins.length byPath.${path} == 1 && !hasFileAncestor path) paths
    && builtins.elem "config.json" paths
    && weights != []
    && !builtins.any (matches ".*[.][gG][gG][uU][fF]") paths
    && (
      (builtins.length weights == 1 && !matches ".*-of-[0-9]+[.]safetensors" (builtins.head weights))
      || builtins.elem "model.safetensors.index.json" paths
    );

  isHfSnapshotSpec = spec: let
    utilization = spec.gpuMemoryUtilization or null;
    limits = spec.limitMmPerPrompt or null;
    args = spec.extraArgs or [];
  in
    builtins.isAttrs spec
    && matches ".+" (spec.repo or null)
    && matches "[0-9a-f]{40}" (spec.rev or null)
    && validWeights (spec.files or [])
    && positive (spec.maxModelLen or null)
    && builtins.isFloat utilization
    && utilization > 0.1
    && utilization <= 0.95
    && builtins.isBool (spec.enforceEager or false)
    && ((spec.quantization or null) == null || builtins.isString spec.quantization)
    && (limits == null || (builtins.isAttrs limits && builtins.all builtins.isInt (builtins.attrValues limits)))
    && ((spec.toolCallParser or null) == null || builtins.isString spec.toolCallParser)
    && builtins.isList args
    && builtins.all builtins.isString args;

  # Normalize backendKind to backend and external projectors to entries in
  # files. Native weights live exclusively in snapshot.files. Legacy text and
  # vector profiles need neither a snapshot nor a projector.
  validVisionProfile = profile: let
    backend = profile.backend or defaultBackend;
    mode = profile.visionMode or defaultVisionMode.${backend};
    pin = profile.pinnedProjectorSha256 or null;
    files = profile.files or [];
    capabilities = profile.capabilities or [];
    pinned = builtins.filter (entry: (entry.sha256 or null) == pin) files;
    projectorFile = (builtins.head pinned).file or null;
  in
    builtins.isAttrs profile
    && builtins.elem backend backendKinds
    && builtins.isList capabilities
    && mode == defaultVisionMode.${backend}
    && (
      if mode == "native"
      then pin == null && (profile.projector or null) == null && files == [] && isHfSnapshotSpec (profile.snapshot or null)
      else
        !builtins.elem "vision" capabilities
        || (
          sha256Hex pin
          && builtins.isList files
          && builtins.length pinned == 1
          && relativeFile projectorFile
          && matches "(.*/)?mmproj[^/]*[.]gguf" projectorFile
          && !matches ".*-of-[0-9].*" projectorFile
        )
    );
in {
  inherit backendKinds defaultBackend visionModes defaultVisionMode;
  inherit hfSnapshotContract isHfSnapshotFile isHfSnapshotSpec validVisionProfile;
  lbChatBodyLimitBytes = 33554432;

  localArbitrationContract = {
    publicPort = 8013;
    internalHost = "127.0.0.1";
    llamaSwapPort = 18013;
    vllmLocalPort = 18014;
    idleTtlSeconds = 120; # Profile ttl overrides this default.
    startupTimeoutSeconds = 240;
    unloadTimeoutSeconds = 15;
    urgentUnloadTimeoutSeconds = 5; # Total GameMode/image-run budget.

    # GameMode (GET) and image-run (POST) must use :8013, never the internal
    # llama-swap port. Drain both engines under one deadline including mutex
    # wait; fail closed if either remains active.
    publicUnload = {
      methods = ["GET" "POST"];
      path = "/unload";
    };
    llamaSwapUnload = {
      method = "GET";
      path = "/unload";
    };
    supervisor = {
      health = {
        method = "GET";
        path = "/health";
        status = 200;
        json = {
          status = "ok";
          active_model = "id|null";
          state = ["idle" "starting" "ready" "unloading"];
        };
      };
      models = {
        method = "GET";
        path = "/v1/models";
        status = 200;
        format = "openai-model-list";
        includeColdProfiles = true;
      };
      unload = {
        method = "POST";
        path = "/internal/unload";
        # Drain, SIGTERM then SIGKILL the vllm serve process group within
        # the caller's deadline. 200 only after exit or if already idle.
        # Already idle means unloaded=false, previous_model=null.
        status = 200;
        json = {
          unloaded = "bool";
          previous_model = "id|null";
        };
      };
      chat = {
        method = "POST";
        path = "/v1/chat/completions";
        passthrough = "/v1/*"; # Except discovery above.
        loadOnDemand = true;
        responseModes = ["stream" "buffer"];
        resetIdleTtlOnCompletion = true;
      };
    };

    # Only :8013 may initiate loads. Under one node mutex resolve aliases,
    # check holds even for hits and recheck residency. Reserve each request
    # through upstream completion (including streams and cancellation cleanup).
    # Peer switches, explicit unloads and TTL expiry must respect reservations.
    # Fail closed (denied below) on conflicts or unverifiable checks. Keep
    # the mutex through cold startup until residency or confirmed teardown;
    # never treat a timeout, lost client or unknown peer state as idle.
    coldAdmission = {
      mutexScope = "node";
      holdPaths = ["/run/infernix-node/holds/gamemode"];
      # Keep the shared GPU lock until the worker has its own shared lease.
      # Only a disabled peer can be skipped. Never credit peer memory.
      # Preserve the observed proxy's effective free MiB for llama-swap:
      # count only configured, evictable siblings without reservations.
      # For a vLLM profile switch, drain the previous profile before measuring.
      minFreeVramMiBAccounting = {
        llama-server = "free-plus-evictableProcessNames";
        vllm = "free-after-previous-profile-exit";
      };
      steps = [
        "check-holds"
        "acquire-shared-gpu-lock-nonblocking"
        "reject-conflicting-reservations"
        "unload-peer-and-confirm-idle"
        "verify-minFreeVramMiB"
        "recheck-holds"
        "forward-under-reservation"
      ];
      denied = {
        status = 503;
        headers."X-Should-Retry" = "false";
        json.error = {
          type = "gpu_unavailable";
          code = "gpu_unavailable";
        };
      };
    };

    # Match JSON object keys by presence, not truthiness (including null).
    # Move the value and delete the top-level key only on this exact route.
    gbnfRewrite = {
      backend = "vllm";
      method = "POST";
      path = "/v1/chat/completions";
      requireAbsent = "structured_outputs";
      moveFrom = ["grammar"];
      moveTo = ["structured_outputs" "grammar"];
    };
  };
}
