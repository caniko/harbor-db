//! Non-bailing PostgreSQL qualification harness built on [`EphemeralCluster`].
//!
//! Runs five orthogonal qualification checks in a single pass against a real
//! disposable PostgreSQL cluster (e.g. PostgreSQL 18 + project extensions):
//! 1. `db/baseline-immutability` (optional trusted SHA-384 baseline audit)
//! 2. `db/pg-fresh-install` (clean DB -> all candidate migrations)
//! 3. `db/pg-upgrade-rehearsal` (baseline migrations -> deterministic seed -> delta migrations)
//! 4. `db/pg-schema-parity` (`pg_dump --schema-only` normalized diff, blocked if fresh or upgrade failed)
//! 5. `db/pg-effective-privileges` (PostgreSQL system-catalog privilege, RLS,
//!    `SECURITY DEFINER` `search_path`, and `ALTER DEFAULT PRIVILEGES` audit)
//!
//! Emits a `harbor-db.qualify-receipt.v1` JSON report and optional
//! `simit.ci-findings.v1` JSON (zero Rust crate coupling to `simit`).

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Serialize;
use thiserror::Error;

use crate::audit::{AuditOptions, audit_migrations};

use super::ephemeral::{
    EphemeralCluster, EphemeralClusterConfig, EphemeralClusterError, validate_identifier,
};

/// Schema identifier for the harbor-db qualification receipt.
pub const QUALIFY_RECEIPT_SCHEMA: &str = "harbor-db.qualify-receipt.v1";

const SIMIT_FINDINGS_SCHEMA: &str = "simit.ci-findings.v1";
const ZERO_REVISION: &str = "0000000000000000000000000000000000000000";

#[derive(Debug, Error)]
pub enum QualifyError {
    #[error("ephemeral PostgreSQL cluster error: {0}")]
    Cluster(#[from] EphemeralClusterError),
    #[error("I/O error on {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid qualification configuration: {0}")]
    Config(String),
    #[error("serializing qualification output: {0}")]
    Serialize(#[from] serde_json::Error),
}

/// Configuration for a single-pass PostgreSQL qualification run.
#[derive(Debug, Clone)]
pub struct QualifyConfig {
    /// Directory containing PostgreSQL binaries (`initdb`, `pg_ctl`, `psql`, `pg_dump`).
    pub pg_bin_dir: Option<PathBuf>,
    /// Candidate SQL migrations directory.
    pub migrations_dir: PathBuf,
    /// Optional trusted append-only SHA-384 baseline file (`baseline.sha384`).
    pub baseline_path: Option<PathBuf>,
    /// Optional directory containing the authentic released baseline migrations
    /// for upgrade rehearsal. When omitted, upgrade rehearsal replays migrations
    /// with `version <= baseline_head` from `migrations_dir` (if `baseline_path`
    /// is provided) or is marked `not_applicable` with an explicit rule/reason.
    pub baseline_migrations_dir: Option<PathBuf>,
    /// Optional bootstrap SQL run as superuser on each database after extensions
    /// and before migrations (e.g. `ALTER DEFAULT PRIVILEGES` policy mirroring
    /// `postgresql-setup.service`).
    pub bootstrap_sql_path: Option<PathBuf>,
    /// Optional deterministic seed SQL executed on `upgrade_db` after baseline
    /// migrations and before candidate delta migrations.
    pub seed_sql_path: Option<PathBuf>,
    /// Optional post-upgrade verification SQL executed after delta migrations.
    pub post_upgrade_verify_sql_path: Option<PathBuf>,
    /// Extensions to create before running migrations (e.g. `["vector", "postgis"]`).
    pub extensions: Vec<String>,
    /// Schema-owner role that runs migrations (non-superuser by default if distinct
    /// from cluster superuser).
    pub owner_role: String,
    /// Runtime application role evaluated by `db/pg-effective-privileges`.
    pub app_role: String,
    /// Schemas audited by `db/pg-effective-privileges` (defaults to `["public"]`).
    pub schemas: Vec<String>,
    /// Tables that `app_role` is required to have `SELECT`/`INSERT`/`UPDATE`/`DELETE`
    /// on. When empty, every user table in `schemas` is checked for at least `SELECT`
    /// (or full CRUD when `require_crud_on_all_tables` is true).
    pub required_app_tables: Vec<String>,
    /// Require `SELECT, INSERT, UPDATE, DELETE` for `app_role` on every user table
    /// in `schemas` (excluding `_sqlx_migrations`).
    pub require_crud_on_all_tables: bool,
    /// Tables that `PUBLIC` must NOT have any privileges on.
    pub forbid_public_tables: Vec<String>,
    /// Optional JSON receipt output path (`harbor-db.qualify-receipt.v1`).
    pub receipt_out: Option<PathBuf>,
    /// Optional `simit.ci-findings.v1` JSON output path (also honors `SIMIT_FINDINGS_OUT`).
    pub findings_out: Option<PathBuf>,
}

impl Default for QualifyConfig {
    fn default() -> Self {
        Self {
            pg_bin_dir: None,
            migrations_dir: PathBuf::from("migrations"),
            baseline_path: None,
            baseline_migrations_dir: None,
            bootstrap_sql_path: None,
            seed_sql_path: None,
            post_upgrade_verify_sql_path: None,
            extensions: Vec::new(),
            owner_role: "app_owner".to_owned(),
            app_role: "app_runtime".to_owned(),
            schemas: vec!["public".to_owned()],
            required_app_tables: Vec::new(),
            require_crud_on_all_tables: true,
            forbid_public_tables: Vec::new(),
            receipt_out: None,
            findings_out: None,
        }
    }
}

/// Terminal disposition for one qualification check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckDisposition {
    Passed,
    Failed,
    Blocked,
    NotApplicable,
}

/// Per-check accounting entry in `QualifyReport`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QualifyCheckResult {
    pub id: String,
    pub disposition: CheckDisposition,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_by: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_applicable_rule: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_applicable_reason: Option<String>,
    pub finding_count: usize,
}

/// One structured diagnostic finding emitted by qualification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QualifyFinding {
    pub check_id: String,
    pub fingerprint: String,
    pub category: String,
    pub rule: String,
    pub subject: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub what_broke: String,
    pub excerpt: String,
    pub diagnosis_status: &'static str,
    pub diagnosis_summary: String,
    pub provenance: Vec<String>,
    pub action_kind: &'static str,
    pub action_summary: String,
}

/// Complete single-pass qualification report (`harbor-db.qualify-receipt.v1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QualifyReport {
    pub schema: &'static str,
    pub pg_version: String,
    pub passed: bool,
    pub checks: Vec<QualifyCheckResult>,
    pub findings: Vec<QualifyFinding>,
}

