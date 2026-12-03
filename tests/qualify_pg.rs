#![cfg(feature = "testing")]

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use harbor_db::testing::qualify::{
    CheckDisposition, QualifyConfig, dispositions_by_id, qualify_postgres,
};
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

fn find_pg_bin_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("HARBOR_DB_PG_BIN_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HARBOR_DB_TEST_POSTGRES").map(|p| PathBuf::from(p).join("bin"))
        })
        && dir.join("initdb").is_file()
    {
        return Some(dir);
    }
    if Command::new("initdb")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
    {
        return None;
    }
    None
}

fn pg_available() -> bool {
    find_pg_bin_dir().is_some()
        || Command::new("initdb")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
}

#[test]
fn qualify_all_five_checks_pass_on_clean_migrations() {
    if !pg_available() {
        return;
    }
    let tmp = tempdir().expect("tempdir");
    let migrations = tmp.path().join("migrations");
    fs::create_dir_all(&migrations).expect("mkdir");

    let m1 = br#"CREATE TABLE items (
    id BIGSERIAL PRIMARY KEY,
    title TEXT NOT NULL
);
GRANT SELECT, INSERT, UPDATE, DELETE ON TABLE items TO app_runtime;
GRANT USAGE, SELECT ON SEQUENCE items_id_seq TO app_runtime;
"#;
    let m2 = br#"ALTER TABLE items ADD COLUMN slug TEXT NOT NULL DEFAULT 'unset';
"#;
    fs::write(migrations.join("0001_init.sql"), m1).expect("m1");
    fs::write(migrations.join("0002_slug.sql"), m2).expect("m2");

    let baseline = tmp.path().join("baseline.sha384");
    fs::write(&baseline, format!("{}  0001_init.sql\n", sha384_hex(m1))).expect("baseline");

    let seed = tmp.path().join("seed.sql");
    fs::write(
        &seed,
        "INSERT INTO items (title) VALUES ('existing row');\n",
    )
    .expect("seed");

    let verify = tmp.path().join("verify.sql");
    fs::write(
        &verify,
        "SELECT count(*) FROM items WHERE slug = 'unset';\n",
    )
    .expect("verify");

    let findings_out = tmp.path().join("findings.json");
    let report = qualify_postgres(&QualifyConfig {
        pg_bin_dir: find_pg_bin_dir(),
        migrations_dir: migrations,
        baseline_path: Some(baseline),
        seed_sql_path: Some(seed),
        post_upgrade_verify_sql_path: Some(verify),
        findings_out: Some(findings_out.clone()),
        ..QualifyConfig::default()
    })
    .expect("qualify");

    assert!(report.passed, "report={report:#?}");
    assert!(report.findings.is_empty());
    let disp = dispositions_by_id(&report);
    assert_eq!(disp["db/baseline-immutability"], CheckDisposition::Passed);
    assert_eq!(disp["db/pg-fresh-install"], CheckDisposition::Passed);
    assert_eq!(disp["db/pg-upgrade-rehearsal"], CheckDisposition::Passed);
    assert_eq!(disp["db/pg-schema-parity"], CheckDisposition::Passed);
    assert_eq!(disp["db/pg-effective-privileges"], CheckDisposition::Passed);

    let parsed: Value =
        serde_json::from_str(&fs::read_to_string(&findings_out).expect("read findings"))
            .expect("valid json");
    assert_eq!(parsed["schema"], "simit.ci-findings.v1");
    assert_eq!(parsed["findings"].as_array().expect("array").len(), 0);
}

