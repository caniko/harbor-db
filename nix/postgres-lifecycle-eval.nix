{
  pkgs,
  module,
  lifecycleModule,
}: let
  inherit (pkgs) lib;
  inherit (import ./eval-checks.nix {inherit pkgs;}) mkEvalCheck;
  # Preserve the input path during cold read-only flake qualification.
  eval = import (pkgs.path + "/nixos/lib/eval-config.nix") {
    system = pkgs.stdenv.hostPlatform.system;
    modules = [
      lifecycleModule
      # Multiple consumers import the default module; its options must appear
      # once, including when the standalone lifecycle module is also imported.
      {imports = [module];}
      {imports = [module];}
      {
        system.stateVersion = "26.05";
        services.postgresql = {
          enable = true;
          package = pkgs.postgresql_18;
          dataDir = "/srv/postgres/18";
        };
        services.harbor-db.postgresql = {
          enable = true;
          stateDir = "/srv/postgres/authority";
          requiredMounts = ["/srv"];
          writerFence.blockedUnits = ["fixture-client.service"];
          switchAdoption.systemIdentifier = "12345";
          recovery = {
            requireWriterFence = true;
            systemIdentifier = "12345";
            backupRoot = "/srv/backups";
            snapshotFile = "/srv/backups/records.json";
            receiptFile = "/srv/backups/recovery.json";
            offHostReceiptFile = "/srv/backups/off-host.json";
            recordChecks.records = {
              database = "app";
              sql = "SELECT count(*) FROM records";
            };
          };
          upgrade = {
            oldPackage = pkgs.postgresql_17;
            oldDataDir = "/srv/postgres/17";
            validateCommand = ["${pkgs.writeShellScript "validate-upgrade" "exit 0"}"];
          };
        };
        systemd.services.fixture-client = {
          unitConfig.ConditionPathExists = ["/fixture/ready"];
          serviceConfig.ExecStart = "/fixture/client";
        };
      }
    ];
  };
  preStart = eval.config.systemd.services.postgresql.preStart;
  upgrade = eval.config.systemd.services.harbor-db-postgresql-upgrade;
  withoutAdoption = eval.extendModules {
    modules = [{services.harbor-db.postgresql.switchAdoption = lib.mkForce null;}];
  };
  withPreparation = eval.extendModules {
    modules = [
      {
        services.harbor-db.postgresql.recoveryPreparation = {
          readinessCommand = ["/fixture/readiness"];
          backupCommand = ["/fixture/backup"];
          restoreCommand = ["/fixture/restore"];
          readWritePaths = ["/srv/backups" "/srv/disposable"];
          requiredMounts = ["/srv"];
          offHostReceiptImportFile = "/srv/import/off-host.json";
        };
      }
    ];
  };
  withRollout = withPreparation.extendModules {
    modules = [
      {
        # The rollout hands the executor this export; it is required.
        services.harbor-db.postgresql.recoveryPreparation.exportCommand = ["/fixture/export"];
        services.harbor-db.postgresql.rollout = {
          exportRoot = "/srv/harbor-db/export";
          pausedPublishers = ["fixture-backup.service"];
          executor = {
            host = "executor";
            user = "operator";
            command = ["/fixture/certify"];
          };
        };
      }
    ];
  };
  preparationHook = pkgs.writeText "recovery-preparation-hook" withPreparation.config.system.preSwitchChecks."00-0-harbor-db-postgresql-prepare";
  sourceLocalPolicy = {
    prepare,
    fenced,
  }:
    eval.extendModules {
      modules = [
        {
          services.harbor-db.postgresql = {
            recovery.repositoryProtocol = "source-local-v1";
            recovery.requireWriterFence = lib.mkForce fenced;
            recoveryPreparation =
              if prepare
              then withPreparation.config.services.harbor-db.postgresql.recoveryPreparation
              else null;
          };
        }
      ];
    };
  sourceLocalFenceRejected = policy:
    lib.any (entry:
      !entry.assertion && entry.message == "Managed source-local recovery preparation requires writer fencing; read-only certification and retired enrollment may remain unfenced.")
    policy.config.assertions;
  preparationPathsAccepted = overrides: let
    selected = (withPreparation.extendModules {modules = [overrides];}).config;
  in
    lib.all (entry: entry.assertion || !(lib.hasPrefix "Managed recovery preparation" entry.message || lib.hasPrefix "Managed recovery provisioning" entry.message)) selected.assertions;
  receiptPathsAccepted = overrides: let
    selected = (eval.extendModules {modules = [{services.harbor-db.postgresql.recovery = overrides;}];}).config;
  in
    lib.all (entry: entry.assertion || entry.message != "PostgreSQL recovery snapshots, local receipts and off-host receipts must use distinct paths.") selected.assertions;
