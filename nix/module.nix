{
  config,
  lib,
  pkgs,
  ...
}: let
  inherit (lib) mkEnableOption mkIf mkMerge mkOption optionalAttrs types;

  cfg = config.services.harbor-db;

  safeCredentialName = name: builtins.match "[A-Za-z0-9_.-]{1,255}" name != null && !(lib.elem name ["." ".."]);
  safeEnvironmentName = name: builtins.match "[A-Za-z_][A-Za-z0-9_]*" name != null;

  sqlIdentifier = value: "\"" + builtins.replaceStrings ["\""] ["\"\""] value + "\"";

  credentialEntries = credentials:
    lib.mapAttrsToList (name: path: "${name}:${path}") credentials;

  migrationType = types.submodule ({name, ...}: {
    options =
      commonOperationOptions
      // {
        enable = mkEnableOption "harbor-db database operation ${name}";

        description = mkOption {
          type = types.str;
          default = "${name} database operation";
          description = "Human-readable description for the database-operation unit.";
        };

        command = mkOption {
          type = types.str;
          description = "Full command that applies this database operation idempotently.";
        };

        checkCommand = mkOption {
          type = types.nullOr types.str;
          default = null;
          description = "Optional read-only command that reports pending or incompatible database state.";
        };

        restoreCommand = mkOption {
          type = types.nullOr types.str;
          default = null;
          description = "Optional on-demand restore command that repairs pending operations and verifies.";
        };

        preStart = mkOption {
          type = types.listOf types.str;
          default = [];
          description = "systemd ExecStartPre lines for the apply unit only; the check and restore units never run them.";
        };

        user = mkOption {
          type = types.nullOr types.str;
          default = null;
          description = "User to run the database operation as.";
        };

        group = mkOption {
          type = types.nullOr types.str;
          default = null;
          description = "Group to run the database operation as.";
        };

        environment = mkOption {
          type = types.attrsOf types.str;
          default = {};
          description = "Environment variables for database-operation units.";
        };

        path = mkOption {
          type = types.listOf types.package;
          default = [];
          description = "Packages added to PATH for database-operation units.";
        };

        loadCredentials = mkOption {
          type = types.listOf types.str;
          default = [];
          description = "systemd LoadCredential entries for database-operation units.";
        };

        after = mkOption {
          type = types.listOf types.str;
          default = [];
          description = "Units this database-operation unit should start after.";
        };

        requires = mkOption {
          type = types.listOf types.str;
          default = [];
          description = "Units required by this database-operation unit.";
        };

        wants = mkOption {
          type = types.listOf types.str;
          default = [];
          description = "Units wanted by this database-operation unit.";
        };

        beforeUnits = mkOption {
          type = types.listOf types.str;
          default = [];
          description = "Application units ordered after this database-operation unit.";
        };

        requiredByUnits = mkOption {
          type = types.listOf types.str;
          default = [];
          description = "Application units that require this database-operation unit.";
        };

        serviceConfig = mkOption {
          type = types.attrs;
          default = {};
          description = "Additional or overriding systemd serviceConfig for database-operation units.";
        };
      };
  });

  runnerType = types.submodule {
    options = {
      package = mkOption {
        type = types.nullOr types.package;
        default = null;
        description = "Optional package containing the migration executable.";
      };

      executable = mkOption {
        type = types.nullOr types.str;
        default = null;
        example = "bin/my-app";
        description = "Executable path, relative to package when package is set or absolute otherwise.";
      };

      args = mkOption {
        type = types.listOf types.str;
        default = [];
        description = "Arguments passed to the migration executable.";
      };

      checkArgs = mkOption {
        type = types.nullOr (types.listOf types.str);
        default = null;
        description = "Arguments passed to the migration executable for read-only readiness checks.";
      };

      credentialArgs = mkOption {
        type = types.listOf types.str;
        default = [];
        description = "Credential names appended as file paths to the executable arguments.";
      };

      credentialEnvironment = mkOption {
        type = types.attrsOf types.str;
        default = {};
        description = "Environment names mapped to credential names; values are runtime file paths, never secret contents.";
      };

      command = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Full migration command. Overrides package/executable/args when set.";
      };

      checkCommand = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Full read-only readiness check command. Overrides package/executable/checkArgs when set.";
      };
    };
  };

  operationType = types.submodule ({name, ...}: {
    options =
      commonOperationOptions
      // {
        enable = mkEnableOption "harbor-db lifecycle operation ${name}";

        backend = mkOption {
          type = types.enum ["generic" "postgres" "clickhouse" "typedb"];
          default = "generic";
          description = "Database family owned by this operation.";
        };

        phase = mkOption {
          type = types.enum ["schema" "backfill" "operational" "maintenance"];
          default = "schema";
          description = "Lifecycle phase used for reporting and deployment policy. Maintenance operations (index rebuilds, re-runnable upkeep) are also rehearsed by `rehearsal`.";
        };

        safety = mkOption {
          type = types.enum ["automatic" "operator_confirmed"];
          default = "automatic";
          description = "Whether apply runs this operation during normal activation.";
        };

        runner = mkOption {
          type = runnerType;
          default = {};
          description = "Structured apply/check command for this operation.";
        };

        dependsOn = mkOption {
          type = types.listOf types.str;
          default = [];
          description = "Operation identifiers that must run first.";
        };

        loadCredentials = mkOption {
          type = types.listOf types.str;
          default = [];
          description = "Legacy systemd LoadCredential entries for this operation.";
        };

        after = mkOption {
          type = types.listOf types.str;
          default = [];
          description = "Units this lifecycle operation should start after.";
        };

        requires = mkOption {
          type = types.listOf types.str;
          default = [];
          description = "Units required by this lifecycle operation.";
        };

        wants = mkOption {
          type = types.listOf types.str;
          default = [];
          description = "Units wanted by this lifecycle operation.";
        };

        runtimeUnits = mkOption {
          type = types.listOf types.str;
          default = [];
          description = "Runtime units gated on this lifecycle operation.";
        };

        beforeUnits = mkOption {
          type = types.listOf types.str;
          default = [];
          description = "Units ordered after this lifecycle operation.";
        };

        requiredByUnits = mkOption {
          type = types.listOf types.str;
          default = [];
          description = "Units that require this lifecycle operation.";
        };

        serviceConfig = mkOption {
          type = types.attrs;
          default = {};
          description = "Additional systemd serviceConfig for this operation.";
        };
      };
  });

  commonOperationOptions = {
    kind = mkOption {
      type = types.enum ["generic" "database" "credential"];
      default = "generic";
      description = "Broad kind of lifecycle operation.";
    };

    lifecycle = mkOption {
      type = types.enum ["ensure" "reconcile" "restore"];
      default = "ensure";
      description = "Idempotent lifecycle contract for this operation.";
    };

    credentials = mkOption {
      type = types.attrsOf types.path;
      default = {};
      description = "Credential name to source-file mapping; contents stay outside the plan and process environment.";
    };

    stateDirectory = mkOption {
      type = types.nullOr types.str;
      default = null;
      description = "Optional systemd StateDirectory for this operation.";
    };

    runtimeDirectory = mkOption {
      type = types.nullOr types.str;
      default = null;
      description = "Optional systemd RuntimeDirectory for this operation.";
    };
  };

  grantType = types.submodule {
    options = {
      enable = mkEnableOption "post-migration PostgreSQL grants";

      runtimeRole = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "PostgreSQL role used by runtime services after migrations have run.";
      };

      schema = mkOption {
        type = types.str;
        default = "public";
        description = "PostgreSQL schema to grant runtime privileges on.";
      };

      tablePrivileges = mkOption {
        type = types.listOf types.str;
        default = ["SELECT" "INSERT" "UPDATE" "DELETE"];
        description = "Table privileges granted to runtimeRole on all current tables in schema.";
      };

      sequencePrivileges = mkOption {
        type = types.listOf types.str;
        default = ["USAGE" "SELECT" "UPDATE"];
        description = "Sequence privileges granted to runtimeRole on all current sequences in schema.";
      };
    };
  };

  postgresType = types.submodule {
    options = {
      enable = mkEnableOption "PostgreSQL migration helpers";

      databaseUrl = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "PostgreSQL connection URL used by generated grant commands.";
      };

      setupUnits = mkOption {
        type = types.listOf types.str;
        default = [];
        example = ["postgresql-setup.service"];
        description = "PostgreSQL setup units the migration must run after and require.";
      };

      package = mkOption {
        type = types.package;
        default =
          if config.services.postgresql.enable or false
          then config.services.postgresql.package
          else pkgs.postgresql;
        defaultText = "config.services.postgresql.package or pkgs.postgresql";
        description = "PostgreSQL package providing psql for generated helper commands.";
      };

      grants = mkOption {
        type = grantType;
        default = {};
        description = "Optional grants applied after the migration command succeeds.";
      };

      database = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Project database name. Defaults to postgres.provision.database when provisioning is enabled.";
      };

      superuserExtensions = mkOption {
        type = types.listOf (types.strMatching "[A-Za-z_][A-Za-z0-9_-]*");
        default = [];
        example = ["postgis"];
        description = ''
          Extensions only a superuser may create (for example postgis). The apply unit runs
          `CREATE EXTENSION IF NOT EXISTS` for each as the PostgreSQL superuser, in database
          `postgres.database`, before the non-superuser owner's migration command. It connects
          to the cluster `services.postgresql` configures: `settings.unix_socket_directories`
          (default `/run/postgresql`) and `settings.port`, never the project environment.
          Because the extension is created there, evaluation requires the project's own targets
          to be that cluster too: `postgres.provision.socketDirectory`/`port`,
          `environment.PGHOST`/`PGPORT` and the host/port named by `postgres.databaseUrl` must
          match it. A URL that names host or port more than once (a repeated query keyword, or
          both the authority and the query) is refused as ambiguous, as are query keys that
          could select another cluster (`hostaddr`, `service`, ...), percent-encoded query keys
          and multiple hosts. Only `postgres://`/`postgresql://` URIs can be verified; a
          keyword/value connection string is refused. Only a small set of non-targeting query
          keys is accepted, and `PGSERVICE`, `PGSERVICEFILE`, `PGHOSTADDR` and `PGSYSCONFDIR`
          are refused in the project environment. Point the targets at the local cluster or set
          `superuserExtensions = []` and create the extension yourself. Rehearsals create the
          same extensions before restoring the production copy.
        '';
      };
    };
  };

  rehearsalType = types.submodule {
    options = {
      enable = mkEnableOption "the on-demand rehearsal unit (migrations and maintenance on a restored production copy)";

      source = {
        database = mkOption {
          type = types.nullOr types.str;
          default = null;
          description = "Live database to copy. Defaults to the project database.";
        };

        host = mkOption {
          type = types.str;
          default = "/run/postgresql";
          description = "Unix-socket directory of the live server. The unit user must authenticate without a password.";
        };

        user = mkOption {
          type = types.nullOr types.str;
          default = null;
          description = "PostgreSQL role for pg_dump when it differs from the unit's OS user.";
        };
      };

      owner = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Non-superuser owner role created in the copy. Defaults to postgres.provision.ownerRole, then the project user.";
      };

      superuser = mkOption {
        type = types.str;
        default = "harbor_rehearsal_admin";
        description = ''
          Bootstrap superuser role `initdb` creates in the disposable cluster. It must
          differ from `owner`: a database cannot be restored for an owner that is the
          cluster's own superuser. It never exists in the source, so pick a name no
          production role uses.
        '';
      };

      user = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          OS user of the rehearsal unit (defaults to the project user; initdb refuses root).
          It must be able to pg_dump the live database over `source.host` without a password
          and write `workDirectory`. For example, grant it read access the way a read-only
          operator role is granted: `GRANT pg_read_all_data TO <role>;` (PostgreSQL 14+), or
          `GRANT SELECT ON ALL TABLES/SEQUENCES IN SCHEMA public` plus matching
          `ALTER DEFAULT PRIVILEGES FOR ROLE <owner>`; pg_dump also needs sequence state.
        '';
      };

      workDirectory = mkOption {
        type = types.strMatching "/[^\n]*";
        example = "/data/scratch/harbor-db-rehearsal";
        description = "Existing directory for the dump and disposable cluster. It needs space for both; each run's subdirectory is removed unless `keep` is set.";
      };

      package = mkOption {
        type = types.package;
        default =
          if config.services.postgresql.enable or false
          then config.services.postgresql.finalPackage
          else pkgs.postgresql;
        defaultText = "config.services.postgresql.finalPackage or pkgs.postgresql";
        description = "PostgreSQL package providing initdb, pg_ctl, pg_dump, pg_restore and psql, with the extensions the project needs.";
      };

      jobs = mkOption {
        type = types.ints.between 1 64;
        default = 4;
        description = "Parallel jobs for pg_dump and pg_restore.";
      };

      timeoutSeconds = mkOption {
        type = types.ints.between 1 86400;
        default = 14400;
        description = "Deadline for the whole rehearsal, excluding the bounded cleanup.";
      };

      probes = mkOption {
        type = types.listOf (types.submodule {
          options = {
            name = mkOption {type = types.str;};
            sql = mkOption {
              type = types.str;
              description = "Read-only SQL run as the owner after the steps; its output goes into the receipt.";
            };
          };
        });
        default = [];
        description = "SQL probes recorded in the receipt.";
      };

      keep = mkOption {
        type = types.bool;
        default = false;
        description = "Keep the (stopped) work directory for inspection instead of removing it.";
      };
    };
  };

  projectType = types.submodule ({name, ...}: {
    options = {
      enable = mkEnableOption "harbor-db project ${name}";

      description = mkOption {
        type = types.str;
        default = "${name} lifecycle operations";
        description = "Human-readable description for the generated lifecycle unit.";
      };

      runner = mkOption {
        type = runnerType;
        default = {};
        description = "Command runner used to apply and optionally check database state.";
      };

      operations = mkOption {
        type = types.attrsOf operationType;
        default = {};
        description = "Structured lifecycle operations. The runner shorthand becomes the default operation.";
      };

      user = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "User to run the migration command as.";
      };

      group = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Group to run the migration command as.";
      };

      environment = mkOption {
        type = types.attrsOf types.str;
        default = {};
        description = "Environment variables for generated migration units.";
      };

      path = mkOption {
        type = types.listOf types.package;
        default = [];
        description = "Packages added to PATH for generated migration units.";
      };

      loadCredentials = mkOption {
        type = types.listOf types.str;
        default = [];
        description = "Legacy systemd LoadCredential entries for generated lifecycle units.";
      };

      credentials = mkOption {
        type = types.attrsOf types.path;
        default = {};
        description = "Credential name to source-file mapping for generated lifecycle units.";
      };

      stateDirectory = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Optional systemd StateDirectory for generated lifecycle units.";
      };

      runtimeDirectory = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Optional systemd RuntimeDirectory for generated lifecycle units.";
      };

      after = mkOption {
        type = types.listOf types.str;
        default = [];
        description = "Additional units the generated migration unit should start after.";
      };

      requires = mkOption {
        type = types.listOf types.str;
        default = [];
        description = "Additional units required by the generated migration unit.";
      };

      wants = mkOption {
        type = types.listOf types.str;
        default = [];
        description = "Units wanted by the generated migration unit.";
      };

      runtimeUnits = mkOption {
        type = types.listOf types.str;
        default = [];
        description = "Runtime units ordered after and requiring the generated migration unit.";
      };

      serviceConfig = mkOption {
        type = types.attrs;
        default = {};
        description = "Additional or overriding systemd serviceConfig for generated lifecycle units.";
      };

      postgres = mkOption {
        type = postgresType;
        default = {};
        description = "PostgreSQL-specific ordering and post-operation helpers.";
      };

      rehearsal = mkOption {
        type = rehearsalType;
        default = {};
        description = ''
          On-demand `harbor-db-<name>-rehearse.service`: restore a copy of the live database
          into a disposable private cluster and run the runner's migrate/check steps and the
          `maintenance` operations as the non-superuser owner. Receipts land in
          `/var/lib/harbor-db-<name>-rehearse/`, the unit's own state directory. The unit has
          no timer and is never wanted by a target.
        '';
      };
    };
  });

  enabledMigrations = lib.filterAttrs (_: migration: migration.enable) cfg.migrations;
  enabledProjects = lib.filterAttrs (_: project: project.enable) cfg.projects;

  runnerConfigured = runner: runner.command != null || runner.executable != null;

  projectOperations = project:
    (lib.optionalAttrs (runnerConfigured project.runner) {
      default = {
        enable = true;
        kind = "database";
        lifecycle = "ensure";
        backend =
          if project.postgres.enable
          then "postgres"
          else "generic";
        phase = "schema";
        safety = "automatic";
        inherit (project) runner;
        dependsOn = [];
        credentials = {};
        loadCredentials = [];
        stateDirectory = null;
        runtimeDirectory = null;
        after = [];
        requires = [];
        wants = [];
        runtimeUnits = [];
        beforeUnits = [];
        requiredByUnits = [];
        serviceConfig = {};
      };
    })
    // project.operations;

  enabledOperations = project:
    lib.filterAttrs (_: operation: operation.enable) (projectOperations project);

  projectHasChecks = project:
    lib.any
    (operation: operation.runner.checkCommand != null || operation.runner.checkArgs != null)
    (lib.attrValues (enabledOperations project));

  operationValues = project: lib.attrValues (enabledOperations project);

  projectCredentialSources = project:
    lib.foldl'
    (sources: operation: sources // operation.credentials)
    project.credentials
    (operationValues project);

  projectUnitList = field: project:
    lib.unique ((project.${field} or []) ++ lib.concatMap (operation: operation.${field}) (operationValues project));

  projectDirectoryConfig = project: let
    stateDirectories = lib.unique (
      lib.optional (project.stateDirectory != null) project.stateDirectory
      ++ lib.concatMap (operation: lib.optional (operation.stateDirectory != null) operation.stateDirectory) (operationValues project)
    );
    runtimeDirectories = lib.unique (
      lib.optional (project.runtimeDirectory != null) project.runtimeDirectory
      ++ lib.concatMap (operation: lib.optional (operation.runtimeDirectory != null) operation.runtimeDirectory) (operationValues project)
    );
  in
    (lib.optionalAttrs (stateDirectories != []) {StateDirectory = stateDirectories;})
    // (lib.optionalAttrs (runtimeDirectories != []) {RuntimeDirectory = runtimeDirectories;});

  sqlLiteral = value: "'" + builtins.replaceStrings ["'"] ["''"] value + "'";

  fullCommandSpec = name: suffix: command: let
    script = pkgs.writeShellScript "harbor-db-${name}-${suffix}" ''
      set -eu
      ${command}
    '';
  in {
    program = "${script}";
    args = [];
    environment = {};
  };

  withCredentialReferences = runner: {
    credential_args = runner.credentialArgs;
    credential_environment = runner.credentialEnvironment;
  };

  runnerCommandSpec = name: suffix: runner: args:
    if runner.command != null
    then (fullCommandSpec name suffix runner.command) // (withCredentialReferences runner)
    else
      {
        program =
          if runner.package != null
          then "${runner.package}/${runner.executable}"
          else runner.executable;
        inherit args;
        environment = {};
      }
      // (withCredentialReferences runner);

  runnerCheckSpec = name: runner:
    if runner.checkCommand != null
    then (fullCommandSpec name "check" runner.checkCommand) // (withCredentialReferences runner)
    else if runner.checkArgs != null
    then runnerCommandSpec name "check" (runner // {command = null;}) runner.checkArgs
    else null;

  grantApplySpec = _name: project: {
    program = "${project.postgres.package}/bin/psql";
    args = [
      project.postgres.databaseUrl
      "-v"
      "ON_ERROR_STOP=1"
      "-c"
      "GRANT USAGE ON SCHEMA ${sqlIdentifier project.postgres.grants.schema} TO ${sqlIdentifier project.postgres.grants.runtimeRole};"
      "-c"
      "GRANT ${lib.concatStringsSep ", " project.postgres.grants.tablePrivileges} ON ALL TABLES IN SCHEMA ${sqlIdentifier project.postgres.grants.schema} TO ${sqlIdentifier project.postgres.grants.runtimeRole};"
      "-c"
      "GRANT ${lib.concatStringsSep ", " project.postgres.grants.sequencePrivileges} ON ALL SEQUENCES IN SCHEMA ${sqlIdentifier project.postgres.grants.schema} TO ${sqlIdentifier project.postgres.grants.runtimeRole};"
    ];
    environment = {};
  };

  grantCheckSpec = project: let
    grants = project.postgres.grants;
    tableChecks = map (privilege: "COALESCE((SELECT bool_and(has_table_privilege(${sqlLiteral grants.runtimeRole}, format('%I.%I', schemaname, tablename), ${sqlLiteral privilege})) FROM pg_tables WHERE schemaname = ${sqlLiteral grants.schema}), true)") grants.tablePrivileges;
    sequenceChecks = map (privilege: "COALESCE((SELECT bool_and(has_sequence_privilege(${sqlLiteral grants.runtimeRole}, format('%I.%I', sequence_schema, sequence_name), ${sqlLiteral privilege})) FROM information_schema.sequences WHERE sequence_schema = ${sqlLiteral grants.schema}), true)") grants.sequencePrivileges;
    checks =
      [
        "has_schema_privilege(${sqlLiteral grants.runtimeRole}, ${sqlLiteral grants.schema}, 'USAGE')"
      ]
      ++ tableChecks
      ++ sequenceChecks;
  in {
    program = "${project.postgres.package}/bin/psql";
    args = [
      project.postgres.databaseUrl
      "-v"
      "ON_ERROR_STOP=1"
      "-tAc"
      "SELECT ${lib.concatStringsSep " AND " checks};"
    ];
    environment = {};
  };

  operationToPlan = name: operation: {
    id = name;
    inherit (operation) kind;
    inherit (operation) lifecycle;
    inherit (operation) backend;
    inherit (operation) phase;
    inherit (operation) safety;
    apply = runnerCommandSpec name "apply" operation.runner operation.runner.args;
    check = runnerCheckSpec name operation.runner;
    depends_on = operation.dependsOn;
  };

  projectPlan = name: project: let
    operations = enabledOperations project;
    baseOperations = lib.mapAttrsToList operationToPlan operations;
    grantOperation = lib.optional (project.postgres.enable && project.postgres.grants.enable) {
      id = "postgres-grants";
      kind = "database";
      lifecycle = "ensure";
      backend = "postgres";
      phase = "schema";
      safety = "automatic";
      apply = grantApplySpec name project;
      check = grantCheckSpec project;
      depends_on = ["default"];
    };
  in
    pkgs.writeText "harbor-db-${name}-plan.json" (builtins.toJSON {
      version = 1;
      inherit name;
      operations = baseOperations ++ grantOperation;
    });

  projectApplyCommand = name: project:
    assert cfg.package != null;
    let
      command = lib.escapeShellArgs (map toString [
        "${toString cfg.package}/bin/harbor-db"
        "apply"
        "--manifest"
        (projectPlan name project)
      ]);
    in "${pkgs.writeShellScript "harbor-db-${name}-apply" ''
      set -eu
      exec ${command}
    ''}";

  projectCheckCommand = name: project:
    assert cfg.package != null;
    let
      command = lib.escapeShellArgs (map toString [
        "${toString cfg.package}/bin/harbor-db"
        "check"
        "--manifest"
        (projectPlan name project)
      ]);
    in "${pkgs.writeShellScript "harbor-db-${name}-check" ''
      set -eu
      exec ${command}
    ''}";

  restoreOperationIds = _name: project:
    lib.attrNames (lib.filterAttrs (_: operation: operation.lifecycle == "restore") (enabledOperations project));

  projectRestoreCommand = name: project:
    assert cfg.package != null;
    let
      command = lib.escapeShellArgs (map toString ([
          "${toString cfg.package}/bin/harbor-db"
          "restore"
          "--manifest"
          (projectPlan name project)
        ]
        ++ lib.concatMap (operation: ["--operation" operation]) (restoreOperationIds name project) ++ ["--confirm"]));
    in "${pkgs.writeShellScript "harbor-db-${name}-restore" ''
      set -eu
      exec ${command}
    ''}";

  projectDatabase = project:
    if project.postgres.database != null
    then project.postgres.database
    else if project.postgres.provision.enable
    then project.postgres.provision.database
    else null;

  # `superuserExtensions` are created by the local cluster's superuser, so the
  # pre-start targets the cluster `services.postgresql` configures. nixpkgs
  # builds PostgreSQL with /run/postgresql as its default socket directory.
  localPostgresSuperuser = config.services.postgresql.superUser or "postgres";
  localPostgresSettings = config.services.postgresql.settings or {};
  # The server setting is a comma-separated list; psql takes one directory.
  localPostgresSocketDirectory = lib.trim (lib.head (lib.splitString "," (toString (localPostgresSettings.unix_socket_directories or "/run/postgresql"))));
  localPostgresPort = toString (localPostgresSettings.port or 5432);

  # Query keys the local-cluster guard can leave to libpq: they do not select a
  # cluster. host/port are verified separately; any other key (hostaddr,
  # service, target_session_attrs, passfile, ...) is refused rather than
  # emulated, so the guard fails closed.
  permittedUrlKeys = ["application_name" "connect_timeout" "dbname" "options" "sslmode" "user"];

  # The host and port a `postgres.databaseUrl` names. Only `postgres://` and
  # `postgresql://` URIs are verifiable: a keyword/value conninfo string yields
  # no targets and is refused. libpq parses the query
  # after the FIRST `?` and keeps the LAST repeated keyword, so a repeated
  # keyword, or one named in both the authority and the query, is ambiguous:
  # refuse it instead of emulating precedence.
  databaseUrlTarget = url: let
    queryString = lib.concatStringsSep "?" (lib.tail (lib.splitString "?" url));
    pairs = lib.filter (pair: pair != "") (lib.splitString "&" queryString);
    keys = lib.unique (map (pair: lib.head (lib.splitString "=" pair)) pairs);
    parameters = parameter: lib.filter (pair: lib.hasPrefix "${parameter}=" pair) pairs;
    parameterValues = parameter: map (pair: lib.removePrefix "${parameter}=" pair) (parameters parameter);
    withoutScheme = lib.removePrefix "postgresql://" (lib.removePrefix "postgres://" url);
    hasScheme = withoutScheme != url;
    # The authority ends at the first `/` or `?` (`postgres://?host=...` has none).
    authority = lib.head (lib.splitString "?" (lib.head (lib.splitString "/" withoutScheme)));
    # `[user[:password]@]host[:port]`; the last `@` keeps userinfo out.
    hostPortString = lib.last (lib.splitString "@" authority);
    hostPort = lib.splitString ":" hostPortString;
    authorityHost = lib.optionalString hasScheme (lib.head hostPort);
    authorityPort = lib.optionalString (hasScheme && lib.length hostPort > 1) (lib.last hostPort);
    hostValues = parameterValues "host";
    portValues = parameterValues "port";
    # libpq accepts a percent-encoded socket directory (`host=%2Frun%2Fpostgresql`).
    decode = value: lib.replaceStrings ["%2F" "%2f"] ["/" "/"] value;
  in {
    host = decode (
      if hostValues != []
      then lib.last hostValues
      else authorityHost
    );
    port =
      if portValues != []
      then lib.last portValues
      else authorityPort;
    ambiguous =
      lib.optional (!(lib.hasPrefix "postgres://" url) && !(lib.hasPrefix "postgresql://" url)) "postgres.databaseUrl is not a postgres:// or postgresql:// URI and cannot be verified"
      ++ map (key: "postgres.databaseUrl query key ${key} is percent-encoded and cannot be verified") (lib.filter (key: lib.hasInfix "%" key) keys)
      ++ map (key: "postgres.databaseUrl query key ${key} can select another cluster and is not verified") (lib.filter (key: !(lib.hasInfix "%" key) && !(lib.elem key permittedUrlKeys) && !(lib.elem key ["host" "port"])) keys)
      ++ lib.optional (lib.hasInfix "," hostPortString || lib.any (value: lib.hasInfix "," value) (hostValues ++ portValues)) "postgres.databaseUrl names multiple hosts or ports, which cannot be verified"
      ++ lib.optional (lib.length (parameters "host") > 1) "postgres.databaseUrl repeats host in its query"
      ++ lib.optional (lib.length (parameters "port") > 1) "postgres.databaseUrl repeats port in its query"
      ++ lib.optional (authorityHost != "" && hostValues != []) "postgres.databaseUrl names host in both its authority and its query"
      ++ lib.optional (authorityPort != "" && portValues != []) "postgres.databaseUrl names port in both its authority and its query";
  };

  # Environment variables that select a cluster the local-cluster guard cannot
  # verify against its socket directory and port.
  unverifiableEnvironmentKeys = ["PGSERVICE" "PGSERVICEFILE" "PGHOSTADDR" "PGSYSCONFDIR"];

  # Every cluster target a project declares: structured provisioning, its
  # migration environment and its grant URL. `superuserExtensions` may only be
  # used when all of them are the local cluster the pre-start writes to.
  projectClusterTargets = project: let
    environment = project.environment;
    provision = project.postgres.provision;
    url = project.postgres.databaseUrl;
    urlTarget = databaseUrlTarget url;
  in
    (lib.optional provision.enable {
      source = "postgres.provision";
      host = provision.socketDirectory;
      port = toString provision.port;
    })
    ++ [
      {
        source = "environment";
        host = environment.PGHOST or null;
        port = environment.PGPORT or null;
      }
    ]
    ++ lib.optional (url != null) {
      source = "postgres.databaseUrl";
      inherit (urlTarget) host port;
    };

  clusterMismatches = project: let
    environment = project.environment;
  in
    map (key: "environment ${key} can select another cluster and is not verified") (lib.filter (key: builtins.hasAttr key environment) unverifiableEnvironmentKeys)
    ++ (
      if project.postgres.databaseUrl != null
      then (databaseUrlTarget project.postgres.databaseUrl).ambiguous
      else []
    )
    ++ lib.concatMap (target:
      (lib.optional (target.host != null && target.host != "" && target.host != localPostgresSocketDirectory) "${target.source} host ${target.host} (the local socket directory is ${localPostgresSocketDirectory})")
      ++ (lib.optional (target.port != null && target.port != "" && target.port != localPostgresPort) "${target.source} port ${target.port} (the local port is ${localPostgresPort})"))
    (projectClusterTargets project);

  # Untrusted extensions must exist before the non-superuser owner migrates.
  # `+` runs the line unsandboxed as root so it can drop to the superuser; it
  # belongs to the apply unit only, so readiness checks stay read-only. The
  # project environment reaches the whole unit, and runuser keeps it, so psql
  # gets a cleared environment: PGUSER or PGHOST would otherwise retarget or
  # fail the superuser connection. `-U` names the superuser explicitly, and
  # `-h`/`-p` name the local cluster, because the cleared environment no
  # longer carries a project PGPORT or PGHOST.
  superuserExtensionsPreStart = project:
    lib.optional (project.postgres.superuserExtensions != []) ("+"
      + lib.escapeShellArgs ([
          "${pkgs.util-linux}/bin/runuser"
          "-u"
          localPostgresSuperuser
          "--"
          "${pkgs.coreutils}/bin/env"
          "-i"
          "${project.postgres.package}/bin/psql"
          "-X"
          "-U"
          localPostgresSuperuser
          "-h"
          localPostgresSocketDirectory
          "-p"
          localPostgresPort
          "-v"
          "ON_ERROR_STOP=1"
          "-d"
          (toString (projectDatabase project))
        ]
        ++ lib.concatMap (extension: ["-c" "CREATE EXTENSION IF NOT EXISTS \"${extension}\""]) project.postgres.superuserExtensions));

  rehearsalProjects = lib.filterAttrs (_: project: project.rehearsal.enable) enabledProjects;

  rehearsalOwner = project:
    if project.rehearsal.owner != null
    then project.rehearsal.owner
    else if project.postgres.provision.enable
    then project.postgres.provision.ownerRole
    else project.user;

  rehearsalUser = project:
    if project.rehearsal.user != null
    then project.rehearsal.user
    else project.user;

  rehearsalDatabase = project:
    if project.rehearsal.source.database != null
    then project.rehearsal.source.database
    else projectDatabase project;

  rehearsalSuperuser = project: project.rehearsal.superuser;

  # Rehearsal owns its state directory: systemd would otherwise recursively
  # chown the project's production state to a distinct rehearsal.user.
  rehearsalStateDirectory = name: "harbor-db-${name}-rehearse";

  rehearsalReceiptDirectory = name: "/var/lib/${rehearsalStateDirectory name}";

  # The rehearsal engine owns the connection, so unit environment that would
  # retarget it is dropped; credentials cannot be reproduced and are rejected.
  rehearsalStepEnvironment = project:
    lib.filterAttrs (key: _: key != "DATABASE_URL" && !(lib.hasPrefix "PG" key)) project.environment;

  rehearsalMaintenanceOperations = project: let
    maintenance = lib.filterAttrs (_: operation: operation.phase == "maintenance") (enabledOperations project);
    ordered = lib.toposort (a: b: lib.elem a.name b.value.dependsOn) (lib.mapAttrsToList lib.nameValuePair maintenance);
    # ponytail: dependsOn cycles are reported by `harbor-db apply`; here they fall back to name order.
  in
    if ordered ? result
    then ordered.result
    else lib.mapAttrsToList lib.nameValuePair maintenance;

  rehearsalSteps = name: project: let
    argv = spec: [spec.program] ++ spec.args;
    step = stepName: kind: spec: {
      name = stepName;
      inherit kind;
      argv = argv spec;
      env = rehearsalStepEnvironment project;
    };
    checkStep = stepName: runner: lib.optional (runnerCheckSpec name runner != null) (step stepName "check" (runnerCheckSpec name runner));
    runnerSteps =
      [(step "migrate" "migrate" (runnerCommandSpec name "apply" project.runner project.runner.args))]
      ++ checkStep "check" project.runner;
    maintenanceSteps =
      lib.concatMap (operation:
        [(step "maintenance-${operation.name}" "maintenance" (runnerCommandSpec operation.name "apply" operation.value.runner operation.value.runner.args))]
        ++ checkStep "maintenance-${operation.name}-check" operation.value.runner)
      (rehearsalMaintenanceOperations project);
  in
    runnerSteps ++ maintenanceSteps;

  rehearsalPlan = name: project: let
    rehearsal = project.rehearsal;
  in
    pkgs.writeText "harbor-db-${name}-rehearsal-plan.json" (builtins.toJSON {
      schema = "harbor-db.rehearsal-plan.v1";
      package = toString rehearsal.package;
      source.live =
        {
          host = rehearsal.source.host;
          database = rehearsalDatabase project;
        }
        // optionalAttrs (rehearsal.source.user != null) {user = rehearsal.source.user;};
      owner = rehearsalOwner project;
      superuser = rehearsalSuperuser project;
      database = projectDatabase project;
      superuser_extensions = project.postgres.superuserExtensions;
      steps = rehearsalSteps name project;
      probes = map (probe: {inherit (probe) name sql;}) rehearsal.probes;
      work_directory = rehearsal.workDirectory;
      timeout_seconds = rehearsal.timeoutSeconds;
      jobs = rehearsal.jobs;
      keep = rehearsal.keep;
    });

  rehearsalService = name: project: let
    rehearsal = project.rehearsal;
  in {
    description = "${project.description} rehearsal on a restored production copy";
    after = project.postgres.setupUnits;
    inherit (project) path;
    # On demand only: no timer and no wantedBy, and activation never starts it.
    restartIfChanged = false;
    stopIfChanged = false;
    serviceConfig =
      {
        Type = "oneshot";
        User = rehearsalUser project;
        StateDirectory = rehearsalStateDirectory name;
        ExecStart = lib.escapeShellArgs (map toString [
          "${toString cfg.package}/bin/harbor-db-rehearse"
          "--plan"
          (rehearsalPlan name project)
          "--receipt-dir"
          (rehearsalReceiptDirectory name)
        ]);
        # The engine's own deadline plus its bounded cluster cleanup.
        TimeoutStartSec = rehearsal.timeoutSeconds + 600;
        NoNewPrivileges = true;
        PrivateTmp = true;
        ProtectHome = true;
        ProtectSystem = "strict";
        ReadWritePaths = [rehearsal.workDirectory];
      }
      // optionalAttrs (project.group != null) {Group = project.group;};
  };

  projectToMigration = name: project: {
    enable = true;
    inherit (project) description user group environment path;
    preStart = superuserExtensionsPreStart project;
    loadCredentials = project.loadCredentials ++ lib.concatMap (operation: operation.loadCredentials) (operationValues project);
    credentials = projectCredentialSources project;
    command = projectApplyCommand name project;
    checkCommand =
      if projectHasChecks project
      then projectCheckCommand name project
      else null;
    restoreCommand =
      if restoreOperationIds name project != []
      then projectRestoreCommand name project
      else null;
    after = project.postgres.setupUnits ++ projectUnitList "after" project;
    requires = project.postgres.setupUnits ++ projectUnitList "requires" project;
    wants = projectUnitList "wants" project;
    beforeUnits = projectUnitList "beforeUnits" project ++ projectUnitList "runtimeUnits" project;
    requiredByUnits = projectUnitList "requiredByUnits" project ++ projectUnitList "runtimeUnits" project;
    serviceConfig =
      projectDirectoryConfig project
      // lib.foldl' (serviceConfig: operation: serviceConfig // operation.serviceConfig) {} (operationValues project)
      // project.serviceConfig;
  };

  serviceConfigFor = migration:
    {
      Type = "oneshot";
      NoNewPrivileges = true;
      PrivateTmp = true;
      ProtectHome = true;
      ProtectSystem = "strict";
    }
    // optionalAttrs (migration.user != null) {
      User = migration.user;
    }
    // optionalAttrs (migration.group != null) {
      Group = migration.group;
    }
    // optionalAttrs (migration.loadCredentials != [] || migration.credentials != {}) {
      LoadCredential = migration.loadCredentials ++ credentialEntries migration.credentials;
    }
    // optionalAttrs (migration.stateDirectory != null) {
      StateDirectory = migration.stateDirectory;
    }
    // optionalAttrs (migration.runtimeDirectory != null) {
      RuntimeDirectory = migration.runtimeDirectory;
    }
    // migration.serviceConfig;

  migrationService = _name: migration: {
    inherit (migration) description;
    inherit (migration) environment path;
    inherit (migration) after;
    inherit (migration) requires;
    inherit (migration) wants;
    before = migration.beforeUnits;
    requiredBy = migration.requiredByUnits;
    # A migration is a deployment gate, not a one-shot dependency that only
    # runs when an application happens to be started.  Want it from the
    # normal boot target so a corrected candidate gets another chance after a
    # previous migration failure, and restart it when its generated command
    # or manifest changes during NixOS activation.
    wantedBy = lib.optionals (migration.requiredByUnits != []) ["multi-user.target"];
    restartIfChanged = true;
    stopIfChanged = true;
    serviceConfig =
      serviceConfigFor migration
      // {
        ExecStart = migration.command;
      }
      // optionalAttrs (migration.preStart != []) {
        ExecStartPre = migration.preStart ++ lib.toList (migration.serviceConfig.ExecStartPre or []);
      };
  };

  runtimeActivationService = name: migration:
    mkIf (migration.requiredByUnits != []) {
      description = "Start ${migration.description} runtime units after a successful migration";
      after = ["harbor-db-${name}.service"];
      requires = ["harbor-db-${name}.service"];
      wantedBy = ["multi-user.target"];
      restartIfChanged = true;
      stopIfChanged = true;
      serviceConfig = {
        Type = "oneshot";
        ExecStart = pkgs.writeShellScript "harbor-db-${name}-start-runtime" ''
          set -eu
          for unit in ${lib.escapeShellArgs migration.requiredByUnits}; do
            ${pkgs.systemd}/bin/systemctl reset-failed "$unit" || true
            ${pkgs.systemd}/bin/systemctl start --no-block "$unit"
          done
        '';
      };
    };

  checkService = _name: migration:
    mkIf (migration.checkCommand != null) {
      description = "${migration.description} readiness check";
      inherit (migration) environment path;
      inherit (migration) after;
      inherit (migration) requires;
      inherit (migration) wants;
      serviceConfig =
        serviceConfigFor migration
        // {
          ExecStart = migration.checkCommand;
        };
    };

  restoreService = _name: migration: {
    description = "${migration.description} on-demand restore";
    inherit (migration) environment path;
    inherit (migration) after;
    inherit (migration) requires;
    inherit (migration) wants;
    restartIfChanged = true;
    stopIfChanged = true;
    serviceConfig =
      serviceConfigFor migration
      // {
        ExecStart = migration.restoreCommand;
      };
  };