#[test]
fn qualify_catches_upgrade_only_failure_on_seeded_rows_while_blocking_parity_and_running_privileges()
 {
    if !pg_available() {
        return;
    }
    let tmp = tempdir().expect("tempdir");
    let migrations = tmp.path().join("migrations");
    fs::create_dir_all(&migrations).expect("mkdir");

    let m1 = br#"CREATE TABLE items (
    id BIGSERIAL PRIMARY KEY,
    title TEXT NOT NULL
);
GRANT SELECT, INSERT, UPDATE, DELETE ON TABLE items TO app_runtime;
GRANT USAGE, SELECT ON SEQUENCE items_id_seq TO app_runtime;
"#;
    // NOT NULL without DEFAULT passes on empty fresh DB, fails on seeded upgrade DB!
    let m2 = b"ALTER TABLE items ADD COLUMN code TEXT NOT NULL;\n";
    fs::write(migrations.join("0001_init.sql"), m1).expect("m1");
    fs::write(migrations.join("0002_not_null_no_default.sql"), m2).expect("m2");

    let baseline = tmp.path().join("baseline.sha384");
    fs::write(&baseline, format!("{}  0001_init.sql\n", sha384_hex(m1))).expect("baseline");

    let seed = tmp.path().join("seed.sql");
    fs::write(
        &seed,
        "INSERT INTO items (title) VALUES ('pre-existing');\n",
    )
    .expect("seed");

    let report = qualify_postgres(&QualifyConfig {
        pg_bin_dir: find_pg_bin_dir(),
        migrations_dir: migrations,
        baseline_path: Some(baseline),
        seed_sql_path: Some(seed),
        ..QualifyConfig::default()
    })
    .expect("qualify");

    assert!(!report.passed);
    let disp = dispositions_by_id(&report);
    assert_eq!(disp["db/baseline-immutability"], CheckDisposition::Passed);
    assert_eq!(disp["db/pg-fresh-install"], CheckDisposition::Passed);
    assert_eq!(disp["db/pg-upgrade-rehearsal"], CheckDisposition::Failed);
    assert_eq!(disp["db/pg-schema-parity"], CheckDisposition::Blocked);
    assert_eq!(disp["db/pg-effective-privileges"], CheckDisposition::Passed);

    let parity = report
        .checks
        .iter()
        .find(|c| c.id == "db/pg-schema-parity")
        .expect("parity");
    assert_eq!(parity.blocked_by, vec!["db/pg-upgrade-rehearsal"]);
}

#[test]
fn qualify_catches_catalog_privilege_rls_and_security_definer_violations_in_one_pass() {
    if !pg_available() {
        return;
    }
    let tmp = tempdir().expect("tempdir");
    let migrations = tmp.path().join("migrations");
    fs::create_dir_all(&migrations).expect("mkdir");

    // 1. Table missing runtime grants + sequence missing USAGE
    // 2. Table with RLS enabled and zero policies
    // 3. SECURITY DEFINER function missing SET search_path
    let m1 = br#"CREATE TABLE secrets (
    id BIGSERIAL PRIMARY KEY,
    payload TEXT NOT NULL
);
CREATE TABLE rls_locked (
    id INTEGER PRIMARY KEY
);
GRANT SELECT, INSERT, UPDATE, DELETE ON TABLE rls_locked TO app_runtime;
ALTER TABLE rls_locked ENABLE ROW LEVEL SECURITY;
CREATE FUNCTION unsafe_fn() RETURNS integer LANGUAGE sql SECURITY DEFINER AS $$ SELECT 1 $$;
"#;
    fs::write(migrations.join("0001_init.sql"), m1).expect("m1");

    let report = qualify_postgres(&QualifyConfig {
        pg_bin_dir: find_pg_bin_dir(),
        migrations_dir: migrations,
        ..QualifyConfig::default()
    })
    .expect("qualify");

    assert!(!report.passed);
    let disp = dispositions_by_id(&report);
    assert_eq!(disp["db/pg-fresh-install"], CheckDisposition::Passed);
    assert_eq!(disp["db/pg-effective-privileges"], CheckDisposition::Failed);

    let rules: Vec<&str> = report.findings.iter().map(|f| f.rule.as_str()).collect();
    assert!(
        rules.contains(&"harbor-db.missing-effective-table-privilege"),
        "rules={rules:?}"
    );
    assert!(
        rules.contains(&"harbor-db.missing-sequence-usage"),
        "rules={rules:?}"
    );
    assert!(
        rules.contains(&"harbor-db.rls-enabled-without-policies"),
        "rules={rules:?}"
    );
    assert!(
        rules.contains(&"harbor-db.security-definer-without-search-path"),
        "rules={rules:?}"
    );
}

