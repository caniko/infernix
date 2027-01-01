{
  config,
  lib,
  pkgs,
  ...
}: let
  inherit (lib) concatStringsSep mkEnableOption mkIf mkOption types;
  cfg = config.services.infernix.node;
  defaultStateDir = "/run/infernix-node";
  vllmUnit = "infernix-vllm-local.service";
  vllm = config.services.infernix.vllmLocal or {};
  vllmEnabled = vllm.enable or false;
  llama = config.services.infernix.llama-swap or {};
  enabledUnits = lib.filter (unit: vllmEnabled || unit != vllmUnit);
  managedUnits =
    enabledUnits cfg.units
    ++ lib.optional (vllmEnabled && !(builtins.elem vllmUnit cfg.units)) vllmUnit;
  units = concatStringsSep " " (map lib.escapeShellArg managedUnits);
  batchUnits = concatStringsSep " " (map lib.escapeShellArg cfg.batchUnits);

  nodectl = pkgs.writeShellApplication {
    name = "infernix-nodectl";
    runtimeInputs = [pkgs.coreutils pkgs.gnused pkgs.systemd pkgs.util-linux];
    text = ''
      set -euo pipefail

      state_dir="''${INFERNIX_NODE_STATE_DIR:-${defaultStateDir}}"
      marker="$state_dir/disabled"
      holds_dir="$state_dir/holds"
      lock_file="$state_dir/holds.lock"
      systemctl_bin="''${INFERNIX_SYSTEMCTL:-systemctl}"
      units=(${units})
      batch_units=(${batchUnits})

      now_epoch() {
        if [ -n "''${INFERNIX_NODECTL_NOW_EPOCH:-}" ]; then
          printf '%s\n' "$INFERNIX_NODECTL_NOW_EPOCH"
        else
          date +%s
        fi
      }

      validate_owner() {
        local owner=$1
        if [ -z "$owner" ] || [ "''${#owner}" -gt 64 ]; then
          echo "invalid hold owner: $owner" >&2
          exit 64
        fi
        case "$owner" in
          *[!A-Za-z0-9._-]* | "." | "..")
            echo "invalid hold owner: $owner" >&2
            exit 64
            ;;
        esac
      }

      ensure_lock() {
        mkdir -p "$state_dir" "$holds_dir"
        exec 9>"$lock_file"
        flock --exclusive 9
      }

      prune_expired_holds() {
        local now
        now=$(now_epoch)
        local f expires
        for f in "$holds_dir"/*; do
          [ -e "$f" ] || continue
          expires=$(sed -n 's/^expires_at=//p' "$f" 2>/dev/null | head -n 1 || true)
          if [[ "$expires" =~ ^[0-9]+$ ]] && [ "$expires" -gt 0 ] && [ "$now" -ge "$expires" ]; then
            rm -f "$f"
          fi
        done
      }

      has_active_holds() {
        local f
        for f in "$holds_dir"/*; do
          [ -e "$f" ] && return 0
        done
        return 1
      }

      stop_batch_units() {
        local unit
        for unit in "''${batch_units[@]}"; do
          [ -n "$unit" ] || continue
          if "$systemctl_bin" is-active --quiet "$unit" 2>/dev/null; then
            "$systemctl_bin" stop "$unit"
          fi
        done
      }

      start_batch_units_if_allowed() {
        if [ -e "$marker" ] || has_active_holds; then
          return 0
        fi
        local unit
        for unit in "''${batch_units[@]}"; do
          [ -n "$unit" ] || continue
          if ! "$systemctl_bin" is-active --quiet "$unit" 2>/dev/null; then
            "$systemctl_bin" start "$unit"
          fi
        done
      }

      case "''${1:-}" in
        off)
          ensure_lock
          touch "$marker"
          for unit in "''${units[@]}"; do
            [ -n "$unit" ] || continue
            "$systemctl_bin" stop "$unit"
          done
          stop_batch_units
          ;;
        on)
          ensure_lock
          rm -f "$marker"
          prune_expired_holds
          for unit in "''${units[@]}"; do
            [ -n "$unit" ] || continue
            "$systemctl_bin" start "$unit"
          done
          start_batch_units_if_allowed
          ;;
        status)
          if [ -e "$marker" ]; then
            echo "off"
            exit 1
          fi
          echo "on"
          ;;
        hold)
          sub="''${2:-}"
          case "$sub" in
            acquire)
              owner="''${3:-}"
              validate_owner "$owner"
              ttl_secs=0
              shift 3 || true
              while [ "$#" -gt 0 ]; do
                case "$1" in
                  --ttl-secs)
                    ttl_secs="''${2:-}"
                    if ! [[ "$ttl_secs" =~ ^[0-9]+$ ]] || [ "$ttl_secs" -le 0 ]; then
                      echo "invalid --ttl-secs: $ttl_secs" >&2
                      exit 64
                    fi
                    shift 2
                    ;;
                  *)
                    echo "unknown hold acquire option: $1" >&2
                    exit 64
                    ;;
                esac
              done
              ensure_lock
              prune_expired_holds
              expires_at=0
              if [ "$ttl_secs" -gt 0 ]; then
                expires_at=$(( $(now_epoch) + ttl_secs ))
              fi
              tmp=$(mktemp "$holds_dir/.tmp.XXXXXX")
              printf 'owner=%s\nexpires_at=%s\n' "$owner" "$expires_at" > "$tmp"
              mv -f "$tmp" "$holds_dir/$owner"
              stop_batch_units
              ;;
            release)
              owner="''${3:-}"
              validate_owner "$owner"
              ensure_lock
              rm -f "$holds_dir/$owner"
              prune_expired_holds
              start_batch_units_if_allowed
              ;;
            reconcile)
              ensure_lock
              prune_expired_holds
              start_batch_units_if_allowed
              ;;
            status)
              ensure_lock
              prune_expired_holds
              found=0
              for f in "$holds_dir"/*; do
                [ -e "$f" ] || continue
                basename "$f"
                found=1
              done
              [ "$found" = 1 ]
              ;;
            *)
              echo "usage: infernix-nodectl hold acquire <owner> [--ttl-secs N] | release <owner> | reconcile | status" >&2
              exit 64
              ;;
          esac
          ;;
        *)
          echo "usage: infernix-nodectl off|on|status|hold ..." >&2
          exit 64
          ;;
      esac
    '';
  };

  nodeServer = pkgs.writeText "infernix-node.py" ''
    import http.server
    import json
    import os
    import subprocess
    import socketserver
    import time

    state_dir = "${defaultStateDir}"
    marker = os.path.join(state_dir, "disabled")
    holds_dir = os.path.join(state_dir, "holds")
    healthUnits = ${builtins.toJSON (
      if cfg.healthUnits == null
      then managedUnits
      else enabledUnits cfg.healthUnits
    )}

    def units_active():
        for unit in healthUnits:
            result = subprocess.run(
                ["${pkgs.systemd}/bin/systemctl", "is-active", "--quiet", unit],
                check=False,
            )
            if result.returncode != 0:
                return False
        return True

    def active_batch_holds():
        if not os.path.isdir(holds_dir):
            return []
        now = int(time.time())
        owners = []
        for name in sorted(os.listdir(holds_dir)):
            if name.startswith("."):
                continue
            path = os.path.join(holds_dir, name)
            try:
                with open(path, "r", encoding="utf-8") as handle:
                    expires = 0
                    for line in handle:
                        if line.startswith("expires_at="):
                            expires = int(line.split("=", 1)[1].strip())
                    if expires == 0 or now < expires:
                        owners.append(name)
            except (OSError, ValueError):
                continue
        return owners

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path != "/healthz":
                self.send_response(404)
                self.end_headers()
                return
            enabled = not os.path.exists(marker)
            active = units_active()
            body = json.dumps({
                "enabled": enabled,
                "units_active": active,
                "batch_holds": active_batch_holds(),
            }).encode()
            self.send_response(200 if enabled and active else 503)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, format, *args):
            return

    with socketserver.TCPServer(("${cfg.host}", ${toString cfg.port}), Handler) as httpd:
        httpd.serve_forever()
  '';
in {
  options.services.infernix.node = {
    enable = mkEnableOption "Infernix backend node health and drain control";

    host = mkOption {
      type = types.str;
      default = "0.0.0.0";
      description = "Address to bind the node health endpoint to.";
    };

    port = mkOption {
      type = types.port;
      default = 8020;
      description = "Port for the node health endpoint.";
    };

    units = mkOption {
      type = types.listOf types.str;
      default = [];
      example = ["llama-swap.service" "ollama.service"];
      description = "Interactive/core systemd units stopped on `off` and started on `on` (never stopped by batch-only holds). The local vLLM supervisor is managed automatically when enabled.";
    };

    batchUnits = mkOption {
      type = types.listOf types.str;
      default = [];
      example = ["infernix-workerd.service" "comfyui.service"];
      description = "Batch/background systemd units paused by `infernix-nodectl hold acquire <owner>` and resumed when all named holds clear (unless operator `off` is active).";
    };

    healthUnits = mkOption {
      type = types.nullOr (types.listOf types.str);
      default = null;
      example = ["llama-swap.service" "infernix-vllm-local.service"];
      description = "Systemd units required for /healthz to report healthy. Defaults to all managed units when null. An explicit list can omit optional backends. The local vLLM unit is ignored when disabled.";
    };

    openFirewallInterfaces = mkOption {
      type = types.listOf types.str;
      default = [];
      description = "Network interfaces where the node health TCP port is opened.";
    };

    nodectlPackage = mkOption {
      type = types.package;
      readOnly = true;
      default = nodectl;
      description = "Generated infernix-nodectl package for local control hooks.";
    };
  };

  config = mkIf cfg.enable {
    environment.systemPackages = [cfg.nodectlPackage];

    # Keep the existing per-model gates file and use the supervisor's served
    # IDs rather than assuming that they equal the Nix attribute names.
    systemd.services.llama-swap-observe-proxy = mkIf (vllmEnabled && (llama.enable or false) && (llama.observeProxy.enable or false)) {
      environment.INFERNIX_VLLM_ROUTES = let
        host =
          if lib.hasInfix ":" vllm.listenAddress
          then "[${vllm.listenAddress}]"
          else vllm.listenAddress;
      in
        builtins.toJSON {
          vllmUpstream = "http://${host}:${toString vllm.port}";
          vllmModels = builtins.listToAttrs (map (model: lib.nameValuePair model.id model.aliases) (builtins.attrValues vllm.models));
          inherit (vllm) gpuLockPath;
        };
    };

    systemd.services.infernix-node = {
      description = "Infernix backend node health endpoint";
      after = ["network-online.target"];
      wants = ["network-online.target"];
      wantedBy = ["multi-user.target"];
      serviceConfig = {
        ExecStart = "${pkgs.python3}/bin/python3 ${nodeServer}";
        RuntimeDirectory = "infernix-node";
        Restart = "on-failure";
        RestartSec = 5;
        DynamicUser = true;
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
