{
  description = "infernix — Declarative NixOS modules for AI/ML model serving";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

    flake-parts = {
      url = "github:hercules-ci/flake-parts";
      inputs.nixpkgs-lib.follows = "nixpkgs";
    };

    visual-rubric = {
      url = "github:caniko/visual-rubric";
      inputs.nixpkgs.follows = "nixpkgs";
      inputs.harbor-rs.follows = "harbor-rs";
      inputs.plinth.follows = "plinth";
    };

    plinth = {
      url = "github:caniko/plinth/189572e2740296244ac5ebd2f6a6d3ed0c767cf0";
      # Plinth pins nixpkgs to its Cargo.lock's Dioxus CLI contract.
      inputs.flake-parts.follows = "flake-parts";
      inputs.harbor-rs.follows = "harbor-rs";
    };

    harbor-rs = {
      url = "github:caniko/harbor-rs/a65fc1b30ae9cd9bce0eab45d9fcb1f0c4cc2d2a";
      inputs.nixpkgs.follows = "nixpkgs";
      inputs.flake-parts.follows = "flake-parts";
    };

    fleetix = {
      url = "github:caniko/fleetix";
      inputs.nixpkgs.follows = "nixpkgs";
      inputs.harbor-rs.follows = "harbor-rs";
      inputs.crane.follows = "harbor-rs/crane";
      inputs.rust-overlay.follows = "rust-overlay";
    };

    openpencil = {
      # Consume the dependent integration branch until the minimal flake PR
      # lands; this branch contains the manifest/runtime surface.
      url = "github:caniko/openpencil/agent/openpencil-integration-publish";
      inputs.nixpkgs.follows = "nixpkgs";
      inputs.flake-parts.follows = "flake-parts";
      inputs.rs-harbor.follows = "harbor-rs";
      inputs.py-harbor.follows = "harbor-py";
      inputs.crane.follows = "harbor-rs/crane";
      inputs.rust-overlay.follows = "rust-overlay";
      inputs.nix-pklx.inputs.harbor-rs.follows = "harbor-rs";
      inputs.nix-pklx.inputs.plinth.follows = "plinth";
      inputs.nix-pklx.inputs.crane.follows = "harbor-rs/crane";
      inputs.nix-pklx.inputs.rust-overlay.follows = "rust-overlay";
    };

    rust-overlay.follows = "harbor-rs/rust-overlay";

    harbor-py = {
      url = "github:caniko/harbor-py/1fed8f5aa8c40885454061ac072ee03239bf387e";
      inputs.nixpkgs.follows = "nixpkgs";
      inputs.harbor-meta.follows = "harbor-rs/harbor-meta";
    };
  };

  outputs = inputs @ {
    self,
    nixpkgs,
    flake-parts,
    visual-rubric,
    plinth,
    harbor-rs,
    harbor-py,
    fleetix,
    openpencil,
    rust-overlay,
  }: let
    # infernix's outputs serve AI/ML hosts with discrete GPUs (CUDA on
    # NVIDIA, ROCm on AMD) and llama.cpp/ollama builds whose upstreams
    # only ship x86_64 in practice. No aarch64-linux consumer exists,
    # so evaluating aarch64 outputs is dead weight that doubles
    # `nix flake check` heap for nothing.
    systems = ["x86_64-linux"];
    packageSystems = [
      "x86_64-linux"
      "aarch64-linux"
    ];
    forAllSystems = nixpkgs.lib.genAttrs systems;
    forAllPackageSystems = nixpkgs.lib.genAttrs packageSystems;

    mkLbPackageForPkgs = pkgs: pkgs.callPackage ./packages/infernix-lb.nix {};

    mkCargoPackageWithCrane = {
      pkgs,
      packageName,
      extraCheckInputs ? [],
    }: let
      toolchain = harbor-rs.lib.mkToolchain {
        inherit pkgs;
        toolchainProfile = "nightly";
      };
      inherit (toolchain) craneLib;
      source = ./.;
      src = craneLib.cleanCargoSource source;
      commonArgs = {
        inherit src;
        rsHarborCargoTomlContents = builtins.readFile ./Cargo.toml;
        pname = packageName;
        version = "0.1.0";
        strictDeps = true;
        cargoExtraArgs = "-p ${packageName}";
        # The ledger integration tests start a throwaway cluster with
        # initdb/pg_ctl, so the check phase needs the server binaries.
        nativeCheckInputs = [pkgs.postgresql] ++ extraCheckInputs;
      };
      cargoArtifacts = craneLib.buildDepsOnly commonArgs;
    in
      craneLib.buildPackage (commonArgs
        // {
          inherit cargoArtifacts;
        });

    mkLbPackageWithCrane = pkgs:
      mkCargoPackageWithCrane {
        inherit pkgs;
        packageName = "infernix-lb";
      };

    mkWorkerdPackageWithCrane = pkgs:
      mkCargoPackageWithCrane {
        inherit pkgs;
        packageName = "infernix-workerd";
      };

    mkImageRunPackageWithCrane = pkgs:
      mkCargoPackageWithCrane {
        inherit pkgs;
        packageName = "infernix-image-run";
        extraCheckInputs = [pkgs.python3];
      };

    mkGpuAdmissionPackageWithCrane = pkgs:
      mkCargoPackageWithCrane {
        inherit pkgs;
        packageName = "infernix-gpu-admission";
      };

    mkBenchPackageWithCrane = pkgs:
      mkCargoPackageWithCrane {
        inherit pkgs;
        packageName = "infernix-bench";
      };

    mkLbPackage = system:
      mkLbPackageWithCrane (import nixpkgs {
        inherit system;
        overlays = [rust-overlay.overlays.default];
      });

    mkWorkerdPackage = system:
      mkWorkerdPackageWithCrane (import nixpkgs {
        inherit system;
        overlays = [rust-overlay.overlays.default];
      });

    mkImageRunPackage = system:
      mkImageRunPackageWithCrane (import nixpkgs {
        inherit system;
        overlays = [rust-overlay.overlays.default];
      });

    mkGpuAdmissionPackage = system:
      mkGpuAdmissionPackageWithCrane (import nixpkgs {
        inherit system;
        overlays = [rust-overlay.overlays.default];
      });

    mkBenchPackage = system:
      mkBenchPackageWithCrane (import nixpkgs {
        inherit system;
        overlays = [rust-overlay.overlays.default];
      });
  in
    flake-parts.lib.mkFlake {inherit inputs;} {
      imports = [flake-parts.flakeModules.partitions];
      inherit systems;

      flake = {
        lib = {
          modelLocks = true;
          inherit mkLbPackageForPkgs;
          mkComfyuiMemoryGuard = import ./lib/comfyui-memory-guard.nix;
          animationPrefetchScript = ./lib/animation-prefetch.sh;
          modelCatalog = import ./lib/model-catalog.nix {inherit (nixpkgs) lib;};
          colibriPackaging = import ./lib/colibri-packaging.nix {inherit (nixpkgs) lib;};
          openpencilSupport = true;
        };

        nixosModules = {
          visual-rubric = {
            imports = [./modules/nixos/visual-rubric.nix];
            _module.args.infernixVisualRubric = visual-rubric;
          };
          default = {pkgs, ...}: {
            imports = [./modules/nixos];
            # Thread the locked nixos-unstable nixpkgs flake into the module tree
            # so ollama / llama-cpp / llama-swap can re-instantiate it with the
            # consumer's own system + config (GPU flags, allowUnfree, etc.).
            _module.args.infernixBleedingNixpkgs = nixpkgs;
            _module.args.infernixVisualRubric = visual-rubric;
            _module.args.infernixCodexAcp = self.packages.${pkgs.stdenv.hostPlatform.system}.codex-acp;
            _module.args.infernixSelf = self;
            _module.args.infernixMkLbPackageForPkgs = mkLbPackageForPkgs;
          };

          pink-raven-workload = ./modules/nixos/pink-raven-workload.nix;
        };

        homeModules = {
          default = {pkgs, ...}: {
            imports = [fleetix.homeModules.mcp (import ./modules/home-manager)];
            _module.args.infernixFleetixLib = fleetix.lib;
            _module.args.infernixVisualRubric = visual-rubric;
            _module.args.infernixCodexAcp = self.packages.${pkgs.stdenv.hostPlatform.system}.codex-acp;
            _module.args.infernixPonytail = self.packages.${pkgs.stdenv.hostPlatform.system}.ponytail;
            _module.args.infernixHeadroom = self.packages.${pkgs.stdenv.hostPlatform.system}.headroom;
          };
          headroom = {pkgs, ...}: {
            imports = [fleetix.homeModules.mcp ./modules/home-manager/headroom.nix];
            _module.args.infernixHeadroom = self.packages.${pkgs.stdenv.hostPlatform.system}.headroom;
          };
          # Path module: deduplicates with the copy imported by `default`.
          agents = ./modules/home-manager/agents.nix;
          opencode = {
            imports = [
              ./modules/home-manager/model-providers.nix
              ./modules/home-manager/opencode.nix
            ];
          };
          claude-code = {pkgs, ...}: {
            imports = [
              ./modules/home-manager/model-providers.nix
              ./modules/home-manager/claude-code.nix
            ];
            _module.args.infernixCodexProvider = self.packages.${pkgs.stdenv.hostPlatform.system}.codex-provider;
          };
          # Opt-in sub-module that writes programs.goose.* from the
          # services.infernix.goose outputs. Only import for users that also
          # import goose-hm's HM module.
          goose = import ./modules/home-manager/goose-programs.nix;
          # Opt-in sub-module that writes programs.yh.steeds from the
          # services.infernix.yeehaw outputs. Only import for users that also
          # import yeeHaw's HM module.
          yeehaw = import ./modules/home-manager/yeehaw-programs.nix;
          # Opt-in sub-module that writes programs.visual-rubric.* from the
          # services.infernix.visual-rubric outputs.
          visualRubric = import ./modules/home-manager/visual-rubric-programs.nix;
          openpencil = {...}: {
            imports = [
              fleetix.homeModules.mcp
              ./modules/home-manager/harnesses.nix
              ./modules/home-manager/mcp.nix
              ./modules/home-manager/openpencil.nix
            ];
            _module.args.infernixOpenPencil = openpencil;
            _module.args.infernixFleetixLib = fleetix.lib;
          };
        };

        packages = forAllPackageSystems (system: let
          pkgs = nixpkgs.legacyPackages.${system};
          infernix-lb = mkLbPackage system;
          infernix-workerd = mkWorkerdPackage system;
          infernix-image-run = mkImageRunPackage system;
          infernix-gpu-admission = mkGpuAdmissionPackage system;
          infernix-bench = mkBenchPackage system;
          visualRubricPackage =
            if
              builtins.hasAttr "packages" visual-rubric
              && builtins.hasAttr system visual-rubric.packages
              && builtins.hasAttr "default" visual-rubric.packages.${system}
            then visual-rubric.packages.${system}.default
            else null;
          website =
            if system == "x86_64-linux"
            then
              plinth.lib.${system}.mkProjectSite
              {
                pname = "infernix-website";
                domain = "infernix.tartanoglu.com";
                configPath = ./website/plinth-project.toml;
              }
            else null;
        in
          {
            inherit infernix-bench infernix-gpu-admission infernix-image-run infernix-lb infernix-workerd;
            # TODO(animation G2): package the Python adapters while G2 owns
            # `adapters/**`. Each adapter becomes one package here and one entry in
            # the workload-fabric `adapters` option; do not guess their layout.
            codex-acp = pkgs.callPackage ./packages/codex-acp.nix {};
            codex-provider = pkgs.callPackage ./packages/codex-provider.nix {};
            ponytail = pkgs.callPackage ./packages/ponytail.nix {};
            rhubarb-lip-sync = pkgs.callPackage ./packages/rhubarb-lip-sync {};
            model-fetch = pkgs.callPackage ./packages/model-fetch {};
            headroom = import ./packages/headroom {
              inherit pkgs;
              harborPy = harbor-py;
            };
            default = infernix-lb;
          }
          // nixpkgs.lib.optionalAttrs (system == "x86_64-linux") {
            inherit website;
            site = website;
          }
          // nixpkgs.lib.optionalAttrs (system == "x86_64-linux" && visualRubricPackage != null) {
            visual-rubric = visualRubricPackage;
          });

        apps = forAllSystems (system: let
          pkgs = nixpkgs.legacyPackages.${system};
        in
          {
            infernix-bench = {
              type = "app";
              program = "${self.packages.${system}.infernix-bench}/bin/infernix-bench";
            };

            deploy-pages = plinth.lib.${system}.mkDeployPagesApp {
              domain = "infernix.tartanoglu.com";
            };
          }
          // nixpkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
            # Simit prebuild publication on trunk (secret ATTIC_TOKEN). Linux
            # outputs only: darwin builds never reach the public canix cache.
            push-flake-inputs = harbor-rs.lib.mkAtticPush {
              inherit pkgs;
              flake = ".";
              paths = with self.packages.${system}; [
                infernix-bench
                infernix-lb
                infernix-workerd
                infernix-image-run
                infernix-gpu-admission
                codex-acp
                headroom
                ponytail
              ];
              adapter = harbor-rs.lib.mkAdapter {
                attic = {
                  endpoint = "https://attic.candee.baby";
                  cache = "canix";
                  tokenEnvVar = "ATTIC_TOKEN";
                };
              };
            };
          });
      };

      partitions.dev = {
        extraInputsFlake = ./dev;
        module = {inputs, ...}: let
          inherit (inputs) home-manager;
        in {
          perSystem = {system, ...}: {
            # Keep CI's Rust workspace formatting coverage on its pinned toolchain.
            formatter = let
              pkgs = import nixpkgs {
                inherit system;
                overlays = [rust-overlay.overlays.default];
              };
              toolchain = harbor-rs.lib.mkToolchain {
                inherit pkgs;
                toolchainProfile = "nightly";
              };
              treefmt = inputs.treefmt-nix.lib.evalModule pkgs {
                imports = [harbor-rs.treefmtModules.rust];
                projectRootFile = "flake.nix";
                programs.rustfmt.package = toolchain.rustToolchain;
              };
            in
              treefmt.config.build.wrapper;

            devShells = let
              pkgs = import nixpkgs {
                inherit system;
                overlays = [rust-overlay.overlays.default];
              };
              toolchain = harbor-rs.lib.mkToolchain {
                inherit pkgs;
                toolchainProfile = "nightly";
              };
              cross = harbor-rs.lib.mkCross {inherit pkgs system;};
            in {
              default = toolchain.craneLib.devShell {
                # postgresql is not a build input: the ledger integration tests start a
                # throwaway cluster with initdb/pg_ctl.
                packages = [pkgs.pkg-config pkgs.postgresql pkgs.openssl];
              };
              docs = harbor-rs.lib.mkDocsShell {
                inherit pkgs cross;
                inherit (toolchain) craneLib;
                packages = [plinth.packages.${system}.plinth-project];
                extraShellHook = ''
                  echo "Project site: plinth-project serve --config website/plinth-project.toml"
                '';
              };
            };

            checks = let
              pkgs = import nixpkgs {inherit system;};
              claudeCodeSample = home-manager.lib.homeManagerConfiguration {
                inherit pkgs;
                modules = [
                  self.homeModules.default
                  self.homeModules.claude-code
                  {
                    home = {
                      username = "tester";
                      homeDirectory = "/home/tester";
                      stateVersion = "24.11";
                    };
                    services.infernix.claude-code.enable = true;
                  }
                ];
              };
              opencodeModelSample = home-manager.lib.homeManagerConfiguration {
                inherit pkgs;
                modules = [
                  self.homeModules.default
                  self.homeModules.opencode
                  {
                    home = {
                      username = "tester";
                      homeDirectory = "/home/tester";
                      stateVersion = "24.11";
                    };
                  }
                ];
              };
              animationWorkerSample =
                (nixpkgs.lib.nixosSystem {
                  inherit system;
                  modules = [
                    self.nixosModules.default
                    {
                      system.stateVersion = "24.11";
                      networking.hostName = "animation-worker";
                      services.infernix.imageRunner.enable = true;
                      services.infernix.animationWorker = {
                        enable = true;
                        enableGpuAdmission = false;
                        runMigrations = true;
                        device = "fixture-gpu";
                        modelRoot = "/var/lib/animation-models";
                        databaseHost = "db.example.test";
                        databasePasswordFile = "/run/keys/animation-db";
                      };
                    }
                  ];
                }).config;
              animationWorkerCheck = let
                services = animationWorkerSample.systemd.services;
                migrate = "infernix-workload-migrate.service";
                databaseEnv = "infernix-workload-database-env.service";
                dependsOn = service: unit: builtins.elem unit service.requires && builtins.elem unit service.after;
              in
                dependsOn services.infernix-workerd migrate
                && dependsOn services.infernix-workload-migrate databaseEnv
                && builtins.elem "d /var/lib/animation-models 0710 infernix-worker infernix-image-handoff -" animationWorkerSample.systemd.tmpfiles.rules
                && builtins.elem "d /var/lib/animation-models/.venvs 0710 infernix-worker infernix-image-handoff -" animationWorkerSample.systemd.tmpfiles.rules;
              workloadFabricSample = nixpkgs.lib.nixosSystem {
                inherit system;
                modules = [
                  self.nixosModules.default
                  {
                    system.stateVersion = "24.11";

                    services.infernix.workloadFabric = {
                      enable = true;
                      databaseUrl = "postgres:///canix?host=/run/postgresql";
                      workerId = "atlas";
                      hubUrl = "http://127.0.0.1:8014";
                      hubTokenFile = "/run/keys/generic-hub-token";
                      capabilities = ["cpu" "semantic"];
                      admission = {
                        command = ["/bin/canix" "host" "gpu-admission" "check" "--device" "murph-a770"];
                        recheckSecs = 20;
                        timeoutSecs = 3;
                        preempt = true;
                      };
                      adapters.fixture = {
                        workload = "fixture";
                        queues = ["code" "semantic"];
                        profiles = ["fixture-rocm"];
                        artifacts = true;
                        command = "/bin/canix";
                        args = ["fixture" "run-job"];
                      };
                      adapters.vagrant-image = {
                        workload = "vagrant";
                        queues = ["image"];
                        profiles = ["vagrant.z-image-turbo-text"];
                        artifacts = true;
                        deliveryMode = "pack_output";
                        deliveryPack = "vagrant";
                        tokenFile = "/run/keys/vagrant-worker-token";
                        preemptRequeue = false;
                        command = "/bin/infernix-image-adapter";
                        args = ["--pack" "vagrant"];
                      };
                      profiles.semantic = {
                        routing = {
                          primary = {
                            endpoint = "local-lb";
                            baseUrl = "http://127.0.0.1:8014/v1";
                            model = "fixture-model";
                            healthUrl = "http://127.0.0.1:8014/healthz";
                          };
                          fallback = {
                            endpoint = "local-fallback";
                            baseUrl = "http://127.0.0.1:8015/v1";
                            model = "fixture-model";
                            healthUrl = "http://127.0.0.1:8015/healthz";
                          };
                          capability = "chat";
                          timeoutSecs = 42;
                          retry.maxAttempts = 2;
                        };
                        execution = {
                          adapter = "fixture-adapter";
                          queues = ["semantic"];
                        };
                        lease = {
                          enabled = true;
                          concurrency = 2;
                          durationSecs = 90;
                          heartbeatSecs = 30;
                          maxAttempts = 3;
                        };
                      };
                    };

                    services.infernix.imageRunner = {
                      enable = true;
                      registryDir = "/etc/infernix/image-registry";
                      comfyUrl = "http://127.0.0.1:8188";
                      comfyUnit = "comfyui.service";
                      comfyCleanupSocket = "/run/infernix-comfyui-cleanup/cleanup.sock";
                      backend = "rocm";
                      vramFloorMib = 20480;
                    };
                  }
                ];
              };
              cloudRouterSample = nixpkgs.lib.nixosSystem {
                inherit system;
                modules = [
                  self.nixosModules.default
                  {
                    system.stateVersion = "24.11";

                    services.infernix.fleet = {
                      nodes.atlas = {
                        # Exercise Fleetix's published address resolver. The old
                        # adapters.infernix API is absent from the locked input.
                        address = fleetix.lib.hosts.resolveHostAddress {
                          topology = {
                            hosts.atlas = {
                              network = {
                                lanIp = "192.0.2.88";
                                directLinkIp = "198.51.100.1";
                              };
                              links.wg-home.address = "203.0.113.5";
                            };
                          };
                          hostName = "atlas";
                          policy = ["lan" "wg-home"];
                        };
                        priority = 30;
                        models.qwen3-vl-8b = {
                          name = "qwen3-vl-8b";
                          capabilities = ["chat"];
                        };
                      };
                      loadBalancer = {
                        enable = true;
                        host = "192.0.2.31";
                        port = 8014;
                      };
                    };

                    services.infernix.cloud-router.enable = true;
                  }
                ];
              };
              fleetLegacyLanIpSample = nixpkgs.lib.nixosSystem {
                inherit system;
                modules = [
                  self.nixosModules.default
                  {
                    system.stateVersion = "24.11";

                    services.infernix.fleet = {
                      nodes.atlas = {
                        lanIp = "192.0.2.88";
                        models.qwen3-vl-8b = {
                          name = "qwen3-vl-8b";
                          capabilities = ["chat"];
                        };
                      };
                      loadBalancer.enable = true;
                    };
                  }
                ];
              };
              pinkRavenWorkloadSample = nixpkgs.lib.nixosSystem {
                inherit system;
                modules = [
                  self.nixosModules.pink-raven-workload
                  ({lib, ...}: {
                    options.services.pink-raven = lib.mkOption {
                      type = lib.types.attrs;
                      default = {};
                      description = "Dummy Pink Raven option tree for workload module checks.";
                    };

                    config = {
                      system.stateVersion = "24.11";
                      services.infernix.workloads.pinkRaven.enable = true;
                    };
                  })
                ];
              };
              llamaSwapExtraFilesSample = nixpkgs.lib.nixosSystem {
                inherit system;
                modules = [
                  self.nixosModules.default
                  {
                    system.stateVersion = "24.11";

                    services.infernix.gpu = {
                      vendor = "cpu";
                      inherit pkgs;
                    };

                    services.infernix.llama-swap = {
                      enable = true;
                      modelsDir = "/var/lib/infernix-models";
                      models.test-model = {
                        repo = "example/main-model";
                        file = "main.gguf";
                        ctxSize = 2048;
                        extraFiles = [
                          {
                            repo = "example/main-model";
                            file = "mmproj-main.gguf";
                          }
                        ];
                      };
                    };
                  }
                ];
              };
              llamaSwapDownloadScript =
                pkgs.writeText
                "infernix-download-extra-files-script"
                llamaSwapExtraFilesSample.config.systemd.services.infernix-download.script;
              llamaSwapFreshLockSample = llamaSwapExtraFilesSample.extendModules {
                modules = [{services.infernix.llama-swap.modelsDir = nixpkgs.lib.mkForce "/new/nested/models";}];
              };
              llamaSwapCustomLockSample = llamaSwapFreshLockSample.extendModules {
                modules = [{services.infernix.llama-swap.lockPath = nixpkgs.lib.mkForce "/custom/deep/models.doty-lock";}];
              };
              modelLockParentFixtures = map (sample: let
                lockPath = sample.config.services.infernix.llama-swap.lockPath;
                rules = builtins.filter (rule: nixpkgs.lib.hasInfix (builtins.dirOf lockPath) rule) sample.config.systemd.tmpfiles.rules;
              in {
                inherit lockPath;
                # Alternate-root tests retain production paths/modes, using the
                # sandbox's own uid/gid instead of trying to chown files to root.
                rules = map (nixpkgs.lib.replaceStrings [" root root "] [" - - "]) rules;
              }) [llamaSwapFreshLockSample llamaSwapCustomLockSample];
              gpuGateSample = nixpkgs.lib.nixosSystem {
                inherit system;
                modules = [
                  self.nixosModules.default
                  {
                    system.stateVersion = "24.11";

                    services.infernix.gpu = {
                      vendor = "cpu";
                      inherit pkgs;
                    };

                    services.infernix.gpuGate = {
                      enable = true;
                      device = "atlas-7900xtx";
                    };

                    services.infernix.workloadFabric = {
                      enable = true;
                      databaseUrl = "postgres:///canix?host=/run/postgresql";
                      gpuDevice = "atlas-7900xtx";
                      hubTokenFile = "/run/keys/infernix-hub-token";
                      memoryMax = "8G";
                      cpuQuota = "200%";
                      tasksMax = 64;
                      adapters.fixture = {
                        workload = "animation";
                        queues = ["asset"];
                        profiles = ["fixture-rocm"];
                        command = "/bin/true";
                      };
                    };

                    services.infernix.comfyui = {
                      enable = true;
                      package = pkgs.hello;
                    };

                    services.infernix.llama-swap = {
                      enable = true;
                      modelsDir = "/var/lib/infernix-models";
                      models.test-model = {
                        repo = "example/main-model";
                        file = "main.gguf";
                        ctxSize = 2048;
                      };
                    };
                  }
                ];
              };

              visualRubricDirectSample = home-manager.lib.homeManagerConfiguration {
                inherit pkgs;
                extraSpecialArgs = {osConfig = null;};
                modules = [
                  self.homeModules.default
                  {
                    home = {
                      username = "tester";
                      homeDirectory = "/home/tester";
                      stateVersion = "24.11";
                    };
                    services.infernix.visual-rubric.enable = true;
                  }
                ];
              };
              visualRubricDirectOpencodeSample = home-manager.lib.homeManagerConfiguration {
                inherit pkgs;
                extraSpecialArgs = {osConfig = null;};
                modules = [
                  self.homeModules.default
                  {
                    home = {
                      username = "tester";
                      homeDirectory = "/home/tester";
                      stateVersion = "24.11";
                    };
                    services.infernix.visual-rubric = {
                      enable = true;
                      mode = "direct";
                      rubric.backend = "opencode";
                    };
                  }
                ];
              };
              visualRubricPipelineSample = home-manager.lib.homeManagerConfiguration {
                inherit pkgs;
                extraSpecialArgs = {osConfig = null;};
                modules = [
                  self.homeModules.default
                  {
                    home = {
                      username = "tester";
                      homeDirectory = "/home/tester";
                      stateVersion = "24.11";
                    };
                    services.infernix.endpoints.local-lb = {
                      type = "llama-swap";
                      url = "http://127.0.0.1:8013";
                      models.vlm = {
                        name = "qwen3-vl-8b";
                        ctxSize = 4096;
                      };
                    };
                    services.infernix.visual-rubric = {
                      enable = true;
                      mode = "pipeline";
                    };
                  }
                ];
              };
              visualRubricDirectConfig =
                visualRubricDirectSample.config.xdg.configFile."visual-rubric/config.toml".source;
              visualRubricPipelineConfig =
                visualRubricPipelineSample.config.xdg.configFile."visual-rubric/config.toml".source;
              visualRubricDirectPackage =
                pkgs.lib.findFirst
                (package: package == visual-rubric.packages.${system}."codex-acp")
                null
                visualRubricDirectSample.config.home.packages;
              visualRubricDirectOpencodePackage =
                pkgs.lib.findFirst
                (package: package == visual-rubric.packages.${system}."codex-acp")
                null
                visualRubricDirectOpencodeSample.config.home.packages;
              visualRubricPipelinePackage =
                pkgs.lib.findFirst
                (package: package == visual-rubric.packages.${system}.default)
                null
                visualRubricPipelineSample.config.home.packages;
              workloadProfileSample = home-manager.lib.homeManagerConfiguration {
                inherit pkgs;
                modules = [
                  self.homeModules.default
                  {
                    home = {
                      username = "tester";
                      homeDirectory = "/home/tester";
                      stateVersion = "24.11";
                    };
                    services.infernix.endpoints = {
                      primary = {
                        type = "llama-swap";
                        url = "http://127.0.0.1:8014";
                        healthUrl = "http://127.0.0.1:8014/healthz";
                        models.semantic = {
                          name = "fixture-model";
                          capabilities = ["chat"];
                        };
                      };
                      fallback = {
                        type = "llama-swap";
                        url = "http://127.0.0.1:8015";
                        healthUrl = "http://127.0.0.1:8015/healthz";
                        models.semantic = {
                          name = "fixture-model";
                          capabilities = ["chat"];
                        };
                      };
                    };
                    services.infernix.workloads.semantic = {
                      routing = {
                        endpoint = "primary";
                        model = "semantic";
                        capability = "chat";
                        healthAware = true;
                        timeoutSecs = 42;
                        retry.maxAttempts = 2;
                        fallback = {
                          endpoint = "fallback";
                          model = "semantic";
                        };
                        credentialRef = "opaque-fixture-reference";
                      };
                      execution = {
                        adapter = "fixture-adapter";
                        queues = ["semantic"];
                      };
                      lease = {
                        enabled = true;
                        concurrency = 2;
                        durationSecs = 90;
                        heartbeatSecs = 30;
                        maxAttempts = 3;
                      };
                    };
                  }
                ];
              };
              ponytailHarnesses = [
                "agents"
                "aider"
                "amp"
                "antigravity"
                "claude"
                "cline"
                "claw"
                "codebuddy"
                "codewhale"
                "codex"
                "copilot"
                "copilot-cli"
                "cursor"
                "devin"
                "droid"
                "gemini"
                "hermes"
                "jules"
                "junie"
                "kilo"
                "kiro"
                "kimi"
                "opencode"
                "pi"
                "qoder"
                "swival"
                "trae"
                "trae-cn"
                "vscode"
                "windsurf"
                "zed"
              ];
              ponytailSample = home-manager.lib.homeManagerConfiguration {
                inherit pkgs;
                modules = [
                  self.homeModules.default
                  {
                    home = {
                      username = "tester";
                      homeDirectory = "/home/tester";
                      stateVersion = "24.11";
                    };
                    services.infernix.ponytail = {
                      enable = true;
                      runtimeDir = "/tmp/infernix-ponytail-fixture";
                    };
                  }
                ];
              };
              ponytailActivation = pkgs.writeShellScript "infernix-ponytail-harness-registration" ''
                set -eu
                export HOME="$TMPDIR/ponytail-home"
                rm -rf "$HOME" /tmp/infernix-ponytail-fixture
                mkdir -p "$HOME/.opencode" "$HOME/.codex"
                printf '%s\n' '# existing user guidance' > "$HOME/AGENTS.md"
                printf '%s\n' '{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"keep-me"}]}]}}' > "$HOME/.codex/hooks.json"
                printf '%s\n' '[hooks.state]' > "$HOME/.codex/config.toml"
                printf '%s\n' '{"plugin":["plugins/existing.js","/tmp/infernix-ponytail-fixture/.opencode/plugins/ponytail.mjs"]}' > "$HOME/.opencode/opencode.json"
                ${ponytailSample.config.home.activation.infernixPonytail.data}
                ${ponytailSample.config.home.activation.infernixPonytail.data}
              '';
              openpencilFixturePackage = pkgs.runCommand "openpencil-fixture" {} ''
                mkdir -p "$out/bin" "$out/share/openpencil"
                printf '#!/bin/sh\n' > "$out/bin/openpencil-desktop"
                chmod +x "$out/bin/openpencil-desktop"
                printf '{"version":"fixture","children":[]}\n' > "$out/share/openpencil/default.op"
              '';
              openpencilFixture = {
                lib.integrationManifest = {
                  integration = {
                    packages.prebuiltRuntime = "runtime-prebuilt";
                    executables.desktop = "openpencil-desktop";
                    documentTemplate = "share/openpencil/default.op";
                    harnesses = {
                      claude = {
                        format = "json";
                        configPath = "~/.claude.json";
                        serverKey = "openpencil";
                      };
                      codex = {
                        format = "toml";
                        configPath = "~/.codex/config.toml";
                        serverKey = "openpencil";
                      };
                      hermes = {
                        format = "nix";
                        configPath = "";
                        serverKey = "openpencil";
                      };
                    };
                  };
                };
                packages.${system}.runtime-prebuilt = openpencilFixturePackage;
              };
              openpencilFixtureModules = [
                fleetix.homeModules.mcp
                {_module.args.infernixFleetixLib = fleetix.lib;}
                ./modules/home-manager/harnesses.nix
                ./modules/home-manager/mcp.nix
                ./modules/home-manager/openpencil.nix
              ];
              openpencilSample = home-manager.lib.homeManagerConfiguration {
                inherit pkgs;
                modules =
                  openpencilFixtureModules
                  ++ [
                    {
                      _module.args.infernixOpenPencil = openpencilFixture;
                      home = {
                        username = "tester";
                        homeDirectory = "/home/tester";
                        stateVersion = "24.11";
                      };
                      xdg.enable = true;
                      services.infernix.openpencil = {
                        enable = true;
                        document = "/tmp/infernix-openpencil-fixture/agent.op";
                      };
                      services.infernix.mcp.servers.extra = {
                        command = "/bin/extra-mcp";
                        key = "extra";
                        harnesses = ["claude"];
                      };
                    }
                  ];
              };
              openpencilForceSample = home-manager.lib.homeManagerConfiguration {
                inherit pkgs;
                modules =
                  openpencilFixtureModules
                  ++ [
                    {
                      _module.args.infernixOpenPencil = openpencilFixture;
                      home = {
                        username = "tester";
                        homeDirectory = "/home/tester";
                        stateVersion = "24.11";
                      };
                      xdg.enable = true;
                      services.infernix.openpencil.enable = true;
                      services.infernix.openpencil.document = "/tmp/infernix-openpencil-force/agent.op";
                      services.infernix.harnesses.codex.mode = "force";
                    }
                  ];
              };
              openpencilOffSample = home-manager.lib.homeManagerConfiguration {
                inherit pkgs;
                modules =
                  openpencilFixtureModules
                  ++ [
                    {
                      _module.args.infernixOpenPencil = openpencilFixture;
                      home = {
                        username = "tester";
                        homeDirectory = "/home/tester";
                        stateVersion = "24.11";
                      };
                      xdg.enable = true;
                      services.infernix.openpencil.enable = true;
                      services.infernix.openpencil.document = "/tmp/infernix-openpencil-off/agent.op";
                      services.infernix.harnesses.claude.mode = "off";
                    }
                  ];
              };
              reconcileMcp = sample: ''
                ${pkgs.jq}/bin/jq '.targets |= map(.path |= sub("^/home/tester"; env.HOME))' \
                  ${pkgs.writeText "infernix-mcp-fixture.json" (builtins.toJSON sample.config.fleetix.mcp.manifest)} > "$HOME/mcp-plan.json"
                ${fleetix.packages.${system}.fleetixCrate}/bin/fleetix mcp \
                  --manifest "$HOME/mcp-plan.json" --state "$HOME/.local/state/fleetix/mcp.json" > "$HOME/mcp-report.json"
              '';
              openpencilActivation = pkgs.writeShellScript "infernix-openpencil-activation" ''
                set -eu
                export HOME="$TMPDIR/openpencil-home"
                export XDG_STATE_HOME="$HOME/.local/state"
                rm -rf "$HOME"
                rm -rf /tmp/infernix-openpencil-fixture
                mkdir -p "$HOME/bin" "$HOME/.local/state" "$HOME/.codex"
                printf '#!/bin/sh\n' > "$HOME/bin/claude"
                chmod +x "$HOME/bin/claude"
                cp "$HOME/bin/claude" "$HOME/bin/codex"
                printf '%s\n' '{"keep":true}' > "$HOME/.claude.json"
                printf '%s\n' '[settings]' 'keep = true' > "$HOME/.codex/config.toml"
                printf '%s\n' '[mcp_servers.keep]' 'command = "/bin/keep-mcp"' >> "$HOME/.codex/config.toml"
                export PATH="$HOME/bin:$PATH"
                ${openpencilSample.config.home.activation.infernixOpenPencil.data}
                ${reconcileMcp openpencilSample}
                ${pkgs.jq}/bin/jq -e '.keep == true and .mcpServers.openpencil.command == "${openpencilFixturePackage}/bin/openpencil-desktop" and .mcpServers.extra.command == "/bin/extra-mcp"' "$HOME/.claude.json"
                ${pkgs.jq}/bin/jq -e '.configured | index("claude")' "$HOME/mcp-report.json"
                ${pkgs.jq}/bin/jq -e '.targets | map(.name) | index("hermes") == null' "$HOME/mcp-plan.json"
                grep -Fq 'keep = true' "$HOME/.codex/config.toml"
                grep -Fq '[mcp_servers.keep]' "$HOME/.codex/config.toml"
                grep -Fq '[mcp_servers.openpencil]' "$HOME/.codex/config.toml"
                grep -Fq 'openpencil-desktop' "$HOME/.codex/config.toml"
                ! grep -Fq '[mcpServers.openpencil]' "$HOME/.codex/config.toml"
                test ! -e "$HOME/.codex/config.toml.bak"
                before="$(sha256sum "$HOME/.claude.json")"
                ${openpencilSample.config.home.activation.infernixOpenPencil.data}
                ${reconcileMcp openpencilSample}
                test "$before" = "$(sha256sum "$HOME/.claude.json")"
              '';
              openpencilForceActivation = pkgs.writeShellScript "infernix-openpencil-force-activation" ''
                set -eu
                export HOME="$TMPDIR/openpencil-force-home"
                export XDG_STATE_HOME="$HOME/.local/state"
                rm -rf "$HOME"
                rm -rf /tmp/infernix-openpencil-force
                mkdir -p "$HOME/.local/state"
                export PATH="${pkgs.coreutils}/bin:$HOME/bin"
                ${openpencilForceSample.config.home.activation.infernixOpenPencil.data}
                ${reconcileMcp openpencilForceSample}
                ${pkgs.gnugrep}/bin/grep -Fq 'openpencil-desktop' "$HOME/.codex/config.toml"
                ${pkgs.jq}/bin/jq -e '.configured | index("codex")' "$HOME/mcp-report.json"
              '';
              openpencilOffActivation = pkgs.writeShellScript "infernix-openpencil-off-activation" ''
                set -eu
                export HOME="$TMPDIR/openpencil-off-home"
                export XDG_STATE_HOME="$HOME/.local/state"
                rm -rf "$HOME"
                rm -rf /tmp/infernix-openpencil-off
                mkdir -p "$HOME/bin" "$HOME/.local/state"
                printf '#!/bin/sh\n' > "$HOME/bin/claude"
                chmod +x "$HOME/bin/claude"
                export PATH="$HOME/bin:$PATH"
                ${openpencilOffSample.config.home.activation.infernixOpenPencil.data}
                ${reconcileMcp openpencilOffSample}
                ${pkgs.jq}/bin/jq -e '.configured | index("claude") == null' "$HOME/mcp-report.json"
                test ! -e "$HOME/.claude.json"
              '';
              openpencilMalformedActivation = pkgs.writeShellScript "infernix-openpencil-malformed-activation" ''
                set -eu
                export HOME="$TMPDIR/openpencil-malformed-home"
                export XDG_STATE_HOME="$HOME/.local/state"
                rm -rf "$HOME" /tmp/infernix-openpencil-fixture
                mkdir -p "$HOME/bin" "$HOME/.local/state"
                printf '#!/bin/sh\n' > "$HOME/bin/claude"
                chmod +x "$HOME/bin/claude"
                printf '%s\n' '{' > "$HOME/.claude.json"
                export PATH="$HOME/bin:$PATH"
                ${openpencilSample.config.home.activation.infernixOpenPencil.data}
                if ( ${reconcileMcp openpencilSample} ); then
                  echo "malformed JSON unexpectedly succeeded" >&2
                  exit 1
                fi
                test "$(cat "$HOME/.claude.json")" = "{"
              '';
              modelCatalogSample = {
                models = {
                  qwen3-vl-8b = {
                    host = "atlas";
                    repo = "Qwen/Qwen3-VL-8B-Instruct-GGUF";
                    file = "Qwen3VL-8B-Instruct-Q8_0.gguf";
                    ctxSize = 4096;
                    ttl = 300;
                    aliases = ["qwen3-vl" "vlm"];
                    capabilities = ["chat"];
                    extraFiles = [
                      {
                        repo = "Qwen/Qwen3-VL-8B-Instruct-GGUF";
                        file = "mmproj.gguf";
                      }
                    ];
                    extraArgs = [
                      "--mmproj {modelsDir}/mmproj.gguf"
                      "--jinja"
                    ];
                  };
                };
                homeManager.endpoints.atlas-lb.models.vlm.model = "qwen3-vl-8b";
                probes.atlas.chat = [
                  {
                    name = "qwen3-vl-8b";
                    model = "qwen3-vl-8b";
                    maxTokens = 10;
                  }
                ];
              };
              modelCatalogLib = self.lib.modelCatalog;
              renderedLlamaSwapModels = modelCatalogLib.mkLlamaSwapModels {
                catalog = modelCatalogSample;
                host = "atlas";
                modelsDir = "/models";
              };
              renderedFleetModels = modelCatalogLib.mkFleetModels {
                catalog = modelCatalogSample;
                host = "atlas";
              };
              renderedHmModels = modelCatalogLib.mkHmEndpointModels {
                catalog = modelCatalogSample;
                endpoint = "atlas-lb";
              };
              nvidiaGpuOverrides = (import ./lib/gpu.nix {inherit (nixpkgs) lib;}).systemdGpuOverrides {
                vendor = "nvidia";
                visibleDevices = ["0"];
              };
              colibriStubPackage =
                (pkgs.runCommand "colibri-stub" {} ''
                  mkdir -p "$out/bin"
                  printf '#!/bin/sh\nexit 0\n' > "$out/bin/coli"
                  chmod +x "$out/bin/coli"
                '')
                // {
                  passthru = {
                    colibriBackend = "hip";
                    colibriGpuArch = "gfx1100";
                  };
                };
              colibriSample = nixpkgs.lib.nixosSystem {
                inherit system;
                modules = [
                  self.nixosModules.default
                  {
                    system.stateVersion = "24.11";
                    services.infernix.fleet = {
                      localNodeName = "fixture";
                      nodes.fixture.healthUnits = ["llama-swap.service"];
                    };
                    services.infernix.colibri = {
                      package = colibriStubPackage;
                      openFirewallInterfaces = ["wg-home"];
                      profiles.fixture-qwen36 = {
                        enable = true;
                        port = 20213;
                        modelDir = "/data/models/colibri/fixture";
                        stagingDir = "/data/models/colibri/.staging-fixture";
                        modelId = "fixture-qwen36-colibri";
                        engine = "qwen36";
                        backend = "hip";
                        gpuDevices = "0";
                        expertGb = 20;
                        expertSlotsPerLayer = 256;
                        releaseHost = true;
                        strictResidency = true;
                        ctxSize = 8192;
                        ngen = 1024;
                        apiKeyFile = "/run/keys/fixture-colibri";
                        admissionMarker = "/var/lib/infernix-colibri-fixture-qwen36/admission-approved";
                        weightsRepo = "Fixture/qwen36-colibri";
                        weightsRev = "aaaabbbbccccddddeeeeffff0000111122223333";
                        weightsFiles = [
                          {
                            name = "model-00000.safetensors";
                            sizeBytes = 8;
                          }
                          {name = "tokenizer.json";}
                        ];
                        weightsTotalBytes = 16;
                      };
                    };
                  }
                ];
              };
              colibriOwnAssertions = colibriSample.config.services.infernix.colibri.evalChecks;
              # Negative samples: each varies exactly one thing from the green
              # sample; the module must record a failing assertion, never serve.
              colibriBadEngine = nixpkgs.lib.nixosSystem {
                inherit system;
                modules = [
                  self.nixosModules.default
                  {
                    system.stateVersion = "24.11";
                    services.infernix.fleet = {
                      localNodeName = "fixture";
                      nodes.fixture.healthUnits = ["llama-swap.service"];
                    };
                    services.infernix.colibri = {
                      package = colibriStubPackage;
                      profiles.bad-glm =
                        colibriSample.config.services.infernix.colibri.profiles.fixture-qwen36
                        // {
                          engine = "glm";
                        };
                    };
                  }
                ];
              };
              colibriBadPackage = nixpkgs.lib.nixosSystem {
                inherit system;
                modules = [
                  self.nixosModules.default
                  {
                    system.stateVersion = "24.11";
                    services.infernix.fleet = {
                      localNodeName = "fixture";
                      nodes.fixture.healthUnits = ["llama-swap.service"];
                    };
                    services.infernix.colibri = {
                      package =
                        colibriStubPackage
                        // {
                          passthru = {
                            colibriBackend = "cpu";
                            colibriGpuArch = null;
                          };
                        };
                      profiles.bad-pkg = colibriSample.config.services.infernix.colibri.profiles.fixture-qwen36;
                    };
                  }
                ];
              };
              colibriBadHealth = nixpkgs.lib.nixosSystem {
                inherit system;
                modules = [
                  self.nixosModules.default
                  {
                    system.stateVersion = "24.11";
                    services.infernix.fleet.localNodeName = "fixture";
                    services.infernix.colibri = {
                      package = colibriStubPackage;
                      profiles.bad-health = colibriSample.config.services.infernix.colibri.profiles.fixture-qwen36;
                    };
                  }
                ];
              };
              colibriBadStrict = nixpkgs.lib.nixosSystem {
                inherit system;
                modules = [
                  self.nixosModules.default
                  {
                    system.stateVersion = "24.11";
                    services.infernix.fleet = {
                      localNodeName = "fixture";
                      nodes.fixture.healthUnits = ["llama-swap.service"];
                    };
                    services.infernix.colibri = {
                      package = colibriStubPackage;
                      profiles.bad-strict =
                        colibriSample.config.services.infernix.colibri.profiles.fixture-qwen36
                        // {
                          strictResidency = false;
                        };
                    };
                  }
                ];
              };
              colibriBadAssertions = cfg: cfg.config.services.infernix.colibri.evalChecks;
            in {
              optional-engine-dependencies = assert !(self.inputs ? colibri);
              assert !(self.packages.${system} ? colibri-hip) && !(self.packages.${system} ? colibri-cuda);
              assert builtins.all (node: (node.locked.repo or "") != "colibri") (builtins.attrValues (builtins.fromJSON (builtins.readFile ./flake.lock)).nodes);
                pkgs.runCommand "infernix-optional-engine-dependencies" {} ''touch "$out"'';

              nvidia-gpu-systemd-overrides = pkgs.runCommand "infernix-nvidia-gpu-systemd-overrides-check" {} ''
                test "${nvidiaGpuOverrides.ProcSubset.content}" = all
                test "${nvidiaGpuOverrides.LimitMEMLOCK}" = infinity
                test "${nvidiaGpuOverrides.DevicePolicy.content}" = auto
                test "${builtins.elemAt nvidiaGpuOverrides.Environment 0}" = CUDA_VISIBLE_DEVICES=0
                touch "$out"
              '';

              pink-raven-workload = pkgs.runCommand "infernix-pink-raven-workload-check" {} ''
                test "${pinkRavenWorkloadSample.config.services.pink-raven.embeddingBackend}" = "http"
                test "${pinkRavenWorkloadSample.config.services.pink-raven.embeddingModel}" = "qwen3-embedding-8b"
                test "${pinkRavenWorkloadSample.config.services.pink-raven.captionModel}" = "qwen3-vl-8b"
                test "${pinkRavenWorkloadSample.config.services.pink-raven.settings.PINK_RAVEN_EMBEDDING_TIMEOUT_MS}" = "180000"
                touch "$out"
              '';

              model-lock = pkgs.runCommand "infernix-model-lock-check" {nativeBuildInputs = [pkgs.python3 pkgs.systemd];} ''
                mkdir -p tests lib
                cp ${./tests/model_lock_test.py} tests/model_lock_test.py
                cp ${./lib/model-lock.py} lib/model-lock.py
                python3 -m unittest discover -s tests -p '*_test.py'
                ${nixpkgs.lib.concatMapStringsSep "\n" (fixture: ''
                    root="$TMPDIR/${builtins.hashString "sha256" fixture.lockPath}"
                    mkdir -p "$root"
                    printf '%s\n' ${nixpkgs.lib.escapeShellArgs fixture.rules} | systemd-tmpfiles --create --root="$root" -
                    test -f "$root${fixture.lockPath}"
                    inode="$(stat -c %i "$root${fixture.lockPath}")"
                    python3 lib/model-lock.py --shared "$root${fixture.lockPath}" -- true
                    printf '%s\n' ${nixpkgs.lib.escapeShellArgs fixture.rules} | systemd-tmpfiles --create --root="$root" -
                    test "$(stat -c %i "$root${fixture.lockPath}")" = "$inode"
                  '')
                  modelLockParentFixtures}
                touch "$out"
              '';

              colibri = pkgs.runCommand "infernix-colibri-check" {nativeBuildInputs = [pkgs.python3];} ''
                case ${nixpkgs.lib.escapeShellArg (toString colibriSample.config.systemd.services."infernix-colibri-fixture-qwen36".serviceConfig.ExecStart)} in
                  *model-lock.py*--shared*) ;;
                  *) echo "serve unit must hold a shared model lock" >&2; exit 1 ;;
                esac
                case ${nixpkgs.lib.escapeShellArg (toString colibriSample.config.systemd.services."infernix-colibri-fetch-fixture-qwen36".serviceConfig.ExecStart)} in
                  *model-lock.py*--exclusive*) ;;
                  *) echo "fetch unit must hold an exclusive model lock" >&2; exit 1 ;;
                esac
                test "${nixpkgs.lib.boolToString (builtins.all (c: c.ok) colibriOwnAssertions)}" = "true"
                # wantedBy=[] does not stop switch-start: the admission marker
                # condition is the real manual-start gate, ANDed with weights.
                for cond in ${nixpkgs.lib.escapeShellArgs (nixpkgs.lib.toList colibriSample.config.systemd.services."infernix-colibri-fixture-qwen36".unitConfig.ConditionPathExists)}; do
                  case "$cond" in
                    */ready.json|*/admission-approved) ;;
                    *) echo "unexpected start condition: $cond" >&2; exit 1 ;;
                  esac
                done
                test "${colibriSample.config.systemd.services."infernix-colibri-fixture-qwen36".serviceConfig.Type}" = "exec"
                python3 ${./tests/colibri_launcher.py} ${nixpkgs.lib.escapeShellArg (toString colibriSample.config.systemd.services."infernix-colibri-fixture-qwen36".serviceConfig.ExecStart)}
                case ${nixpkgs.lib.escapeShellArg (toString colibriSample.config.systemd.services."infernix-colibri-fixture-qwen36".serviceConfig.LoadCredential)} in
                  *coli-api-key:/run/keys/fixture-colibri*) ;;
                  *) echo "serve unit must load the key as a credential" >&2; exit 1 ;;
                esac
                test "${colibriSample.config.systemd.services."infernix-colibri-fixture-qwen36".environment.COLI_CUDA}" = "1"
                test "${colibriSample.config.systemd.services."infernix-colibri-fixture-qwen36".environment.CUDA_RELEASE_HOST}" = "1"
                test "${colibriSample.config.systemd.services."infernix-colibri-fixture-qwen36".environment.COLI_GPUS}" = "0"
                test "${colibriSample.config.systemd.services."infernix-colibri-fixture-qwen36".environment.CUDA_EXPERT_GB}" = "20"
                test "${colibriSample.config.systemd.services."infernix-colibri-fixture-qwen36".environment.COLI_STRICT_RESIDENCY}" = "1"
                test "${toString colibriSample.config.systemd.services."infernix-colibri-fixture-qwen36".serviceConfig.MemorySwapMax}" = "0"
                test "${colibriSample.config.systemd.services."infernix-colibri-fetch-fixture-qwen36".serviceConfig.Type}" = "oneshot"
                test "${nixpkgs.lib.boolToString (builtins.elem "infernix-colibri-fixture-qwen36.service" colibriSample.config.services.infernix.fleet.nodes.fixture.units)}" = "true"
                # llama-swap keeps draining next to Colibri only where it is enabled;
                # nodectl must not try to stop a missing unit.
                test "${nixpkgs.lib.boolToString (builtins.elem "llama-swap.service" colibriSample.config.services.infernix.fleet.nodes.fixture.units)}" = "false"
                test "${nixpkgs.lib.boolToString (builtins.elem "llama-swap.service" (colibriSample.extendModules {modules = [{services.infernix.llama-swap.enable = true;}];}).config.services.infernix.fleet.nodes.fixture.units)}" = "true"
                test "${nixpkgs.lib.boolToString (builtins.elem 20213 colibriSample.config.networking.firewall.interfaces."wg-home".allowedTCPPorts)}" = "true"
                # Rejections: GLM engine on a gpu backend, package/profile
                # backend mismatch, unpinned healthUnits, and a gpu backend
                # without strictResidency must each record a failing module
                # assertion instead of serving.
                test "${nixpkgs.lib.boolToString (builtins.all (c: c.ok) (colibriBadAssertions colibriBadEngine))}" = "false"
                test "${nixpkgs.lib.boolToString (builtins.all (c: c.ok) (colibriBadAssertions colibriBadPackage))}" = "false"
                test "${nixpkgs.lib.boolToString (builtins.all (c: c.ok) (colibriBadAssertions colibriBadHealth))}" = "false"
                test "${nixpkgs.lib.boolToString (builtins.all (c: c.ok) (colibriBadAssertions colibriBadStrict))}" = "false"
                touch "$out"
              '';

              # The router must refuse what it cannot serve instead of answering from
              # another vendor. Rejections happen before any upstream call or key lookup.
              cloud-router = assert cloudRouterSample.config.services.infernix.fleet.nodes.atlas.address == "192.0.2.88";
              assert cloudRouterSample.config.services.infernix.loadBalancer.backends.atlas.baseUrl == "http://192.0.2.88:8013";
              assert fleetLegacyLanIpSample.config.services.infernix.loadBalancer.backends.atlas.baseUrl == "http://192.0.2.88:8013";
                pkgs.runCommand "infernix-cloud-router-check" {nativeBuildInputs = [pkgs.curl];} ''
                  ${cloudRouterSample.config.systemd.services.infernix-cloud-router.serviceConfig.ExecStart} &
                  for _ in $(seq 50); do curl -fsS http://127.0.0.1:2099/health >/dev/null 2>&1 && break; sleep 0.2; done
                  code() { curl -s -o /dev/null -w '%{http_code}' -H 'Content-Type: application/json' -d "$2" "http://127.0.0.1:2099$1"; }
                  test "$(code /v1/chat/completions '{"model":"claude-sonnet-5-5"}')" = 400
                  test "$(code /v1/messages '{"model":"deepseek-v4-flash"}')" = 400
                  # A routed model passes routing and stops only at its missing key.
                  test "$(code /v1/chat/completions '{"model":"deepseek-v4-flash"}')" = 500
                  kill %1
                  touch "$out"
                '';

              visual-rubric-home = pkgs.runCommand "infernix-visual-rubric-home-check" {} ''
                grep -Fq 'mode = "direct"' ${visualRubricDirectConfig}
                grep -Fq 'backend = "${visualRubricDirectSample.config.services.infernix.acp.resolvedProviders.codex.command}"' ${visualRubricDirectConfig}
                grep -Fq 'model = "gpt-5.5"' ${visualRubricDirectConfig}
                grep -Fq 'effort = "medium"' ${visualRubricDirectConfig}
                ! grep -Fq '[vision]' ${visualRubricDirectConfig}
                test "${visualRubricDirectPackage}" = "${visual-rubric.packages.${system}."codex-acp"}"
                test "${visualRubricDirectOpencodePackage}" = "${visual-rubric.packages.${system}."codex-acp"}"

                grep -Fq 'mode = "pipeline"' ${visualRubricPipelineConfig}
                grep -Fq 'backend = "opencode"' ${visualRubricPipelineConfig}
                grep -Fq 'args = [' ${visualRubricPipelineConfig}
                grep -Fq 'url = "http://127.0.0.1:8013"' ${visualRubricPipelineConfig}
                grep -Fq 'model = "qwen3-vl-8b"' ${visualRubricPipelineConfig}
                test "${visualRubricPipelinePackage}" = "${visual-rubric.packages.${system}.default}"
                touch "$out"
              '';

              ponytail-harness-registration = let
                version = nixpkgs.lib.head (nixpkgs.lib.splitString "-" self.packages.${system}.ponytail.version);
              in
                pkgs.runCommand "infernix-ponytail-harness-registration-check" {} ''
                  ${ponytailActivation}
                  expected='${builtins.toJSON ponytailHarnesses}'
                  actual='${builtins.toJSON ponytailSample.config.services.infernix.ponytail.registeredHarnesses}'
                  test "$actual" = "$expected"
                  test "${ponytailSample.config.services.infernix.ponytail.adapterStatus.codex.mode}" = native
                  test "${ponytailSample.config.services.infernix.ponytail.adapterStatus.cursor.scope}" = project-only
                  test -f "$TMPDIR/ponytail-home/AGENTS.md"
                  test "$(grep -Fc '<!-- infernix-ponytail: begin -->' "$TMPDIR/ponytail-home/AGENTS.md")" -eq 1
                  test "$(grep -Fc '# existing user guidance' "$TMPDIR/ponytail-home/AGENTS.md")" -eq 1
                  ${pkgs.jq}/bin/jq -e '.hooks.SessionStart | length == 2' "$TMPDIR/ponytail-home/.codex/hooks.json"
                  ${pkgs.jq}/bin/jq -e '.hooks.UserPromptSubmit | length == 1' "$TMPDIR/ponytail-home/.codex/hooks.json"
                  ${pkgs.jq}/bin/jq -e '.hooks.SessionStart[1].hooks[0].command | startswith("PLUGIN_DATA=")' "$TMPDIR/ponytail-home/.codex/hooks.json"
                  ${pkgs.jq}/bin/jq -e '.hooks.UserPromptSubmit[0].hooks[0].command | startswith("PLUGIN_DATA=")' "$TMPDIR/ponytail-home/.codex/hooks.json"
                  test "$(grep -Fc 'hooks.json:session_start:1:0' "$TMPDIR/ponytail-home/.codex/config.toml")" -eq 1
                  test "$(grep -Fc 'hooks.json:user_prompt_submit:0:0' "$TMPDIR/ponytail-home/.codex/config.toml")" -eq 1
                  test "$(grep -Ec 'trusted_hash = \"sha256:[0-9a-f]{64}\"' "$TMPDIR/ponytail-home/.codex/config.toml")" -eq 2
                  ${pkgs.jq}/bin/jq -e '.hooks.SubagentStart == null' "$TMPDIR/ponytail-home/.codex/hooks.json"
                  ${pkgs.jq}/bin/jq -e '.hooks.SubagentStart | length == 1' "$TMPDIR/ponytail-home/.claude/settings.json"
                  ${pkgs.jq}/bin/jq -e '.plugin == ["plugins/existing.js"]' "$TMPDIR/ponytail-home/.opencode/opencode.json"
                  plugin_dir="$TMPDIR/ponytail-home/.config/opencode/plugins/ponytail"
                  ${pkgs.jq}/bin/jq -e '.main == "./index.js" and .type == "module"' "$plugin_dir/package.json"
                  test "$(ls -A "$plugin_dir" | sort | tr '\n' ' ')" = "index.js package.json "
                  grep -Fq "id: 'ponytail'" "$plugin_dir/index.js"
                  grep -Fq "ctx.session.hook('context'" "$plugin_dir/index.js"
                  grep -Fq "hooks/'" "$plugin_dir/index.js"
                  ${pkgs.nodejs}/bin/node --check --input-type=module < "$plugin_dir/index.js"
                  XDG_CONFIG_HOME="$TMPDIR/ponytail-home/.config" ${pkgs.nodejs}/bin/node --input-type=module -e '
                    const plugin = (await import(process.argv[1])).default;
                    let hook;
                    await plugin.setup({ command: { transform: async () => {} }, session: { hook: async (n, cb) => { if (n === "context") hook = cb; } } });
                    const ev = { system: [] };
                    hook(ev);
                    if (ev.system.length !== 1 || ev.system[0].type !== "text" || !ev.system[0].text.includes("Ponytail")) throw new Error("context hook did not inject");
                    const fs = await import("node:fs");
                    fs.writeFileSync(process.env.XDG_CONFIG_HOME + "/opencode/.ponytail-active", "off");
                    const off = { system: [] };
                    hook(off);
                    if (off.system.length !== 0) throw new Error("off mode injected");
                  ' "$plugin_dir/index.js"
                  printf x > "$plugin_dir/user-file"
                  if (export HOME="$TMPDIR/ponytail-home"; ${ponytailSample.config.home.activation.infernixPonytail.data}) 2>/dev/null; then echo "activation overwrote unmanaged dir" >&2; exit 1; fi
                  test -f "$plugin_dir/user-file"
                  rm "$plugin_dir/user-file"
                  mv "$plugin_dir" "$plugin_dir.user" && ln -s "$plugin_dir.user" "$plugin_dir"
                  if (export HOME="$TMPDIR/ponytail-home"; ${ponytailSample.config.home.activation.infernixPonytail.data}) 2>/dev/null; then echo "activation wrote through a symlinked plugin dir" >&2; exit 1; fi
                  rm "$plugin_dir" && mv "$plugin_dir.user" "$plugin_dir"
                  managed_cfg="$TMPDIR/ponytail-managed-opencode.json"
                  printf '{}\n' > "$managed_cfg" && chmod 444 "$managed_cfg"
                  oc_cfg="$TMPDIR/ponytail-home/.config/opencode/opencode.json"
                  rm -f "$oc_cfg" && ln -s "$managed_cfg" "$oc_cfg"
                  (export HOME="$TMPDIR/ponytail-home"; ${ponytailSample.config.home.activation.infernixPonytail.data})
                  test -L "$oc_cfg"
                  test "$(readlink "$oc_cfg")" = "$managed_cfg"
                  rm "$oc_cfg"
                  ${pkgs.nodejs}/bin/node --check /tmp/infernix-ponytail-fixture/hooks/ponytail-activate.js
                  ${pkgs.nodejs}/bin/node --check /tmp/infernix-ponytail-fixture/hooks/ponytail-mode-tracker.js
                  ${pkgs.nodejs}/bin/node --check /tmp/infernix-ponytail-fixture/.opencode/plugins/ponytail.mjs
                  ${pkgs.nodejs}/bin/node --check /tmp/infernix-ponytail-fixture/pi-extension/index.js
                  test -L "$TMPDIR/ponytail-home/.pi/agent/extensions/ponytail"
                  test -L "$TMPDIR/ponytail-home/.gemini/extensions/ponytail"
                  test -L "$TMPDIR/ponytail-home/.openclaw/skills/ponytail"
                  test -L "$TMPDIR/ponytail-home/.codex/plugins/ponytail"
                  test -L "$TMPDIR/ponytail-home/.codex/plugins/cache/ponytail/ponytail/local"
                  test -d "$TMPDIR/ponytail-home/.codex/plugins/cache/ponytail/ponytail/${version}"
                  test -f "$TMPDIR/ponytail-home/.codex/plugins/cache/ponytail/ponytail/${version}/.codex-plugin/plugin.json"
                  test -f "$TMPDIR/ponytail-home/.codex/plugins/ponytail/.codex-plugin/plugin.json"
                  test -f "$TMPDIR/ponytail-home/.codex/plugins/ponytail/skills/ponytail/SKILL.md"
                  test -f "$TMPDIR/ponytail-home/.codex/plugins/ponytail/hooks/claude-codex-hooks.json"
                  grep -Fq '[plugins."ponytail@ponytail"]' "$TMPDIR/ponytail-home/.codex/config.toml"
                  grep -Fq 'enabled = true' "$TMPDIR/ponytail-home/.codex/config.toml"
                  grep -Fq '[features]' "$TMPDIR/ponytail-home/.codex/config.toml"
                  grep -Fq 'plugins = true' "$TMPDIR/ponytail-home/.codex/config.toml"
                  grep -Fq '[marketplaces.ponytail]' "$TMPDIR/ponytail-home/.codex/config.toml"
                  grep -Fq 'source_type = "local"' "$TMPDIR/ponytail-home/.codex/config.toml"
                  grep -Fq 'source = "/tmp/infernix-ponytail-fixture"' "$TMPDIR/ponytail-home/.codex/config.toml"
                  touch "$out"
                '';

              openpencil-mcp = pkgs.runCommand "infernix-openpencil-mcp-check" {} ''
                test "${openpencilSample.config.services.infernix.mcp.resolvedServers.openpencil.command}" = "${openpencilFixturePackage}/bin/openpencil-desktop"
                test "${builtins.elemAt openpencilSample.config.services.infernix.mcp.resolvedServers.openpencil.args 0}" = "--mcp"
                ${openpencilActivation}
                ${openpencilForceActivation}
                ${openpencilOffActivation}
                ${openpencilMalformedActivation}
                touch "$out"
              '';

              mcp-adapters = assert import ./tests/mcp.nix {
                inherit pkgs fleetix;
                homeManager = home-manager;
              };
                pkgs.runCommand "infernix-mcp-adapters" {} ''touch $out'';

              skill-telemetry = assert import ./tests/skill-telemetry.nix {
                inherit pkgs;
                homeManager = home-manager;
              };
                pkgs.runCommand "infernix-skill-telemetry-check" {} ''touch "$out"'';

              model-fetch = import ./tests/model-fetch {
                inherit pkgs nixpkgs;
                nixosModule = self.nixosModules.default;
              };

              runtime-modules = import ./tests/runtime-modules.nix {
                inherit pkgs nixpkgs self;
                nixosModule = self.nixosModules.default;
              };

              workload-fabric-postgres = import ./tests/workload-fabric-postgres.nix {
                inherit pkgs nixpkgs;
                nixosModule = self.nixosModules.default;
              };

              rhubarb-lip-sync-eval = let
                pkg = self.packages.${system}.rhubarb-lip-sync;
              in
                assert pkg.pname == "rhubarb-lip-sync";
                assert pkg.version == "1.14.0";
                assert pkg.meta.mainProgram == "rhubarb";
                assert builtins.isString pkg.drvPath;
                  pkgs.runCommand "infernix-rhubarb-lip-sync-eval-check" {} ''
                    touch "$out"
                  '';

              harness-agents = assert import ./tests/agents.nix {
                inherit pkgs;
                homeManager = home-manager;
              };
                pkgs.runCommand "infernix-harness-agents" {} ''touch $out'';

              codex-acp-closure = let
                closure = pkgs.closureInfo {
                  rootPaths = [self.packages.${system}.codex-acp];
                };
              in
                pkgs.runCommand "infernix-codex-acp-closure-check" {} ''
                  package=${self.packages.${system}.codex-acp}
                  test -x "$package/bin/codex-acp"
                  test -f "$package/libexec/codex-acp/index.js"
                  test ! -e "$package/lib/node_modules"
                  test "$(find "$package" -type f | wc -l)" -eq 2
                  test "$(grep -Fxc '${pkgs.codex}' ${closure}/store-paths)" -eq 1
                  touch "$out"
                '';

              claude-code-routing = pkgs.runCommand "infernix-claude-code-routing-check" {} ''
                providers=$(${pkgs.jq}/bin/jq -c '.Providers' ${claudeCodeSample.config.xdg.configFile."claude-code-router/config.json".source})
                opencode='${builtins.toJSON opencodeModelSample.config.programs.opencode.settings.provider}'
                printf '%s' "$providers" | ${pkgs.jq}/bin/jq -e 'map(.name) | sort == ["codex","deepseek","gmi","opencode","opencode-go","xiaomi"]'
                printf '%s' "$providers" | ${pkgs.jq}/bin/jq -e '.[] | select(.name == "codex") | .api_base_url == "http://127.0.0.1:3967/v1/chat/completions"'
                printf '%s' "$providers" | ${pkgs.jq}/bin/jq -e '.[] | select(.name == "deepseek") | .api_key == "$DEEPSEEK_API_KEY"'
                printf '%s' "$providers" | ${pkgs.jq}/bin/jq -e '.[] | select(.name == "codex") | .api_key == "$INFERNIX_CODEX_PROVIDER_TOKEN"'
                ${pkgs.jq}/bin/jq -e '.APIKEY == "$INFERNIX_CODEX_PROVIDER_TOKEN"' ${claudeCodeSample.config.xdg.configFile."claude-code-router/config.json".source}
                test "${toString claudeCodeSample.config.systemd.user.services.infernix-codex-provider.Service.EnvironmentFile}" = "${toString claudeCodeSample.config.systemd.user.services.claude-code-router.Service.EnvironmentFile}"
                printf '%s' "$opencode" | ${pkgs.jq}/bin/jq -e 'keys | sort == ["codex","deepseek","gmi","opencode","opencode-go","xiaomi"]'
                test "${claudeCodeSample.config.home.sessionVariables.ANTHROPIC_BASE_URL}" = "http://127.0.0.1:3456"
                test "${builtins.elemAt claudeCodeSample.config.systemd.user.services.infernix-codex-provider.Service.ExecStart 0}" = "${self.packages.${system}.codex-provider}/bin/infernix-codex-provider"
                test "${builtins.elemAt claudeCodeSample.config.systemd.user.services.claude-code-router.Service.ExecStart 0}" = "${pkgs.claude-code-router}/bin/ccr start"
                touch "$out"
              '';

              headroom = assert import ./tests/headroom.nix {
                inherit pkgs fleetix;
                homeManager = home-manager;
              };
                pkgs.runCommand "infernix-headroom-check" {} "touch $out";

              headroom-runtime =
                pkgs.runCommand "infernix-headroom-runtime" {
                  TIKTOKEN_CACHE_DIR = self.packages.${system}.headroom.tokenizerCache;
                } ''
                  ${self.packages.${system}.headroom.pythonInterpreter} ${./tests/headroom-runtime.py} ${nixpkgs.lib.getExe self.packages.${system}.headroom}
                  touch "$out"
                '';

              codex-provider-closure = pkgs.runCommand "infernix-codex-provider-closure-check" {} ''
                package=${self.packages.${system}.codex-provider}
                test -x "$package/bin/infernix-codex-provider"
                test -f "$package/libexec/infernix-codex-provider/server.mjs"
                grep -Fq 'const args = ["exec"' "$package/libexec/infernix-codex-provider/server.mjs"
                ! grep -Eiq 'mcp|acp' "$package/libexec/infernix-codex-provider/server.mjs"
                touch "$out"
              '';

              workload-fabric = pkgs.runCommand "infernix-workload-fabric-check" {} ''
                ${assert animationWorkerCheck; ""}
                test "${workloadFabricSample.config.services.infernix.workloadFabric.workerId}" = "atlas"
                case ${pkgs.lib.escapeShellArg (toString workloadFabricSample.config.systemd.services.infernix-workerd.serviceConfig.ExecStart)} in
                  *"/bin/infernix-workerd --config"*" worker") ;;
                  *) echo "workerd service does not run the worker command" >&2; exit 1 ;;
                esac
                requires='${builtins.toJSON workloadFabricSample.config.systemd.services.infernix-workerd.requires}'
                printf '%s' "$requires" | ${pkgs.jq}/bin/jq -e 'index("infernix-workload-migrate.service")'
                queues='${builtins.toJSON workloadFabricSample.config.services.infernix.workloadFabric.adapters.fixture.queues}'
                printf '%s' "$queues" | ${pkgs.jq}/bin/jq -e '.[0] == "code" and .[1] == "semantic"'
                grep -Fq 'timeout_secs = 42' "${workloadFabricSample.config.services.infernix.workloadFabric.configFile}"
                grep -Fq 'heartbeat_secs = 30' "${workloadFabricSample.config.services.infernix.workloadFabric.configFile}"
                grep -Fq 'health_url = "http://127.0.0.1:8014/healthz"' "${workloadFabricSample.config.services.infernix.workloadFabric.configFile}"
                grep -Fq 'fixture-rocm' "${workloadFabricSample.config.services.infernix.workloadFabric.configFile}"
                grep -Fq 'artifacts = true' "${workloadFabricSample.config.services.infernix.workloadFabric.configFile}"
                grep -Fq '[worker.admission]' "${workloadFabricSample.config.services.infernix.workloadFabric.configFile}"
                grep -Fq 'command = ["/bin/canix", "host", "gpu-admission", "check", "--device", "murph-a770"]' "${workloadFabricSample.config.services.infernix.workloadFabric.configFile}"
                grep -Fq 'recheck_secs = 20' "${workloadFabricSample.config.services.infernix.workloadFabric.configFile}"
                grep -Fq 'timeout_secs = 3' "${workloadFabricSample.config.services.infernix.workloadFabric.configFile}"
                grep -Fq 'preempt = true' "${workloadFabricSample.config.services.infernix.workloadFabric.configFile}"
                grep -Fq 'hub_url = "http://127.0.0.1:8014"' "${workloadFabricSample.config.services.infernix.workloadFabric.configFile}"
                grep -Fq 'delivery_mode = "pack_output"' "${workloadFabricSample.config.services.infernix.workloadFabric.configFile}"
                grep -Fq 'delivery_pack = "vagrant"' "${workloadFabricSample.config.services.infernix.workloadFabric.configFile}"
                grep -Fq 'preempt_requeue = false' "${workloadFabricSample.config.services.infernix.workloadFabric.configFile}"
                grep -Fq 'hub_token_file_env = "INFERNIX_ADAPTER_TOKEN_FILE_VAGRANT_IMAGE"' "${workloadFabricSample.config.services.infernix.workloadFabric.configFile}"
                sample_worker='${builtins.toJSON workloadFabricSample.config.systemd.services.infernix-workerd.serviceConfig}'
                printf '%s' "$sample_worker" | ${pkgs.jq}/bin/jq -e '
                  .LoadCredential | index("infernix-adapter-token-vagrant-image:/run/keys/vagrant-worker-token")
                '
                printf '%s' "$sample_worker" | ${pkgs.jq}/bin/jq -e '
                  .Environment | index("INFERNIX_ADAPTER_TOKEN_FILE_VAGRANT_IMAGE=/run/credentials/infernix-workerd.service/infernix-adapter-token-vagrant-image")
                '
                printf '%s' "$sample_worker" | ${pkgs.jq}/bin/jq -e '
                  .Environment | index("INFERNIX_IMAGE_RUNNER_SOCKET=/run/infernix-image-runner/runner.sock")
                '
                printf '%s' "$sample_worker" | ${pkgs.jq}/bin/jq -e '.MemorySwapMax == "0"'
                sample_runner='${builtins.toJSON workloadFabricSample.config.systemd.services.infernix-image-runner.serviceConfig}'
                printf '%s' "$sample_runner" | ${pkgs.jq}/bin/jq -e '
                  .User == "infernix-image-runner"
                  and .UMask == "0007"
                  and .Delegate == "memory pids"
                  and .DelegateSubgroup == "runner"
                  and .MemorySwapMax == "0"
                  and (.LoadCredential // [] | length == 0)
                  and (.EnvironmentFile // [] | length == 0)
                '
                ! grep -Eiq 'opaque-fixture-reference|prompt|source' "${workloadFabricSample.config.services.infernix.workloadFabric.configFile}"
                touch "$out"
              '';

              gpu-gate = pkgs.runCommand "infernix-gpu-gate-check" {} ''
                tmpfiles='${builtins.toJSON gpuGateSample.config.systemd.tmpfiles.rules}'
                printf '%s' "$tmpfiles" | ${pkgs.jq}/bin/jq -e '
                  map(select(. == "f /run/infernix/gpu/atlas-7900xtx.lock 0660 root render -")) | length == 1
                '

                users='${builtins.toJSON gpuGateSample.config.users.users.infernix-worker}'
                printf '%s' "$users" | ${pkgs.jq}/bin/jq -e '.extraGroups == ["render", "video"]'
                printf '%s' "$users" | ${pkgs.jq}/bin/jq -e '.isSystemUser == true'

                model_cmd=${nixpkgs.lib.escapeShellArg gpuGateSample.config.services.llama-swap.settings.models.test-model.cmd}
                case "$model_cmd" in
                  *flock*--shared*/run/infernix/gpu/atlas-7900xtx.lock*) ;;
                  *) echo "llama-swap model command must take the shared device gate: $model_cmd" >&2; exit 1 ;;
                esac
                ungated_cmd=${nixpkgs.lib.escapeShellArg llamaSwapExtraFilesSample.config.services.llama-swap.settings.models.test-model.cmd}
                case "$ungated_cmd" in
                  *infernix/gpu*) echo "the gate must default off: $ungated_cmd" >&2; exit 1 ;;
                esac

                comfy=${nixpkgs.lib.escapeShellArg (toString gpuGateSample.config.systemd.services.comfyui.serviceConfig.ExecStart)}
                case "$comfy" in
                  *flock*--shared*/run/infernix/gpu/atlas-7900xtx.lock*) ;;
                  *) echo "ComfyUI ExecStart must take the shared device gate" >&2; exit 1 ;;
                esac

                worker='${builtins.toJSON gpuGateSample.config.systemd.services.infernix-workerd.serviceConfig}'
                printf '%s' "$worker" | ${pkgs.jq}/bin/jq -e '.User == "infernix-worker"'
                printf '%s' "$worker" | ${pkgs.jq}/bin/jq -e '.Group == "infernix-worker"'
                printf '%s' "$worker" | ${pkgs.jq}/bin/jq -e '.MemoryMax == "8G"'
                printf '%s' "$worker" | ${pkgs.jq}/bin/jq -e '.CPUQuota == "200%"'
                printf '%s' "$worker" | ${pkgs.jq}/bin/jq -e '.TasksMax == 64'
                printf '%s' "$worker" | ${pkgs.jq}/bin/jq -e '
                  .ReadWritePaths | index("/var/lib/infernix-workload/staging") and index("/var/lib/infernix-workload/cache")
                '
                printf '%s' "$worker" | ${pkgs.jq}/bin/jq -e '
                  .LoadCredential | index("infernix-hub-token:/run/keys/infernix-hub-token")
                '
                printf '%s' "$worker" | ${pkgs.jq}/bin/jq -e '
                  .Environment | index("INFERNIX_HUB_TOKEN_FILE=/run/credentials/infernix-workerd.service/infernix-hub-token")
                '
                printf '%s' "$worker" | ${pkgs.jq}/bin/jq -e '.Environment | index("INFERNIX_GPU_DEVICE=atlas-7900xtx")'
                printf '%s' "$worker" | ${pkgs.jq}/bin/jq -e '
                  .Environment | index("INFERNIX_ADAPTER_CACHE_DIR=/var/lib/infernix-workload/cache")
                '
                grep -Fq 'gpu_device = "atlas-7900xtx"' "${gpuGateSample.config.services.infernix.workloadFabric.configFile}"
                ! grep -Fq '[worker.admission]' "${gpuGateSample.config.services.infernix.workloadFabric.configFile}"
                touch "$out"
              '';

              workload-profile = pkgs.runCommand "infernix-workload-profile-check" {} ''
                profile='${builtins.toJSON workloadProfileSample.config.services.infernix.resolvedWorkloads.semantic}'
                printf '%s' "$profile" | ${pkgs.jq}/bin/jq -e '
                  .schemaVersion == 1
                  and .routing.primary.capability == "chat"
                  and .routing.fallback.endpoint == "fallback"
                  and .routing.healthAware == true
                  and .routing.timeoutSecs == 42
                  and .execution.adapter == "fixture-adapter"
                  and .lease.heartbeatSecs == 30
                  and .lease.maxAttempts == 3
                  and .routing.credentialRequired == true
                '
                ! printf '%s' "$profile" | ${pkgs.jq}/bin/jq -e 'tostring | test("opaque-fixture-reference|prompt|source")'
                touch "$out"
              '';

              llama-swap-extra-files = pkgs.runCommand "infernix-llama-swap-extra-files-check" {} ''
                case ${nixpkgs.lib.escapeShellArg llamaSwapExtraFilesSample.config.services.llama-swap.settings.models.test-model.cmd} in
                  *model-lock.py*--shared*) ;;
                  *) echo "llama-server must hold a shared model lock" >&2; exit 1 ;;
                esac
                grep -Fq ${nixpkgs.lib.escapeShellArg "exec 9<>${nixpkgs.lib.escapeShellArg llamaSwapExtraFilesSample.config.services.infernix.llama-swap.lockPath}"} ${llamaSwapDownloadScript}
                grep -Fq 'flock --exclusive --nonblock 9' ${llamaSwapDownloadScript}
                grep -Fq 'expected_files["main.gguf"]=1' ${llamaSwapDownloadScript}
                grep -Fq 'expected_files["mmproj-main.gguf"]=1' ${llamaSwapDownloadScript}
                grep -Fq 'Downloading main.gguf from example/main-model' ${llamaSwapDownloadScript}
                grep -Fq 'Downloading mmproj-main.gguf from example/main-model' ${llamaSwapDownloadScript}
                test "${toString (builtins.length llamaSwapExtraFilesSample.config.systemd.services.infernix-download.restartTriggers)}" = "1"
                touch "$out"
              '';

              model-catalog = pkgs.runCommand "infernix-model-catalog-check" {} ''
                test "${renderedLlamaSwapModels.qwen3-vl-8b.repo}" = "Qwen/Qwen3-VL-8B-Instruct-GGUF"
                test "${builtins.elemAt renderedLlamaSwapModels.qwen3-vl-8b.extraArgs 0}" = "--mmproj /models/mmproj.gguf"
                test "${renderedFleetModels.qwen3-vl-8b.name}" = "qwen3-vl-8b"
                test "${builtins.elemAt renderedFleetModels.qwen3-vl-8b.capabilities 0}" = "chat"
                test "${renderedHmModels.vlm.name}" = "qwen3-vl-8b"
                test "${toString renderedHmModels.vlm.ctxSize}" = "4096"
                touch "$out"
              '';
            };
          };
        };
      };
      partitionedAttrs = {
        checks = "dev";
        devShells = "dev";
        formatter = "dev";
      };
    };
}
