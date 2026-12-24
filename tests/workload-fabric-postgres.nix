{
  pkgs,
  nixpkgs,
  nixosModule,
}: let
  inherit (pkgs) lib postgresql;
  host = nixpkgs.lib.nixosSystem {
    system = pkgs.stdenv.hostPlatform.system;
    modules = [
      nixosModule
      {
        system.stateVersion = "24.11";
        services.postgresql = {
          enable = true;
          package = postgresql.withPackages (_: []);
        };
        services.infernix.workloadFabric.postgres = {
          enable = true;
          # The derivation creates these files in its build directory at runtime.
          workers.primary.passwordFile = "/proc/self/cwd/primary-password";
          workers.secondary.passwordFile = "/proc/self/cwd/secondary-password";
          workers.peer = {};
          extraGrantRoles = ["fleetix-hub"];
          controllerRoles = ["infernix_workload_primary"];
        };
      }
    ];
  };
  setup = host.config.systemd.services.postgresql-setup.serviceConfig.ExecStart;
  customSchemaHost = host.extendModules {
    modules = [
      {
        services.infernix.workloadFabric.postgres = {
          schema = "custom-ledger";
          workers = lib.mkForce {};
          extraGrantRoles = lib.mkForce [];
        };
      }
    ];
  };
  setupCustom = customSchemaHost.config.systemd.services.postgresql-setup.serviceConfig.ExecStart;
