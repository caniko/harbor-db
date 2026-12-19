{
  lib,
  module,
  pkgs,
}: let
  secretValue = "module-eval-secret";
  secretFile = pkgs.writeText "harbor-db-module-eval-secret" secretValue;
  rawCommand = pkgs.writeShellScript "harbor-db-module-eval-raw" "exit 0";
  runner = pkgs.writeShellScriptBin "module-eval-runner" "exit 0";
  evaluate = additional:
    import (pkgs.path + "/nixos/lib/eval-config.nix") {
      system = pkgs.stdenv.hostPlatform.system;
      modules = [
        module
        {
          system.stateVersion = "24.11";
          boot.loader.grub.devices = ["/dev/vda"];
          fileSystems."/" = {
            device = "/dev/vda";
            fsType = "ext4";
          };
          services.harbor-db.package = pkgs.writeShellScriptBin "harbor-db" "exit 0";
          services.harbor-db.operations.raw = {
            enable = true;
            command = "${rawCommand}";
            checkCommand = "${rawCommand}";
            credentials.token = secretFile;
            stateDirectory = "harbor-db-raw";
            runtimeDirectory = "harbor-db-raw";
          };
          services.harbor-db.projects.demo = {
            enable = true;
            operations.ensure = {
              enable = true;
              kind = "credential";
              lifecycle = "ensure";
              credentials.token = secretFile;
              runner = {
                package = runner;
                executable = "bin/module-eval-runner";
                args = ["ensure"];
                checkArgs = ["check"];
                credentialEnvironment.TOKEN_FILE = "token";
              };
              stateDirectory = "harbor-db-module-eval";
              runtimeDirectory = "harbor-db-module-eval";
              after = ["network-online.target"];
              requires = ["network-online.target"];
              runtimeUnits = ["demo-app.service"];
            };
            operations.restore = {
              enable = true;
              lifecycle = "restore";
              safety = "operator_confirmed";
              runner = {
                command = "systemctl start demo-helper.service";
                checkCommand = "test -f /var/lib/harbor-db-restore-healed";
              };
            };
          };
          users.users.rehearsed = {
            isSystemUser = true;
            group = "rehearsed";
          };
          users.groups.rehearsed = {};
          services.harbor-db.projects.rehearsed = {
            enable = true;
            user = "rehearsed";
            stateDirectory = "harbor-db-rehearsed";
            # The rehearsal engine owns the connection: these must not reach steps,
            # and PGUSER must not reach the privileged superuser pre-start either.
            environment = {
              RUST_LOG = "info";
              DATABASE_URL = "postgres:///live";
              PGHOST = "/run/postgresql";
              PGUSER = "rehearsed_owner";
            };
            runner = {
              package = runner;
              executable = "bin/module-eval-runner";
              args = ["migrate"];
              checkArgs = ["check"];
            };
            operations.reindex = {
              enable = true;
              phase = "maintenance";
              safety = "operator_confirmed";
              runner = {
                package = runner;
                executable = "bin/module-eval-runner";
                args = ["reindex"];
                checkArgs = ["check"];
              };
            };
            postgres = {
              enable = true;
              database = "rehearsed_db";
              superuserExtensions = ["postgis"];
            };
            rehearsal = {
              enable = true;
              owner = "rehearsed_owner";
              workDirectory = "/var/tmp/harbor-rehearsal";
              probes = [
                {
                  name = "rows";
                  sql = "select 1";
                }
              ];
            };
          };
          services.harbor-db.dataDirectories = [
            {
              path = "/var/lib/harbor-db-data";
              user = "postgres";
              group = "postgres";
              mode = "0700";
            }
          ];
        }
        additional
      ];
    };
  eval = evaluate {};
  failed = evaluation: builtins.filter (item: !item.assertion) evaluation.config.assertions;
  rejected = evaluation: fragment: lib.any (item: lib.hasInfix fragment item.message) (failed evaluation);
  credentialNames = ["" "." ".." "../token" (lib.concatStrings (lib.replicate 256 "a"))];
  credentials = name: {
    enable = true;
    credentials.${name} = secretFile;
    runner.executable = "${runner}/bin/module-eval-runner";
    runner.credentialArgs = [name];
  };
  service = eval.config.systemd.services.harbor-db-demo;
  checkService = eval.config.systemd.services.harbor-db-demo-check;
  restoreService = eval.config.systemd.services.harbor-db-demo-restore;
  rehearseService = eval.config.systemd.services.harbor-db-rehearsed-rehearse;
  rehearsedApply = eval.config.systemd.services.harbor-db-rehearsed;
  rehearsedCheck = eval.config.systemd.services.harbor-db-rehearsed-check;
  rawService = eval.config.systemd.services.harbor-db-raw;
