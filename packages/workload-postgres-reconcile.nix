{
  lib,
  writeShellApplication,
  postgresql,
  coreutils,
  database,
  schema,
  ownerRole,
  workers,
  grantRoles,
}:
writeShellApplication {
  name = "infernix-workload-postgres-reconcile";
  runtimeInputs = [postgresql coreutils];
  text = ''
    db=${lib.escapeShellArg database}
    schema=${lib.escapeShellArg schema}
    owner=${lib.escapeShellArg ownerRole}

    sql() {
      psql -X -w -q -v ON_ERROR_STOP=1 "$@"
    }

    sql -d postgres -v db="$db" -v owner="$owner" <<'SQL'
    ALTER DATABASE :"db" OWNER TO :"owner";
    SQL

    ${lib.optionalString (schema != "public") ''
      sql -d "$db" -v schema="$schema" -v owner="$owner" <<'SQL'
      CREATE SCHEMA IF NOT EXISTS :"schema" AUTHORIZATION :"owner";
      SQL
    ''}

    role_exists() {
      sql -d postgres -tA -v role="$1" <<'SQL'
    SELECT 1 FROM pg_roles WHERE rolname = :'role';
    SQL
    }

    ensure_worker() {
      local role="$1" name="$2" password_file="$3" exists password quoted
      exists=$(role_exists "$role")
      sql -d postgres -v role="$role" -v exists="''${exists:-0}" <<'SQL'
    \if :exists
    ALTER ROLE :"role" LOGIN;
    \else
    CREATE ROLE :"role" LOGIN;
    \endif
    SQL
      if [[ -z "$password_file" ]]; then
        return
      fi
      if [[ ! -r "$password_file" ]]; then
        printf '%s: password secret not readable at %s; the %s worker cannot connect with that secret\n' \
          "$role" "$password_file" "$name" >&2
        return
      fi

      password=$(cat -- "$password_file" && printf '.')
      password=''${password%.}
      password=''${password%$'\n'}
      if [[ -z "$password" ]]; then
        printf '%s: password secret is empty\n' "$role" >&2
        return 1
      fi

      # Don't put the password in argv or include it in statement/error logs.
      quoted=''${password//\'/\'\'}
      if ! printf '%s\n' \
        'SET standard_conforming_strings = on;' \
        "SET log_statement = 'none';" \
        "SET log_min_error_statement = 'panic';" \
        'SET log_min_duration_statement = -1;' \
        'SET log_min_duration_sample = -1;' \
        'SET log_transaction_sample_rate = 0;' \
        "ALTER ROLE :\"role\" PASSWORD '$quoted';" \
        | sql -d postgres -v role="$role" 2>/dev/null; then
        printf '%s: password sync failed\n' "$role" >&2
        return 1
      fi
    }

    ${lib.concatStringsSep "\n" (lib.mapAttrsToList (name: worker: "ensure_worker ${lib.escapeShellArgs [worker.role name (toString worker.passwordFile)]}")
        workers)}

    for role in ${lib.escapeShellArgs grantRoles}; do
      exists=$(role_exists "$role")
      if [[ -z "$exists" ]]; then
        printf '%s: role %s absent; its grants are deferred to the next setup run\n' "$db" "$role" >&2
        continue
      fi
      sql -d "$db" -v db="$db" -v schema="$schema" -v owner="$owner" -v role="$role" <<'SQL'
    GRANT CONNECT ON DATABASE :"db" TO :"role";
    GRANT USAGE ON SCHEMA :"schema" TO :"role";
    GRANT SELECT, INSERT, UPDATE ON ALL TABLES IN SCHEMA :"schema" TO :"role";
    GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA :"schema" TO :"role";
    ALTER DEFAULT PRIVILEGES FOR ROLE :"owner" IN SCHEMA :"schema"
      GRANT SELECT, INSERT, UPDATE ON TABLES TO :"role";
    ALTER DEFAULT PRIVILEGES FOR ROLE :"owner" IN SCHEMA :"schema"
      GRANT USAGE, SELECT ON SEQUENCES TO :"role";
    SQL
    done
  '';
}