in
  pkgs.runCommand "infernix-workload-fabric-postgres-check" {
    nativeBuildInputs = [postgresql];
  } ''
    set -eu
    export PGDATA="$TMPDIR/pgdata" PGHOST="$TMPDIR/socket" PGUSER=postgres
    mkdir "$PGHOST"
    initdb --no-locale --encoding=UTF8 --auth=trust -U postgres
    printf '%s\n' \
      'local all postgres trust' \
      'local all all scram-sha-256' > "$PGDATA/pg_hba.conf"
    pg_ctl -l "$TMPDIR/postgres.log" -o "-c listen_addresses= -k $PGHOST -c log_statement=all -c shared_preload_libraries=pg_stat_statements" -w start
    trap 'pg_ctl -m immediate -w stop >/dev/null' EXIT

    admin() {
      psql -X -w -v ON_ERROR_STOP=1 "$@"
    }
    worker() {
      local role="$1" password="$2"
      shift 2
      PGPASSWORD="$password" psql -X -w -v ON_ERROR_STOP=1 -U "$role" -d infernix_workload "$@"
    }
    expect_failure() {
      local message="$1"
      shift
      if "$@" 2>expected-error; then
        echo "Expected failure: $message" >&2
        exit 1
      fi
      grep -F "$message" expected-error
    }
    primary_verifier() {
      admin -d postgres -tA -c "SELECT rolpassword FROM pg_authid WHERE rolname = 'infernix_workload_primary'"
    }
    create_objects() {
      admin -d infernix_workload -v tbl="$1" -v seq="$1-seq" <<'SQL'
    SET ROLE "infernix-worker";
    CREATE TABLE :"tbl" (id bigint);
    CREATE SEQUENCE :"seq";
    SQL
    }
    exercise_grants() {
      local role="$1" password="$2" table="$3"
      worker "$role" "$password" -v tbl="$table" -v seq="\"$table-seq\"" <<'SQL'
    BEGIN;
    INSERT INTO :"tbl" VALUES (nextval(:'seq'));
    UPDATE :"tbl" SET id = id + 1;
    SELECT id FROM :"tbl";
    SELECT last_value FROM :seq;
    ROLLBACK;
    SQL
    }

    admin -d postgres <<'SQL'
    CREATE EXTENSION pg_stat_statements;
    CREATE DATABASE infernix_workload;
    CREATE ROLE "infernix-worker" LOGIN;
    CREATE ROLE infernix_workload_peer NOLOGIN PASSWORD 'keep this password';
    SQL
    admin -d infernix_workload <<'SQL'
    ALTER SCHEMA public OWNER TO postgres;
    REVOKE ALL ON SCHEMA public FROM PUBLIC;
    SQL
    original="p'w\\with\$chars & space"$'\xc2\xa0\xc2\xad'
    printf '%s\n' "$original" > primary-password
    ${setup} 2>first-setup
    grep -F 'infernix_workload_secondary: password secret not readable' first-setup
    grep -F 'role fleetix-hub absent; its grants are deferred' first-setup
    first_verifier=$(primary_verifier)
    [[ "$first_verifier" == 'SCRAM-SHA-256$'* ]]
    test "$(admin -d postgres -tA -c "SELECT pg_get_userbyid(datdba) FROM pg_database WHERE datname = 'infernix_workload'")" = infernix-worker
    test "$(admin -d infernix_workload -tA -c "SELECT pg_get_userbyid(nspowner) FROM pg_namespace WHERE nspname = 'public'")" = postgres
    test "$(admin -d postgres -tA -c "SELECT count(*) FROM pg_roles WHERE rolname IN ('infernix_workload_primary', 'infernix_workload_secondary', 'infernix_workload_peer') AND rolcanlogin")" = 3
    worker infernix_workload_peer 'keep this password' -c 'SELECT current_user;'
    test "$(admin -d infernix_workload -tA -c "SELECT pg_get_userbyid(relowner) FROM pg_class WHERE oid = 'infernix_workload_workers'::regclass")" = infernix-worker
    worker infernix_workload_peer 'keep this password' -c "INSERT INTO infernix_workload_workers (id,boot_id,concurrency) VALUES ('infx-job','boot',1)"
    expect_failure 'permission denied' worker infernix_workload_peer 'keep this password' -c 'DELETE FROM infernix_workload_workers;'
    test "$(worker infernix_workload_primary "$original" -qtA -c "DELETE FROM infernix_workload_workers WHERE id='infx-job' RETURNING id")" = infx-job

    create_objects current_ledger
    exercise_grants infernix_workload_primary "$original" current_ledger
    exercise_grants infernix_workload_primary "p'w\\with\$chars & space " current_ledger
    expect_failure 'permission denied' worker infernix_workload_primary "$original" -c 'DELETE FROM current_ledger;'
    expect_failure 'permission denied' worker infernix_workload_primary "$original" -c 'CREATE TABLE forbidden (id int);'
    expect_failure 'must be owner' worker infernix_workload_primary "$original" -c 'DROP TABLE current_ledger;'

    admin -d postgres <<'SQL'
    CREATE ROLE "fleetix-hub" LOGIN PASSWORD 'test peer role';
    SQL
    rotated=$'rotated\n'
    printf '%s\n' "$rotated" > primary-password
    printf '%s\n' 'secondary fixture secret' > secondary-password
    ${setup}
    rotated_verifier=$(primary_verifier)
    [[ "$rotated_verifier" == 'SCRAM-SHA-256$'* && "$rotated_verifier" != "$first_verifier" ]]
    test "$(admin -d postgres -tA <<'SQL'
    SELECT coalesce(bool_and(query LIKE $p$ALTER ROLE "infernix_workload_primary" WITH PASSWORD 'SCRAM-SHA-256$%$p$), false)
    FROM pg_stat_statements
    WHERE query LIKE 'ALTER ROLE "infernix_workload_primary"%PASSWORD %';
    SQL
    )" = t
    expect_failure 'password authentication failed' worker infernix_workload_primary "$original" -c 'SELECT 1;'
    expect_failure 'password authentication failed' worker infernix_workload_primary rotated -c 'SELECT 1;'
    create_objects future_ledger
    for table in current_ledger future_ledger; do
      exercise_grants infernix_workload_primary "$rotated" "$table"
      exercise_grants infernix_workload_secondary 'secondary fixture secret' "$table"
      exercise_grants fleetix-hub 'test peer role' "$table"
    done
    worker infernix_workload_primary "$rotated" -c 'DELETE FROM infernix_workload_workers;'
    expect_failure 'permission denied' worker fleetix-hub 'test peer role' -c 'DELETE FROM infernix_workload_workers;'
    expect_failure 'permission denied' worker infernix_workload_primary "$rotated" -c 'DELETE FROM future_ledger;'

    printf '\n' > primary-password
    expect_failure 'infernix_workload_primary: password secret is empty' ${setup}
    exercise_grants infernix_workload_primary "$rotated" future_ledger
    if grep -Eq 'with.*chars & space|secondary fixture secret|rotated' "$TMPDIR/postgres.log"; then
      echo "PostgreSQL logged a password from the reconciler" >&2
      exit 1
    fi
    ${setupCustom}
    test "$(admin -d infernix_workload -tA -c "SELECT pg_get_userbyid(nspowner) FROM pg_namespace WHERE nspname = 'custom-ledger'")" = infernix-worker
    worker infernix_workload_primary "$rotated" -c 'DELETE FROM "custom-ledger".infernix_workload_workers;'
    touch "$out"
  ''