/// Execute all five qualification checks in one non-bailing pass.
pub fn qualify_postgres(config: &QualifyConfig) -> Result<QualifyReport, QualifyError> {
    validate_identifier(&config.owner_role)?;
    validate_identifier(&config.app_role)?;
    for ext in &config.extensions {
        validate_extension_name(ext)?;
    }
    for schema in &config.schemas {
        validate_identifier(schema)?;
    }

    let mut checks = Vec::new();
    let mut findings = Vec::new();

    // 1. Trusted baseline immutability audit (independent of PG cluster).
    let mut baseline_head: Option<i64> = None;
    if let Some(baseline_path) = &config.baseline_path {
        match audit_migrations(&AuditOptions {
            migrations_dir: config.migrations_dir.clone(),
            baseline_path: baseline_path.clone(),
            append_new_to_baseline: false,
            findings_out: None,
            check_id: Some("db/baseline-immutability".to_owned()),
        }) {
            Ok(audit) => {
                baseline_head = audit.baseline_head;
                let count = audit.violations.len();
                for v in audit.violations {
                    findings.push(QualifyFinding {
                        check_id: "db/baseline-immutability".to_owned(),
                        fingerprint: format!(
                            "database/migration-immutability:{}:{}",
                            v.rule, v.subject
                        ),
                        category: "database/migration-immutability".to_owned(),
                        rule: v.rule.to_owned(),
                        subject: v.subject,
                        path: v.path,
                        what_broke: v.what_broke,
                        excerpt: v.excerpt,
                        diagnosis_status: "confirmed",
                        diagnosis_summary: v.diagnosis_summary,
                        provenance: v.provenance,
                        action_kind: v.action_kind,
                        action_summary: v.action_summary,
                    });
                }
                checks.push(QualifyCheckResult {
                    id: "db/baseline-immutability".to_owned(),
                    disposition: if count == 0 {
                        CheckDisposition::Passed
                    } else {
                        CheckDisposition::Failed
                    },
                    blocked_by: Vec::new(),
                    not_applicable_rule: None,
                    not_applicable_reason: None,
                    finding_count: count,
                });
            }
            Err(err) => {
                findings.push(QualifyFinding {
                    check_id: "db/baseline-immutability".to_owned(),
                    fingerprint: "database/migration-immutability:audit-error".to_owned(),
                    category: "database/migration-immutability".to_owned(),
                    rule: "harbor-db.baseline-audit-error".to_owned(),
                    subject: baseline_path.display().to_string(),
                    path: Some(baseline_path.display().to_string()),
                    what_broke: format!("Baseline audit failed to load: {err}"),
                    excerpt: err.to_string(),
                    diagnosis_status: "confirmed",
                    diagnosis_summary:
                        "Could not read or parse the declared trusted migration baseline file."
                            .to_owned(),
                    provenance: vec![format!("baseline:{}", baseline_path.display())],
                    action_kind: "investigate",
                    action_summary:
                        "Verify the baseline file exists and uses `<sha384>  <file>` format."
                            .to_owned(),
                });
                checks.push(QualifyCheckResult {
                    id: "db/baseline-immutability".to_owned(),
                    disposition: CheckDisposition::Failed,
                    blocked_by: Vec::new(),
                    not_applicable_rule: None,
                    not_applicable_reason: None,
                    finding_count: 1,
                });
            }
        }
    } else {
        checks.push(QualifyCheckResult {
            id: "db/baseline-immutability".to_owned(),
            disposition: CheckDisposition::NotApplicable,
            blocked_by: Vec::new(),
            not_applicable_rule: Some("qualify-config:no-baseline-file".to_owned()),
            not_applicable_reason: Some(
                "No --baseline SHA-384 file was supplied to this qualification invocation."
                    .to_owned(),
            ),
            finding_count: 0,
        });
    }

    let candidate_migrations = load_sorted_migrations(&config.migrations_dir)?;

    // Start one disposable EphemeralCluster for fresh, upgrade, parity, and privileges.
    let mut cluster = EphemeralCluster::start(EphemeralClusterConfig {
        pg_bin_dir: config.pg_bin_dir.clone(),
        ..Default::default()
    })?;
    let pg_version = cluster
        .query_lines("postgres", "SHOW server_version;")?
        .into_iter()
        .next()
        .unwrap_or_else(|| "unknown".to_owned());

    // Create owner and runtime application roles cleanly (non-superuser).
    setup_roles(&cluster, &config.owner_role, &config.app_role)?;

    // 2. Fresh install check (`fresh_db`).
    let fresh_db = "qualify_fresh";
    prepare_database(
        config.pg_bin_dir.as_deref(),
        &cluster,
        fresh_db,
        &config.owner_role,
        &config.app_role,
        &config.extensions,
        config.bootstrap_sql_path.as_deref(),
    )?;
    let fresh_findings = {
        let version_findings = validate_forward_migration_versions(
            &candidate_migrations,
            "db/pg-fresh-install",
            "fresh",
        );
        if version_findings.is_empty() {
            apply_migration_files(
                config.pg_bin_dir.as_deref(),
                &cluster,
                fresh_db,
                &config.owner_role,
                &candidate_migrations,
                "db/pg-fresh-install",
                "fresh",
            )
        } else {
            version_findings
        }
    };
    let fresh_ok = fresh_findings.is_empty();
    let fresh_count = fresh_findings.len();
    findings.extend(fresh_findings);
    checks.push(QualifyCheckResult {
        id: "db/pg-fresh-install".to_owned(),
        disposition: if fresh_ok {
            CheckDisposition::Passed
        } else {
            CheckDisposition::Failed
        },
        blocked_by: Vec::new(),
        not_applicable_rule: None,
        not_applicable_reason: None,
        finding_count: fresh_count,
    });

    // 3. Authentic baseline + seed -> candidate delta upgrade rehearsal (`upgrade_db`).
    let upgrade_db = "qualify_upgrade";
    let (upgrade_disposition, upgrade_findings) = run_upgrade_rehearsal(
        &cluster,
        upgrade_db,
        config,
        &candidate_migrations,
        baseline_head,
    )?;
    let upgrade_count = upgrade_findings.len();
    findings.extend(upgrade_findings);
    checks.push(QualifyCheckResult {
        id: "db/pg-upgrade-rehearsal".to_owned(),
        disposition: upgrade_disposition,
        blocked_by: Vec::new(),
        not_applicable_rule: (upgrade_disposition == CheckDisposition::NotApplicable)
            .then(|| "qualify-config:no-baseline-for-upgrade".to_owned()),
        not_applicable_reason: (upgrade_disposition == CheckDisposition::NotApplicable).then(|| {
            "Neither --baseline-migrations-dir nor --baseline was supplied for upgrade rehearsal."
                .to_owned()
        }),
        finding_count: upgrade_count,
    });

    // 4. Fresh-vs-upgrade normalized schema parity (`pg_dump --schema-only`).
    let mut parity_blockers = Vec::new();
    if !fresh_ok {
        parity_blockers.push("db/pg-fresh-install".to_owned());
    }
    if upgrade_disposition == CheckDisposition::Failed {
        parity_blockers.push("db/pg-upgrade-rehearsal".to_owned());
    }
    if upgrade_disposition == CheckDisposition::NotApplicable {
        checks.push(QualifyCheckResult {
            id: "db/pg-schema-parity".to_owned(),
            disposition: CheckDisposition::NotApplicable,
            blocked_by: Vec::new(),
            not_applicable_rule: Some("qualify-config:no-baseline-for-upgrade".to_owned()),
            not_applicable_reason: Some(
                "Schema parity requires both fresh install and upgrade rehearsal.".to_owned(),
            ),
            finding_count: 0,
        });
    } else if !parity_blockers.is_empty() {
        checks.push(QualifyCheckResult {
            id: "db/pg-schema-parity".to_owned(),
            disposition: CheckDisposition::Blocked,
            blocked_by: parity_blockers,
            not_applicable_rule: None,
            not_applicable_reason: None,
            finding_count: 0,
        });
    } else {
        let parity_findings = check_schema_parity(config, &cluster, fresh_db, upgrade_db)?;
        let parity_count = parity_findings.len();
        findings.extend(parity_findings);
        checks.push(QualifyCheckResult {
            id: "db/pg-schema-parity".to_owned(),
            disposition: if parity_count == 0 {
                CheckDisposition::Passed
            } else {
                CheckDisposition::Failed
            },
            blocked_by: Vec::new(),
            not_applicable_rule: None,
            not_applicable_reason: None,
            finding_count: parity_count,
        });
    }

    // 5. Effective runtime privilege + RLS + SECURITY DEFINER + default privileges audit.
    // Runs on whichever database(s) completed schema setup (fresh, upgrade, or both),
    // blocking only if neither succeeded.
    let mut priv_targets = Vec::new();
    if fresh_ok {
        priv_targets.push(("fresh", fresh_db));
    }
    if upgrade_disposition == CheckDisposition::Passed {
        priv_targets.push(("upgrade", upgrade_db));
    }
    if priv_targets.is_empty() {
        let mut blockers = vec!["db/pg-fresh-install".to_owned()];
        if upgrade_disposition == CheckDisposition::Failed {
            blockers.push("db/pg-upgrade-rehearsal".to_owned());
        }
        checks.push(QualifyCheckResult {
            id: "db/pg-effective-privileges".to_owned(),
            disposition: CheckDisposition::Blocked,
            blocked_by: blockers,
            not_applicable_rule: None,
            not_applicable_reason: None,
            finding_count: 0,
        });
    } else {
        let mut priv_findings = Vec::new();
        for (label, db_name) in priv_targets {
            priv_findings.extend(audit_effective_privileges(
                &cluster, db_name, label, config,
            )?);
        }
        let priv_count = priv_findings.len();
        findings.extend(priv_findings);
        checks.push(QualifyCheckResult {
            id: "db/pg-effective-privileges".to_owned(),
            disposition: if priv_count == 0 {
                CheckDisposition::Passed
            } else {
                CheckDisposition::Failed
            },
            blocked_by: Vec::new(),
            not_applicable_rule: None,
            not_applicable_reason: None,
            finding_count: priv_count,
        });
    }

    cluster.stop();

    let passed = checks.iter().all(|c| {
        matches!(
            c.disposition,
            CheckDisposition::Passed | CheckDisposition::NotApplicable
        )
    });

    let report = QualifyReport {
        schema: QUALIFY_RECEIPT_SCHEMA,
        pg_version,
        passed,
        checks,
        findings,
    };

    if let Some(receipt_path) = &config.receipt_out {
        write_json_atomic(receipt_path, &report)?;
    }
    if let Some(findings_path) = config
        .findings_out
        .clone()
        .or_else(|| env::var_os("SIMIT_FINDINGS_OUT").map(PathBuf::from))
    {
        write_simit_findings(&findings_path, &report)?;
    }

    Ok(report)
}