in
  (import ./eval-checks.nix {inherit pkgs;}).mkEvalCheck {
    name = "harbor-db-module-eval";
    resultMessage = "harbor-db generic lifecycle module keeps credentials out of plans";
    # Inspect realized artifacts in the builder rather than during evaluation.
    nativeBuildInputs = [pkgs.python3];
    runtimeScript = ''
      python3 - ${lib.escapeShellArgs [service.serviceConfig.ExecStart restoreService.serviceConfig.ExecStart secretValue (toString secretFile) rehearseService.serviceConfig.ExecStart]} "$out/assertions.json" <<'PY'
      import json
      from pathlib import Path
      import shlex
      import sys

      apply_path, restore_path, secret_value, secret_source, rehearse_exec, evidence_path = sys.argv[1:]

      def command(path):
          commands = []
          for line in Path(path).read_text().splitlines():
              tokens = shlex.split(line, comments=True)
              if tokens and tokens[0] == "exec":
                  commands.append(tokens[1:])
          if len(commands) != 1:
              raise RuntimeError(f"{path}: expected exactly one exec command")
          return commands[0]

      def values(tokens, option):
          result = []
          for index, token in enumerate(tokens):
              if token == option:
                  if index + 1 == len(tokens) or tokens[index + 1].startswith("--"):
                      raise RuntimeError(f"missing value for {option}")
                  result.append(tokens[index + 1])
          return result

      apply_command = command(apply_path)
      restore_command = command(restore_path)
      manifests = values(apply_command, "--manifest")
      if len(manifests) != 1 or apply_command[1:2] != ["apply"]:
          raise RuntimeError("apply command must select exactly one manifest")
      plan_text = Path(manifests[0]).read_text()
      plan = json.loads(plan_text)
      if type(plan.get("version")) is not int or plan["version"] != 1:
          raise RuntimeError("generated plan must have explicit version 1")

      passed = []

      def check(name, condition, message):
          if not condition:
              raise RuntimeError(f"{name}: {message}")
          passed.append({"name": name, "message": message})

      check(
          "credential-value-is-not-in-plan",
          secret_value not in plan_text and secret_source not in plan_text,
          "credential contents must not be serialized into the generated plan",
      )
      operations = {operation["id"]: operation for operation in plan["operations"]}
      credential_commands = [operations["ensure"][kind] for kind in ("apply", "check")]
      check(
          "credential-reference-is-a-file-path",
          "credential_environment" in plan_text and "token" in plan_text
          and all(spec["credential_environment"] == {"TOKEN_FILE": "token"}
                  and spec["credential_args"] == [] and spec["environment"] == {}
                  for spec in credential_commands),
          "plans must contain only the credential name reference",
      )
      selected = values(restore_command, "--operation")
      expected = [operation["id"] for operation in plan["operations"]
                  if operation["lifecycle"] == "restore"]
      check(
          "restore-targets-only-restore-operations",
          restore_command[1:2] == ["restore"]
          and values(restore_command, "--manifest") == manifests
          and selected == expected == ["restore"]
          and restore_command.count("--confirm") == 1
          and "ensure" not in selected,
          "the restore command must select exactly the restore-lifecycle operations",
      )
      rehearse = shlex.split(rehearse_exec)
      rehearse_plan = json.loads(Path(values(rehearse, "--plan")[0]).read_text())
      steps = {step["name"]: step for step in rehearse_plan["steps"]}
      check(
          "rehearsal-plan-is-the-documented-schema",
          rehearse_plan["schema"] == "harbor-db.rehearsal-plan.v1"
          and rehearse_plan["source"] == {"live": {"host": "/run/postgresql", "database": "rehearsed_db"}}
          and (rehearse_plan["owner"], rehearse_plan["database"]) == ("rehearsed_owner", "rehearsed_db")
          and rehearse_plan["superuser"] == "harbor_rehearsal_admin"
          and rehearse_plan["superuser"] != rehearse_plan["owner"]
          and rehearse_plan["superuser_extensions"] == ["postgis"]
          and rehearse_plan["probes"] == [{"name": "rows", "sql": "select 1"}]
          and rehearse_plan["work_directory"] == "/var/tmp/harbor-rehearsal"
          and rehearse_plan["package"].startswith("/nix/store/")
          and (rehearse_plan["jobs"], rehearse_plan["timeout_seconds"], rehearse_plan["keep"]) == (4, 14400, False),
          "the plan must carry the live source, owner, a distinct bootstrap superuser, extensions, probes, limits and package",
      )
      check(
          "rehearsal-steps-are-the-runner-and-maintenance-operations",
          [(name, step["kind"], step["argv"][1:]) for name, step in steps.items()]
          == [("migrate", "migrate", ["migrate"]), ("check", "check", ["check"]),
              ("maintenance-reindex", "maintenance", ["reindex"]),
              ("maintenance-reindex-check", "check", ["check"])],
          "steps must be the runner migrate/check followed by each maintenance operation and its check, nothing else",
      )
      check(
          "rehearsal-step-environment-cannot-retarget-the-connection",
          all(step["env"] == {"RUST_LOG": "info"} for step in steps.values()),
          "project environment reaches steps except DATABASE_URL and PG* variables",
      )
      check(
          "rehearsal-receipts-live-under-its-own-state-directory",
          values(rehearse, "--receipt-dir") == ["/var/lib/harbor-db-rehearsed-rehearse"],
          "receipts must be written to the rehearsal unit's own state directory, not the project's",
      )
      evidence = Path(evidence_path)
      evidence.write_text(json.dumps(json.loads(evidence.read_text()) + passed) + "\n")
      PY
    '';
    assertions = [
      {
        name = "generated-credential-name-rejection";
        assertion = lib.all (name: rejected (evaluate {services.harbor-db.projects.extra = credentials name;}) "credential names") credentialNames;
        message = "Generated plans must reject empty, dot, parent, escaping and overlong credential names at evaluation.";
      }
      {
        name = "raw-migration-credential-name-rejection";
        assertion =
          lib.all (name:
            rejected (evaluate {
              services.harbor-db.migrations.extra = {
                enable = true;
                command = "${rawCommand}";
                credentials.${name} = secretFile;
              };
            }) "credential names")
          credentialNames;
        message = "Raw migration credential names must obey the same filename contract.";
      }
      {
        name = "valid-credential-name-boundaries";
        assertion = lib.all (name: failed (evaluate {services.harbor-db.projects.extra = credentials name;}) == []) [(lib.concatStrings (lib.replicate 255 "a")) ".token_09-v1"];
        message = "A 255-byte name and safe dot/underscore/hyphen names must remain admissible.";
      }
      {
        name = "generated-credential-environment-name-rejection";
        assertion = lib.all (key:
          rejected (evaluate {
            services.harbor-db.projects.extra = {
              enable = true;
              credentials.token = secretFile;
              runner.executable = "${runner}/bin/module-eval-runner";
              runner.credentialEnvironment.${key} = "token";
            };
          }) "environment names") ["" "BAD=NAME" "BAD NAME" "9NAME" "BAD-NAME"];
        message = "An evaluated generated plan must use portable environment names for credential paths.";
      }
      {
        name = "ordinary-environment-name-rejection";
        assertion = lib.all (key: let
          project = evaluate {
            services.harbor-db.projects.extra = {
              enable = true;
              runner.executable = "${runner}/bin/module-eval-runner";
              environment.${key} = "literal";
            };
          };
          migration = evaluate {
            services.harbor-db.migrations.extra = {
              enable = true;
              command = "${rawCommand}";
              environment.${key} = "literal";
            };
          };
        in
          rejected project "environment names" && rejected migration "environment names") ["" "BAD=NAME" "BAD NAME" "9NAME" "BAD-NAME"];
        message = "Project and raw migration ordinary environments must reject malformed keys before service generation.";
      }
      {
        name = "credential-load-is-per-operation-source";
        assertion = lib.elem "token:${secretFile}" service.serviceConfig.LoadCredential;
        message = "the operation credential source must be rendered as a systemd LoadCredential entry";
      }
      {
        name = "state-directory";
        assertion = service.serviceConfig.StateDirectory == ["harbor-db-module-eval"];
        message = "operation stateDirectory must reach systemd serviceConfig";
      }
      {
        name = "runtime-directory";
        assertion = service.serviceConfig.RuntimeDirectory == ["harbor-db-module-eval"];
        message = "operation runtimeDirectory must reach systemd serviceConfig";
      }
      {
        name = "dependency-gating";
        assertion = lib.elem "network-online.target" service.after && lib.elem "network-online.target" service.requires;
        message = "operation dependencies must gate the generated service";
      }
      {
        name = "runtime-gating";
        assertion = lib.elem "demo-app.service" service.requiredBy && lib.elem "demo-app.service" service.before;
        message = "runtime units must be ordered after and require successful lifecycle completion";
      }
      {
        name = "check-service-loads-credentials";
        assertion = lib.elem "token:${secretFile}" checkService.serviceConfig.LoadCredential;
        message = "read-only checks must receive the same systemd credentials";
      }
      {
        name = "check-command-is-present";
        assertion = checkService.serviceConfig.ExecStart != null;
        message = "ensure operations with checkArgs must expose a check unit";
      }
      {
        name = "raw-operation-credential-loading";
        assertion = lib.elem "token:${secretFile}" rawService.serviceConfig.LoadCredential;
        message = "the operations compatibility surface must load credentials per unit";
      }
      {
        name = "raw-operation-directories";
        assertion = rawService.serviceConfig.StateDirectory == "harbor-db-raw" && rawService.serviceConfig.RuntimeDirectory == "harbor-db-raw";
        message = "raw lifecycle operations must expose state and runtime directories";
      }
      {
        name = "data-directory-tmpfiles-rule";
        assertion = lib.elem "d /var/lib/harbor-db-data 0700 postgres postgres - -" eval.config.systemd.tmpfiles.rules;
        message = "dataDirectories must lower into a boot-time tmpfiles rule";
      }
      {
        name = "data-directory-activation-script";
        assertion = lib.hasInfix "install -d -o postgres -g postgres -m 0700 /var/lib/harbor-db-data" eval.config.system.activationScripts.harbor-db-establish-data-directories.text;
        message = "dataDirectories must lower into an activation script for live switches";
      }
      {
        name = "restore-unit-is-generated";
        assertion = restoreService.serviceConfig.ExecStart != null;
        message = "restore-lifecycle operations must generate an on-demand restore unit";
      }
      {
        name = "rehearsal-unit-is-on-demand";
        assertion =
          rehearseService.serviceConfig.Type
          == "oneshot"
          && (rehearseService.wantedBy or []) == []
          && (rehearseService.requiredBy or []) == []
          && !(eval.config.systemd.timers ? "harbor-db-rehearsed-rehearse")
          && rehearseService.serviceConfig.User == "rehearsed"
          && rehearseService.serviceConfig.StateDirectory
          == "harbor-db-rehearsed-rehearse"
          && rehearseService.serviceConfig.StateDirectory
          != eval.config.services.harbor-db.projects.rehearsed.stateDirectory;
        message = "the rehearsal unit must be a oneshot with no timer or wantedBy, run as the configured user, with a state directory of its own";
      }
      {
        name = "rehearsal-state-directory-is-never-the-project-state-directory";
        assertion = rejected (evaluate {
          services.harbor-db.projects.shared = {
            enable = true;
            user = "rehearsed";
            stateDirectory = "harbor-db-shared-rehearse";
            runner.executable = "${runner}/bin/module-eval-runner";
            postgres.enable = true;
            postgres.database = "shared_db";
            rehearsal = {
              enable = true;
              owner = "shared_owner";
              workDirectory = "/var/tmp/harbor-rehearsal";
            };
          };
        }) "must not share the project state directory";
        message = "the rehearsal unit must never reuse the project's state directory, whatever it is named";
      }
      {
        name = "rehearsal-superuser-differs-from-the-owner";
        assertion = rejected (evaluate {
          services.harbor-db.projects.shared = {
            enable = true;
            user = "rehearsed";
            runner.executable = "${runner}/bin/module-eval-runner";
            postgres.enable = true;
            postgres.database = "shared_db";
            rehearsal = {
              enable = true;
              owner = "shared_owner";
              workDirectory = "/var/tmp/harbor-rehearsal";
              superuser = "shared_owner";
            };
          };
        }) "must differ from the owner";
        message = "the disposable cluster needs a bootstrap superuser distinct from the restored owner";
      }
      {
        name = "superuser-extensions-run-before-the-owner-migration-only";
        assertion = let
          pre = lib.toList (rehearsedApply.serviceConfig.ExecStartPre or []);
        in
          lib.length pre
          == 1
          && lib.hasPrefix "+" (lib.head pre)
          && lib.hasInfix "runuser" (lib.head pre)
          && lib.hasInfix "/bin/env -i " (lib.head pre)
          && lib.hasInfix "-U postgres" (lib.head pre)
          && lib.hasInfix "-h /run/postgresql" (lib.head pre)
          && lib.hasInfix "-p 5432" (lib.head pre)
          && !(lib.hasInfix "rehearsed_owner" (lib.head pre))
          && lib.hasInfix "CREATE EXTENSION IF NOT EXISTS" (lib.head pre)
          && lib.hasInfix "postgis" (lib.head pre)
          && lib.hasInfix "rehearsed_db" (lib.head pre)
          && !(rehearsedCheck.serviceConfig ? ExecStartPre);
        message = "superuserExtensions must pre-create extensions as the explicit superuser in the configured cluster, with a cleared environment, in the apply unit and never in the read-only check unit";
      }
      {
        name = "superuser-pre-start-clears-the-project-connection";
        assertion = let
          pre = lib.head (lib.toList (rehearsedApply.serviceConfig.ExecStartPre or []));
        in
          rehearsedApply.environment.PGUSER
          == "rehearsed_owner"
          && rehearsedApply.environment.PGHOST == "/run/postgresql"
          && lib.hasInfix "/bin/env -i " pre
          && lib.hasInfix "-U postgres" pre;
        message = "a project PGUSER/PGHOST must not survive into the privileged pre-start: it clears PG* and names the superuser with -U";
      }
      {
        name = "superuser-pre-start-targets-the-configured-cluster";
        assertion = let
          evaluation = evaluate {
            services.postgresql.settings = {
              port = 5433;
              unix_socket_directories = "/run/postgresql-eval, /run/postgresql-spare";
            };
          };
          pre = lib.head (lib.toList (evaluation.config.systemd.services.harbor-db-rehearsed.serviceConfig.ExecStartPre or []));
        in
          lib.hasInfix "-h /run/postgresql-eval" pre
          && lib.hasInfix "-p 5433" pre
          && !(lib.hasInfix "5432" pre);
        message = "the privileged pre-start must use the configured socket directory and port, not the cleared environment or libpq defaults";
      }
      {
        name = "superuser-extensions-require-the-local-cluster";
        assertion = let
          mismatched = [
            {
              evaluation = evaluate {services.harbor-db.projects.rehearsed.environment.PGPORT = "5433";};
              fragment = "environment port 5433";
            }
            {
              evaluation = evaluate {services.harbor-db.projects.rehearsed.environment.PGHOST = lib.mkForce "/run/postgresql-other";};
              fragment = "environment host /run/postgresql-other";
            }
            {
              evaluation = evaluate {services.harbor-db.projects.rehearsed.postgres.databaseUrl = "postgres:///rehearsed_db?host=/run/postgresql&port=5433";};
              fragment = "postgres.databaseUrl port 5433";
            }
            {
              evaluation = evaluate {services.harbor-db.projects.rehearsed.postgres.databaseUrl = "postgres://db.example/rehearsed_db";};
              fragment = "postgres.databaseUrl host db.example";
            }
            {
              evaluation = evaluate {services.harbor-db.projects.rehearsed.postgres.databaseUrl = "postgres:///rehearsed_db?port=5432&port=5433";};
              fragment = "postgres.databaseUrl repeats port in its query";
            }
            {
              # libpq reads the query after the first `?`, so the port must be found.
              evaluation = evaluate {services.harbor-db.projects.rehearsed.postgres.databaseUrl = "postgres:///rehearsed_db?port=5433&application_name=x?y";};
              fragment = "postgres.databaseUrl port 5433";
            }
            {
              evaluation = evaluate {services.harbor-db.projects.rehearsed.postgres.databaseUrl = "postgres://db.example:5433/rehearsed_db?port=5432";};
              fragment = "postgres.databaseUrl names port in both its authority and its query";
            }
            {
              evaluation = evaluate {services.harbor-db.projects.rehearsed.postgres.databaseUrl = "postgres://db.example/rehearsed_db?host=/run/postgresql";};
              fragment = "postgres.databaseUrl names host in both its authority and its query";
            }
            {
              evaluation = evaluate {services.harbor-db.projects.rehearsed.postgres.databaseUrl = "postgres:///rehearsed_db?hostaddr=192.0.2.1";};
              fragment = "postgres.databaseUrl query key hostaddr";
            }
            {
              evaluation = evaluate {services.harbor-db.projects.rehearsed.postgres.databaseUrl = "postgres:///rehearsed_db?service=production";};
              fragment = "postgres.databaseUrl query key service";
            }
            {
              evaluation = evaluate {services.harbor-db.projects.rehearsed.environment.PGSERVICE = "production";};
              fragment = "environment PGSERVICE";
            }
            {
              evaluation = evaluate {services.harbor-db.projects.rehearsed.postgres.databaseUrl = "postgres://:5432,remote:5432/rehearsed_db";};
              fragment = "postgres.databaseUrl names multiple hosts or ports";
            }
            {
              evaluation = evaluate {services.harbor-db.projects.rehearsed.postgres.databaseUrl = "postgres:///rehearsed_db?p%6Frt=5433";};
              fragment = "postgres.databaseUrl query key p%6Frt is percent-encoded";
            }
            {
              evaluation = evaluate {services.harbor-db.projects.rehearsed.postgres.databaseUrl = "host=/run/postgresql port=5433 dbname=rehearsed_db";};
              fragment = "postgres.databaseUrl is not a postgres:// or postgresql:// URI";
            }
            {
              evaluation = evaluate {
                services.harbor-db.projects.rehearsed.postgres.provision = {
                  enable = true;
                  database = "provisioned_db";
                  ownerRole = "provisioned_owner";
                  runtimeRole = "provisioned_runtime";
                  runtimeOsUser = "provisioned_runtime";
                  port = 5433;
                };
              };
              fragment = "postgres.provision port 5433";
            }
          ];
          matching = [
            (evaluate {services.harbor-db.projects.rehearsed.environment.PGPORT = "5432";})
            (evaluate {services.harbor-db.projects.rehearsed.postgres.databaseUrl = "postgres:///rehearsed_db?host=/run/postgresql";})
            (evaluate {services.harbor-db.projects.rehearsed.postgres.databaseUrl = "postgres:///rehearsed_db?host=%2Frun%2Fpostgresql";})
            (evaluate {services.harbor-db.projects.rehearsed.postgres.databaseUrl = "postgres:///rehearsed_db?host=/run/postgresql&application_name=x";})
            (evaluate {services.harbor-db.projects.rehearsed.postgres.databaseUrl = "postgres://?host=/run/postgresql&dbname=rehearsed_db";})
            (evaluate {services.harbor-db.projects.rehearsed.postgres.databaseUrl = "postgresql:///rehearsed_db?host=/run/postgresql";})
          ];
        in
          lib.all (case: rejected case.evaluation "extensions are created in the local cluster" && rejected case.evaluation case.fragment) mismatched
          && lib.all (evaluation: !(rejected evaluation "extensions are created in the local cluster")) matching;
        message = "superuserExtensions must be refused, naming the offending target, when the project's provisioning target, migration environment or grant URL names a different cluster; the local socket directory and port stay admissible";
      }
      {
        name = "rehearsal-input-rejection";
        assertion =
          rejected (evaluate {
            services.harbor-db.projects.bare = {
              enable = true;
              runner.executable = "${runner}/bin/module-eval-runner";
              postgres.superuserExtensions = ["postgis"];
            };
          }) "needs postgres.database"
          && rejected (evaluate {
            services.harbor-db.projects.rehearsed = {
              credentials.token = secretFile;
              runner.credentialArgs = ["token"];
            };
          }) "cannot use credentials";
        message = "rehearsal must reject extensions without a database and credentialed runners";
      }
      {
        name = "restore-unit-is-manual";
        assertion = (restoreService.wantedBy or []) == [];
        message = "the restore unit must never start during activation";
      }
    ];
  }
