# NixOS evaluation and runtime checks for Infernix services.
{
  pkgs,
  nixpkgs,
  nixosModule,
  self,
}: let
  inherit (pkgs) lib;
  system = pkgs.stdenv.hostPlatform.system;

  evalHost = extraModule:
    (nixpkgs.lib.nixosSystem {
      inherit system;
      modules = [
        nixosModule
        {
          system.stateVersion = "24.11";
          networking.hostName = "fixture-worker";
          services.infernix.gpu = {
            vendor = "cpu";
            inherit pkgs;
          };
        }
        extraModule
      ];
    }).config;

  # 1. ComfyUI memoryGuard disabled vs enabled
  comfyGuardOff = evalHost {
    services.infernix.comfyui = {
      enable = true;
      package = pkgs.hello;
    };
  };

  comfyGuardOn = evalHost {
    services.infernix.comfyui = {
      enable = true;
      package = pkgs.hello;
      memoryGuard = {
        enable = true;
        admitGiB = 50;
        admitPsi = 5;
        tripGiB = 4;
        tripPsi = 10;
        emergencyGiB = 4;
        watchdogSec = "3s";
        timeoutStartSec = 11;
        admissionCommand = ["/run/current-system/sw/bin/true" "--check"];
      };
    };
  };

  # 2. gpuAdmission: polling mode (onDemand = false) vs socket mode (onDemand = true)
  gpuAdmissionPolling = evalHost {
    services.infernix.gpuAdmission = {
      enable = true;
      package = pkgs.hello;
      onDemand = false;
      device = "arc-a770";
      backend = "fdinfo";
      pciAddress = "0000:0b:00.0";
      maxForeignVramGiB = 4.0;
      maxForeignBusyPercent = 25.0;
    };
  };

  gpuAdmissionOnDemand = evalHost {
    services.infernix.gpuAdmission = {
      enable = true;
      package = pkgs.hello;
      onDemand = true;
      timeoutSecs = 9;
      device = "worker-gpu1";
      backend = "fdinfo";
      maxForeignVramGiB = 3.5;
    };
  };

  # 3. animationWorker enabled with stubbed package/paths
  animationWorkerCfg = evalHost {
    services.infernix.gpuAdmission = {
      package = pkgs.hello;
      onDemand = true;
      maxForeignVramGiB = 4.0;
    };
    services.infernix.workloadFabric.package = pkgs.hello;
    services.infernix.animationWorker = {
      enable = true;
      device = "worker-gpu0";
      modelRoot = "/var/lib/animation-models";
      profilesDir = ../lib;
      databaseHost = "10.0.0.1";
      databasePasswordFile = "/run/secrets/db-pass";
      hubTokenFile = "/run/secrets/hub-token";
      qwenProvisionProject = "qwen-image-edit";
      adapters.sam2 = {
        project = "sam2";
        script = "sam2/adapter.py";
        queues = ["animation.segment"];
        profiles = ["sam2-fixture"];
      };
    };
  };

  postgresHost = extra:
    evalHost {
      imports = [extra];
      boot.loader.grub.devices = ["nodev"];
      fileSystems."/" = {
        device = "/dev/fixture";
        fsType = "ext4";
      };
      services.postgresql.enable = lib.mkDefault true;
      services.infernix.workloadFabric.postgres.enable = true;
    };
  ledger = postgresHost {};
  combined = postgresHost {
    services.infernix.workloadFabric = {
      enable = true;
      package = pkgs.hello;
      databaseUrl = "postgres:///infernix_workload?host=/run/postgresql";
      postgres.workers.fixture.passwordFile = "/run/secrets/fixture";
    };
  };
  migrate = combined.systemd.services.infernix-workload-migrate;
  setup = combined.systemd.services.postgresql-setup;
  postgresCfg = combined.services.infernix.workloadFabric.postgres;
  failsPostgresAssertion = snippet: extra:
    lib.any (a: !a.assertion && lib.hasInfix snippet a.message) (postgresHost extra).assertions;

  # Exercise the catalog through both the local services and the fleet renderer.
  host = "fixture-worker";
  rootDir = "/var/lib/snapshots";
  snapshot = {
    repo = "example/vision";
    rev = "0123456789abcdef0123456789abcdef01234567";
    files = map (file: {
      inherit file;
      sizeBytes = builtins.stringLength file;
      sha256 = builtins.hashString "sha256" file;
    }) ["config.json" "model.safetensors"];
    maxModelLen = 16384;
    gpuMemoryUtilization = 0.8;
  };
  vision = {
    name = "vision";
    capabilities = ["chat" "vision"];
    supportsVisionInput = true;
  };
  catalog.models.vl =
    vision
    // {
      inherit host snapshot;
      backend = "vllm";
      visionMode = "native";
      revision = "r1";
      aliases = ["camera"];
    };
  localProfiles = {
    enable = true;
    package = pkgs.hello;
    models = self.lib.modelCatalog.mkVllmLocalModels {inherit catalog host rootDir;};
  };
  snapshotJob = {
    inherit (snapshot) repo rev files;
    kind = "hf-snapshot";
    description = "Vision fixture";
    modelId = "vl";
    destDir = "${rootDir}/";
  };
  standalone = evalHost {services.infernix.vllmLocal = localProfiles;};
  missingManifest = evalHost {
    services.infernix.vllmLocal = localProfiles // {
      models = lib.mapAttrs (_: model: removeAttrs model ["manifest"]) localProfiles.models;
    };
  };
  drift = evalHost {
    services.infernix = {
      vllmLocal = localProfiles;
      modelFetch.jobs.vision = snapshotJob // {repo = "example/other";};
    };
  };
  projectorDigest = builtins.hashString "sha256" "projector";
  projector = {
    repo = "example/vision";
    file = "mmproj.gguf";
  };
  ggufVision = extraFiles: self.lib.modelCatalog.mkLlamaSwapModels {
    inherit host;
    modelsDir = "/var/lib/gguf";
    catalog.models.gguf =
      vision
      // {
        inherit host extraFiles;
        repo = "example/vision";
        file = "vision.gguf";
        aliases = ["photo"];
        ctxSize = 2048;
        pinnedProjectorSha256 = projectorDigest;
        extraArgs = ["--mmproj {modelsDir}/mmproj.gguf"];
      };
  };
  dual = evalHost {
    boot.loader.grub.devices = ["nodev"];
    fileSystems."/" = {
      device = "/dev/fixture";
      fsType = "ext4";
    };
    services.infernix = {
      llama-swap = {
        enable = true;
        modelsDir = "/var/lib/gguf";
        models = ggufVision [(projector // {sha256 = projectorDigest;})] // {
          text = {
            repo = "example/text";
            file = "text.gguf";
            ctxSize = 2048;
            aliases = ["lite"];
          };
        };
        observeProxy.modelGates.text = {
          minFreeVramMiB = 2048;
          drmPciAddress = "0000:01:00.0";
        };
        observeProxy.modelGates."vision@r1" = {
          minFreeVramMiB = 4096;
          drmPciAddress = "0000:01:00.0";
        };
      };
      modelFetch.jobs.vision = snapshotJob;
      vllmLocal = localProfiles;
      fleet = {
        nodes.local = {
          address = "127.0.0.1";
          models = self.lib.modelCatalog.mkFleetModels {inherit catalog host;};
        };
        loadBalancer.enable = true;
      };
      loadBalancer.package = pkgs.hello;
    };
  };
  services = dual.systemd.services;
  proxy = services.llama-swap-observe-proxy;
  supervisor = services.infernix-vllm-local;
  fetch = services.model-fetch-vision;
  gpuLock = dual.services.infernix.gpuGate.lockPath;
  modelLock = "${rootDir}.doty-lock";
  badVision = evalHost {
    services.infernix.fleet = {
      nodes.local = {
        address = "127.0.0.1";
        models.vl = vision // {backend = "llama-server";};
      };
      loadBalancer.enable = true;
    };
  };
  rejectsUnpinned = prefix:
    lib.any (a: !a.assertion && lib.hasPrefix "services.infernix.${prefix}.local.models.vl:" a.message) badVision.assertions;
  download = pkgs.writeShellScript "fixture-download" ''
    set -eu
    ${lib.replaceStrings ["/var/lib/gguf"] ["./gguf"] services.infernix-download.script}
  '';

  rhubarbPkg = self.packages.${system}.rhubarb-lip-sync;
  helperGuardScript = self.lib.mkComfyuiMemoryGuard {
    inherit pkgs;
    admitGiB = 46;
    admitPsi = 5;
    tripGiB = 16;
    tripPsi = 10;
    emergencyGiB = 6;
  };
in
  # ComfyUI memoryGuard disabled
  assert !(comfyGuardOff.systemd.services ? comfyui-memory-guard);
  assert !(builtins.elem "comfyui-memory-guard.service" comfyGuardOff.systemd.services.comfyui.bindsTo);
  # ComfyUI memoryGuard enabled
  assert comfyGuardOn.systemd.services ? comfyui-memory-guard;
  assert comfyGuardOn.systemd.services.comfyui-memory-guard.serviceConfig.Type == "notify";
  assert comfyGuardOn.systemd.services.comfyui-memory-guard.serviceConfig.WatchdogSec == "3s";
  assert builtins.elem "comfyui-memory-guard.service" comfyGuardOn.systemd.services.comfyui.bindsTo;
  assert builtins.elem "comfyui-memory-guard.service" comfyGuardOn.systemd.services.comfyui.after;
  assert lib.hasInfix "--check" comfyGuardOn.systemd.services.comfyui-memory-guard.serviceConfig.ExecStart;
  # gpuAdmission polling mode
  assert gpuAdmissionPolling.systemd.services ? infernix-gpu-admission;
  assert !(gpuAdmissionPolling.systemd.services ? "infernix-gpu-admission@");
  assert !(gpuAdmissionPolling.systemd.sockets ? infernix-gpu-admission);
  assert gpuAdmissionPolling.systemd.services.infernix-gpu-admission.serviceConfig.Restart == "always";
  assert lib.hasInfix "--pci 0000:0b:00.0" gpuAdmissionPolling.systemd.services.infernix-gpu-admission.serviceConfig.ExecStart;
  assert builtins.elem "check" gpuAdmissionPolling.services.infernix.gpuAdmission.checkCommand;
  assert !(builtins.elem "--socket" gpuAdmissionPolling.services.infernix.gpuAdmission.checkCommand);
  # gpuAdmission onDemand mode
  assert gpuAdmissionOnDemand.systemd.sockets ? infernix-gpu-admission;
  assert gpuAdmissionOnDemand.systemd.services ? "infernix-gpu-admission@";
  assert !(gpuAdmissionOnDemand.systemd.services ? infernix-gpu-admission);
  assert gpuAdmissionOnDemand.systemd.sockets.infernix-gpu-admission.socketConfig.ListenStream == "/run/infernix-gpu-admission/worker-gpu1.sock";
  assert gpuAdmissionOnDemand.systemd.services."infernix-gpu-admission@".serviceConfig.Restart == "no";
  assert lib.hasInfix "--json" gpuAdmissionOnDemand.systemd.services."infernix-gpu-admission@".serviceConfig.ExecStart;
  assert lib.hasInfix "--once" gpuAdmissionOnDemand.systemd.services."infernix-gpu-admission@".serviceConfig.ExecStart;
  assert builtins.elem "--socket" gpuAdmissionOnDemand.services.infernix.gpuAdmission.checkCommand;
  assert builtins.elem "/run/infernix-gpu-admission/worker-gpu1.sock" gpuAdmissionOnDemand.services.infernix.gpuAdmission.checkCommand;
  # animationWorker
  assert animationWorkerCfg.services.infernix.gpuAdmission.enable;
  assert animationWorkerCfg.services.infernix.gpuAdmission.device == "worker-gpu0";
  assert animationWorkerCfg.services.infernix.gpuGate.enable;
  assert animationWorkerCfg.services.infernix.gpuGate.device == "worker-gpu0";
  assert animationWorkerCfg.services.infernix.workloadFabric.admission.command == animationWorkerCfg.services.infernix.gpuAdmission.checkCommand;
  assert animationWorkerCfg.services.infernix.workloadFabric.admission.preempt;
  assert animationWorkerCfg.systemd.services.infernix-workload-migrate.enable == false;
  assert animationWorkerCfg.systemd.services ? infernix-workload-database-env;
  assert animationWorkerCfg.systemd.services ? infernix-animation-provision;
  assert animationWorkerCfg.systemd.services ? infernix-qwen-image-provision;
  assert animationWorkerCfg.systemd.services ? infernix-staging-janitor;
  assert animationWorkerCfg.systemd.timers ? infernix-staging-janitor;
  assert builtins.elem "infernix-workload-database-env.service" animationWorkerCfg.systemd.services.infernix-workerd.requires;
  assert builtins.elem "infernix-animation-provision.service" animationWorkerCfg.systemd.services.infernix-workerd.after;
  # PostgreSQL works on a combined host and on a standalone ledger.
  assert lib.all (a: a.assertion) combined.assertions;
  assert combined.services.postgresql.ensureDatabases == ["infernix_workload"];
  assert map (role: role.name) combined.services.postgresql.ensureUsers == ["infernix-worker"];
  assert postgresCfg.workers.fixture.role == "infernix_workload_fixture";
  assert lib.hasSuffix "/bin/infernix-workload-postgres-reconcile" setup.script;
  assert setup.serviceConfig.User == "postgres";
  assert lib.all (unit: builtins.elem unit migrate.after) ["postgresql.service" "postgresql-setup.service"];
  assert lib.all (unit: builtins.elem unit migrate.requires) ["postgresql.service" "postgresql-setup.service"];
  assert migrate.serviceConfig.User == "infernix-worker";
  assert migrate.serviceConfig.Group == "infernix-worker";
  assert lib.all (a: a.assertion) ledger.assertions;
  assert !(ledger.systemd.services ? infernix-workerd);
  assert !(ledger.systemd.services ? infernix-workload-migrate);
  assert failsPostgresAssertion "requires services.postgresql.enable" {services.postgresql.enable = false;};
  assert failsPostgresAssertion "identifiers must match" {
    services.infernix.workloadFabric.postgres.workers.fixture.role = "bad;role";
  };
  assert failsPostgresAssertion "worker roles must be unique" {
    services.infernix.workloadFabric.postgres.workers = {
      fixture = {};
      duplicate.role = "infernix_workload_fixture";
    };
  };
  assert failsPostgresAssertion "grant roles must not include ownerRole" {
    services.infernix.workloadFabric.postgres.extraGrantRoles = ["infernix-worker"];
  };
  assert failsPostgresAssertion "outside the Nix store" {
    services.infernix.workloadFabric.postgres.workers.fixture.passwordFile = "${builtins.storeDir}/not-a-runtime-secret";
  };
  # No local node agent: the two engines still share one public proxy and gate.
  assert lib.all (a: a.assertion) dual.assertions;
  assert dual.services.llama-swap.port == 18013;
  assert lib.hasInfix "--listen-port 8013" proxy.serviceConfig.ExecStart;
  assert lib.hasInfix "--upstream-host 127.0.0.1 --upstream-port 18013" proxy.serviceConfig.ExecStart;
  assert lib.hasInfix gpuLock dual.services.llama-swap.settings.models.text.cmd;
  assert fetch.wantedBy == [] && fetch.serviceConfig.Type == "oneshot";
  assert lib.hasInfix "--exclusive ${modelLock} --" fetch.serviceConfig.ExecStart;
  assert lib.count (rule: lib.hasInfix modelLock rule) dual.systemd.tmpfiles.rules == 1;
  assert rejectsUnpinned "fleet.nodes";
  assert rejectsUnpinned "loadBalancer.backends";
  assert lib.any (a: !a.assertion && lib.hasInfix "publisher, lock and manifest" a.message) drift.assertions;
  assert lib.any (a: !a.assertion && lib.hasInfix "explicit pinned snapshot" a.message) missingManifest.assertions;
  assert !(builtins.tryEval (ggufVision []).gguf).success;
  assert !(builtins.tryEval (ggufVision [(projector // {sha256 = builtins.hashString "sha256" "other";})]).gguf).success;
  assert (builtins.head (ggufVision [projector]).gguf.extraFiles).sha256 == projectorDigest;
  assert builtins.elem "infernix-download.service" services.llama-swap.requires;
  # rhubarb-lip-sync + lib exports
  assert rhubarbPkg.pname == "rhubarb-lip-sync";
  assert rhubarbPkg.version == "1.14.0";
  assert rhubarbPkg.meta.mainProgram == "rhubarb";
  assert builtins.isString rhubarbPkg.drvPath;
  assert builtins.pathExists self.lib.animationPrefetchScript; let
    # 4. Stage 0c: batch-only named holds in infernix-nodectl (preserving llama-swap.service)
    nodeHoldCfg = evalHost {
      services.infernix.fleet = {
        localNodeName = "atlas";
        nodes.atlas = {
          address = "127.0.0.1";
          units = ["llama-swap.service"];
          batchUnits = ["infernix-workerd.service" "comfyui.service"];
          healthUnits = ["llama-swap.service"];
        };
      };
    };
    nodeHoldCtl = lib.getExe nodeHoldCfg.services.infernix.node.nodectlPackage;
    mockSystemctl = pkgs.writeShellScript "mock-systemctl" ''
      set -euo pipefail
      state="$MOCK_UNITS_DIR"
      log="$MOCK_LOG"
      case "$1" in
        is-active)
          unit="$3"
          [ -e "$state/$unit" ]
          ;;
        stop)
          unit="$2"
          echo "stop:$unit" >> "$log"
          rm -f "$state/$unit"
          ;;
        start)
          unit="$2"
          echo "start:$unit" >> "$log"
          touch "$state/$unit"
          ;;
        *)
          exit 64
          ;;
      esac
    '';
  in
    pkgs.runCommand "infernix-runtime-modules-check" {} ''
            test -x ${helperGuardScript}
            test -x ${setup.serviceConfig.ExecStart}
            grep -Fq 'prefetch_profile' ${self.lib.animationPrefetchScript}
            grep -Fq 'prefetch_profile sam2-fixture' ${animationWorkerCfg.systemd.services.infernix-animation-provision.serviceConfig.ExecStart}

            mkdir gguf
            touch gguf/{text,vision}.gguf
            printf projector > gguf/mmproj.gguf
            ${download}
            printf corrupt > gguf/mmproj.gguf
            if ${download} 2>err; then
              echo "accepted mismatched projector" >&2
              exit 1
            fi
            grep -q 'SHA-256 mismatch:' err

            # Compare the actual service inputs, not just the module options.
            ${pkgs.python3}/bin/python3 - \
              ${lib.escapeShellArg proxy.environment.INFERNIX_VLLM_ROUTES} \
              ${lib.escapeShellArg proxy.serviceConfig.ExecStart} \
              ${lib.escapeShellArg supervisor.serviceConfig.ExecStart} \
              ${lib.escapeShellArg fetch.serviceConfig.ExecStart} \
              ${lib.escapeShellArg services.infernix-lb.serviceConfig.ExecStart} \
              ${lib.escapeShellArg standalone.systemd.services.infernix-vllm-local.serviceConfig.ExecStart} <<'PY'
      import json, runpy, shlex, sys, tomllib
      from pathlib import Path

      def config(command, flag=None):
          args = shlex.split(command)
          return Path(args[args.index(flag) + 1 if flag else -1]).read_text()

      routes = json.loads(sys.argv[1])
      proxy = shlex.split(sys.argv[2])
      gate_table = runpy.run_path(proxy[1])["ModelGateTable"]
      gates = gate_table(Path(proxy[proxy.index("--gates-config") + 1]), sys.argv[1])
      local = json.loads(config(sys.argv[3], "--config"))
      job = json.loads(config(sys.argv[4]))
      backend, = tomllib.loads(config(sys.argv[5], "--config"))["backends"]
      model, = local["models"]
      advertised, = backend["models"]
      assert backend["base_url"] == "http://127.0.0.1:8013"
      assert advertised["backend"] == "vllm" and advertised["vision_mode"] == "native"
      assert advertised["supports_vision_input"] and "pinned_projector_sha256" not in advertised
      assert model["id"] == advertised["name"] + "@" + advertised["revision"] == "vision@r1"
      assert set(routes["vllmModels"][model["id"]]) == {"camera", "vl", "vision"}
      assert gates.canonical("vl") == model["id"]
      assert gates.by_model[model["id"]]["min_free_vram_mib"] == 4096
      assert gates.canonical("lite") == "text" and gates.by_model["lite"]["min_free_vram_mib"] == 2048
      assert gates.canonical("photo") == "gguf"
      assert routes["vllmUpstream"] == f"http://{local['listenAddress']}:{local['port']}" == "http://127.0.0.1:18014"
      assert routes["gpuLockPath"] == local["gpuLockPath"] == "${gpuLock}"
      assert local["modelLockPath"] == "${modelLock}"
      assert job["kind"] == job["publish"]["type"] == "hf-snapshot"
      assert job["publish"]["manifestName"] == "COMPLETE.json"
      assert model["snapshotDir"] == f"{job['publish']['destDir']}/{job['modelId']}/{job['rev']}"
      assert model["manifest"] == dict(schemaVersion=1, **{k: job[k] for k in ("repo", "rev", "modelId", "files")})
      assert json.loads(config(sys.argv[6], "--config"))["models"][0]["manifest"] == model["manifest"]
      PY

            # Stage 0c behavioral tests against the real generated infernix-nodectl:
            export INFERNIX_NODE_STATE_DIR="$TMPDIR/node-state"
            export INFERNIX_SYSTEMCTL="${mockSystemctl}"
            export MOCK_UNITS_DIR="$TMPDIR/units"
            export MOCK_LOG="$TMPDIR/systemctl.log"
            mkdir -p "$MOCK_UNITS_DIR"
            : > "$MOCK_LOG"
            touch "$MOCK_UNITS_DIR/llama-swap.service" "$MOCK_UNITS_DIR/infernix-workerd.service" "$MOCK_UNITS_DIR/comfyui.service"

            # 1. gamemode_batch_hold_keeps_warm_llama_swap_alive
            INFERNIX_NODECTL_NOW_EPOCH=1000 ${nodeHoldCtl} hold acquire gamemode
            test -e "$MOCK_UNITS_DIR/llama-swap.service"
            test ! -e "$MOCK_UNITS_DIR/infernix-workerd.service"
            test ! -e "$MOCK_UNITS_DIR/comfyui.service"
            test ! -e "$INFERNIX_NODE_STATE_DIR/disabled"
            ! grep -Fq 'stop:llama-swap.service' "$MOCK_LOG"

            # 2. hold_release_idempotent_across_execstop_and_post
            INFERNIX_NODECTL_NOW_EPOCH=1010 ${nodeHoldCtl} hold release gamemode
            INFERNIX_NODECTL_NOW_EPOCH=1011 ${nodeHoldCtl} hold release gamemode
            test -e "$MOCK_UNITS_DIR/infernix-workerd.service"
            test -e "$MOCK_UNITS_DIR/comfyui.service"
            test "$(grep -c '^start:infernix-workerd.service$' "$MOCK_LOG")" = "1"

            # 3. hold_release_preserves_other_owner_and_operator_disable
            INFERNIX_NODECTL_NOW_EPOCH=1100 ${nodeHoldCtl} hold acquire gamemode
            INFERNIX_NODECTL_NOW_EPOCH=1101 ${nodeHoldCtl} hold acquire eval-handoff
            INFERNIX_NODECTL_NOW_EPOCH=1102 ${nodeHoldCtl} hold release gamemode
            test ! -e "$MOCK_UNITS_DIR/infernix-workerd.service"
            # Operator disables node while eval-handoff is still held; releasing eval-handoff must preserve operator disable.
            INFERNIX_NODECTL_NOW_EPOCH=1103 ${nodeHoldCtl} off
            test -e "$INFERNIX_NODE_STATE_DIR/disabled"
            INFERNIX_NODECTL_NOW_EPOCH=1104 ${nodeHoldCtl} hold release eval-handoff
            test -e "$INFERNIX_NODE_STATE_DIR/disabled"
            test ! -e "$MOCK_UNITS_DIR/infernix-workerd.service"
            test ! -e "$MOCK_UNITS_DIR/llama-swap.service"
            INFERNIX_NODECTL_NOW_EPOCH=1105 ${nodeHoldCtl} on
            test -e "$MOCK_UNITS_DIR/llama-swap.service"
            test -e "$MOCK_UNITS_DIR/infernix-workerd.service"

            # 4. hold_normal_ttl_expiry
            INFERNIX_NODECTL_NOW_EPOCH=2000 ${nodeHoldCtl} hold acquire transient --ttl-secs 60
            test ! -e "$MOCK_UNITS_DIR/infernix-workerd.service"
            INFERNIX_NODECTL_NOW_EPOCH=2059 ${nodeHoldCtl} hold status | grep -qx 'transient'
            ! INFERNIX_NODECTL_NOW_EPOCH=2060 ${nodeHoldCtl} hold status
            INFERNIX_NODECTL_NOW_EPOCH=2060 ${nodeHoldCtl} hold reconcile
            test -e "$MOCK_UNITS_DIR/infernix-workerd.service"
            test -e "$MOCK_UNITS_DIR/llama-swap.service"

            # 5. Stage 1a passive llama-swap observe proxy (queued cold SSE, short direct :8013, LB route, /health bypass)
            ${pkgs.python3}/bin/python3 - ${../lib/llama-swap-observe-proxy.py} "$TMPDIR/proxy-test" <<'PY'
      import glob, http.client, http.server, json, os, socket, subprocess, sys, threading, time

      proxy_script, workdir = sys.argv[1], sys.argv[2]
      log_dir = os.path.join(workdir, "logs")
      status_path = os.path.join(workdir, "status.json")

      def free_port():
          with socket.socket() as s:
              s.bind(("127.0.0.1", 0))
              return s.getsockname()[1]

      upstream_port = free_port()
      proxy_port = free_port()

      class MockLlamaSwap(http.server.BaseHTTPRequestHandler):
          def do_GET(self):
              self.send_response(200)
              self.send_header("Content-Length", "2")
              self.end_headers()
              self.wfile.write(b"ok")

          def do_POST(self):
              length = int(self.headers.get("Content-Length", "0"))
              body = self.rfile.read(length) if length else b""
              payload = json.loads(body or b"{}")
              if payload.get("cold_sse"):
                  time.sleep(0.18)
                  self.send_response(200)
                  self.send_header("Content-Type", "text/event-stream")
                  self.end_headers()
                  for idx in range(3):
                      self.wfile.write(f'data: {{"token":{idx}}}\n\n'.encode())
                      self.wfile.flush()
                      if idx < 2:
                          time.sleep(0.03)
                  self.wfile.write(b"data: [DONE]\n\n")
                  self.wfile.flush()
              else:
                  resp = b'{"ok":true}'
                  self.send_response(200)
                  self.send_header("Content-Type", "application/json")
                  self.send_header("Content-Length", str(len(resp)))
                  self.end_headers()
                  self.wfile.write(resp)

          def log_message(self, format, *args):
              return

      upstream = http.server.ThreadingHTTPServer(("127.0.0.1", upstream_port), MockLlamaSwap)
      t = threading.Thread(target=upstream.serve_forever, daemon=True)
      t.start()

      proc = subprocess.Popen([
          sys.executable, proxy_script,
          "--listen-host", "127.0.0.1",
          "--listen-port", str(proxy_port),
          "--upstream-host", "127.0.0.1",
          "--upstream-port", str(upstream_port),
          "--log-dir", log_dir,
          "--status-path", status_path,
          "--cold-load-threshold-ms", "100",
      ])

      def wait_for_observations(count):
          # A Content-Length response can finish before the proxy logs upstream EOF.
          deadline = time.monotonic() + 2
          while True:
              with open(status_path, encoding="utf-8") as handle:
                  status = json.load(handle)
              if status["total_observed"] >= count:
                  return status
              if time.monotonic() >= deadline:
                  raise AssertionError(f"expected {count} observations, got {status}")
              time.sleep(0.01)

      try:
          for _ in range(50):
              try:
                  conn = http.client.HTTPConnection("127.0.0.1", proxy_port, timeout=2)
                  conn.request("GET", "/health")
                  resp = conn.getresponse()
                  assert resp.status == 200 and resp.read() == b"ok"
                  conn.close()
                  break
              except OSError:
                  time.sleep(0.05)
          else:
              raise AssertionError("observe proxy never came up")

          # (a) Queued cold-load streaming SSE request
          conn = http.client.HTTPConnection("127.0.0.1", proxy_port, timeout=5)
          conn.request("POST", "/v1/chat/completions", body=json.dumps({"cold_sse": True}), headers={"Content-Type": "application/json"})
          resp = conn.getresponse()
          body = resp.read()
          assert resp.status == 200 and b"[DONE]" in body
          conn.close()
          wait_for_observations(1)

          # (b) Short direct request
          conn = http.client.HTTPConnection("127.0.0.1", proxy_port, timeout=5)
          conn.request("POST", "/v1/completions", body=json.dumps({"cold_sse": False}), headers={"Content-Type": "application/json"})
          resp = conn.getresponse()
          assert resp.status == 200 and resp.read() == b'{"ok":true}'
          conn.close()
          wait_for_observations(2)

          # (c) LB-routed request
          conn = http.client.HTTPConnection("127.0.0.1", proxy_port, timeout=5)
          conn.request("POST", "/v1/chat/completions", body=json.dumps({"cold_sse": False}), headers={"Content-Type": "application/json", "X-Infernix-Route": "lb"})
          resp = conn.getresponse()
          assert resp.status == 200 and resp.read() == b'{"ok":true}'
          conn.close()
          status = wait_for_observations(3)

          files = sorted(glob.glob(os.path.join(log_dir, "proxy-ingress-*.ndjson")))
          assert len(files) == 1, f"expected 1 ndjson file, got {files}"
          records = [json.loads(line) for line in open(files[0], encoding="utf-8") if line.strip()]
          assert len(records) == 3, f"expected 3 inference records (/health excluded), got {len(records)}"

          cold, direct, lb = records
          assert cold["queued_cold_load"] is True, cold
          assert cold["token_chunks"] == 3, cold
          assert cold["ttft_ms"] is not None and cold["ttft_ms"] >= 100, cold
          assert cold["max_inter_token_gap_ms"] is not None and cold["max_inter_token_gap_ms"] >= 20, cold
          assert cold["route"] == f"direct:{proxy_port}", cold

          assert direct["queued_cold_load"] is False, direct
          assert direct["route"] == f"direct:{proxy_port}", direct
          assert direct["ingress_ms"] < direct["terminated_ms"], direct

          assert lb["route"] == "lb", lb

          assert status["total_observed"] == 3 and status["in_flight"] == 0 and status["boottime_ns"] > 0, status
      finally:
          proc.terminate()
          proc.wait(timeout=5)
          upstream.shutdown()
      PY

            # 6. Per-model pre-dispatch GPU availability gates (hold file, exclusive flock, VRAM, /running bypass)
            ${pkgs.python3}/bin/python3 - ${../lib/llama-swap-observe-proxy.py} "$TMPDIR/proxy-gates-test" <<'PY'
      import fcntl, http.client, http.server, json, os, socket, subprocess, sys, threading, time

      proxy_script, workdir = sys.argv[1], sys.argv[2]
      os.makedirs(workdir, exist_ok=True)
      log_dir = os.path.join(workdir, "logs")
      status_path = os.path.join(workdir, "status.json")
      hold_file = os.path.join(workdir, "gamemode")
      lock_file = os.path.join(workdir, "gpu.lock")
      drm_dir = os.path.join(workdir, "drm-device")
      os.makedirs(drm_dir, exist_ok=True)
      open(lock_file, "wb").close()

      def write_vram(total_mib, used_mib):
          with open(os.path.join(drm_dir, "mem_info_vram_total"), "w", encoding="utf-8") as f:
              f.write(str(total_mib * 1024 * 1024))
          with open(os.path.join(drm_dir, "mem_info_vram_used"), "w", encoding="utf-8") as f:
              f.write(str(used_mib * 1024 * 1024))

      write_vram(24576, 1500)

      gates_path = os.path.join(workdir, "gates.json")
      with open(gates_path, "w", encoding="utf-8") as f:
          json.dump({
              "models": {
                  "qwen4-atlas": {
                      "canonical_model": "qwen4-atlas",
                      "aliases": ["qwen4-xtx"],
                      "hold_paths": [hold_file],
                      "gpu_lock_path": lock_file,
                      "drm_sysfs_dir": drm_dir,
                      "min_free_vram_mib": 21500,
                      "evictable_process_names": [],
                  }
              }
          }, f)

      running_models = []

      def free_port():
          with socket.socket() as s:
              s.bind(("127.0.0.1", 0))
              return s.getsockname()[1]

      upstream_port = free_port()
      proxy_port = free_port()

      class MockLlamaSwap(http.server.BaseHTTPRequestHandler):
          def do_GET(self):
              if self.path == "/running":
                  body = json.dumps({"running": running_models}).encode()
              else:
                  body = b"ok"
              self.send_response(200)
              self.send_header("Content-Type", "application/json")
              self.send_header("Content-Length", str(len(body)))
              self.end_headers()
              self.wfile.write(body)

          def do_POST(self):
              length = int(self.headers.get("Content-Length", "0"))
              body = self.rfile.read(length) if length else b"{}"
              resp = body
              self.send_response(200)
              self.send_header("Content-Type", "application/json")
              self.send_header("Content-Length", str(len(resp)))
              self.end_headers()
              self.wfile.write(resp)

          def log_message(self, format, *args):
              return

      upstream = http.server.ThreadingHTTPServer(("127.0.0.1", upstream_port), MockLlamaSwap)
      threading.Thread(target=upstream.serve_forever, daemon=True).start()

      proc = subprocess.Popen([
          sys.executable, proxy_script,
          "--listen-host", "127.0.0.1",
          "--listen-port", str(proxy_port),
          "--upstream-host", "127.0.0.1",
          "--upstream-port", str(upstream_port),
          "--log-dir", log_dir,
          "--status-path", status_path,
          "--gates-config", gates_path,
      ])

      def post_chat(model):
          conn = http.client.HTTPConnection("127.0.0.1", proxy_port, timeout=5)
          conn.request("POST", "/v1/chat/completions", body=json.dumps({"model": model, "messages": []}), headers={"Content-Type": "application/json"})
          resp = conn.getresponse()
          data = resp.read()
          hdrs = {k.lower(): v for k, v in resp.getheaders()}
          conn.close()
          return resp.status, hdrs, json.loads(data)

      try:
          for _ in range(50):
              try:
                  conn = http.client.HTTPConnection("127.0.0.1", proxy_port, timeout=2)
                  conn.request("GET", "/health")
                  if conn.getresponse().status == 200:
                      conn.close()
                      break
                  conn.close()
              except OSError:
                  time.sleep(0.05)

          # (a) Clean GPU -> admitted
          st, _, body = post_chat("qwen4-atlas")
          assert st == 200 and body["model"] == "qwen4-atlas", (st, body)

          # (b) Gamemode hold active -> fast 503 + X-Should-Retry: false
          open(hold_file, "wb").close()
          st, hdrs, body = post_chat("qwen4-xtx")
          assert st == 503 and hdrs.get("x-should-retry") == "false" and body["error"]["code"] == "gpu_unavailable", (st, hdrs, body)
          # Non-gated model bypasses gate
          st, _, body = post_chat("bge-reranker")
          assert st == 200 and body["model"] == "bge-reranker", (st, body)
          os.unlink(hold_file)

          # (c) Exclusive GPU lock held -> 503
          fd = os.open(lock_file, os.O_RDWR)
          fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
          try:
              st, hdrs, body = post_chat("qwen4-atlas")
              assert st == 503 and hdrs.get("x-should-retry") == "false" and "gpu lock" in body["error"]["message"], (st, hdrs, body)
          finally:
              fcntl.flock(fd, fcntl.LOCK_UN)
              os.close(fd)

          # (d) Insufficient VRAM -> 503 for cold load
          write_vram(24576, 6000)
          st, hdrs, body = post_chat("qwen4-atlas")
          assert st == 503 and hdrs.get("x-should-retry") == "false" and "insufficient VRAM" in body["error"]["message"], (st, hdrs, body)

          # (e) Model already running in llama-swap -> admitted even with low free VRAM
          running_models.append({"model": "qwen4-atlas", "state": "ready"})
          st, _, body = post_chat("qwen4-atlas")
          assert st == 200 and body["model"] == "qwen4-atlas", (st, body)
          # Hold STILL overrides even when already running!
          open(hold_file, "wb").close()
          st, hdrs, body = post_chat("qwen4-atlas")
          assert st == 503 and hdrs.get("x-should-retry") == "false", (st, hdrs, body)
          os.unlink(hold_file)
      finally:
          proc.terminate()
          proc.wait(timeout=5)
          upstream.shutdown()
      PY

            touch "$out"
    ''