in
  mkEvalCheck {
    name = "harbor-db-postgres-lifecycle-eval";
    resultMessage = "PostgreSQL identity guard precedes initialization and upgrade is explicit";
    nativeBuildInputs = [pkgs.python3 pkgs.bash];
    runtimeScript = ''
      # NixOS assembles every hook into one ShellCheck-checked script; building
      # it here fails CI on the same lint consumers hit at system build time.
      test -x ${withPreparation.config.system.preSwitchChecksScript}
      python3 ${../tests/check_recovery_preparation_hook.py} ${preparationHook} \
        ${pkgs.systemd}/bin/systemd-run ${pkgs.systemd}/bin/systemctl
    '';
    assertions = [
      {
        name = "lifecycle-configuration-matches-check-platform";
        message = "Lifecycle configuration and preparation dependencies must use the check's native platform.";
        assertion = eval.pkgs.stdenv.hostPlatform.system == pkgs.stdenv.hostPlatform.system;
      }
      {
        name = "rollout-transport-requires-one-immutable-hook";
        message = "A root executor transport hook must be one immutable store executable, rendered only when set.";
        assertion = let
          hook = "${pkgs.writeShellScript "immutable-transport" "exit 0"}";
          with' = transport: withRollout.extendModules {modules = [{services.harbor-db.postgresql.rollout.executor.transport = lib.mkForce transport;}];};
          accepted = transport:
            lib.all (a: a.assertion || a.message != "The rollout's root executor transport hook must be one immutable store executable.")
            (with' transport).config.assertions;
          rendered = builtins.fromJSON (builtins.unsafeDiscardStringContext (with' hook).config.environment.etc."harbor-db/postgresql-rollout.json".source.text);
        in
          accepted hook
          && accepted null
          && !accepted "/run/current-system/sw/bin/transport"
          && !accepted "transport"
          && !accepted "/nix/store/invalid-transport"
          && rendered.executor.transport == hook;
      }
      {
        name = "upgrade-requires-immutable-validator";
        message = "Worker-writable validator entrypoints cannot authorize staged upgrade publication.";
        assertion = let
          accepted = command:
            lib.all (a: a.assertion || !lib.hasPrefix "Staged PostgreSQL upgrades require consumer validation" a.message)
            (eval.extendModules {modules = [{services.harbor-db.postgresql.upgrade.validateCommand = lib.mkForce command;}];}).config.assertions;
        in
          accepted ["${pkgs.writeShellScript "immutable-upgrade-validator" "exit 0"}"]
          && !accepted ["/run/worker-validator"]
          && !accepted ["/srv/postgres/validator"]
          && !accepted ["/nix/store/invalid-validator"]
          && !accepted [];
      }
      {
        name = "recovery-evidence-excludes-postgres-primary-and-policy-trees";
        message = "Snapshot/local/off-host outputs cannot replace PostgreSQL cluster, lifecycle authority, or startup-inhibition files under legacy or source-local policy.";
        assertion = let
          accepted = protocol: key: path: let
            selected =
              (eval.extendModules {
                modules = [
                  {
                    services.harbor-db.postgresql.recovery = {
                      repositoryProtocol = protocol;
                      ${key} = lib.mkForce path;
                    };
                  }
                ];
              }).config;
          in
            lib.all (a: a.assertion || !lib.hasInfix "PostgreSQL storage" a.message) selected.assertions;
        in
          lib.all (protocol:
            lib.all (key:
              accepted protocol key "/srv/postgres/18-sibling/receipt.json"
              && lib.all (path: !accepted protocol key path) ["/srv/postgres/18" "/srv/postgres/18/PG_VERSION" "/srv/postgres/18/global/pg_control" "/srv/postgres/authority" "/srv/postgres/authority/identity.json" "/var/lib/harbor-db/postgresql-startup" "/var/lib/harbor-db/postgresql-startup/policy.json" "/srv/postgres"])
            ["backupRoot" "snapshotFile" "receiptFile" "offHostReceiptFile"]) ["legacy" "source-local-v1"];
      }
      {
        name = "writer-fence-setup-units-are-unique-and-not-the-primary";
        message = "Evaluation must reject setup unit lists that runtime inhibition rejects before installing a persistent gate.";
        assertion = let
          accepted = setupUnits: let
            selected = (eval.extendModules {modules = [{services.harbor-db.postgresql.writerFence.setupUnits = lib.mkForce setupUnits;}];}).config;
          in
            lib.all (entry: entry.assertion || !(lib.hasPrefix "Writer-fence setup units" entry.message)) selected.assertions;
        in
          accepted []
          && accepted ["postgresql-setup.service" "fixture-setup.service"]
          && !accepted ["postgresql.service"]
          && !accepted ["postgresql-setup.service" "postgresql-setup.service"];
      }
      {
        name = "source-local-evidence-reserves-producer-control-namespaces";
        message = "Snapshots and receipts must not replace repository selectors, locks, base backups or WAL; the dedicated evidence subtree remains supported.";
        assertion = let
          accepted = overrides: let
            selected = (eval.extendModules {modules = [{services.harbor-db.postgresql.recovery = {repositoryProtocol = "source-local-v1";} // overrides;}];}).config;
          in
            lib.all (a: a.assertion || !(lib.hasPrefix "PostgreSQL recovery evidence" a.message)) selected.assertions;
        in
          accepted {receiptFile = lib.mkForce "/srv/backups/evidence/local.json";}
          && lib.all (key: lib.all (suffix: !accepted {${key} = lib.mkForce "/srv/backups/${suffix}";}) ["recovery/SELECTED" "base/point/backup_manifest" "wal/segment" "locks/mutate" "BACKUP_LOCK" "LAST_SUCCESS" "recovery.lock" "preparation.lock" "preparation.json"]) ["snapshotFile" "receiptFile" "offHostReceiptFile"];
      }
      {
        name = "legacy-evidence-also-reserves-producer-control-namespaces";
        message = "Default legacy recovery must reserve selectors, locks, base and WAL storage for every evidence output, while accepting dedicated evidence files.";
        assertion = let
          accepted = overrides: let
            selected = (eval.extendModules {modules = [{services.harbor-db.postgresql.recovery = overrides;}];}).config;
          in
            lib.all (entry: entry.assertion || !(lib.hasPrefix "PostgreSQL recovery evidence" entry.message)) selected.assertions;
        in
          accepted {receiptFile = lib.mkForce "/srv/backups/evidence/local.json";}
          && lib.all (key: lib.all (suffix: !accepted {${key} = lib.mkForce "/srv/backups/${suffix}";}) ["recovery/SELECTED" "base/point/backup_manifest" "wal/segment" "locks/mutate" "BACKUP_LOCK" "LAST_SUCCESS" "recovery.lock" "preparation.lock" "preparation.json"]) ["snapshotFile" "receiptFile" "offHostReceiptFile"];
      }
      {
        name = "upgrade-validator-requires-an-absolute-executable";
        message = "Evaluated upgrades must supply a validator executable usable by the bound runtime contract.";
        assertion = let
          accepted = command: let
            selected = (eval.extendModules {modules = [{services.harbor-db.postgresql.upgrade.validateCommand = lib.mkForce command;}];}).config;
          in
            lib.all (entry: entry.assertion || !(lib.hasPrefix "Staged PostgreSQL upgrades require" entry.message)) selected.assertions;
        in
          accepted ["${pkgs.writeShellScript "validator" "exit 0"}" "literal argument"]
          && lib.all (command: !accepted command) [[] [""] ["validator"] ["relative/validator"] ["./validator"]];
      }
      {
        name = "lifecycle-state-is-dedicated-and-normalized";
        message = "Identity state requires a dedicated normalized absolute directory before tmpfiles ownership is generated, independent of managed preparation.";
        assertion = let
          accepted = stateDir: let
            selected = (eval.extendModules {modules = [{services.harbor-db.postgresql.stateDir = lib.mkForce stateDir;}];}).config;
          in
            lib.all (entry: entry.assertion || entry.message != "Harbor DB identity state requires a dedicated normalized absolute directory.") selected.assertions;
        in
          accepted "/srv/harbor-state" && lib.all (path: !accepted path) ["/" "" "relative" "/srv/state/" "/srv//state" "/srv/./state" "/srv/../state" "/srv/state other" "/srv/state\nother"];
      }
      {
        name = "startup-state-is-normalized-and-disjoint";
        message = "Startup inhibition requires normalized storage disjoint in both directions from identity state and PostgreSQL data, including default-path overlaps.";
        assertion = let
          accepted = overrides: let
            selected = (eval.extendModules {modules = [overrides];}).config;
          in
            lib.all (entry: entry.assertion || !(lib.hasPrefix "PostgreSQL startup inhibition" entry.message)) selected.assertions;
          startup = path: {services.harbor-db.postgresql.writerFence.startupStateDir = lib.mkForce path;};
        in
          accepted (startup "/srv/startup-state")
          && accepted (startup "/srv/postgres/authority-other")
          && lib.all (path: !accepted (startup path)) ["/" "/srv/startup/" "/srv//startup" "/srv/./startup" "/srv/../startup" "/srv/startup other" "/srv/startup%other" "/srv/startup\\other" "/srv/postgres/authority" "/srv/postgres/authority/child" "/srv/postgres/18" "/srv/postgres/18/child" "/srv/postgres"]
          && !accepted {services.harbor-db.postgresql.stateDir = lib.mkForce "/var/lib/harbor-db";}
          && !accepted {services.postgresql.dataDir = lib.mkForce "/var/lib/harbor-db";};
      }
      {
        name = "recovery-receipt-paths-are-distinct";
        message = "Local and off-host recovery receipts cannot alias one another or overwrite the snapshot.";
        assertion =
          receiptPathsAccepted {}
          && receiptPathsAccepted {offHostReceiptFile = lib.mkForce null;}
          && !(receiptPathsAccepted {offHostReceiptFile = lib.mkForce "/srv/backups/recovery.json";})
          && !(receiptPathsAccepted {receiptFile = lib.mkForce "/srv/backups/records.json";})
          && !(receiptPathsAccepted {offHostReceiptFile = lib.mkForce "/srv/backups/records.json";});
      }
      {
        name = "preparation-cannot-provision-startup-inhibition-storage";
        message = "Preparation writable/provisioned storage must not change root-owned startup inhibition storage in either containment direction.";
        assertion = let
          startup = withPreparation.config.services.harbor-db.postgresql.writerFence.startupStateDir;
          accepted = path:
            preparationPathsAccepted {
              services.harbor-db.postgresql.recoveryPreparation = {
                readWritePaths = lib.mkForce [path];
                provisionDirectories = lib.mkForce [path];
              };
            };
        in
          accepted "${startup}-sibling"
          && lib.all (path: !accepted path) [startup "${startup}/child" (builtins.dirOf startup)];
      }
      {
        name = "preparation-paths-reject-traversal-before-root-provisioning";
        message = "Provisioning, writable paths and protected roots must have normalized spelling before containment and isolation checks.";
        assertion =
          preparationPathsAccepted {services.harbor-db.postgresql.recoveryPreparation.provisionDirectories = ["/srv/disposable/new"];}
          && lib.all (path:
            !(preparationPathsAccepted {
              services.harbor-db.postgresql.recoveryPreparation.provisionDirectories = [path];
            })) ["/srv/disposable/../postgres/18/new" "/srv/disposable/../postgres/authority/new" "/srv/disposable/./new" "/srv/disposable//new" "/srv/disposable/new/"]
          && lib.all (path:
            !(preparationPathsAccepted {
              services.harbor-db.postgresql.recoveryPreparation.readWritePaths = lib.mkForce [path];
            })) ["/srv/disposable/../postgres/18" "/srv/disposable/../postgres/authority" "/srv/./disposable" "/srv//disposable" "/srv/disposable/"]
          && !(preparationPathsAccepted {services.postgresql.dataDir = lib.mkForce "/srv/postgres/./18";})
          && !(preparationPathsAccepted {services.harbor-db.postgresql.stateDir = lib.mkForce "/srv/postgres/./authority";});
      }
      {
        name = "source-local-producer-fence-policy";
        assertion =
          sourceLocalFenceRejected (sourceLocalPolicy {
            prepare = true;
            fenced = false;
          })
          && !(sourceLocalFenceRejected (sourceLocalPolicy {
            prepare = true;
            fenced = true;
          }))
          && !(sourceLocalFenceRejected (sourceLocalPolicy {
            prepare = false;
            fenced = false;
          }));
        message = "Managed source-local capture rejects an unfenced policy without banning read-only certification or retired enrollment.";
      }
      {
        name = "writer-fence-client-startup";
        assertion =
          eval.config.systemd.services.fixture-client.unitConfig.ConditionPathExists
          == ["/fixture/ready" "!/srv/postgres/authority/writer-fence.json"]
          && !(eval.config.systemd.services.postgresql.unitConfig ? ConditionPathExists)
          && !(eval.config.systemd.services.postgresql-setup.unitConfig ? ConditionPathExists)
          && eval.config.services.harbor-db.postgresql.recovery.requireWriterFence;
        message = "Explicit client gates must preserve existing conditions and leave PostgreSQL control/startup available; bootstrap recovery retains enforced fencing.";
      }
      {
        name = "recovery-writer-fence-policy";
        assertion = let
          manifest = builtins.fromJSON (builtins.unsafeDiscardStringContext eval.config.environment.etc."harbor-db/postgresql.json".source.text);
        in
          manifest.recovery.require_writer_fence && manifest.writer_fence.control_role == "postgres";
        message = "Explicit recovery enrollment must render its writer-fence requirement in the candidate manifest.";
      }
      {
        name = "startup-inhibits-setup-with-primary";
        assertion = let
          manifest = builtins.fromJSON (builtins.unsafeDiscardStringContext eval.config.environment.etc."harbor-db/postgresql.json".source.text);
        in
          manifest.startup_inhibition.setup_units == ["postgresql-setup.service"];
        message = "Persistent startup inhibition must cover setup so a legacy switch cannot run setup SQL against the inhibited primary.";
      }
      {
        name = "rollout-coordinator-manifest";
        assertion = let
          etc = withRollout.config.environment.etc;
          rollout = builtins.fromJSON (builtins.unsafeDiscardStringContext etc."harbor-db/postgresql-rollout.json".source.text);
        in
          !(eval.config.environment.etc ? "harbor-db/postgresql-rollout.json")
          && rollout.version == 2
          && rollout.execution_lock == null
          && !(rollout ? state_dir || rollout ? runuser)
          && rollout.system_identifier == "12345"
          && rollout.clients == ["fixture-client.service"]
          && rollout.setup_units == ["postgresql-setup.service"]
          && rollout.paused_publishers == ["fixture-backup.service"]
          && rollout.import_slot == "/srv/import/off-host.json"
          # Always rendered (required by the coordinator), empty unless declared.
          && rollout.trusted_ancestors == []
          && rollout.executor.command == ["/fixture/certify"]
          # Unset, the hook is not written (older coordinators load the manifest).
          && !(rollout.executor ? transport)
          && lib.last rollout.prepare.provision_directories
          == {
            path = "/srv/harbor-db/export";
            group = "users";
            mode = 488;
          }
          && rollout.maintenance == builtins.unsafeDiscardStringContext (toString etc."harbor-db/postgresql.json".source);
        message = "The opt-in rollout manifest must bind the fenced primary, client inventory, setup units, publishers and executor.";
      }
      {
        name = "rollout-trusted-ancestors-match-the-loader";
        assertion = let
          accepted = ancestor:
            (builtins.tryEval (builtins.deepSeq
              (withRollout.extendModules {modules = [{services.harbor-db.postgresql.rollout.trustedAncestors = [ancestor];}];}).config.services.harbor-db.postgresql.rollout.trustedAncestors
              true)).success;
        in
          lib.all accepted [
            {
              path = "/data/nvme0/can";
              uid = 1000;
            }
            {
              path = "/data/.state/..x";
              uid = 4294967295;
            }
          ]
          && lib.all (ancestor: !accepted ancestor) [
            {
              path = "/data/../etc";
              uid = 1000;
            }
            {
              path = "/data/./can";
              uid = 1000;
            }
            {
              path = "/data/";
              uid = 1000;
            }
            {
              path = "/";
              uid = 1000;
            }
            {
              path = "/data";
              uid = 0;
            }
            {
              path = "/data";
              uid = 4294967296;
            }
          ];
        message = "Trusted ancestors must evaluate only where the coordinator loads them: normalized non-root paths with a non-root u32 uid.";
      }
      {
        name = "rollout-replaces-legacy-preparation-and-rejects-split-properties";
        assertion = let
          checks = withRollout.config.system.preSwitchChecks;
          accepted = overrides:
            lib.all (entry: entry.assertion || !(lib.hasPrefix "Rollout systemd property" entry.message))
            (withRollout.extendModules {modules = [overrides];}).config.assertions;
          rootsAccepted = overrides:
            lib.all (entry: entry.assertion || !(lib.hasPrefix "Rollout roots" entry.message))
            (withRollout.extendModules {modules = [overrides];}).config.assertions;
          rollout = value: {services.harbor-db.postgresql.rollout.exportRoot = lib.mkForce value;};
          preparation = name: value: {services.harbor-db.postgresql.recoveryPreparation.${name} = lib.mkForce value;};
        in
          !(checks ? "00-0-harbor-db-postgresql-prepare")
          && lib.hasInfix "rollout activation-check" checks."00-0-0-harbor-db-postgresql-rollout-guard"
          # Without a rollout, a manifest-free guard still protects an open one.
          && lib.all (selected: lib.hasInfix " rollout-guard" selected.config.system.preSwitchChecks."00-0-0-harbor-db-postgresql-rollout-guard") [eval withPreparation]
          && accepted {}
          # The unused local receipt's directory need not be writable when an
          # executor certifies; without one it must be.
          && rootsAccepted {services.harbor-db.postgresql.recovery.receiptFile = lib.mkForce "/srv/elsewhere/recovery.json";}
          && !rootsAccepted {
            services.harbor-db.postgresql.recovery.receiptFile = lib.mkForce "/srv/elsewhere/recovery.json";
            services.harbor-db.postgresql.recovery.offHostReceiptFile = lib.mkForce null;
          }
          && lib.all (path: !accepted (rollout path)) ["/srv/harbor-db/ex port" "/srv/harbor-db/ex\tport" "/srv/harbor-db/ex%h" "/srv/harbor-db/ex\\port" "/srv/harbor-db/ex'port"]
          && !accepted (preparation "readWritePaths" ["/srv/backups /srv/postgres/18" "/srv/disposable"])
          && !accepted (preparation "supplementaryGroups" ["users wheel"])
          && !accepted (preparation "offHostReceiptImportFile" "/srv/import/off:host.json")
          # Each unit has one role: a retired client is never a paused publisher.
          && lib.all (entry: entry.assertion || !(lib.hasPrefix "Rollout units must each have one role" entry.message)) withRollout.config.assertions
          && lib.any (entry: !entry.assertion && lib.hasPrefix "Rollout units must each have one role" entry.message)
          (withRollout.extendModules {modules = [{services.harbor-db.postgresql.rollout.retiredClients = ["fixture-backup.service"];}];}).config.assertions
          && lib.any (entry: !entry.assertion && lib.hasPrefix "Rollout units must each have one role" entry.message)
          (withRollout.extendModules {modules = [{services.harbor-db.postgresql.rollout.receiverUnits = ["postgresql.service"];}];}).config.assertions
          # Only clients may be templates; the export root has one contract.
          && lib.all (entry: entry.assertion || !(lib.hasPrefix "Rollout paused publishers, receivers" entry.message)) withRollout.config.assertions
          && lib.all (module:
            lib.any (entry: !entry.assertion && lib.hasPrefix "Rollout paused publishers, receivers" entry.message)
            (withRollout.extendModules {modules = [module];}).config.assertions) [
            {services.harbor-db.postgresql.rollout.pausedPublishers = lib.mkForce ["fixture-backup@.service"];}
            {services.harbor-db.postgresql.rollout.receiverUnits = ["fixture-receiver@.service"];}
            {services.harbor-db.postgresql.recoveryPreparation.provisionDirectories = ["/srv/harbor-db/export"];}
          ]
          # What the coordinator's load refuses fails evaluation too.
          && lib.all (entry: entry.assertion || !(lib.hasPrefix "Rollout coordinator:" entry.message)) withRollout.config.assertions
          && lib.all (module:
            lib.any (entry: !entry.assertion && lib.hasPrefix "Rollout coordinator:" entry.message)
            (withRollout.extendModules {modules = [module];}).config.assertions) [
            {services.harbor-db.postgresql.recovery.requireWriterFence = lib.mkForce false;}
            {services.harbor-db.postgresql.recovery.repositoryProtocol = "source-local-v1";}
            {services.harbor-db.postgresql.rollout.pausedPublishers = lib.mkForce ["fixture-backup.timer"];}
            {services.harbor-db.postgresql.rollout.executor.command = lib.mkForce [];}
            {services.harbor-db.postgresql.rollout.executor.command = lib.mkForce ["certify"];}
            {
              networking.hostName = "primary";
              services.harbor-db.postgresql.rollout.executor.host = lib.mkForce "primary";
            }
            {services.harbor-db.postgresql.rollout.executor.user = lib.mkForce "root";}
          ]
          # The roots post-fence steps write are disjoint but for the intended nestings.
          && lib.all (entry: entry.assertion || !(lib.hasPrefix "Rollout roots:" entry.message)) withRollout.config.assertions
          && lib.all (module:
            lib.all (entry: entry.assertion || !(lib.hasPrefix "Rollout roots:" entry.message))
            (withRollout.extendModules {modules = [module];}).config.assertions) [
            {services.harbor-db.postgresql.recoveryPreparation.provisionDirectories = ["/srv/backups" "/srv/backups/evidence"];}
            {services.harbor-db.postgresql.rollout.exportRoot = lib.mkForce "/srv/disposable/export";}
          ]
          && lib.all (module:
            lib.any (entry: !entry.assertion && lib.hasPrefix "Rollout roots:" entry.message)
            (withRollout.extendModules {modules = [module];}).config.assertions) [
            {services.harbor-db.postgresql.rollout.exportRoot = lib.mkForce "/var/lib/harbor-db/postgresql-rollout/export";}
            {services.harbor-db.postgresql.rollout.exportRoot = lib.mkForce "/var/lib/harbor-db/postgresql-startup/export";}
            {
              services.harbor-db.postgresql.recoveryPreparation.provisionDirectories = ["/srv/disposable/work"];
              services.harbor-db.postgresql.rollout.exportRoot = lib.mkForce "/srv/disposable/work/export";
            }
            {services.harbor-db.postgresql.writerFence.startupStateDir = lib.mkForce "/var/lib/harbor-db/postgresql-rollout/startup";}
            {services.harbor-db.postgresql.recoveryPreparation.offHostReceiptImportFile = lib.mkForce "/srv/backups/import.json";}
            {services.harbor-db.postgresql.recoveryPreparation.readWritePaths = lib.mkForce ["/srv/backups" "/srv/backups/nested"];}
            {services.harbor-db.postgresql.recoveryPreparation.readWritePaths = lib.mkForce ["/srv/disposable"];}
            # The backup command fills the backup root from the worker.
            {services.harbor-db.postgresql.recovery.backupRoot = lib.mkForce "/srv/repository";}
          ];
        message = "A rollout replaces the legacy pre-switch preparation with its activation guard and refuses systemd property values that split into extra entries.";
      }
      {
        name = "rollout-guards-render-from-its-maintenance";
        assertion = let
          custom = pkgs.writeText "custom-maintenance.json" "{}";
          plain = value: builtins.unsafeDiscardStringContext (toString value);
          default = plain eval.config.environment.etc."harbor-db/postgresql.json".source;
          guards = selected: let
            inherit (selected.config) system systemd;
          in [
            system.preSwitchChecks."00-harbor-db-postgresql-recovery"
            system.preSwitchChecks.harbor-db-postgresql-adoption
            systemd.services.postgresql.preStart
            systemd.services.postgresql.serviceConfig.ExecStart
            systemd.services.harbor-db-postgresql-recovery-check.serviceConfig.ExecStart
          ];
          renders = path: selected: lib.all (text: lib.hasInfix "--config ${path} " (plain text)) (guards selected);
          customized = withRollout.extendModules {modules = [{services.harbor-db.postgresql.rollout.maintenance = custom;}];};
        in
          renders (plain custom) customized
          && renders default withRollout
          && renders default withPreparation
          # The upgrade keeps the module's own (upgrade-bound) manifest.
          && lib.hasInfix default (plain customized.config.systemd.services.harbor-db-postgresql-upgrade.serviceConfig.ExecStart);
        message = "With a rollout, every guard inspecting recovery, fence or startup state must render from the rollout's maintenance manifest, so activation after adoption agrees with the coordinator.";
      }
      {
        name = "managed-preactivation-preparation";
        assertion = let
          checks = withPreparation.config.system.preSwitchChecks;
          hook = checks."00-0-harbor-db-postgresql-prepare";
        in
          !(eval.config.system.preSwitchChecks ? "00-0-harbor-db-postgresql-prepare")
          && lib.take 2 (builtins.attrNames checks) == ["00-0-0-harbor-db-postgresql-rollout-guard" "00-0-harbor-db-postgresql-prepare"]
          && lib.hasInfix "prepare-recovery --preparation-config" hook
          && lib.hasInfix "--property=User=postgres" hook
          && lib.hasInfix "--property=LoadCredential=recovery-off-host:" hook
          && !lib.hasInfix "prepare-recovery" preStart;
        message = "Preparation must be explicit, run candidate commands before admission, import private independent evidence and never bootstrap at boot.";
      }
      {
        name = "recovery-before-adoption";
        assertion = let
          checks = eval.config.system.preSwitchChecks;
          service = eval.config.systemd.services.harbor-db-postgresql-recovery-check;
        in
          lib.hasInfix "inspect-recovery" checks."00-harbor-db-postgresql-recovery"
          && lib.hasInfix "inspect-backup" withoutAdoption.config.system.preSwitchChecks."00-harbor-db-postgresql-recovery"
          && service.wantedBy == []
          && service.serviceConfig.ReadWritePaths == []
          && service.serviceConfig.User == "postgres"
          && !lib.hasInfix "recovery" preStart;
        message = "Recovery admission must be read-only, precede adoption and never start a boot-time drill.";
      }
      {
        name = "routine-recovery-preflight-only-on-dry-activate";
        assertion = let
          config = withoutAdoption.config;
          hook = config.system.preSwitchChecks."00-harbor-db-postgresql-recovery";
          exec = config.systemd.services.harbor-db-postgresql-recovery-check.serviceConfig.ExecStart;
          command = "${pkgs.util-linux}/bin/runuser -u postgres -- ${exec}";
        in
          lib.hasSuffix " inspect-backup" exec
          && !lib.hasInfix "inspect-recovery" hook
          && hook
          == ''
            case "''${2-}" in
              dry-activate)
                ${command} --preflight
                ;;
              *)
                ${command}
                ;;
            esac
          '';
        message = "Routine dry activation must run backup preflight only; every other action and the standalone service must verify backup contents.";
      }
      {
        name = "rollout-without-adoption-verifies-backup";
        assertion = let
          config =
            (withRollout.extendModules {
              modules = [
                {
                  services.harbor-db.postgresql = {
                    switchAdoption = lib.mkForce null;
                    rollout.maintenance = "/srv/harbor-db/maintenance config.json";
                  };
                }
              ];
            }).config;
          hook = config.system.preSwitchChecks."00-harbor-db-postgresql-recovery";
        in
          lib.hasInfix "--config '/srv/harbor-db/maintenance config.json' inspect-backup" hook
          && !lib.hasInfix "--preflight" hook;
        message = "Rollout without switch adoption must verify backup contents on every activation action and quote its maintenance manifest path.";
      }
      {
        name = "no-implicit-switch-adoption";
        assertion = !(withoutAdoption.config.system.preSwitchChecks ? harbor-db-postgresql-adoption);
        message = "A guarded cluster must not gain an implicit switch-time adoption request.";
      }
      {
        name = "switch-adoption-before-unit-stop-only";
        assertion = let
          check = eval.config.system.preSwitchChecks.harbor-db-postgresql-adoption;
        in
          lib.hasInfix "runuser -u postgres --" check
          && lib.hasInfix "inspect-live --system-identifier 12345" check
          && lib.hasInfix "switch|test)" check
          && lib.hasInfix "adopt-live --system-identifier 12345" check
          && !lib.hasInfix "adopt" preStart;
        message = "Explicit switch adoption must verify the live primary before unit stop; startup cannot adopt.";
      }
      {
        name = "guard-before-initdb";
        assertion =
          lib.hasPrefix "${lib.getExe eval.config.services.harbor-db.postgresql.package} --config" preStart
          && lib.hasInfix "check\n" (builtins.head (lib.splitString "initdb" preStart));
        message = "Identity guard must run before NixOS initdb on every startup.";
      }
      {
        name = "writer-lifetime-lease";
        assertion =
          lib.hasSuffix " serve" eval.config.systemd.services.postgresql.serviceConfig.ExecStart
          && eval.config.systemd.services.postgresql.serviceConfig.NotifyAccess == "main";
        message = "The PostgreSQL process must retain the shared authority lease for its lifetime.";
      }
      {
        name = "offline-upgrade-only";
        assertion = upgrade.wantedBy == [] && lib.elem "postgresql.service" upgrade.conflicts;
        message = "Major upgrades must be explicit and stop the writer.";
      }
      {
        name = "persistent-state-mount";
        assertion = lib.elem "/srv/postgres/authority" eval.config.systemd.services.postgresql.unitConfig.RequiresMountsFor;
        message = "Identity state must be mounted before startup.";
      }
      {
        name = "recovery-evidence-disjoint-from-upgrade-old-data-dir";
        assertion =
          lib.any (a: !a.assertion && lib.hasInfix "PostgreSQL storage" a.message)
          (eval.extendModules {
            modules = [{services.harbor-db.postgresql.recovery.backupRoot = lib.mkForce "/srv/postgres/17/backups";}];
          }).config.assertions;
        message = "PostgreSQL recovery evidence must stay outside upgrade.oldDataDir as well as the target cluster.";
      }
      {
        name = "durable-commit-settings";
        assertion =
          eval.config.services.postgresql.settings.fsync
          && eval.config.services.postgresql.settings.full_page_writes
          && eval.config.services.postgresql.settings.synchronous_commit == "on";
        message = "Guarded clusters must retain PostgreSQL durable-commit settings.";
      }
    ];
  }
