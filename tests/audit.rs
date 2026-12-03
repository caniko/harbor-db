use std::fs;

use harbor_db::audit::{AuditOptions, audit_migrations};
use serde_json::Value;
use sha2::{Digest, Sha384};
use tempfile::tempdir;

fn sha384_hex(bytes: &[u8]) -> String {
    let digest = Sha384::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[test]
fn audit_collects_all_violations_in_one_pass_and_emits_simit_findings() {
    let tmp = tempdir().expect("tempdir");
    let migrations = tmp.path().join("migrations");
    fs::create_dir_all(&migrations).expect("mkdir");

    let m1 = b"CREATE TABLE users (id BIGINT PRIMARY KEY);\n";
    let m2 = b"CREATE TABLE posts (id BIGINT PRIMARY KEY);\n";
    let m3 = b"CREATE TABLE comments (id BIGINT PRIMARY KEY);\n";

    // Baseline pins 0001, 0002, and 0003.
    let baseline = tmp.path().join("baseline.sha384");
    fs::write(
        &baseline,
        format!(
            "{}  0001_users.sql\n{}  0002_posts.sql\n{}  0003_comments.sql\n",
            sha384_hex(m1),
            sha384_hex(m2),
            sha384_hex(m3),
        ),
    )
    .expect("write baseline");

    // Introduce 4 simultaneous violations:
    // 1. Modified historical migration 0001
    fs::write(
        migrations.join("0001_users.sql"),
        b"CREATE TABLE users (id BIGINT PRIMARY KEY, email TEXT);\n",
    )
    .expect("write m1");
    // 2. Missing historical migration 0002 (do not write it)
    // 3. Intact 0003 + duplicate version 0003
    fs::write(migrations.join("0003_comments.sql"), m3).expect("write m3");
    fs::write(
        migrations.join("0003_duplicate.sql"),
        b"CREATE TABLE extra (id INT);\n",
    )
    .expect("write dup");
    // 4. New migration inserted below baseline head (version 2 <= 3)
    fs::write(
        migrations.join("0002_sneaky.sql"),
        b"CREATE TABLE sneaky (id INT);\n",
    )
    .expect("write sneaky");

    let findings_out = tmp.path().join("out").join("audit-findings.json");
    let report = audit_migrations(&AuditOptions {
        migrations_dir: migrations.clone(),
        baseline_path: baseline.clone(),
        // Even with append_new_to_baseline=true, historical violations MUST
        // NOT overwrite or mutate the trusted baseline!
        append_new_to_baseline: true,
        findings_out: Some(findings_out.clone()),
        check_id: Some("db/baseline-immutability".to_owned()),
    })
    .expect("audit runs");

    assert!(!report.passed());
    assert!(report.appended_entries.is_empty());

    let rules: Vec<&str> = report.violations.iter().map(|v| v.rule).collect();
    assert!(rules.contains(&"harbor-db.baseline-sha384-mismatch"));
    assert!(rules.contains(&"harbor-db.baseline-file-missing"));
    assert!(rules.contains(&"harbor-db.duplicate-version"));
    assert!(rules.contains(&"harbor-db.version-below-baseline-head"));

    // Baseline file must remain strictly untouched.
    let baseline_after = fs::read_to_string(&baseline).expect("read baseline");
    assert!(baseline_after.contains("0002_posts.sql"));
    assert!(!baseline_after.contains("0002_sneaky.sql"));

    // Verify emitted simit.ci-findings.v1 document.
    let parsed: Value =
        serde_json::from_str(&fs::read_to_string(&findings_out).expect("read findings"))
            .expect("valid json");
    assert_eq!(parsed["schema"], "simit.ci-findings.v1");
    assert_eq!(parsed["check_id"], "db/baseline-immutability");
    assert_eq!(parsed["producer"]["name"], "harbor-db");
    let findings = parsed["findings"].as_array().expect("findings array");
    assert_eq!(findings.len(), report.violations.len());
    for finding in findings {
        assert_eq!(finding["diagnosis"]["status"], "confirmed");
        assert_eq!(finding["suggested_action"]["kind"], "deterministic");
    }
}

#[test]
fn append_only_update_appends_only_strictly_newer_migrations() {
    let tmp = tempdir().expect("tempdir");
    let migrations = tmp.path().join("migrations");
    fs::create_dir_all(&migrations).expect("mkdir");

    let m1 = b"CREATE TABLE users (id BIGINT PRIMARY KEY);\n";
    let m2 = b"CREATE TABLE posts (id BIGINT PRIMARY KEY);\n";
    fs::write(migrations.join("0001_users.sql"), m1).expect("write m1");
    fs::write(migrations.join("0002_posts.sql"), m2).expect("write m2");

    let baseline = tmp.path().join("baseline.sha384");
    fs::write(&baseline, format!("{}  0001_users.sql\n", sha384_hex(m1))).expect("write baseline");

    let report = audit_migrations(&AuditOptions {
        migrations_dir: migrations.clone(),
        baseline_path: baseline.clone(),
        append_new_to_baseline: true,
        findings_out: None,
        check_id: None,
    })
    .expect("audit runs");
    assert!(report.passed());
    assert_eq!(report.appended_entries.len(), 1);
    assert_eq!(report.appended_entries[0].0, "0002_posts.sql");

    // Re-running audit without update passes cleanly with 2 baseline entries.
    let verify = audit_migrations(&AuditOptions {
        migrations_dir: migrations,
        baseline_path: baseline,
        append_new_to_baseline: false,
        findings_out: None,
        check_id: None,
    })
    .expect("re-audit");
    assert!(verify.passed());
    assert_eq!(verify.baseline_entries, 2);
    assert_eq!(verify.baseline_head, Some(2));
}