in {
  imports = [
    ./application-provision.nix
    ./application-backup.nix
    ./application-transition.nix
    (lib.mkAliasOptionModule ["services" "harbor-db" "operations"] ["services" "harbor-db" "migrations"])
  ];

  options.services.harbor-db = {
    package = mkOption {
      type = types.nullOr types.package;
      default = null;
      description = "harbor-db package used for generated project plan units.";
    };

    migrations = mkOption {
      type = types.attrsOf migrationType;
      default = {};
      description = "Compatibility name for named lifecycle operations managed as systemd units.";
    };

    projects = mkOption {
      type = types.attrsOf projectType;
      default = {};
      description = "Higher-level generic project lifecycle definitions lowered into harbor-db operations.";
    };

    dataDirectories = mkOption {
      type = types.listOf (types.submodule {
        options = {
          path = mkOption {
            type = types.str;
            description = "Absolute path of the data directory.";
          };

          create = mkOption {
            type = types.bool;
            default = true;
            description = "Whether this is new provisionable state. Set false for adopted historical corpus roots; absence then fails activation.";
          };

          user = mkOption {
            type = types.str;
            default = "root";
            description = "Owner of the data directory.";
          };

          group = mkOption {
            type = types.str;
            default = "root";
            description = "Group owner of the data directory.";
          };

          mode = mkOption {
            type = types.str;
            default = "0750";
            description = "Mode of the data directory.";
          };
        };
      });
      default = [];
      description = "Data directories that must exist before any unit that bind-mounts them starts, on every boot and switch.";
    };
  };

  config = mkMerge [
    (mkIf (cfg.dataDirectories != []) {
      assertions = [
        {
          assertion = lib.all (dir: lib.hasPrefix "/" dir.path) cfg.dataDirectories;
          message = "services.harbor-db.dataDirectories: each path must be absolute";
        }
      ];

      # systemd-tmpfiles runs only at boot, ordered after local-fs.target.
      # The activation script covers live switches, where the dir would
      # otherwise be missing when a unit sets up its mount namespace.
      systemd.tmpfiles.rules =
        map (dir: "${
          if dir.create
          then "d"
          else "z"
        } ${dir.path} ${dir.mode} ${dir.user} ${dir.group} - -")
        cfg.dataDirectories;

      system.activationScripts.harbor-db-establish-data-directories = lib.stringAfter ["groups" "users"] (
        lib.concatMapStringsSep "\n" (dir:
          if dir.create
          then "install -d -o ${dir.user} -g ${dir.group} -m ${dir.mode} ${dir.path}"
          else "test -d ${lib.escapeShellArg dir.path} && test ! -L ${lib.escapeShellArg dir.path} || { echo ${lib.escapeShellArg ("Harbor-DB historical source missing: " + dir.path)} >&2; exit 1; }")
        cfg.dataDirectories
      );
    })

    (mkIf (enabledProjects != {}) {
      assertions = lib.flatten (lib.mapAttrsToList (name: project: let
          operations = enabledOperations project;
          credentialSources = projectCredentialSources project;
          operationAssertions = lib.flatten (lib.mapAttrsToList (operationName: operation: [
              {
                assertion = operation.runner.command != null || operation.runner.executable != null;
                message = "services.harbor-db.projects.${name}.operations.${operationName}: set runner.command or runner.executable";
              }
              {
                assertion = operation.runner.command != null || operation.runner.package == null || operation.runner.executable != null;
                message = "services.harbor-db.projects.${name}.operations.${operationName}: runner.package requires runner.executable when runner.command is unset";
              }
              {
                assertion = lib.all (dependency: builtins.hasAttr dependency operations) operation.dependsOn;
                message = "services.harbor-db.projects.${name}.operations.${operationName}: dependsOn references an unknown operation";
              }
              {
                assertion = lib.all (credential: builtins.hasAttr credential credentialSources) (operation.runner.credentialArgs ++ lib.attrValues operation.runner.credentialEnvironment);
                message = "services.harbor-db.projects.${name}.operations.${operationName}: credential references need a matching credentials entry";
              }
              {
                assertion = lib.all safeEnvironmentName (builtins.attrNames operation.runner.credentialEnvironment);
                message = "services.harbor-db.projects.${name}.operations.${operationName}: credential environment names must be portable ASCII identifiers";
              }
            ])
            operations);
        in
          [
            {
              assertion = operations != {} || project.postgres.provision.enable || project.backup.enable || project.transition.enable;
              message = "services.harbor-db.projects.${name}: configure runner or at least one enabled operation";
            }
            {
              assertion = cfg.package != null;
              message = "services.harbor-db.package must be set when a project uses generated plan units";
            }
            {
              assertion = lib.all safeCredentialName (builtins.attrNames credentialSources);
              message = "services.harbor-db.projects.${name}: credential names must be filename-safe ASCII IDs of 1..255 bytes, excluding '.' and '..'";
            }
            {
              assertion = lib.all safeEnvironmentName (builtins.attrNames project.environment);
              message = "services.harbor-db.projects.${name}: environment names must be portable ASCII identifiers";
            }
            {
              assertion = !project.postgres.grants.enable || project.postgres.enable;
              message = "services.harbor-db.projects.${name}: postgres.grants.enable requires postgres.enable";
            }
            {
              assertion = !project.postgres.grants.enable || project.postgres.databaseUrl != null;
              message = "services.harbor-db.projects.${name}: postgres.databaseUrl is required when postgres.grants.enable is set";
            }
            {
              assertion = !project.postgres.grants.enable || project.postgres.grants.runtimeRole != null;
              message = "services.harbor-db.projects.${name}: postgres.grants.runtimeRole is required when postgres.grants.enable is set";
            }
            {
              assertion = !project.postgres.grants.enable || builtins.hasAttr "default" operations;
              message = "services.harbor-db.projects.${name}: postgres grants require the default migration operation";
            }
            {
              assertion = !project.postgres.grants.enable || project.postgres.grants.tablePrivileges != [];
              message = "services.harbor-db.projects.${name}: postgres.grants.tablePrivileges must not be empty";
            }
            {
              assertion = !project.postgres.grants.enable || project.postgres.grants.sequencePrivileges != [];
              message = "services.harbor-db.projects.${name}: postgres.grants.sequencePrivileges must not be empty";
            }
            {
              assertion =
                !(projectHasChecks project)
                || lib.all
                (operation: operation.runner.checkCommand != null || operation.runner.checkArgs != null)
                (lib.attrValues operations);
              message = "services.harbor-db.projects.${name}: every enabled operation needs a read-only check when project checks are configured";
            }
            {
              assertion = project.postgres.superuserExtensions == [] || projectDatabase project != null;
              message = "services.harbor-db.projects.${name}: postgres.superuserExtensions needs postgres.database (or postgres.provision)";
            }
            {
              assertion = project.postgres.superuserExtensions == [] || clusterMismatches project == [];
              message = "services.harbor-db.projects.${name}.postgres.superuserExtensions: extensions are created in the local cluster (socket directory ${localPostgresSocketDirectory}, port ${localPostgresPort}), but this project targets ${lib.concatStringsSep ", " (clusterMismatches project)}; make the project target the local cluster or set superuserExtensions = []";
            }
          ]
          ++ lib.optionals project.rehearsal.enable [
            {
              assertion = runnerConfigured project.runner;
              message = "services.harbor-db.projects.${name}.rehearsal: set runner.command or runner.executable; its migrate and check steps are what gets rehearsed";
            }
            {
              assertion = rehearsalDatabase project != null && projectDatabase project != null;
              message = "services.harbor-db.projects.${name}.rehearsal: set postgres.database (or postgres.provision, or rehearsal.source.database) so the rehearsal knows the database";
            }
            {
              assertion = rehearsalOwner project != null && rehearsalUser project != null;
              message = "services.harbor-db.projects.${name}.rehearsal: set rehearsal.owner and rehearsal.user, or the project user";
            }
            {
              assertion = rehearsalSuperuser project != rehearsalOwner project;
              message = "services.harbor-db.projects.${name}.rehearsal: rehearsal.superuser must differ from the owner role; set rehearsal.superuser to another name";
            }
            {
              assertion = rehearsalStateDirectory name != project.stateDirectory;
              message = "services.harbor-db.projects.${name}.rehearsal: the rehearsal unit must not share the project state directory";
            }
            {
              assertion = lib.all (runner: runner.credentialArgs == [] && runner.credentialEnvironment == {}) ([project.runner] ++ map (operation: operation.value.runner) (rehearsalMaintenanceOperations project));
              message = "services.harbor-db.projects.${name}.rehearsal: rehearsed runners cannot use credentials; the copy must not need production secrets";
            }
          ]
          ++ operationAssertions)
        enabledProjects);

      services.harbor-db.migrations = lib.mapAttrs projectToMigration (lib.filterAttrs (_: project: enabledOperations project != {}) enabledProjects);

      systemd.services = lib.mapAttrs' (name: project: lib.nameValuePair "harbor-db-${name}-rehearse" (rehearsalService name project)) rehearsalProjects;
    })

    (mkIf (enabledMigrations != {}) {
      assertions = lib.flatten (lib.mapAttrsToList (name: migration: [
          {
            assertion = builtins.match "[A-Za-z0-9_.@-]+" name != null;
            message = "services.harbor-db.migrations.${name}: migration names must be valid systemd unit-name fragments";
          }
          {
            assertion = lib.all safeCredentialName (builtins.attrNames migration.credentials);
            message = "services.harbor-db.migrations.${name}: credential names must be filename-safe ASCII IDs of 1..255 bytes, excluding '.' and '..'";
          }
          {
            assertion = lib.all safeEnvironmentName (builtins.attrNames migration.environment);
            message = "services.harbor-db.migrations.${name}: environment names must be portable ASCII identifiers";
          }
        ])
        enabledMigrations);

      systemd.services =
        mkMerge
        [
          (lib.mapAttrs' (name: migration:
              lib.nameValuePair "harbor-db-${name}" (migrationService name migration))
            enabledMigrations)
          (lib.mapAttrs' (name: migration:
              lib.nameValuePair "harbor-db-${name}-check" (checkService name migration))
            enabledMigrations)
          (lib.mapAttrs' (name: migration:
              lib.nameValuePair "harbor-db-${name}-restore" (restoreService name migration))
            (lib.filterAttrs (_: migration: migration.restoreCommand != null) enabledMigrations))
          (lib.mapAttrs' (name: migration:
              lib.nameValuePair "harbor-db-${name}-activate" (runtimeActivationService name migration))
            enabledMigrations)
        ];
    })
  ];
}