fn validate_extension_name(name: &str) -> Result<(), EphemeralClusterError> {
    let bytes = name.as_bytes();
    let valid = !bytes.is_empty()
        && bytes.len() <= 63
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-');
    if valid {
        Ok(())
    } else {
        Err(EphemeralClusterError::InvalidIdentifier(name.to_owned()))
    }
}

fn validate_forward_migration_versions(
    migrations: &[MigrationFile],
    check_id: &str,
    phase: &str,
) -> Vec<QualifyFinding> {
    let mut by_version: std::collections::BTreeMap<i64, Vec<&str>> =
        std::collections::BTreeMap::new();
    let mut findings = Vec::new();
    for mig in migrations {
        if let Some(version) = mig.version {
            by_version
                .entry(version)
                .or_default()
                .push(mig.name.as_str());
        } else {
            let rel_path = format!("migrations/{}", mig.name);
            findings.push(QualifyFinding {
                check_id: check_id.to_owned(),
                fingerprint: format!("database/migration-{phase}:invalid-filename:{}", mig.name),
                category: format!("database/migration-{phase}"),
                rule: "harbor-db.invalid-filename".to_owned(),
                subject: rel_path.clone(),
                path: Some(rel_path),
                what_broke: format!(
                    "Forward migration file `{}` does not start with a numeric `<version>_` prefix.",
                    mig.name
                ),
                excerpt: format!("filename={}", mig.name),
                diagnosis_status: "confirmed",
                diagnosis_summary:
                    "SQLx requires forward migration filenames to begin with an integer version prefix followed by `_`."
                        .to_owned(),
                provenance: vec![format!("migrations-dir:{}", mig.name)],
                action_kind: "deterministic",
                action_summary: format!(
                    "Rename `{}` to `<next_version>_<description>.sql` (or move non-migration SQL outside the migrations directory).",
                    mig.name
                ),
            });
        }
    }
    for (version, names) in by_version {
        if names.len() > 1 {
            findings.push(QualifyFinding {
                check_id: check_id.to_owned(),
                fingerprint: format!("database/migration-{phase}:duplicate-version:{version}"),
                category: format!("database/migration-{phase}"),
                rule: "harbor-db.duplicate-version".to_owned(),
                subject: format!("migration-version:{version}"),
                path: Some(names.join(", ")),
                what_broke: format!(
                    "Multiple forward migration files share numeric version {version}: {}",
                    names.join(", ")
                ),
                excerpt: format!("version={version} files={names:?}"),
                diagnosis_status: "confirmed",
                diagnosis_summary:
                    "SQLx stores applied forward migration versions as the primary key in `_sqlx_migrations`, so duplicate forward versions fail at runtime."
                        .to_owned(),
                provenance: names
                    .iter()
                    .map(|n| format!("migrations-dir:{n}"))
                    .collect(),
                action_kind: "deterministic",
                action_summary: format!(
                    "Renumber the duplicate forward migration version {version} to a strictly unique version above the current head."
                ),
            });
        }
    }
    findings
}

#[derive(Debug, Clone)]
struct MigrationFile {
    version: Option<i64>,
    name: String,
    path: PathBuf,
}

fn load_sorted_migrations(dir: &Path) -> Result<Vec<MigrationFile>, QualifyError> {
    let entries = fs::read_dir(dir).map_err(|source| QualifyError::Io {
        path: dir.display().to_string(),
        source,
    })?;
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| QualifyError::Io {
            path: dir.display().to_string(),
            source,
        })?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.ends_with(".sql") || name.ends_with(".down.sql") {
            continue;
        }
        let version = parse_version(name);
        files.push(MigrationFile {
            version,
            name: name.to_owned(),
            path,
        });
    }
    files.sort_by(|a, b| match (a.version, b.version) {
        (Some(va), Some(vb)) => va.cmp(&vb).then_with(|| a.name.cmp(&b.name)),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.name.cmp(&b.name),
    });
    Ok(files)
}

fn parse_version(name: &str) -> Option<i64> {
    let prefix = name.split('_').next()?;
    if prefix.is_empty() || !prefix.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    prefix.parse::<i64>().ok()
}

fn setup_roles(
    cluster: &EphemeralCluster,
    owner_role: &str,
    app_role: &str,
) -> Result<(), QualifyError> {
    cluster.exec_sql(
        "postgres",
        &format!(
            "CREATE ROLE \"{owner_role}\" LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE;\n\
             CREATE ROLE \"{app_role}\" LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE;"
        ),
    )?;
    Ok(())
}

