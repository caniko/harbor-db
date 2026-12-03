//! Trusted append-only migration checksum baseline auditing (`harbor-db audit`).
//!
//! Validates every migration file in one non-bailing pass without requiring a
//! live database, and optionally emits `simit.ci-findings.v1` JSON (zero Rust
//! crate dependency on `simit`).

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;
use sha2::{Digest, Sha384};
use thiserror::Error;

const SIMIT_FINDINGS_SCHEMA: &str = "simit.ci-findings.v1";
const ZERO_REVISION: &str = "0000000000000000000000000000000000000000";

#[derive(Debug, Error)]
pub enum AuditError {
    #[error("reading {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid baseline entry at line {line}: {detail}")]
    InvalidBaseline { line: usize, detail: String },
    #[error("serializing findings: {0}")]
    Serialize(#[from] serde_json::Error),
}

/// One discovered violation during a non-bailing migration audit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditViolation {
    pub rule: &'static str,
    pub subject: String,
    pub path: Option<String>,
    pub what_broke: String,
    pub excerpt: String,
    pub diagnosis_summary: String,
    pub provenance: Vec<String>,
    pub action_kind: &'static str,
    pub action_summary: String,
}

/// Summary of one complete non-bailing migration baseline audit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditReport {
    pub scanned_files: usize,
    pub baseline_entries: usize,
    pub baseline_head: Option<i64>,
    pub violations: Vec<AuditViolation>,
    pub appended_entries: Vec<(String, String)>,
}

impl AuditReport {
    pub fn passed(&self) -> bool {
        self.violations.is_empty()
    }
}

/// Options controlling `audit_migrations`.
#[derive(Debug, Clone)]
pub struct AuditOptions {
    pub migrations_dir: PathBuf,
    pub baseline_path: PathBuf,
    /// Append-only mode: only appends migrations with `version > baseline_head`,
    /// NEVER overwrites or deletes existing baseline entries.
    pub append_new_to_baseline: bool,
    /// Optional `simit.ci-findings.v1` output path.
    pub findings_out: Option<PathBuf>,
    /// Check ID recorded in emitted findings (defaults to `SIMIT_CHECK_ID` or
    /// `harbor-db/baseline-immutability`).
    pub check_id: Option<String>,
}

