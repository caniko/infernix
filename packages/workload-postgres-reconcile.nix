{
  lib,
  libpq,
  writeShellApplication,
  postgresql,
  python3,
  database,
  schema,
  ownerRole,
  workers,
  grantRoles,
  controllerRoles,
}:
writeShellApplication {
  name = "infernix-workload-postgres-reconcile";
  runtimeInputs = [postgresql python3];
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
    sql -d "$db" -v schema="$schema" -v owner="$owner" <<'SQL'
    GRANT USAGE, CREATE ON SCHEMA :"schema" TO :"owner";
    SQL

    role_exists() {
      sql -d postgres -tA -v role="$1" <<'SQL'
    SELECT 1 FROM pg_roles WHERE rolname = :'role';
    SQL
    }

    ensure_worker() {
      local role="$1" name="$2" password_file="$3" exists verifier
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

      # libpq uses PostgreSQL's SASLprep rules, including fallback to raw bytes.
      verifier=$(python3 - "$role" "$password_file" <<'PY'
    import ctypes as c
    import sys
    from pathlib import Path

    role, password_file = sys.argv[1:]
    password = Path(password_file).read_bytes().removesuffix(b"\n")
    if not password:
        sys.exit(f"{role}: password secret is empty")
    if b"\0" in password:
        sys.exit(f"{role}: password secret contains a NUL byte")

    pq = c.CDLL("${lib.getLib libpq}/lib/libpq.so.5")
    pq.PQconnectdb.argtypes = [c.c_char_p]
    pq.PQconnectdb.restype = c.c_void_p
    pq.PQstatus.argtypes = [c.c_void_p]
    pq.PQfinish.argtypes = [c.c_void_p]
    pq.PQencryptPasswordConn.argtypes = [c.c_void_p, c.c_char_p, c.c_char_p, c.c_char_p]
    pq.PQencryptPasswordConn.restype = c.c_void_p
    pq.PQfreemem.argtypes = [c.c_void_p]
    pq.PQfinish.restype = pq.PQfreemem.restype = None

    conn = pq.PQconnectdb(b"dbname=postgres")
    try:
        if not conn or pq.PQstatus(conn) != 0:
            sys.exit(f"{role}: cannot connect to derive SCRAM verifier")
        verifier = pq.PQencryptPasswordConn(conn, password, role.encode(), b"scram-sha-256")
        if not verifier:
            sys.exit(f"{role}: cannot derive SCRAM verifier")
        try:
            print(c.string_at(verifier).decode("ascii"))
        finally:
            pq.PQfreemem(verifier)
    finally:
        pq.PQfinish(conn)
    PY
      )

      # Only the verifier reaches SQL; keep it out of argv and standard logs.
      if ! printf '%s\n' \
        "SET log_statement = 'none';" \
        "SET log_min_error_statement = 'panic';" \
        'SET log_min_duration_statement = -1;' \
        'SET log_min_duration_sample = -1;' \
        'SET log_transaction_sample_rate = 0;' \
        "ALTER ROLE :\"role\" WITH PASSWORD '$verifier';" \
        | sql -d postgres -v role="$role" 2>/dev/null; then
        printf '%s: password sync failed\n' "$role" >&2
        return 1
      fi
    }

    ${lib.concatStringsSep "\n" (lib.mapAttrsToList (name: worker: "ensure_worker ${lib.escapeShellArgs [worker.role name (toString worker.passwordFile)]}")
        workers)}

    ${lib.optionalString (controllerRoles != []) ''
      # Setup can precede the first migration. Create only the worker table
      # as its usual owner, rather than granting DELETE on all future tables.
      sql -d "$db" -v schema="$schema" -v owner="$owner" <<'SQL'
      SET ROLE :"owner";
      SET search_path TO :"schema";
      ${builtins.readFile ../crates/infernix-workload/src/workers.sql}
      SQL
    ''}

    grant_role() {
      local role="$1" controller="$2" exists
      exists=$(role_exists "$role")
      if [[ -z "$exists" ]]; then
        printf '%s: role %s absent; its grants are deferred to the next setup run\n' "$db" "$role" >&2
        return
      fi
      sql -d "$db" -v db="$db" -v schema="$schema" -v owner="$owner" -v role="$role" -v controller="$controller" <<'SQL'
    GRANT CONNECT ON DATABASE :"db" TO :"role";
    GRANT USAGE ON SCHEMA :"schema" TO :"role";
    GRANT SELECT, INSERT, UPDATE ON ALL TABLES IN SCHEMA :"schema" TO :"role";
    \if :controller
    GRANT DELETE ON TABLE :"schema".infernix_workload_workers TO :"role";
    \endif
    GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA :"schema" TO :"role";
    ALTER DEFAULT PRIVILEGES FOR ROLE :"owner" IN SCHEMA :"schema"
      GRANT SELECT, INSERT, UPDATE ON TABLES TO :"role";
    ALTER DEFAULT PRIVILEGES FOR ROLE :"owner" IN SCHEMA :"schema"
      GRANT USAGE, SELECT ON SEQUENCES TO :"role";
    SQL
    }

    ${lib.concatMapStringsSep "\n" (role: "grant_role ${lib.escapeShellArg role} ${lib.boolToString (lib.elem role controllerRoles)}") grantRoles}
  '';
}