fn prepare_database(
    pg_bin_dir: Option<&Path>,
    cluster: &EphemeralCluster,
    db: &str,
    owner_role: &str,
    app_role: &str,
    extensions: &[String],
    bootstrap_sql_path: Option<&Path>,
) -> Result<(), QualifyError> {
    cluster.exec_sql(
        "postgres",
        &format!(r#"CREATE DATABASE "{db}" OWNER "{owner_role}""#),
    )?;
    cluster.exec_sql(
        db,
        &format!(
            "ALTER SCHEMA public OWNER TO \"{owner_role}\";\n\
             GRANT USAGE ON SCHEMA public TO \"{app_role}\";"
        ),
    )?;
    for ext in extensions {
        cluster.exec_sql(db, &format!(r#"CREATE EXTENSION IF NOT EXISTS "{ext}""#))?;
    }
    if let Some(bootstrap) = bootstrap_sql_path {
        run_sql_file_as_role(pg_bin_dir, cluster, db, "postgres", bootstrap).map_err(|stderr| {
            QualifyError::Cluster(EphemeralClusterError::CommandFailed {
                command: format!("bootstrap {}", bootstrap.display()),
                status: Some(1),
                stderr,
            })
        })?;
    }
    Ok(())
}

fn has_sqlx_no_transaction_directive(sql_path: &Path) -> bool {
    let Ok(text) = fs::read_to_string(sql_path) else {
        return false;
    };
    text.starts_with("-- no-transaction")
}

fn quote_psql_path(path: &Path) -> String {
    let raw = path.display().to_string();
    format!("'{}'", raw.replace('\'', "''"))
}

fn run_sql_file_as_role(
    pg_bin_dir: Option<&Path>,
    cluster: &EphemeralCluster,
    db: &str,
    role: &str,
    sql_path: &Path,
) -> Result<(), String> {
    let mut cmd = match pg_bin_dir {
        Some(dir) => Command::new(dir.join("psql")),
        None => pg_command_for("psql"),
    };
    cmd.arg("-h")
        .arg(cluster.socket_dir())
        .arg("-U")
        .arg(role)
        .arg("-d")
        .arg(db)
        .arg("-X")
        .arg("-q")
        .arg("-v")
        .arg("ON_ERROR_STOP=1");
    if !has_sqlx_no_transaction_directive(sql_path) {
        cmd.arg("--single-transaction");
    }
    let output = cmd
        .arg("-f")
        .arg(sql_path)
        .output()
        .map_err(|err| format!("spawning psql: {err}"))?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        if stderr.is_empty() {
            Err(format!(
                "psql exited with status {:?}",
                output.status.code()
            ))
        } else {
            Err(stderr)
        }
    }
}

fn apply_migration_files(
    pg_bin_dir: Option<&Path>,
    cluster: &EphemeralCluster,
    db: &str,
    owner_role: &str,
    migrations: &[MigrationFile],
    check_id: &str,
    phase: &str,
) -> Vec<QualifyFinding> {
    if migrations.is_empty() {
        return Vec::new();
    }
    // Replay the entire migration stream on one persistent PostgreSQL session
    // (matching SQLx's migrator connection semantics so session state like
    // `SET search_path` carries across files) while keeping per-file
    // transaction boundaries and exact per-file failure attribution.
    let mut script = String::new();
    for mig in migrations {
        script.push_str("\\echo __HARBOR_MIG_START__:");
        script.push_str(&mig.name);
        script.push('\n');
        let no_tx = has_sqlx_no_transaction_directive(&mig.path);
        if !no_tx {
            script.push_str("BEGIN;\n");
        }
        script.push_str("\\i ");
        script.push_str(&quote_psql_path(&mig.path));
        script.push('\n');
        if !no_tx {
            script.push_str("COMMIT;\n");
        }
    }

    let script_path = cluster
        .socket_dir()
        .join(format!("harbor-replay-{db}-{phase}.sql"));
    if let Err(err) = fs::write(&script_path, script.as_bytes()) {
        return vec![QualifyFinding {
            check_id: check_id.to_owned(),
            fingerprint: format!("database/migration-{phase}:script-write-error"),
            category: format!("database/migration-{phase}"),
            rule: "harbor-db.migration-sql-error".to_owned(),
            subject: format!("db:{db}"),
            path: None,
            what_broke: format!("Failed to write temporary replay script for {phase}: {err}"),
            excerpt: err.to_string(),
            diagnosis_status: "confirmed",
            diagnosis_summary: "Could not write migration replay script file.".to_owned(),
            provenance: vec![format!("pg-db:{db}"), format!("pg-role:{owner_role}")],
            action_kind: "investigate",
            action_summary: "Verify disk space and temporary directory permissions.".to_owned(),
        }];
    }

    let mut cmd = match pg_bin_dir {
        Some(dir) => Command::new(dir.join("psql")),
        None => pg_command_for("psql"),
    };
    let output_res = cmd
        .arg("-h")
        .arg(cluster.socket_dir())
        .arg("-U")
        .arg(owner_role)
        .arg("-d")
        .arg(db)
        .arg("-X")
        .arg("-q")
        .arg("-v")
        .arg("ON_ERROR_STOP=1")
        .arg("-f")
        .arg(&script_path)
        .output();
    let _ = fs::remove_file(&script_path);
    let output = match output_res {
        Ok(out) => out,
        Err(err) => {
            return vec![QualifyFinding {
                check_id: check_id.to_owned(),
                fingerprint: format!("database/migration-{phase}:psql-spawn-error"),
                category: format!("database/migration-{phase}"),
                rule: "harbor-db.migration-sql-error".to_owned(),
                subject: format!("db:{db}"),
                path: None,
                what_broke: format!("Failed to spawn psql for {phase} migration replay: {err}"),
                excerpt: err.to_string(),
                diagnosis_status: "confirmed",
                diagnosis_summary: "Could not start psql session for migration replay.".to_owned(),
                provenance: vec![format!("pg-db:{db}"), format!("pg-role:{owner_role}")],
                action_kind: "investigate",
                action_summary: "Verify PostgreSQL binaries are available on PATH or --pg-bin-dir."
                    .to_owned(),
            }];
        }
    };
    if output.status.success() {
        return Vec::new();
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let failing_name = stdout
        .lines()
        .filter_map(|line| line.strip_prefix("__HARBOR_MIG_START__:"))
        .next_back()
        .map(str::trim)
        .unwrap_or_else(|| migrations[0].name.as_str());
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    let excerpt = if stderr.is_empty() {
        format!("psql exited with status {:?}", output.status.code())
    } else {
        stderr.chars().take(1500).collect()
    };
    vec![QualifyFinding {
        check_id: check_id.to_owned(),
        fingerprint: format!("database/migration-{phase}:sql-error:{failing_name}"),
        category: format!("database/migration-{phase}"),
        rule: "harbor-db.migration-sql-error".to_owned(),
        subject: format!("migrations/{failing_name}"),
        path: Some(format!("migrations/{failing_name}")),
        what_broke: format!(
            "Migration `{failing_name}` failed during {phase} execution on PostgreSQL."
        ),
        excerpt,
        diagnosis_status: "confirmed",
        diagnosis_summary: format!(
            "PostgreSQL rejected `{failing_name}` under role `{owner_role}` during {phase} rehearsal."
        ),
        provenance: vec![
            format!("pg-db:{db}"),
            format!("pg-role:{owner_role}"),
            format!("migration:{failing_name}"),
        ],
        action_kind: "investigate",
        action_summary: format!(
            "Fix the SQL error in `{failing_name}` reported by PostgreSQL and re-run qualification."
        ),
    }]
}

fn run_upgrade_rehearsal(
    cluster: &EphemeralCluster,
    upgrade_db: &str,
    config: &QualifyConfig,
    candidate_migrations: &[MigrationFile],
    baseline_head: Option<i64>,
) -> Result<(CheckDisposition, Vec<QualifyFinding>), QualifyError> {
    let (baseline_files, delta_files) = if let Some(base_dir) = &config.baseline_migrations_dir {
        let base = load_sorted_migrations(base_dir)?;
        let mut pre_findings =
            validate_forward_migration_versions(&base, "db/pg-upgrade-rehearsal", "baseline");
        pre_findings.extend(validate_forward_migration_versions(
            candidate_migrations,
            "db/pg-upgrade-rehearsal",
            "upgrade-delta",
        ));
        if !pre_findings.is_empty() {
            return Ok((CheckDisposition::Failed, pre_findings));
        }
        let base_versions: BTreeSet<i64> = base.iter().filter_map(|m| m.version).collect();
        let base_names: BTreeSet<String> = base.iter().map(|m| m.name.clone()).collect();
        // Match SQLx's migrator: replay EVERY unapplied forward migration,
        // including any out-of-order migration whose version falls below the
        // baseline head.
        let delta: Vec<MigrationFile> = candidate_migrations
            .iter()
            .filter(|m| {
                !base_names.contains(&m.name)
                    && m.version.is_none_or(|v| !base_versions.contains(&v))
            })
            .cloned()
            .collect();
        (base, delta)
    } else if let Some(head) = baseline_head {
        let pre_findings = validate_forward_migration_versions(
            candidate_migrations,
            "db/pg-upgrade-rehearsal",
            "upgrade",
        );
        if !pre_findings.is_empty() {
            return Ok((CheckDisposition::Failed, pre_findings));
        }
        let base: Vec<MigrationFile> = candidate_migrations
            .iter()
            .filter(|m| m.version.is_some_and(|v| v <= head))
            .cloned()
            .collect();
        let delta: Vec<MigrationFile> = candidate_migrations
            .iter()
            .filter(|m| m.version.is_some_and(|v| v > head))
            .cloned()
            .collect();
        (base, delta)
    } else {
        return Ok((CheckDisposition::NotApplicable, Vec::new()));
    };

    prepare_database(
        config.pg_bin_dir.as_deref(),
        cluster,
        upgrade_db,
        &config.owner_role,
        &config.app_role,
        &config.extensions,
        config.bootstrap_sql_path.as_deref(),
    )?;

    let mut findings = apply_migration_files(
        config.pg_bin_dir.as_deref(),
        cluster,
        upgrade_db,
        &config.owner_role,
        &baseline_files,
        "db/pg-upgrade-rehearsal",
        "baseline",
    );
    if !findings.is_empty() {
        return Ok((CheckDisposition::Failed, findings));
    }

    if let Some(seed_path) = &config.seed_sql_path
        && let Err(stderr) = run_sql_file_as_role(
            config.pg_bin_dir.as_deref(),
            cluster,
            upgrade_db,
            &config.owner_role,
            seed_path,
        )
    {
        findings.push(QualifyFinding {
            check_id: "db/pg-upgrade-rehearsal".to_owned(),
            fingerprint: "database/migration-upgrade:seed-sql-error".to_owned(),
            category: "database/migration-upgrade".to_owned(),
            rule: "harbor-db.seed-sql-error".to_owned(),
            subject: seed_path.display().to_string(),
            path: Some(seed_path.display().to_string()),
            what_broke: format!(
                "Baseline seed fixture `{}` failed to load before delta migrations.",
                seed_path.display()
            ),
            excerpt: stderr.chars().take(1500).collect(),
            diagnosis_status: "confirmed",
            diagnosis_summary:
                "Deterministic upgrade seed SQL failed against the released baseline schema."
                    .to_owned(),
            provenance: vec![format!("seed:{}", seed_path.display())],
            action_kind: "investigate",
            action_summary: "Repair the seed SQL fixture so it matches the released baseline schema."
                .to_owned(),
        });
        return Ok((CheckDisposition::Failed, findings));
    }

    findings.extend(apply_migration_files(
        config.pg_bin_dir.as_deref(),
        cluster,
        upgrade_db,
        &config.owner_role,
        &delta_files,
        "db/pg-upgrade-rehearsal",
        "upgrade-delta",
    ));
    if !findings.is_empty() {
        return Ok((CheckDisposition::Failed, findings));
    }

    if let Some(verify_path) = &config.post_upgrade_verify_sql_path
        && let Err(stderr) = run_sql_file_as_role(
            config.pg_bin_dir.as_deref(),
            cluster,
            upgrade_db,
            &config.app_role,
            verify_path,
        )
    {
        findings.push(QualifyFinding {
            check_id: "db/pg-upgrade-rehearsal".to_owned(),
            fingerprint: "database/migration-upgrade:post-upgrade-verify-error".to_owned(),
            category: "database/migration-upgrade".to_owned(),
            rule: "harbor-db.post-upgrade-verify-error".to_owned(),
            subject: verify_path.display().to_string(),
            path: Some(verify_path.display().to_string()),
            what_broke: format!(
                "Post-upgrade verification `{}` failed under runtime role `{}`.",
                verify_path.display(),
                config.app_role
            ),
            excerpt: stderr.chars().take(1500).collect(),
            diagnosis_status: "confirmed",
            diagnosis_summary:
                "Post-upgrade runtime verification query failed on the upgraded database."
                    .to_owned(),
            provenance: vec![
                format!("pg-db:{upgrade_db}"),
                format!("pg-role:{}", config.app_role),
                format!("verify:{}", verify_path.display()),
            ],
            action_kind: "investigate",
            action_summary:
                "Inspect the post-upgrade query error and verify data/grants after migration."
                    .to_owned(),
        });
        return Ok((CheckDisposition::Failed, findings));
    }

    Ok((CheckDisposition::Passed, findings))
}

fn check_schema_parity(
    config: &QualifyConfig,
    cluster: &EphemeralCluster,
    fresh_db: &str,
    upgrade_db: &str,
) -> Result<Vec<QualifyFinding>, QualifyError> {
    let fresh_dump = normalized_schema_dump(config.pg_bin_dir.as_deref(), cluster, fresh_db)?;
    let upgrade_dump = normalized_schema_dump(config.pg_bin_dir.as_deref(), cluster, upgrade_db)?;

    if fresh_dump == upgrade_dump {
        return Ok(Vec::new());
    }

    let diff = simple_line_diff(&fresh_dump, &upgrade_dump);
    Ok(vec![QualifyFinding {
        check_id: "db/pg-schema-parity".to_owned(),
        fingerprint: "database/schema-parity:fresh-vs-upgrade-drift".to_owned(),
        category: "database/schema-parity".to_owned(),
        rule: "harbor-db.schema-parity-drift".to_owned(),
        subject: format!("{fresh_db} vs {upgrade_db}"),
        path: None,
        what_broke:
            "Normalized `pg_dump --schema-only` differs between fresh install and upgraded baseline."
                .to_owned(),
        excerpt: diff.chars().take(2000).collect(),
        diagnosis_status: "confirmed",
        diagnosis_summary:
            "Fresh installation and baseline+delta upgrade produced divergent PostgreSQL schemas."
                .to_owned(),
        provenance: vec![
            format!("pg_dump:{fresh_db}"),
            format!("pg_dump:{upgrade_db}"),
        ],
        action_kind: "investigate",
        action_summary:
            "Reconcile fresh and upgrade migration paths so both converge to the exact same schema."
                .to_owned(),
    }])
}

fn normalized_schema_dump(
    pg_bin_dir: Option<&Path>,
    cluster: &EphemeralCluster,
    db: &str,
) -> Result<Vec<String>, QualifyError> {
    let mut cmd = match pg_bin_dir {
        Some(dir) => Command::new(dir.join("pg_dump")),
        None => Command::new("pg_dump"),
    };
    let output = cmd
        .arg("-h")
        .arg(cluster.socket_dir())
        .arg("-U")
        .arg("postgres")
        .arg("-d")
        .arg(db)
        .arg("--schema-only")
        .arg("--no-owner")
        .arg("--no-privileges")
        .output()
        .map_err(|source| QualifyError::Io {
            path: "pg_dump".to_owned(),
            source,
        })?;
    if !output.status.success() {
        return Err(QualifyError::Cluster(
            EphemeralClusterError::CommandFailed {
                command: format!("pg_dump {db}"),
                status: output.status.code(),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            },
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    Ok(normalize_schema_dump(&text))
}

/// Normalize `pg_dump --schema-only` output by stripping dump-level session
/// metadata outside dollar-quoted function bodies while preserving every byte
/// inside `$tag$...$tag$` bodies verbatim.
fn normalize_schema_dump(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut active_dollar_tag: Option<String> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim_end();
        let started_inside = active_dollar_tag.is_some();
        update_dollar_quote_state(line, &mut active_dollar_tag);
        if started_inside {
            out.push(line.to_owned());
            continue;
        }
        if line.is_empty()
            || line.starts_with("--")
            || line.starts_with("\\restrict ")
            || line.starts_with("\\unrestrict ")
            || line.starts_with("SET ")
            || line.starts_with("SELECT pg_catalog.set_config(")
        {
            continue;
        }
        out.push(line.to_owned());
    }
    out
}

fn update_dollar_quote_state(line: &str, active_tag: &mut Option<String>) {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut in_single_quote = false;

    while i < bytes.len() {
        if let Some(tag) = active_tag.as_deref() {
            let tag_bytes = tag.as_bytes();
            if bytes[i..].starts_with(tag_bytes) {
                i += tag_bytes.len();
                *active_tag = None;
            } else {
                i += 1;
            }
            continue;
        }
        if in_single_quote {
            if bytes[i] == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                } else {
                    in_single_quote = false;
                    i += 1;
                }
            } else {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            break;
        }
        if bytes[i] == b'\'' {
            in_single_quote = true;
            i += 1;
            continue;
        }
        if bytes[i] == b'$'
            && let Some(tag) = parse_dollar_tag(&bytes[i..])
        {
            i += tag.len();
            *active_tag = Some(tag);
            continue;
        }
        i += 1;
    }
}

fn parse_dollar_tag(bytes: &[u8]) -> Option<String> {
    let rest = bytes.strip_prefix(b"$")?;
    let end = rest.iter().position(|&b| b == b'$')?;
    let inner = &rest[..end];
    if inner.is_empty()
        || (inner
            .first()
            .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
            && inner
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || *b == b'_'))
    {
        std::str::from_utf8(&bytes[..end + 2])
            .ok()
            .map(str::to_owned)
    } else {
        None
    }
}

fn simple_line_diff(fresh: &[String], upgrade: &[String]) -> String {
    let fresh_set: BTreeSet<&str> = fresh.iter().map(String::as_str).collect();
    let upgrade_set: BTreeSet<&str> = upgrade.iter().map(String::as_str).collect();
    let mut out = Vec::new();
    for line in fresh {
        if !upgrade_set.contains(line.as_str()) {
            out.push(format!("-fresh: {line}"));
        }
    }
    for line in upgrade {
        if !fresh_set.contains(line.as_str()) {
            out.push(format!("+upgrade: {line}"));
        }
    }
    if out.is_empty() {
        out.push("schema lines match as sets but differ in ordering".to_owned());
    }
    out.join("\n")
}

fn audit_effective_privileges(
    cluster: &EphemeralCluster,
    db: &str,
    label: &str,
    config: &QualifyConfig,
) -> Result<Vec<QualifyFinding>, QualifyError> {
    let mut findings = Vec::new();
    let schema_list = config
        .schemas
        .iter()
        .map(|s| format!("'{s}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let app_role = &config.app_role;
    let owner_role = &config.owner_role;

    // 0. Schema USAGE privilege for every audited schema (required by PostgreSQL
    // before any object privilege inside that schema can be used at runtime).
    let schema_rows = cluster.query_lines(
        db,
        &format!(
            "SELECT nspname \
             FROM pg_namespace \
             WHERE nspname IN ({schema_list}) \
               AND NOT has_schema_privilege('{app_role}', oid, 'USAGE') \
             ORDER BY nspname;"
        ),
    )?;
    for schema in schema_rows {
        findings.push(QualifyFinding {
            check_id: "db/pg-effective-privileges".to_owned(),
            fingerprint: format!("database/privileges:missing-schema-usage:{schema}:{app_role}"),
            category: "database/privileges".to_owned(),
            rule: "harbor-db.missing-schema-usage".to_owned(),
            subject: schema.clone(),
            path: None,
            what_broke: format!(
                "Runtime role `{app_role}` lacks USAGE privilege on schema `{schema}` ({label} DB)."
            ),
            excerpt: format!("has_schema_privilege('{app_role}', '{schema}', 'USAGE') = false"),
            diagnosis_status: "confirmed",
            diagnosis_summary: format!(
                "PostgreSQL requires schema USAGE before `{app_role}` can access objects in schema `{schema}`."
            ),
            provenance: vec![format!(
                "pg-catalog:has_schema_privilege:{db}:{app_role}:{schema}"
            )],
            action_kind: "deterministic",
            action_summary: format!("GRANT USAGE ON SCHEMA \"{schema}\" TO \"{app_role}\";"),
        });
    }

    // 1. Catalog-level effective table privileges (`has_table_privilege`).
    let required_tables: BTreeSet<&str> = config
        .required_app_tables
        .iter()
        .map(String::as_str)
        .collect();
    let mut matched_required: BTreeSet<&str> = BTreeSet::new();
    let table_rows = cluster.query_lines(
        db,
        &format!(
            "SELECT n.nspname || '.' || c.relname || '|' || \
                    has_table_privilege('{app_role}', c.oid, 'SELECT') || '|' || \
                    has_table_privilege('{app_role}', c.oid, 'INSERT') || '|' || \
                    has_table_privilege('{app_role}', c.oid, 'UPDATE') || '|' || \
                    has_table_privilege('{app_role}', c.oid, 'DELETE') || '|' || \
                    pg_get_userbyid(c.relowner) \
             FROM pg_class c \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname IN ({schema_list}) \
               AND c.relkind IN ('r', 'p') \
               AND c.relname <> '_sqlx_migrations' \
               AND NOT EXISTS ( \
                 SELECT 1 FROM pg_depend d \
                 WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid AND d.deptype = 'e' \
               ) \
             ORDER BY n.nspname, c.relname;"
        ),
    )?;
    for row in table_rows {
        let parts: Vec<&str> = row.split('|').collect();
        if parts.len() != 6 {
            continue;
        }
        let fq_table = parts[0];
        let short_name = fq_table.split('.').nth(1).unwrap_or(fq_table);
        let matched_fq = if let Some(&req) = required_tables.get(fq_table) {
            matched_required.insert(req);
            true
        } else {
            false
        };
        let matched_short = if let Some(&req) = required_tables.get(short_name) {
            matched_required.insert(req);
            true
        } else {
            false
        };
        let is_explicitly_required = matched_fq || matched_short;
        let must_check = config.require_crud_on_all_tables
            || required_tables.is_empty()
            || is_explicitly_required;
        if !must_check {
            continue;
        }
        let is_true = |val: &str| matches!(val, "t" | "true");
        let perms = [
            ("SELECT", is_true(parts[1])),
            ("INSERT", is_true(parts[2])),
            ("UPDATE", is_true(parts[3])),
            ("DELETE", is_true(parts[4])),
        ];
        let missing: Vec<&str> = perms
            .iter()
            .filter(|(perm, granted)| {
                !*granted
                    && (config.require_crud_on_all_tables
                        || is_explicitly_required
                        || *perm == "SELECT")
            })
            .map(|(perm, _)| *perm)
            .collect();
        if !missing.is_empty() {
            let owner = parts[5];
            findings.push(QualifyFinding {
                check_id: "db/pg-effective-privileges".to_owned(),
                fingerprint: format!(
                    "database/privileges:missing-table-grant:{fq_table}:{app_role}:{}",
                    missing.join(",")
                ),
                category: "database/privileges".to_owned(),
                rule: "harbor-db.missing-effective-table-privilege".to_owned(),
                subject: fq_table.to_owned(),
                path: None,
                what_broke: format!(
                    "Runtime role `{app_role}` lacks {} on `{fq_table}` ({label} DB, owner `{owner}`).",
                    missing.join(", ")
                ),
                excerpt: format!(
                    "has_table_privilege('{app_role}', '{fq_table}', [{}]) = false (owner={owner})",
                    missing.join(", ")
                ),
                diagnosis_status: "confirmed",
                diagnosis_summary: format!(
                    "PostgreSQL catalog `has_table_privilege` confirms `{app_role}` cannot perform {} on `{fq_table}`.",
                    missing.join(", ")
                ),
                provenance: vec![
                    format!("pg-catalog:has_table_privilege:{db}:{app_role}:{fq_table}"),
                    format!("pg-catalog:pg_class.relowner={owner}"),
                ],
                action_kind: "deterministic",
                action_summary: format!(
                    "Grant {} on `{fq_table}` (and configure `ALTER DEFAULT PRIVILEGES FOR ROLE \"{owner_role}\"`) to `{app_role}`.",
                    missing.join(", ")
                ),
            });
        }
    }
    for req in &required_tables {
        if !matched_required.contains(req) {
            findings.push(QualifyFinding {
                check_id: "db/pg-effective-privileges".to_owned(),
                fingerprint: format!("database/privileges:missing-required-table:{req}"),
                category: "database/privileges".to_owned(),
                rule: "harbor-db.missing-required-table".to_owned(),
                subject: (*req).to_owned(),
                path: None,
                what_broke: format!(
                    "Required application table `{req}` was not found in audited schemas ({}) on the {label} DB.",
                    config.schemas.join(", ")
                ),
                excerpt: format!(
                    "required_app_table='{req}' missing from schemas [{}]",
                    config.schemas.join(", ")
                ),
                diagnosis_status: "confirmed",
                diagnosis_summary: format!(
                    "Qualification requires effective CRUD privileges on `{req}`, but no matching table exists in the audited schemas."
                ),
                provenance: vec![
                    format!("pg-catalog:pg_class:{db}"),
                    format!("config:required_app_tables:{req}"),
                ],
                action_kind: "investigate",
                action_summary: format!(
                    "Create table `{req}` in a forward migration or fix the table/schema name in `--required-app-tables` / `--schemas`."
                ),
            });
        }
    }

    // 2. Forbidden PUBLIC grants on sensitive tables (all table privileges).
    if !config.forbid_public_tables.is_empty() {
        for table in &config.forbid_public_tables {
            let escaped = table.replace('\'', "''");
            let rows = cluster.query_lines(
                db,
                &format!(
                    "SELECT string_agg(priv, ',' ORDER BY priv) \
                     FROM unnest(ARRAY['SELECT','INSERT','UPDATE','DELETE','TRUNCATE','REFERENCES','TRIGGER']) AS priv \
                     WHERE to_regclass('{escaped}') IS NOT NULL \
                       AND has_table_privilege('public', to_regclass('{escaped}'), priv);"
                ),
            )?;
            if let Some(granted) = rows.first().map(|s| s.trim()).filter(|s| !s.is_empty()) {
                findings.push(QualifyFinding {
                    check_id: "db/pg-effective-privileges".to_owned(),
                    fingerprint: format!("database/privileges:public-grant:{table}"),
                    category: "database/privileges".to_owned(),
                    rule: "harbor-db.forbidden-public-table-grant".to_owned(),
                    subject: table.clone(),
                    path: None,
                    what_broke: format!(
                        "`PUBLIC` has forbidden privilege(s) ({granted}) on sensitive table `{table}` ({label} DB)."
                    ),
                    excerpt: format!(
                        "has_table_privilege('public', '{table}', [{granted}]) = true"
                    ),
                    diagnosis_status: "confirmed",
                    diagnosis_summary:
                        "Unrestricted PUBLIC grant exposes sensitive table access to any database role."
                            .to_owned(),
                    provenance: vec![format!(
                        "pg-catalog:has_table_privilege:{db}:public:{table}"
                    )],
                    action_kind: "deterministic",
                    action_summary: format!("REVOKE ALL ON TABLE {table} FROM PUBLIC;"),
                });
            }
        }
    }

    // 3. Sequence USAGE privilege for runtime role.
    // Materialize `c.relkind = 'S'` before invoking `has_sequence_privilege`
    // so PostgreSQL never evaluates it on non-sequence rows (e.g. pg_toast).
    // Exclude extension-owned sequences (`deptype = 'e'`) and identity-owned
    // sequences (`deptype = 'i'`), which PostgreSQL evaluates via
    // `nextval_internal` without requiring runtime USAGE grants.
    let seq_rows = cluster.query_lines(
        db,
        &format!(
            "WITH seqs AS MATERIALIZED ( \
               SELECT c.oid, n.nspname || '.' || c.relname AS fq_name \
               FROM pg_class c \
               JOIN pg_namespace n ON n.oid = c.relnamespace \
               WHERE n.nspname IN ({schema_list}) \
                 AND c.relkind = 'S' \
                 AND NOT EXISTS ( \
                   SELECT 1 FROM pg_depend d \
                   WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid AND d.deptype IN ('e', 'i') \
                 ) \
             ) \
             SELECT fq_name FROM seqs \
             WHERE NOT has_sequence_privilege('{app_role}', oid, 'USAGE') \
             ORDER BY fq_name;"
        ),
    )?;
    for seq in seq_rows {
        findings.push(QualifyFinding {
            check_id: "db/pg-effective-privileges".to_owned(),
            fingerprint: format!("database/privileges:missing-sequence-usage:{seq}:{app_role}"),
            category: "database/privileges".to_owned(),
            rule: "harbor-db.missing-sequence-usage".to_owned(),
            subject: seq.clone(),
            path: None,
            what_broke: format!(
                "Runtime role `{app_role}` lacks USAGE privilege on sequence `{seq}` ({label} DB)."
            ),
            excerpt: format!("has_sequence_privilege('{app_role}', '{seq}', 'USAGE') = false"),
            diagnosis_status: "confirmed",
            diagnosis_summary: format!(
                "INSERTs using sequence `{seq}` will fail at runtime under `{app_role}`."
            ),
            provenance: vec![format!(
                "pg-catalog:has_sequence_privilege:{db}:{app_role}:{seq}"
            )],
            action_kind: "deterministic",
            action_summary: format!("GRANT USAGE, SELECT ON SEQUENCE {seq} TO \"{app_role}\";"),
        });
    }

    // 4. RLS enabled with zero policies (locks out non-owner runtime role completely).
    let rls_rows = cluster.query_lines(
        db,
        &format!(
            "SELECT n.nspname || '.' || c.relname \
             FROM pg_class c \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname IN ({schema_list}) \
               AND c.relkind IN ('r', 'p') \
               AND c.relrowsecurity = true \
               AND NOT EXISTS (SELECT 1 FROM pg_policy p WHERE p.polrelid = c.oid) \
             ORDER BY n.nspname, c.relname;"
        ),
    )?;
    for table in rls_rows {
        findings.push(QualifyFinding {
            check_id: "db/pg-effective-privileges".to_owned(),
            fingerprint: format!("database/privileges:rls-no-policies:{table}"),
            category: "database/privileges".to_owned(),
            rule: "harbor-db.rls-enabled-without-policies".to_owned(),
            subject: table.clone(),
            path: None,
            what_broke: format!(
                "Table `{table}` has Row-Level Security enabled with zero `pg_policy` definitions ({label} DB)."
            ),
            excerpt: format!("pg_class.relrowsecurity=true AND count(pg_policy)=0 for {table}"),
            diagnosis_status: "confirmed",
            diagnosis_summary:
                "PostgreSQL denies all rows to non-owner roles when RLS is enabled without any policies."
                    .to_owned(),
            provenance: vec![
                format!("pg-catalog:pg_class.relrowsecurity:{db}:{table}"),
                format!("pg-catalog:pg_policy:{db}:{table}=0"),
            ],
            action_kind: "investigate",
            action_summary: format!(
                "Add explicit RLS policies for `{table}` or disable RLS if not intended."
            ),
        });
    }

    // 5. SECURITY DEFINER functions missing explicit `SET search_path`.
    let secdef_rows = cluster.query_lines(
        db,
        &format!(
            "SELECT n.nspname || '.' || p.proname || '(' || pg_get_function_identity_arguments(p.oid) || ')' \
             FROM pg_proc p \
             JOIN pg_namespace n ON n.oid = p.pronamespace \
             WHERE n.nspname IN ({schema_list}) \
               AND p.prosecdef = true \
               AND NOT EXISTS ( \
                 SELECT 1 FROM unnest(coalesce(p.proconfig, ARRAY[]::text[])) cfg \
                 WHERE cfg LIKE 'search_path=%' \
               ) \
               AND NOT EXISTS ( \
                 SELECT 1 FROM pg_depend d \
                 WHERE d.classid = 'pg_proc'::regclass AND d.objid = p.oid AND d.deptype = 'e' \
               ) \
             ORDER BY 1;"
        ),
    )?;
    for func in secdef_rows {
        findings.push(QualifyFinding {
            check_id: "db/pg-effective-privileges".to_owned(),
            fingerprint: format!("database/privileges:secdef-missing-search-path:{func}"),
            category: "database/privileges".to_owned(),
            rule: "harbor-db.security-definer-without-search-path".to_owned(),
            subject: func.clone(),
            path: None,
            what_broke: format!(
                "`SECURITY DEFINER` function `{func}` does not pin `SET search_path` ({label} DB)."
            ),
            excerpt: format!("pg_proc.prosecdef=true AND search_path missing from proconfig for {func}"),
            diagnosis_status: "confirmed",
            diagnosis_summary:
                "SECURITY DEFINER functions without an explicit search_path are vulnerable to object-resolution hijacking."
                    .to_owned(),
            provenance: vec![format!("pg-catalog:pg_proc.proconfig:{db}:{func}")],
            action_kind: "deterministic",
            action_summary: format!(
                "Alter `{func}` to set `SET search_path = pg_catalog, public` (or explicit schema list)."
            ),
        });
    }

    Ok(findings)
}

fn pg_command_for(tool: &str) -> Command {
    if let Some(dir) = env::var_os("HARBOR_DB_PG_BIN_DIR")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HARBOR_DB_TEST_POSTGRES").map(|p| PathBuf::from(p).join("bin")))
        && dir.join(tool).is_file()
    {
        return Command::new(dir.join(tool));
    }
    Command::new(tool)
}

#[derive(Serialize)]
struct ProducerWire {
    name: &'static str,
    version: &'static str,
}

#[derive(Serialize)]
struct LocationWire {
    path: String,
}

#[derive(Serialize)]
struct EvidenceWire {
    excerpt: String,
    exit_code: i32,
}

#[derive(Serialize)]
struct DiagnosisWire {
    status: &'static str,
    summary: String,
    provenance: Vec<String>,
}

#[derive(Serialize)]
struct ActionWire {
    kind: &'static str,
    summary: String,
}

#[derive(Serialize)]
struct SimitFindingWire {
    check_id: String,
    fingerprint: String,
    category: String,
    rule: String,
    severity: &'static str,
    subject: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    location: Option<LocationWire>,
    what_broke: String,
    raw_evidence: EvidenceWire,
    diagnosis: DiagnosisWire,
    suggested_action: ActionWire,
}

#[derive(Serialize)]
struct SimitFindingsDocWire {
    schema: &'static str,
    check_id: String,
    revision: String,
    run_id: String,
    attempt: u64,
    producer: ProducerWire,
    findings: Vec<SimitFindingWire>,
}

fn write_simit_findings(path: &Path, report: &QualifyReport) -> Result<(), QualifyError> {
    let check_id = env::var("SIMIT_CHECK_ID")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "db/pg-qualify".to_owned());
    let revision = env::var("SIMIT_REVISION")
        .ok()
        .filter(|v| v.len() == 40 && v.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .unwrap_or_else(|| ZERO_REVISION.to_owned());
    let run_id = env::var("SIMIT_RUN_ID")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "local".to_owned());
    let attempt = env::var("SIMIT_ATTEMPT")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&n| n >= 1)
        .unwrap_or(1);

    let findings = report
        .findings
        .iter()
        .map(|f| SimitFindingWire {
            check_id: f.check_id.clone(),
            fingerprint: f.fingerprint.clone(),
            category: f.category.clone(),
            rule: f.rule.clone(),
            severity: "error",
            subject: f.subject.clone(),
            location: f.path.as_ref().map(|p| LocationWire { path: p.clone() }),
            what_broke: f.what_broke.clone(),
            raw_evidence: EvidenceWire {
                excerpt: f.excerpt.clone(),
                exit_code: 1,
            },
            diagnosis: DiagnosisWire {
                status: f.diagnosis_status,
                summary: f.diagnosis_summary.clone(),
                provenance: f.provenance.clone(),
            },
            suggested_action: ActionWire {
                kind: f.action_kind,
                summary: f.action_summary.clone(),
            },
        })
        .collect();

    let doc = SimitFindingsDocWire {
        schema: SIMIT_FINDINGS_SCHEMA,
        check_id,
        revision,
        run_id,
        attempt,
        producer: ProducerWire {
            name: "harbor-db-qualify",
            version: env!("CARGO_PKG_VERSION"),
        },
        findings,
    };
    write_json_atomic(path, &doc)
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), QualifyError> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|source| QualifyError::Io {
            path: parent.display().to_string(),
            source,
        })?;
    }
    let mut json = serde_json::to_string_pretty(value)?;
    json.push('\n');
    let tmp = path.with_extension("qualify.tmp");
    fs::write(&tmp, json).map_err(|source| QualifyError::Io {
        path: tmp.display().to_string(),
        source,
    })?;
    fs::rename(&tmp, path).map_err(|source| QualifyError::Io {
        path: path.display().to_string(),
        source,
    })?;
    Ok(())
}

/// Helper to summarize check dispositions into a map (useful for callers and tests).
#[must_use]
pub fn dispositions_by_id(report: &QualifyReport) -> BTreeMap<String, CheckDisposition> {
    report
        .checks
        .iter()
        .map(|c| (c.id.clone(), c.disposition))
        .collect()
}