/// Audit all SQL migrations in `migrations_dir` against a trusted append-only
/// SHA-384 baseline file, collecting EVERY violation in one pass.
pub fn audit_migrations(options: &AuditOptions) -> Result<AuditReport, AuditError> {
    let baseline = load_baseline(&options.baseline_path)?;
    let baseline_head = baseline
        .keys()
        .filter_map(|name| parse_migration_version(name))
        .max();

    let mut discovered: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut by_version: BTreeMap<i64, Vec<String>> = BTreeMap::new();

    let entries = fs::read_dir(&options.migrations_dir).map_err(|source| AuditError::Io {
        path: options.migrations_dir.display().to_string(),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| AuditError::Io {
            path: options.migrations_dir.display().to_string(),
            source,
        })?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.ends_with(".sql") {
            continue;
        }
        let bytes = fs::read(&path).map_err(|source| AuditError::Io {
            path: path.display().to_string(),
            source,
        })?;
        if let Some(version) = parse_migration_version(name) {
            by_version.entry(version).or_default().push(name.to_owned());
        }
        discovered.insert(name.to_owned(), bytes);
    }

    let mut violations = Vec::new();
    let baseline_display = options.baseline_path.display().to_string();

    // 1. Duplicate migration version prefixes (allowing valid SQLx `.up.sql` / `.down.sql` pairs).
    for (version, mut names) in by_version {
        names.sort();
        let is_reversible_pair = names.len() == 2
            && names.iter().filter(|n| n.ends_with(".up.sql")).count() == 1
            && names.iter().filter(|n| n.ends_with(".down.sql")).count() == 1;
        if names.len() > 1 && !is_reversible_pair {
            violations.push(AuditViolation {
                rule: "harbor-db.duplicate-version",
                subject: format!("migration-version:{version}"),
                path: Some(names.join(", ")),
                what_broke: format!(
                    "Multiple migration files share numeric version {version}: {}",
                    names.join(", ")
                ),
                excerpt: format!("version={version} files={names:?}"),
                diagnosis_summary:
                    "SQLx migration versions must be strictly unique across the migrations directory."
                        .to_owned(),
                provenance: names
                    .iter()
                    .map(|n| format!("migrations-dir:{n}"))
                    .collect(),
                action_kind: "deterministic",
                action_summary: format!(
                    "Renumber the newly added duplicate version {version} above the current head."
                ),
            });
        }
    }

    // 2. Check every trusted baseline entry: missing or modified bytes.
    for (name, expected_sha384) in &baseline {
        let rel_path = format!("migrations/{name}");
        match discovered.get(name) {
            None => {
                violations.push(AuditViolation {
                    rule: "harbor-db.baseline-file-missing",
                    subject: rel_path.clone(),
                    path: Some(rel_path),
                    what_broke: format!(
                        "Pinned historical migration `{name}` is missing from `{}`.",
                        options.migrations_dir.display()
                    ),
                    excerpt: format!("expected_sha384={expected_sha384} actual=MISSING"),
                    diagnosis_summary:
                        "Deleting or renaming a released migration breaks SQLx history validation on deployed databases."
                            .to_owned(),
                    provenance: vec![format!("trusted-baseline:{baseline_display}:{name}")],
                    action_kind: "deterministic",
                    action_summary: format!(
                        "Restore `{name}` unchanged and apply any rollback/change as a new forward migration."
                    ),
                });
            }
            Some(bytes) => {
                let actual_sha384 = sha384_hex(bytes);
                if actual_sha384 != *expected_sha384 {
                    violations.push(AuditViolation {
                        rule: "harbor-db.baseline-sha384-mismatch",
                        subject: rel_path.clone(),
                        path: Some(rel_path),
                        what_broke: format!(
                            "Historical migration `{name}` SHA-384 differs from trusted baseline."
                        ),
                        excerpt: format!("expected={expected_sha384} actual={actual_sha384}"),
                        diagnosis_summary:
                            "File bytes of a previously released migration were modified, which fails SQLx checksum verification against deployed databases."
                                .to_owned(),
                        provenance: vec![
                            format!("trusted-baseline:{baseline_display}:{name}"),
                            format!("sha384:expected={expected_sha384},actual={actual_sha384}"),
                        ],
                        action_kind: "deterministic",
                        action_summary: format!(
                            "Restore `{name}` to its released bytes and express the change as a new forward migration."
                        ),
                    });
                }
            }
        }
    }

    // 3. Detect out-of-order new migrations inserted below the trusted baseline head.
    let mut candidates_to_append: Vec<(i64, String, String)> = Vec::new();
    let baseline_names: BTreeSet<&str> = baseline.keys().map(String::as_str).collect();
    for (name, bytes) in &discovered {
        if baseline_names.contains(name.as_str()) {
            continue;
        }
        let Some(version) = parse_migration_version(name) else {
            let rel_path = format!("migrations/{name}");
            violations.push(AuditViolation {
                rule: "harbor-db.invalid-filename",
                subject: rel_path.clone(),
                path: Some(rel_path),
                what_broke: format!(
                    "Migration file `{name}` does not start with a numeric `<version>_` prefix."
                ),
                excerpt: format!("filename={name}"),
                diagnosis_summary:
                    "SQLx requires migration filenames to begin with an integer version prefix followed by `_`."
                        .to_owned(),
                provenance: vec![format!("migrations-dir:{name}")],
                action_kind: "deterministic",
                action_summary: format!(
                    "Rename `{name}` to `<next_version>_<description>.sql`."
                ),
            });
            continue;
        };
        if let Some(head) = baseline_head
            && version <= head
        {
            let rel_path = format!("migrations/{name}");
            violations.push(AuditViolation {
                rule: "harbor-db.version-below-baseline-head",
                subject: rel_path.clone(),
                path: Some(rel_path),
                what_broke: format!(
                    "New migration `{name}` (version {version}) is at or below trusted baseline head {head}."
                ),
                excerpt: format!("new_version={version} baseline_head={head}"),
                diagnosis_summary:
                    "Inserting a new migration below an already-released version creates out-of-order history relative to deployed databases."
                        .to_owned(),
                provenance: vec![
                    format!("trusted-baseline:{baseline_display}:head={head}"),
                    format!("migrations-dir:{name}"),
                ],
                action_kind: "deterministic",
                action_summary: format!(
                    "Renumber `{name}` to a version strictly greater than {head}."
                ),
            });
        } else {
            candidates_to_append.push((version, name.clone(), sha384_hex(bytes)));
        }
    }

    // Append-only update: ONLY succeeds when zero historical violations exist,
    // and strictly preserves all existing baseline lines byte-for-byte.
    let mut appended_entries = Vec::new();
    if options.append_new_to_baseline && violations.is_empty() && !candidates_to_append.is_empty() {
        candidates_to_append.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let mut updated = if options.baseline_path.exists() {
            fs::read_to_string(&options.baseline_path).map_err(|source| AuditError::Io {
                path: baseline_display.clone(),
                source,
            })?
        } else {
            String::new()
        };
        if !updated.is_empty() && !updated.ends_with('\n') {
            updated.push('\n');
        }
        for (_, name, digest) in candidates_to_append {
            updated.push_str(&format!("{digest}  {name}\n"));
            appended_entries.push((name, digest));
        }
        fs::write(&options.baseline_path, updated).map_err(|source| AuditError::Io {
            path: baseline_display,
            source,
        })?;
    }

    let report = AuditReport {
        scanned_files: discovered.len(),
        baseline_entries: baseline.len(),
        baseline_head,
        violations,
        appended_entries,
    };

    if let Some(findings_path) = options
        .findings_out
        .clone()
        .or_else(|| env::var_os("SIMIT_FINDINGS_OUT").map(PathBuf::from))
    {
        write_simit_findings(&findings_path, &report, options.check_id.as_deref())?;
    }

    Ok(report)
}