#[test]
fn qualify_catches_fresh_vs_upgrade_schema_parity_drift() {
    if !pg_available() {
        return;
    }
    let tmp = tempdir().expect("tempdir");
    let baseline_dir = tmp.path().join("baseline_migrations");
    let candidate_dir = tmp.path().join("candidate_migrations");
    fs::create_dir_all(&baseline_dir).expect("mkdir base");
    fs::create_dir_all(&candidate_dir).expect("mkdir cand");

    // Authentic baseline created an index; candidate silently edited 0001 to drop it!
    let base_m1 = br#"CREATE TABLE items (id INTEGER PRIMARY KEY, title TEXT NOT NULL);
CREATE INDEX idx_items_title ON items (title);
GRANT SELECT, INSERT, UPDATE, DELETE ON TABLE items TO app_runtime;
"#;
    let cand_m1 = br#"CREATE TABLE items (id INTEGER PRIMARY KEY, title TEXT NOT NULL);
GRANT SELECT, INSERT, UPDATE, DELETE ON TABLE items TO app_runtime;
"#;
    fs::write(baseline_dir.join("0001_init.sql"), base_m1).expect("base m1");
    fs::write(candidate_dir.join("0001_init.sql"), cand_m1).expect("cand m1");

    let baseline = tmp.path().join("baseline.sha384");
    fs::write(
        &baseline,
        format!("{}  0001_init.sql\n", sha384_hex(base_m1)),
    )
    .expect("baseline");

    let report = qualify_postgres(&QualifyConfig {
        pg_bin_dir: find_pg_bin_dir(),
        migrations_dir: candidate_dir,
        baseline_path: Some(baseline),
        baseline_migrations_dir: Some(baseline_dir),
        ..QualifyConfig::default()
    })
    .expect("qualify");

    assert!(!report.passed);
    let disp = dispositions_by_id(&report);
    // BOTH baseline immutability AND schema parity catch the drift in ONE pass!
    assert_eq!(disp["db/baseline-immutability"], CheckDisposition::Failed);
    assert_eq!(disp["db/pg-fresh-install"], CheckDisposition::Passed);
    assert_eq!(disp["db/pg-upgrade-rehearsal"], CheckDisposition::Passed);
    assert_eq!(disp["db/pg-schema-parity"], CheckDisposition::Failed);
    assert_eq!(disp["db/pg-effective-privileges"], CheckDisposition::Passed);
}

#[test]
fn qualify_rejects_unversioned_migration_filename_and_missing_required_app_table() {
    if !pg_available() {
        return;
    }
    // 1. Unversioned forward migration filename must fail before replay even without --baseline.
    let tmp_bad = tempdir().expect("tempdir bad");
    let bad_migrations = tmp_bad.path().join("migrations");
    fs::create_dir_all(&bad_migrations).expect("mkdir bad");
    fs::write(
        bad_migrations.join("invalid_init.sql"),
        b"CREATE TABLE items (id INTEGER PRIMARY KEY);\n",
    )
    .expect("write invalid_init");

    let bad_report = qualify_postgres(&QualifyConfig {
        pg_bin_dir: find_pg_bin_dir(),
        migrations_dir: bad_migrations,
        ..QualifyConfig::default()
    })
    .expect("qualify invalid filename");

    assert!(!bad_report.passed, "report={bad_report:#?}");
    let bad_disp = dispositions_by_id(&bad_report);
    assert_eq!(
        bad_disp["db/baseline-immutability"],
        CheckDisposition::NotApplicable
    );
    assert_eq!(bad_disp["db/pg-fresh-install"], CheckDisposition::Failed);
    assert_eq!(
        bad_disp["db/pg-effective-privileges"],
        CheckDisposition::Blocked
    );
    assert!(
        bad_report
            .findings
            .iter()
            .any(|f| f.rule == "harbor-db.invalid-filename"
                && f.path.as_deref() == Some("migrations/invalid_init.sql")),
        "findings={:#?}",
        bad_report.findings
    );

    // 2. Explicitly required application table absent from audited schemas must fail privileges.
    let tmp_missing = tempdir().expect("tempdir missing");
    let migrations = tmp_missing.path().join("migrations");
    fs::create_dir_all(&migrations).expect("mkdir missing");
    fs::write(
        migrations.join("0001_init.sql"),
        br#"CREATE TABLE items (id INTEGER PRIMARY KEY);
GRANT SELECT, INSERT, UPDATE, DELETE ON TABLE items TO app_runtime;
"#,
    )
    .expect("write 0001");

    let missing_report = qualify_postgres(&QualifyConfig {
        pg_bin_dir: find_pg_bin_dir(),
        migrations_dir: migrations,
        required_app_tables: vec!["items".to_owned(), "public.nonexistent_table".to_owned()],
        ..QualifyConfig::default()
    })
    .expect("qualify missing required table");

    assert!(!missing_report.passed, "report={missing_report:#?}");
    let missing_disp = dispositions_by_id(&missing_report);
    assert_eq!(
        missing_disp["db/pg-fresh-install"],
        CheckDisposition::Passed
    );
    assert_eq!(
        missing_disp["db/pg-effective-privileges"],
        CheckDisposition::Failed
    );
    assert!(
        missing_report.findings.iter().any(|f| {
            f.rule == "harbor-db.missing-required-table" && f.subject == "public.nonexistent_table"
        }),
        "findings={:#?}",
        missing_report.findings
    );
    assert!(
        !missing_report
            .findings
            .iter()
            .any(|f| f.subject == "items" || f.subject == "public.items"),
        "matched table `items` should not emit a finding: {:#?}",
        missing_report.findings
    );
}
