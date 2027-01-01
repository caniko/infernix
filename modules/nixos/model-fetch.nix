# Pinned, manifest-gated model fetch jobs (`packages/model-fetch`).
#
# Each job stages one pinned revision (repo + rev + exact file list with byte
# sizes), verifies it, and atomically publishes a revision-specific ready
# manifest. Units are manual-only (never WantedBy): the operator runs
# `systemctl start model-fetch-<name>` explicitly, so downloads are never a
# boot, evaluation, or ordinary build dependency, and nothing outside the Nix
# store is touched until the operator acts.
{
  config,
  lib,
  pkgs,
  ...
}: let
  inherit (lib) mkOption types;
  modelFetch = pkgs.callPackage ../../packages/model-fetch {};
  modelLock = import ../../lib/model-lock.nix {inherit lib pkgs;};
  inherit (import ../../lib/vllm-contract.nix) hfSnapshotContract isHfSnapshotFile;
  jobType = types.submodule ({config, ...}: let
    snapshot = config.kind == "hf-snapshot";
  in {
    options = {
      description = mkOption {
        type = types.str;
        description = "Human-readable purpose of this fetch job.";
      };
      repo = mkOption {
        type = types.str;
        description = "Hugging Face repository holding the snapshot.";
      };
      modelId = mkOption {
        type = types.nullOr (types.strMatching "[A-Za-z0-9_-][A-Za-z0-9._-]*");
        default = null;
        description = "Single directory component identifying an hf-snapshot model.";
      };
      rev = mkOption {
        type = types.str;
        apply = rev:
          if snapshot && builtins.match "[0-9a-f]{40}" rev == null
          then throw "hf-snapshot requires a pinned lowercase 40-hex rev"
          else rev;
        description = "Pinned commit SHA of the snapshot.";
      };
      files = mkOption {
        type = types.listOf (types.submodule {
          options = {
            name = mkOption {
              type = types.nullOr types.str;
              default = null;
              description = "Repo-relative file path for per-file jobs.";
            };
            file = mkOption {
              type = types.nullOr types.str;
              default = null;
              description = "Repo-relative file path for hf-snapshot.";
            };
            sizeBytes = mkOption {
              type = types.nullOr types.ints.positive;
              default = null;
              description = "Exact expected byte size, when verified out of band. Null skips the size check (HF metadata verification still applies); the landed size is recorded in the manifest.";
            };
            sha256 = mkOption {
              type = types.nullOr (types.strMatching "[0-9a-f]{64}");
              default = null;
              description = "Pinned sha256 of the file. When set, a download with any other digest fails and a manifest recording another digest re-fetches.";
            };
          };
        });
        default = [];
        apply = files:
          if snapshot
          then
            if
              config.modelId
              == null
              || files == []
              || !builtins.all (f: f.name == null && isHfSnapshotFile f) files
              || !lib.allUnique (map (f: f.file) files)
            then throw "hf-snapshot requires modelId and unique { file, sizeBytes, sha256 } pins"
            else map (f: {inherit (f) file sizeBytes sha256;}) files
          else if builtins.all (f: f.name != null && f.file == null) files
          then map (f: {inherit (f) name sizeBytes sha256;}) files
          else throw "Per-file model jobs require name, not file";
        description = "Exact files to fetch. Only per-file jobs allow an empty list for whole-revision diagnostics.";
      };
      totalBytes = mkOption {
        type = types.nullOr types.ints.positive;
        default = null;
        description = "Declared payload size for space budgeting and ±10% landed-total sanity. Null budgets from the sum of declared file sizes.";
      };
      kind = mkOption {
        type = types.enum ["gguf-file" "comfyui-model-file" "hf-snapshot"];
        description = "Publish individual files (preserving repo-relative folders) or a complete pinned Safetensors snapshot.";
      };
      stagingDir = mkOption {
        type = types.nullOr types.path;
        default = null;
        description = "Staging directory. Null derives <destDir>/.staging-<job> automatically. Override only to relocate within the same filesystem for atomic publish.";
      };
      destDir = mkOption {
        type = types.path;
        # Derive the publisher lock and the consumer lookup key from the same root.
        apply = dir:
          if !snapshot
          then dir
          else let
            parts = lib.filter (part: part != "" && part != ".") (lib.splitString "/" (toString dir));
          in
            if parts == [] || builtins.elem ".." parts
            then throw "hf-snapshot requires a non-root destDir without parent traversal"
            else "/" + lib.concatStringsSep "/" parts;
        description = "Shared destination directory. Snapshots install under <destDir>/<modelId>/<rev>.";
      };
      manifestName = mkOption {
        type = types.str;
        default =
          if snapshot
          then hfSnapshotContract.manifestName
          else "ready.json";
        apply = name:
          if snapshot && name != hfSnapshotContract.manifestName
          then throw "hf-snapshot requires COMPLETE.json"
          else name;
        description = "Manifest filename inside the destination or revision directory.";
      };
      lockPath = mkOption {
        type = types.str;
        default = "${toString config.destDir}.doty-lock";
        description = "Persistent lock inode shared by model producers, consumers and retention tooling such as Doty.";
      };
      reserveBytes = mkOption {
        type = types.ints.positive;
        default = 10 * 1024 * 1024 * 1024;
        description = "Free-space reserve that must remain after the payload lands.";
      };
    };
  });
  cfg = config.services.infernix.modelFetch;
  jobJson = name: job: let
    snapshot = job.kind == "hf-snapshot";
    staging =
      if job.stagingDir != null
      then toString job.stagingDir
      else "${toString job.destDir}/.staging-${name}";
  in
    pkgs.writeText "model-fetch-${name}.json" (builtins.toJSON ({
        inherit (job) repo rev kind reserveBytes;
        files =
          if snapshot
          then job.files
          else map (f: {inherit (f) name sizeBytes;} // lib.optionalAttrs (f.sha256 != null) {inherit (f) sha256;}) job.files;
        stagingDir = staging;
      }
      // lib.optionalAttrs snapshot {inherit (job) modelId;}
      // lib.optionalAttrs (!snapshot && job.totalBytes != null) {inherit (job) totalBytes;}
      // {
        publish = {
          type =
            if snapshot
            then "hf-snapshot"
            else "file-move";
          destDir = toString job.destDir;
          inherit (job) manifestName;
        };
      }));
in {
  options.services.infernix.modelFetch.jobs = mkOption {
    type = types.attrsOf jobType;
    default = {};
    description = "Pinned, manifest-gated model fetch jobs (manual oneshot units).";
  };

  config = {
    systemd.tmpfiles.rules = lib.unique (lib.mapAttrsToList (_: job: modelLock.anchor job.lockPath) cfg.jobs);
    systemd.services =
      lib.mapAttrs' (name: job:
        lib.nameValuePair "model-fetch-${name}" {
          description = "Fetch pinned model snapshot (${job.description})";
          after = ["network-online.target"];
          wants = ["network-online.target"];
          serviceConfig = {
            Type = "oneshot";
            ExecStart = lib.escapeShellArgs (modelLock.command false job.lockPath ++ ["${modelFetch}/bin/model-fetch" "${jobJson name job}"]);
            # Multi-GB downloads: no start timeout (failure modes are the
            # script's own loud errors, not the watchdog).
            TimeoutStartSec = "infinity";
            NoNewPrivileges = true;
            PrivateTmp = true;
            UMask = "0022";
          };
        })
      cfg.jobs;
  };
}