fn load_baseline(path: &Path) -> Result<BTreeMap<String, String>, AuditError> {
    let text = fs::read_to_string(path).map_err(|source| AuditError::Io {
        path: path.display().to_string(),
        source,
    })?;
    let mut entries = BTreeMap::new();
    for (idx, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((digest, name)) = line.split_once("  ") else {
            return Err(AuditError::InvalidBaseline {
                line: idx + 1,
                detail: "expected `<96-hex-sha384>  <filename>`".to_owned(),
            });
        };
        if digest.len() != 96
            || !digest
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(AuditError::InvalidBaseline {
                line: idx + 1,
                detail: format!("invalid SHA-384 hex digest `{digest}`"),
            });
        }
        if name.trim().is_empty() || name.contains('/') || name.contains('\\') {
            return Err(AuditError::InvalidBaseline {
                line: idx + 1,
                detail: format!("invalid migration filename `{name}`"),
            });
        }
        if entries.insert(name.to_owned(), digest.to_owned()).is_some() {
            return Err(AuditError::InvalidBaseline {
                line: idx + 1,
                detail: format!("duplicate baseline entry for `{name}`"),
            });
        }
    }
    Ok(entries)
}

fn parse_migration_version(name: &str) -> Option<i64> {
    let prefix = name.split('_').next()?;
    if prefix.is_empty() || !prefix.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    prefix.parse::<i64>().ok()
}

fn sha384_hex(bytes: &[u8]) -> String {
    let digest = Sha384::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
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
struct FindingWire {
    check_id: String,
    fingerprint: String,
    category: &'static str,
    rule: &'static str,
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
struct FindingsDocWire {
    schema: &'static str,
    check_id: String,
    revision: String,
    run_id: String,
    attempt: u64,
    producer: ProducerWire,
    findings: Vec<FindingWire>,
}

fn write_simit_findings(
    path: &Path,
    report: &AuditReport,
    override_check_id: Option<&str>,
) -> Result<(), AuditError> {
    let check_id = override_check_id
        .map(str::to_owned)
        .or_else(|| env::var("SIMIT_CHECK_ID").ok().filter(|v| !v.is_empty()))
        .unwrap_or_else(|| "harbor-db/baseline-immutability".to_owned());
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

    let findings: Vec<FindingWire> = report
        .violations
        .iter()
        .map(|v| FindingWire {
            check_id: check_id.clone(),
            fingerprint: format!("database/migration-immutability:{}:{}", v.rule, v.subject),
            category: "database/migration-immutability",
            rule: v.rule,
            severity: "error",
            subject: v.subject.clone(),
            location: v.path.as_ref().map(|p| LocationWire { path: p.clone() }),
            what_broke: v.what_broke.clone(),
            raw_evidence: EvidenceWire {
                excerpt: v.excerpt.clone(),
                exit_code: 1,
            },
            diagnosis: DiagnosisWire {
                status: "confirmed",
                summary: v.diagnosis_summary.clone(),
                provenance: v.provenance.clone(),
            },
            suggested_action: ActionWire {
                kind: v.action_kind,
                summary: v.action_summary.clone(),
            },
        })
        .collect();

    let doc = FindingsDocWire {
        schema: SIMIT_FINDINGS_SCHEMA,
        check_id,
        revision,
        run_id,
        attempt,
        producer: ProducerWire {
            name: "harbor-db",
            version: env!("CARGO_PKG_VERSION"),
        },
        findings,
    };

    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|source| AuditError::Io {
            path: parent.display().to_string(),
            source,
        })?;
    }
    let mut json = serde_json::to_string_pretty(&doc)?;
    json.push('\n');
    let tmp = path.with_extension("findings.tmp");
    fs::write(&tmp, json).map_err(|source| AuditError::Io {
        path: tmp.display().to_string(),
        source,
    })?;
    fs::rename(&tmp, path).map_err(|source| AuditError::Io {
        path: path.display().to_string(),
        source,
    })?;
    Ok(())
}
