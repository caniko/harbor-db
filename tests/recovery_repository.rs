//! Reader fixtures only: these binaries do not qualify a physical WAL producer.
use harbor_db::storage::{
    codec, cutover, durable, pg_core, process, recovery, recovery_repository, writer_fence,
};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::PathBuf,
};

struct Fixture {
    root: tempfile::TempDir,
    config: Value,
    now: i64,
    meta: Value,
}
impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        for name in [
            "backup/base/base-1",
            "backup/recovery/captures",
            "backup/recovery/pins",
            "backup/recovery/snapshots",
            "package/bin",
            "backup/evidence",
            "backup/locks",
            "backup/wal",
            "data",
            "restored",
            "state",
        ] {
            fs::create_dir_all(root.path().join(name)).unwrap();
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let config = json!({"major":"18", "package":root.path().join("package"), "recovery":{
            "backup_root":root.path().join("backup"), "system_identifier":"12345", "max_age_seconds":3600,
            "snapshot_file":root.path().join("backup/evidence/snapshot.json"), "receipt_file":root.path().join("backup/evidence/receipt.json"),
            "record_checks":[{"name":"rows", "database":"app", "sql":"SELECT records"}]}});
        let manifest = root.path().join("backup/base/base-1/backup_manifest");
        fs::write(&manifest, "{\"WAL-Ranges\": [{\"Timeline\": 1, \"Start-LSN\": \"0/80\", \"End-LSN\": \"0/100\"}]}\n").unwrap();
        fs::write(root.path().join("backup/base/base-1/PG_VERSION"), "18\n").unwrap();
        let control = root.path().join("package/bin/pg_controldata");
        fs::write(
            &control,
            "#!/bin/sh\nprintf 'Database system identifier: 12345\\n'\n",
        )
        .unwrap();
        fs::set_permissions(control, fs::Permissions::from_mode(0o700)).unwrap();
        let meta = json!({"backup_id":"base-1", "system_identifier":"12345", "pg_major":18,
            "epoch_id":"0123456789abcdef0123456789abcdef", "backup_stop_lsn":"0/100", "post_backup_lsn":"0/200",
            "version":1, "capture_id":"capture-1", "manifest_sha256":codec::file_digest(&manifest).unwrap(),
            "record_contract_sha256":recovery::contract(&config["recovery"]).unwrap(),
            "source_machine_sha256":codec::file_digest(&fs::canonicalize(option_env!("HARBOR_DB_TEST_MACHINE_ID").unwrap_or("/etc/machine-id")).unwrap()).unwrap(),
            "writer_fence_token":"0123456789abcdef0123456789abcdef", "record_hashes":{"rows":codec::digest(b"actual records\n")},
            "completed_at":now, "wal_segment_bytes":16777216, "timeline":1});
        durable::write_json(&root.path().join("backup/base/base-1.meta.json"), &meta).unwrap();
        durable::write_json(
            &root.path().join("backup/recovery/captures/capture-1.json"),
            &meta,
        )
        .unwrap();
        durable::write_json(
            &root.path().join("backup/recovery/pins/capture-1.json"),
            &meta,
        )
        .unwrap();
        fs::write(
            root.path().join("backup/recovery/PROTOCOL"),
            "source-local-v1\n",
        )
        .unwrap();
        fs::write(
            root.path().join("backup/LAST_SUCCESS"),
            "2026-10-10T12:00:00Z\n",
        )
        .unwrap();
        fs::write(root.path().join("backup/recovery/SELECTED"), "capture-1\n").unwrap();
        let mut wal_inventory = json!({});
        for name in ["000000010000000000000000", "000000010000000000000001"] {
            fs::File::create(root.path().join("backup/wal").join(name))
                .unwrap()
                .set_len(16777216)
                .unwrap();
            wal_inventory[name] =
                json!(codec::file_digest(&root.path().join("backup/wal").join(name)).unwrap());
        }
        durable::write_json(
            &root
                .path()
                .join("backup/recovery/captures/capture-1.wal-inventory"),
            &wal_inventory,
        )
        .unwrap();
        Self {
            root,
            config,
            now,
            meta,
        }
    }
    fn p(&self, path: &str) -> PathBuf {
        self.root.path().join(path)
    }
    fn snapshot_path(&self) -> PathBuf {
        self.p("backup/recovery/snapshots/capture-1.json")
    }
    fn python(&self) -> Value {
        let mut spec = process::CommandSpec::new(vec!["python3".into(), "-B".into(), "-c".into(),
            "import json,sys; from harbor_db import recovery\nc=json.loads(sys.argv[1])\ntry:\n s=recovery.policy(c); d,b=recovery.backup(c,s,int(sys.argv[2])); print(json.dumps({'directory':str(d),'binding':b}))\nexcept Exception as e: print(json.dumps({'error':str(e)}))".into(), self.config.to_string(), self.now.to_string()]);
        spec.environment = Some(std::collections::BTreeMap::from([
            (
                "PYTHONPATH".into(),
                format!("{}/python", env!("CARGO_MANIFEST_DIR")),
            ),
            ("PATH".into(), std::env::var("PATH").unwrap()),
        ]));
        serde_json::from_slice(&process::execute(&spec).unwrap()).unwrap()
    }
    fn publish_meta(&self, meta: &Value) {
        durable::write_json(&self.p("backup/recovery/captures/capture-1.json"), meta).unwrap();
        fs::copy(
            self.p("backup/recovery/captures/capture-1.json"),
            self.p("backup/recovery/pins/capture-1.json"),
        )
        .unwrap();
    }
}

#[test]
fn selected_capture_requires_complete_retained_wal_through_post_target_in_both_engines() {
    let mut f = Fixture::new();
    f.copied_source();
    recovery_repository::select(&f.config, &f.config["recovery"], f.now).unwrap();
    assert!(f.python().get("error").is_none());
    for name in ["000000010000000000000000", "000000010000000000000001"] {
        let path = f.p("backup/wal").join(name);
        fs::rename(&path, path.with_extension("partial")).unwrap();
        assert!(recovery_repository::select(&f.config, &f.config["recovery"], f.now).is_err());
        assert!(f.python().get("error").is_some());
        assert!(recovery::evidence_check(&f.config, Some(f.now)).is_err());
        assert!(f.python_action("check").get("error").is_some());
        fs::rename(path.with_extension("partial"), &path).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(16777215)
            .unwrap();
        assert!(recovery_repository::select(&f.config, &f.config["recovery"], f.now).is_err());
        assert!(f.python().get("error").is_some());
        assert!(recovery::evidence_check(&f.config, Some(f.now)).is_err());
        assert!(f.python_action("check").get("error").is_some());
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(16777216)
            .unwrap();
    }
    recovery_repository::select(&f.config, &f.config["recovery"], f.now).unwrap();
    assert!(f.python().get("error").is_none());
    assert!(recovery::evidence_check(&f.config, Some(f.now)).is_ok());
    assert!(f.python_action("check").get("error").is_none());
}

#[test]
fn same_length_wal_corruption_invalidates_selected_readiness_without_rebinding_evidence_in_both_engines()
 {
    use std::io::{Seek, SeekFrom, Write};
    let mut f = Fixture::new();
    f.copied_source();
    let snapshot = fs::read(f.snapshot_path()).unwrap();
    let receipt = fs::read(f.p("backup/evidence/receipt.json")).unwrap();
    for name in ["000000010000000000000000", "000000010000000000000001"] {
        let mut wal = fs::OpenOptions::new()
            .write(true)
            .open(f.p("backup/wal").join(name))
            .unwrap();
        wal.seek(SeekFrom::Start(8192)).unwrap();
        wal.write_all(b"corrupted bytes").unwrap();
        assert_eq!(wal.metadata().unwrap().len(), 16777216);
        assert!(
            recovery::evidence_check(&f.config, Some(f.now)).is_err(),
            "same-length corrupt WAL accepted: {name}"
        );
        assert!(f.python_action("check").get("error").is_some());
        assert_eq!(fs::read(f.snapshot_path()).unwrap(), snapshot);
        assert_eq!(
            fs::read(f.p("backup/evidence/receipt.json")).unwrap(),
            receipt
        );
        wal.seek(SeekFrom::Start(8192)).unwrap();
        wal.write_all(&[0; 15]).unwrap();
        assert!(recovery::evidence_check(&f.config, Some(f.now)).is_ok());
        assert!(f.python_action("check").get("error").is_none());
    }
}

#[test]
fn wal_inventory_is_mandatory_and_cannot_be_rebound_after_certification_in_both_engines() {
    let mut f = Fixture::new();
    f.copied_source();
    let path = f.p("backup/recovery/captures/capture-1.wal-inventory");
    let original = fs::read(&path).unwrap();
    let snapshot = fs::read(f.snapshot_path()).unwrap();
    let receipt = fs::read(f.p("backup/evidence/receipt.json")).unwrap();
    fs::remove_file(&path).unwrap();
    assert!(recovery::evidence_check(&f.config, Some(f.now)).is_err());
    assert!(f.python_action("check").get("error").is_some());
    fs::write(&path, &original).unwrap();
    let mut inventory = codec::decode(&original).unwrap();
    inventory
        .as_object_mut()
        .unwrap()
        .remove("000000010000000000000001");
    durable::write_json(&path, &inventory).unwrap();
    assert!(recovery::evidence_check(&f.config, Some(f.now)).is_err());
    assert!(f.python_action("check").get("error").is_some());
    let wal = f.p("backup/wal/000000010000000000000001");
    let mut file = fs::OpenOptions::new().write(true).open(&wal).unwrap();
    use std::io::Write;
    file.write_all(b"corrupted bytes").unwrap();
    inventory = codec::decode(&original).unwrap();
    inventory["000000010000000000000001"] = json!(codec::file_digest(&wal).unwrap());
    durable::write_json(&path, &inventory).unwrap();
    // Even rewriting the inventory to match corruption cannot reuse accepted
    // source/receipt bindings to its original immutable carrier bytes.
    assert!(recovery::evidence_check(&f.config, Some(f.now)).is_err());
    assert!(f.python_action("check").get("error").is_some());
    assert_eq!(fs::read(f.snapshot_path()).unwrap(), snapshot);
    assert_eq!(
        fs::read(f.p("backup/evidence/receipt.json")).unwrap(),
        receipt
    );
    use std::io::{Seek, SeekFrom};
    file.seek(SeekFrom::Start(0)).unwrap();
    file.write_all(&[0; 15]).unwrap();
    fs::write(&path, original).unwrap();
    assert!(recovery::evidence_check(&f.config, Some(f.now)).is_ok());
    assert!(f.python_action("check").get("error").is_none());
}

#[test]
fn invalid_repository_protocol_is_rejected_before_mutation_in_both_readers() {
    let mut f = Fixture::new();
    for protocol in [json!("typo"), Value::Null, json!(1)] {
        f.config["recovery"]["repository_protocol"] = protocol;
        assert!(recovery::policy(&f.config).is_err());
        assert!(f.python().get("error").is_some());
    }
}

#[test]
fn generated_timestamp_is_not_a_legacy_completed_identifier() {
    let f = Fixture::new();
    assert!(
        f.python()["error"]
            .as_str()
            .unwrap()
            .contains("invalid completed backup identifier")
    );
}

#[test]
fn identical_metadata_carriers_preserve_complete_legacy_and_selected_bindings() {
    let mut f = Fixture::new();
    fs::write(f.p("backup/LAST_SUCCESS"), "base-1\n").unwrap();
    let legacy = f.python();
    assert!(legacy.get("error").is_none(), "{legacy}");
    f.config["recovery"]["repository_protocol"] = json!("legacy");
    assert_eq!(f.python(), legacy);
    f.config["recovery"]["repository_protocol"] = json!("source-local-v1");
    // Actual generated-service timestamp remains untouched by capture selection.
    fs::write(f.p("backup/LAST_SUCCESS"), "2026-10-10T12:00:00Z\n").unwrap();
    let selected = recovery_repository::select(&f.config, &f.config["recovery"], f.now).unwrap();
    assert_eq!(selected.metadata(), &f.meta);
    assert_eq!(
        selected.metadata_path(),
        f.p("backup/recovery/captures/capture-1.json")
    );
    assert_eq!(selected.snapshot_path(), f.snapshot_path());
    let mut extended = legacy.clone();
    extended["binding"]["wal_inventory_sha256"] = json!(
        codec::file_digest(&f.p("backup/recovery/captures/capture-1.wal-inventory")).unwrap()
    );
    assert_eq!(selected.binding(), &extended["binding"]);
    assert_eq!(f.python(), extended);
    assert_eq!(
        fs::read(f.p("backup/base/base-1.meta.json")).unwrap(),
        fs::read(selected.metadata_path()).unwrap()
    );
    assert!(
        fs::read_dir(f.p("backup/base"))
            .unwrap()
            .filter_map(Result::ok)
            .all(|entry| entry.file_name() == "base-1" || entry.file_name() == "base-1.meta.json")
    );
    selected
        .validate_snapshot(
            f.meta["writer_fence_token"].as_str(),
            &f.meta["record_hashes"],
        )
        .unwrap();
    assert!(
        selected
            .validate_snapshot(None, &f.meta["record_hashes"])
            .is_err()
    );
    assert!(
        selected
            .validate_snapshot(
                f.meta["writer_fence_token"].as_str(),
                &json!({"rows":codec::digest(b"other actual records")})
            )
            .is_err()
    );
}

fn unchanged_files(root: &std::path::Path) -> Vec<(PathBuf, Vec<u8>, std::time::SystemTime)> {
    let mut result = Vec::new();
    for entry in fs::read_dir(root).unwrap() {
        let entry = entry.unwrap();
        let metadata = entry.path().symlink_metadata().unwrap();
        if metadata.is_dir() {
            result.extend(unchanged_files(&entry.path()));
        } else if metadata.is_file() {
            result.push((
                entry.path(),
                fs::read(entry.path()).unwrap(),
                metadata.modified().unwrap(),
            ));
        }
    }
    result.sort_by(|a, b| a.0.cmp(&b.0));
    result
}

fn rejected_unchanged(f: &Fixture) {
    let before = unchanged_files(f.root.path());
    assert!(recovery_repository::select(&f.config, &f.config["recovery"], f.now).is_err());
    assert!(f.python().get("error").is_some());
    assert_eq!(unchanged_files(f.root.path()), before);
}

#[test]
fn capture_drift_and_invalid_metadata_are_rejected_without_writes() {
    let mut f = Fixture::new();
    f.config["recovery"]["repository_protocol"] = json!("source-local-v1");
    for (key, value) in [
        ("version", json!(true)),
        ("capture_id", json!("different")),
        ("backup_id", json!("../base-1")),
        (
            "manifest_sha256",
            json!(codec::digest(b"different manifest")),
        ),
        (
            "record_contract_sha256",
            json!(codec::digest(b"different contract")),
        ),
        ("record_hashes", json!({})),
        ("source_machine_sha256", json!(null)),
        ("source_machine_sha256", json!("")),
        ("source_machine_sha256", json!("A".repeat(64))),
        ("source_machine_sha256", json!(17)),
        (
            "record_hashes",
            json!({"wrong":codec::digest(b"actual records\n")}),
        ),
        ("record_hashes", json!({"rows":"F".repeat(64)})),
        ("writer_fence_token", json!("not-a-token")),
        ("epoch_id", json!("different")),
        ("completed_at", json!(f.now - 7200)),
        ("completed_at", json!(f.now + 7200)),
        ("wal_segment_bytes", json!(3 << 20)),
        ("wal_segment_bytes", json!(true)),
        ("post_backup_lsn", json!("0/100")),
        ("system_identifier", json!("99999")),
        ("pg_major", json!(17)),
    ] {
        let mut metadata = f.meta.clone();
        metadata[key] = value;
        f.publish_meta(&metadata);
        rejected_unchanged(&f);
    }
    f.publish_meta(&f.meta);
    fs::write(f.p("backup/base/base-1/backup_manifest"), "drift").unwrap();
    rejected_unchanged(&f);
}

#[test]
fn unsafe_selectors_and_redirected_carriers_are_rejected_without_writes() {
    let mut f = Fixture::new();
    f.config["recovery"]["repository_protocol"] = json!("source-local-v1");
    for selector in [
        "../capture-1".to_owned(),
        ".capture-1".into(),
        "capture-1.partial".into(),
        "é".into(),
        format!("capture-1{}", " ".repeat(256)),
    ] {
        fs::write(f.p("backup/recovery/SELECTED"), selector).unwrap();
        rejected_unchanged(&f);
    }
    fs::write(f.p("backup/recovery/SELECTED"), "capture-1\n").unwrap();
    for path in [
        "backup/recovery/PROTOCOL",
        "backup/recovery/SELECTED",
        "backup/recovery/pins/capture-1.json",
        "backup/recovery/captures/capture-1.json",
        "backup/base/base-1/backup_manifest",
    ] {
        let original = f.p(path);
        let moved = original.with_extension("saved");
        fs::rename(&original, &moved).unwrap();
        symlink(&moved, &original).unwrap();
        rejected_unchanged(&f);
        fs::remove_file(&original).unwrap();
        fs::rename(&moved, &original).unwrap();
    }
    let original = f.p("backup/recovery/captures");
    let moved = f.p("backup/recovery/redirected");
    fs::rename(&original, &moved).unwrap();
    symlink(&moved, &original).unwrap();
    rejected_unchanged(&f);
}

#[test]
fn protocol_and_exact_immutable_pin_carrier_are_required() {
    let mut f = Fixture::new();
    f.config["recovery"]["repository_protocol"] = json!("source-local-v1");
    for path in [
        "backup/recovery/PROTOCOL",
        "backup/recovery/pins/capture-1.json",
    ] {
        let bytes = fs::read(f.p(path)).unwrap();
        fs::remove_file(f.p(path)).unwrap();
        rejected_unchanged(&f);
        fs::write(f.p(path), bytes).unwrap();
    }
    fs::write(f.p("backup/recovery/PROTOCOL"), "legacy\n").unwrap();
    rejected_unchanged(&f);
    fs::write(f.p("backup/recovery/PROTOCOL"), "source-local-v1\n").unwrap();
    let compact = serde_json::to_vec(&f.meta).unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&compact).unwrap(), f.meta);
    fs::write(f.p("backup/recovery/pins/capture-1.json"), compact).unwrap();
    rejected_unchanged(&f);
}

#[test]
fn actual_manifest_ranges_bind_timeline_stop_and_target() {
    let mut f = Fixture::new();
    f.config["recovery"]["repository_protocol"] = json!("source-local-v1");
    for ranges in [
        json!([]),
        json!([{"Timeline":1,"Start-LSN":"0/101","End-LSN":"0/100"}]),
        json!([{"Timeline":1,"Start-LSN":"0/80","End-LSN":"bad"}]),
        json!([{"Timeline":2,"Start-LSN":"0/80","End-LSN":"0/100"}]),
        json!([{"Timeline":true,"Start-LSN":"0/80","End-LSN":"0/100"}]),
        json!([{"Timeline":1,"Start-LSN":"0/80","End-LSN":"0/100"},{"Timeline":2,"Start-LSN":"0/90","End-LSN":"0/100"}]),
        json!([{"Timeline":1,"Start-LSN":"0/80","End-LSN":"0/300"}]),
    ] {
        fs::write(
            f.p("backup/base/base-1/backup_manifest"),
            json!({"WAL-Ranges":ranges}).to_string(),
        )
        .unwrap();
        let mut meta = f.meta.clone();
        meta["manifest_sha256"] =
            json!(codec::file_digest(&f.p("backup/base/base-1/backup_manifest")).unwrap());
        f.publish_meta(&meta);
        rejected_unchanged(&f);
    }
}

impl Fixture {
    fn copied_source(&mut self) {
        self.config["recovery"]["repository_protocol"] = json!("source-local-v1");
        self.config["recovery"]["require_writer_fence"] = json!(false);
        self.config["recovery"]["verify_timeout_seconds"] = json!(10);
        self.config["recovery"]["source_hostname"] = json!("primary-host");
        self.config["data_dir"] = json!(self.p("data"));
        self.config["state_dir"] = json!(self.p("state"));
        self.config["resource"] = json!("repository-reader-fixture");
        fs::write(self.p("data/PG_VERSION"), "18\n").unwrap();
        fs::write(self.p("data/identifier"), "12345").unwrap();
        for path in [
            "backup/locks/mutate",
            "backup/evidence/recovery.lock",
            "backup/evidence/preparation.lock",
        ] {
            fs::write(self.p(path), "").unwrap();
        }
        self.executable("package/bin/pg_verifybackup", "exit 0");
        self.executable("noop", "exit 0");
        fs::write(self.p("rows"), "actual records\n").unwrap();
        fs::write(self.p("primary.json"), json!({"data_dir":self.p("data"), "major":"18", "system_identifier":"12345", "fsync":"on", "full_page_writes":"on", "synchronous_commit":"on", "in_recovery":false}).to_string()).unwrap();
        fs::write(self.p("restored.json"), json!({"data_dir":self.p("restored"), "major":"18", "system_identifier":"12345", "read_only":"on", "in_recovery":false, "replay_lsn":"0/200"}).to_string()).unwrap();
        self.executable("package/bin/psql", &format!("for arg in \"$@\"; do case \"$arg\" in *current_setting*default_transaction_read_only*) cat '{}'; exit;; *pg_control_system*) cat '{}'; exit;; esac; done; cat '{}'", self.p("restored.json").display(), self.p("primary.json").display(), self.p("rows").display()));
        let selected =
            recovery_repository::select(&self.config, &self.config["recovery"], self.now).unwrap();
        let mut source = selected.binding().clone();
        source["version"] = json!(1);
        source["completed_at"] = json!(self.now);
        source["record_contract_sha256"] = self.meta["record_contract_sha256"].clone();
        source["source_machine_sha256"] = self.meta["source_machine_sha256"].clone();
        source["writer_fence_token"] = self.meta["writer_fence_token"].clone();
        source["records"] = self.meta["record_hashes"].clone();
        durable::write_json(&self.snapshot_path(), &source).unwrap();
        recovery::certify(
            &self.config,
            &self.p("restored"),
            std::path::Path::new("/restore/socket"),
            55432,
            Some(self.now),
            Some("primary-host"),
        )
        .unwrap();
        assert!(recovery::evidence_check(&self.config, Some(self.now)).is_ok());
    }
    fn executable(&self, path: &str, body: &str) {
        fs::write(self.p(path), format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(self.p(path), fs::Permissions::from_mode(0o700)).unwrap();
    }
    fn preparation(&self) -> Value {
        json!({"readiness_command":[self.p("noop")],"backup_command":[self.p("noop")],"restore_command":[self.p("noop")]})
    }
    fn python_action(&self, action: &str) -> Value {
        let script = "import json,sys; from pathlib import Path; from harbor_db import recovery\nif sys.argv[4]: recovery.application_backup.machine=lambda:recovery.application_backup.digest(sys.argv[4])\nc=json.loads(sys.argv[1]); a=sys.argv[2]; now=int(sys.argv[3]); root=Path(c['data_dir']).parent\ntry:\n if a=='certify': r=recovery.certify(c,root/'restored','/restore/socket',55432,now=now,hostname='primary-host')\n elif a=='snapshot': r=recovery.snapshot(c,'/run/postgresql',5432,now=now)\n elif a=='import': r=recovery.import_off_host(c,root/'incoming.json',now=now)\n elif a=='prepare': r=recovery.prepare(c,{k:[str(root/'noop')] for k in ('readiness_command','backup_command','restore_command')},'/run/postgresql',5432)\n elif a=='live': r=recovery.live_check(c,'/run/postgresql',5432,now=now)\n else: r=recovery.check(c,now=now)\n print(json.dumps(r))\nexcept Exception as e: print(json.dumps({'error':str(e)}))";
        let mut spec = process::CommandSpec::new(vec![
            "python3".into(),
            "-B".into(),
            "-c".into(),
            script.into(),
            self.config.to_string(),
            action.into(),
            self.now.to_string(),
            option_env!("HARBOR_DB_TEST_MACHINE_ID")
                .unwrap_or("")
                .into(),
        ]);
        spec.environment = Some(std::collections::BTreeMap::from([
            (
                "PYTHONPATH".into(),
                format!("{}/python", env!("CARGO_MANIFEST_DIR")),
            ),
            ("PATH".into(), std::env::var("PATH").unwrap()),
        ]));
        serde_json::from_slice(&process::execute(&spec).unwrap()).unwrap()
    }
}

#[test]
fn forged_source_records_or_token_never_certify_admit_import_or_prepare() {
    for key in ["records", "writer_fence_token", "source_machine_sha256"] {
        let mut f = Fixture::new();
        f.copied_source();
        assert!(f.python_action("certify").get("error").is_none());
        let mut source = durable::read_json(&f.snapshot_path()).unwrap();
        source[key] = if key == "records" {
            fs::write(f.p("rows"), "forged records\n").unwrap();
            json!({"rows":codec::digest(b"forged records\n")})
        } else if key == "writer_fence_token" {
            json!("fedcba9876543210fedcba9876543210")
        } else {
            json!("0".repeat(64))
        };
        durable::write_json(&f.snapshot_path(), &source).unwrap();
        let mut receipt = durable::read_json(&f.p("backup/evidence/receipt.json")).unwrap();
        receipt["records"] = source["records"].clone();
        receipt["snapshot_sha256"] = json!(codec::file_digest(&f.snapshot_path()).unwrap());
        durable::write_json(&f.p("backup/evidence/receipt.json"), &receipt).unwrap();
        durable::write_json(&f.p("incoming.json"), &receipt).unwrap();
        f.config["recovery"]["off_host_receipt_file"] = json!(f.p("backup/evidence/off-host.json"));
        for action in ["certify", "check", "live", "import", "prepare"] {
            let before = unchanged_files(f.root.path());
            let result = match action {
                "certify" => recovery::certify(
                    &f.config,
                    &f.p("restored"),
                    std::path::Path::new("/restore/socket"),
                    55432,
                    Some(f.now),
                    Some("independent-host"),
                ),
                "check" => recovery::evidence_check(&f.config, Some(f.now)),
                "live" => recovery::live_check(
                    &f.config,
                    std::path::Path::new("/run/postgresql"),
                    5432,
                    Some(f.now),
                ),
                "import" => {
                    recovery::import_off_host(&f.config, &f.p("incoming.json"), Some(f.now))
                }
                _ => recovery::prepare_at(
                    &f.config,
                    &f.preparation(),
                    std::path::Path::new("/run/postgresql"),
                    5432,
                    Some(f.now),
                ),
            };
            let error = result.unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains(if key == "source_machine_sha256" {
                        "source-local snapshot"
                    } else {
                        "source-local capture differs"
                    }),
                "{action} / {key}: {error}"
            );
            let python = f.python_action(action);
            assert!(
                python["error"]
                    .as_str()
                    .unwrap()
                    .contains(if key == "source_machine_sha256" {
                        "source-local snapshot"
                    } else {
                        "source-local capture differs"
                    }),
                "{action} / {key}: {python}"
            );
            assert_eq!(unchanged_files(f.root.path()), before);
        }
    }
}

#[test]
fn selected_generation_ignores_global_snapshot_and_uncommitted_capture() {
    let mut f = Fixture::new();
    f.copied_source();
    let old_source = fs::read(f.snapshot_path()).unwrap();
    let old_receipt = durable::read_json(&f.p("backup/evidence/receipt.json")).unwrap();
    durable::write_json(
        &f.p("backup/evidence/snapshot.json"),
        &json!({"writer_fence_token":"wrong", "records":{}}),
    )
    .unwrap();
    let mut pending = f.meta.clone();
    pending["capture_id"] = json!("capture-2");
    durable::write_json(&f.p("backup/recovery/captures/capture-2.json"), &pending).unwrap();
    fs::copy(
        f.p("backup/recovery/captures/capture-2.json"),
        f.p("backup/recovery/pins/capture-2.json"),
    )
    .unwrap();
    // Pending publication has no snapshot and has not committed SELECTED.
    let before = unchanged_files(f.root.path());
    assert!(recovery::evidence_check(&f.config, Some(f.now)).is_ok());
    assert!(f.python_action("check").get("error").is_none());
    assert_eq!(unchanged_files(f.root.path()), before);
    let native = recovery::certify(
        &f.config,
        &f.p("restored"),
        std::path::Path::new("/restore/socket"),
        55432,
        Some(f.now),
        Some("primary-host"),
    )
    .unwrap();
    assert_eq!(native, old_receipt);
    assert_eq!(f.python_action("certify"), native);
    assert_eq!(fs::read(f.snapshot_path()).unwrap(), old_source);
    assert_eq!(native["snapshot_sha256"], codec::digest(&old_source));
}

#[test]
fn primary_snapshot_retry_returns_frozen_generation_without_republishing() {
    let mut f = Fixture::new();
    f.copied_source();
    f.executable("package/bin/pg_ctl", "exit 3");
    fs::write(f.p("data/postgresql.auto.conf"), "# original\n").unwrap();
    let fence = writer_fence::open_fence(&f.config, "12345").unwrap();
    let record = writer_fence::startup(&f.config).unwrap().unwrap();
    fs::write(f.p("fence.json"),json!({"data_dir":f.config["data_dir"],"major":"18","system_identifier":"12345","hba_file":record["hba_file"],"control_role":"postgres","in_recovery":false,"fsync":"on","full_page_writes":"on","synchronous_commit":"on","preload_libraries":[],"logical_subscriptions":0,"prepared_transactions":0,"other_writers":0}).to_string()).unwrap();
    f.executable("package/bin/psql",&format!("for arg in \"$@\"; do case \"$arg\" in *prepared_transactions*) cat '{}'; exit;; *current_setting*default_transaction_read_only*) cat '{}'; exit;; *pg_control_system*) cat '{}'; exit;; esac; done; cat '{}'",f.p("fence.json").display(),f.p("restored.json").display(),f.p("primary.json").display(),f.p("rows").display()));
    f.meta["writer_fence_token"] = fence["token"].clone();
    f.meta["epoch_id"] = fence["token"].clone();
    f.meta["completed_at"] = json!(f.now - 10);
    f.publish_meta(&f.meta);
    f.config["recovery"]["require_writer_fence"] = json!(true);
    let selected = recovery_repository::select(&f.config, &f.config["recovery"], f.now).unwrap();
    let mut source = selected.binding().clone();
    source["version"] = json!(1);
    source["completed_at"] = f.meta["completed_at"].clone();
    source["record_contract_sha256"] = f.meta["record_contract_sha256"].clone();
    source["source_machine_sha256"] = f.meta["source_machine_sha256"].clone();
    source["writer_fence_token"] = f.meta["writer_fence_token"].clone();
    source["records"] = f.meta["record_hashes"].clone();
    durable::write_json(&f.snapshot_path(), &source).unwrap();
    let receipt = recovery::certify(
        &f.config,
        &f.p("restored"),
        std::path::Path::new("/restore/socket"),
        55432,
        Some(f.now),
        Some("primary-host"),
    )
    .unwrap();
    let before = unchanged_files(f.root.path());
    let native = recovery::snapshot(
        &f.config,
        std::path::Path::new("/run/postgresql"),
        5432,
        Some(f.now + 30),
    )
    .unwrap();
    assert_eq!(native, source);
    assert_eq!(f.python_action("snapshot"), source);
    assert_eq!(unchanged_files(f.root.path()), before);
    assert_eq!(
        receipt["snapshot_sha256"],
        codec::file_digest(&f.snapshot_path()).unwrap()
    );
    assert!(recovery::evidence_check(&f.config, Some(f.now + 30)).is_ok());
    assert!(f.python_action("check").get("error").is_none());
    // Neither language can silently repair an incomplete generation.
    fs::remove_file(f.snapshot_path()).unwrap();
    let before = unchanged_files(f.root.path());
    assert!(
        recovery::snapshot(
            &f.config,
            std::path::Path::new("/run/postgresql"),
            5432,
            Some(f.now)
        )
        .is_err()
    );
    assert!(f.python_action("snapshot").get("error").is_some());
    assert_eq!(unchanged_files(f.root.path()), before);
}

#[test]
fn preparation_without_selected_capture_requires_explicit_producer_without_writes() {
    let mut f = Fixture::new();
    f.copied_source();
    fs::remove_file(f.p("backup/recovery/SELECTED")).unwrap();
    let before = unchanged_files(f.root.path());
    let error = recovery::prepare_at(
        &f.config,
        &f.preparation(),
        std::path::Path::new("/run/postgresql"),
        5432,
        Some(f.now),
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("explicitly published producer capture"),
        "{error}"
    );
    let python = f.python_action("prepare");
    assert!(
        python["error"]
            .as_str()
            .unwrap()
            .contains("explicitly published producer capture"),
        "{python}"
    );
    assert_eq!(unchanged_files(f.root.path()), before);
}

#[test]
fn source_local_primary_snapshot_requires_fence_before_evidence_mutation() {
    let mut f = Fixture::new();
    f.config["recovery"]["repository_protocol"] = json!("source-local-v1");
    for fence in [None, Some(false)] {
        if let Some(fence) = fence {
            f.config["recovery"]["require_writer_fence"] = json!(fence);
        }
        let before = unchanged_files(f.root.path());
        assert!(
            recovery::snapshot(
                &f.config,
                std::path::Path::new("/run/postgresql"),
                5432,
                Some(f.now)
            )
            .unwrap_err()
            .to_string()
            .contains("require the writer fence")
        );
        let mut spec = process::CommandSpec::new(vec!["python3".into(), "-B".into(), "-c".into(), "import json,sys; from harbor_db import recovery\ntry: recovery.snapshot(json.loads(sys.argv[1]),'/run/postgresql',5432)\nexcept Exception as e: print(str(e))".into(), f.config.to_string()]);
        spec.environment = Some(std::collections::BTreeMap::from([
            (
                "PYTHONPATH".into(),
                format!("{}/python", env!("CARGO_MANIFEST_DIR")),
            ),
            ("PATH".into(), std::env::var("PATH").unwrap()),
        ]));
        assert!(
            String::from_utf8(process::execute(&spec).unwrap())
                .unwrap()
                .contains("require the writer fence")
        );
        assert_eq!(unchanged_files(f.root.path()), before);
        // Independent certification policy intentionally permits false.
        assert!(recovery::policy(&f.config).is_ok());
    }
}

impl Fixture {
    fn cutover_resource(&self) -> Value {
        durable::write_json(
            &self.p("state/identity.json"),
            &pg_core::identity(&self.config, "12345").unwrap(),
        )
        .unwrap();
        fs::write(self.p("state/lock"), "").unwrap();
        durable::write_json(&self.p("database.json"), &self.config).unwrap();
        json!({"kind":"postgres", "config":self.p("database.json"), "socket_dir":"/run/postgresql", "port":5432})
    }
    fn python_check(&self, script: &str, arguments: Vec<String>) -> Value {
        let mut argv = vec!["python3".into(), "-B".into(), "-c".into(), script.into()];
        argv.extend(arguments);
        let mut spec = process::CommandSpec::new(argv);
        spec.environment = Some(std::collections::BTreeMap::from([
            (
                "PYTHONPATH".into(),
                format!("{}/python", env!("CARGO_MANIFEST_DIR")),
            ),
            ("PATH".into(), std::env::var("PATH").unwrap()),
        ]));
        serde_json::from_slice(&process::execute(&spec).unwrap()).unwrap()
    }
}

#[test]
fn source_local_cutover_hashes_selected_snapshot_with_absent_or_unrelated_legacy_carrier() {
    let mut f = Fixture::new();
    f.copied_source();
    let config = f.cutover_resource();
    let expected = codec::file_digest(&f.snapshot_path()).unwrap();
    for legacy in [
        None,
        Some(json!({"writer_fence_token":"unrelated", "records":{}})),
    ] {
        if let Some(value) = legacy {
            durable::write_json(&f.p("backup/evidence/snapshot.json"), &value).unwrap();
        }
        let before = unchanged_files(f.root.path());
        for phase in ["preflight", "activate", "certify"] {
            let native = cutover::check_resource(&config, phase, Some(f.now), None).unwrap();
            assert_eq!(native["database_snapshot_sha256"], expected);
            let script = "import json,sys; from harbor_db import cutover\ntry: print(json.dumps(cutover.check_resource(json.loads(sys.argv[1]),phase=sys.argv[2],now=int(sys.argv[3]))))\nexcept Exception as e: print(json.dumps({'error':str(e)}))";
            let python = f.python_check(
                script,
                vec![config.to_string(), phase.into(), f.now.to_string()],
            );
            assert_eq!(python, native, "{phase}: {python}");
        }
        assert_eq!(unchanged_files(f.root.path()), before);
    }
}

#[test]
fn pending_switch_adoption_defers_only_the_identity_record_in_both_engines() {
    let mut f = Fixture::new();
    f.copied_source();
    let mut config = f.cutover_resource();
    fs::remove_file(f.p("state/identity.json")).unwrap();
    fs::remove_file(f.p("state/lock")).unwrap();
    let expected = codec::file_digest(&f.snapshot_path()).unwrap();
    let script = "import json,sys; from harbor_db import cutover\ntry: print(json.dumps(cutover.check_resource(json.loads(sys.argv[1]),phase=sys.argv[2],now=int(sys.argv[3]))))\nexcept Exception as e: print(json.dumps({'error':str(e)}))";
    let check = |config: &Value, phase: &str| {
        let native = cutover::check_resource(config, phase, Some(f.now), None)
            .unwrap_or_else(|error| json!({"error": error.to_string()}));
        let python = f.python_check(
            script,
            vec![config.to_string(), phase.into(), f.now.to_string()],
        );
        assert_eq!(python, native, "{phase}: {python}");
        native
    };
    let rejected = |config: &Value, phases: &[&str], reason: &str| {
        for phase in phases {
            let error = check(config, phase)["error"]
                .as_str()
                .unwrap_or("")
                .to_owned();
            assert!(error.contains(reason), "{phase}: {error}");
        }
    };
    let before = unchanged_files(f.root.path());
    let all = ["preflight", "activate", "startup", "certify"];
    rejected(&config, &all, "not adopted");
    config["switch_adoption_identifier"] = json!("12345");
    for phase in ["preflight", "activate"] {
        assert_eq!(check(&config, phase)["database_snapshot_sha256"], expected);
    }
    rejected(&config, &["startup", "certify"], "not adopted");
    config["switch_adoption_identifier"] = json!("67890");
    rejected(
        &config,
        &["preflight", "activate"],
        "same authoritative cluster",
    );
    assert_eq!(unchanged_files(f.root.path()), before);
    assert!(!f.p("state/identity.json").exists() && !f.p("state/lock").exists());
    // Once adopted, a stale request never bypasses registered identity checks.
    config["switch_adoption_identifier"] = json!("12345");
    let mut stale = f.config.clone();
    stale["resource"] = json!("replacement");
    durable::write_json(
        &f.p("state/identity.json"),
        &pg_core::identity(&stale, "12345").unwrap(),
    )
    .unwrap();
    fs::write(f.p("state/lock"), "").unwrap();
    rejected(&config, &["preflight", "activate"], "identity mismatch");
    for (identifier, valid) in [
        ("12345", true),
        ("0123", false),
        ("", false),
        ("12a", false),
    ] {
        let manifest = json!({"version":1,"enforced":true,"host":"fixture","resources":{"postgresql":{"user":"postgres", "kind":"postgres", "config":config["config"], "switch_adoption_identifier":identifier}}});
        assert_eq!(
            cutover::validate_manifest(&manifest, "fixture").is_ok(),
            valid,
            "{identifier}"
        );
    }
}

#[test]
fn pending_major_upgrade_admits_source_until_published_in_both_engines() {
    let mut f = Fixture::new();
    f.copied_source();
    let mut config = f.cutover_resource();
    let stub = |path: &std::path::Path, body: &str| {
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    };
    stub(&f.p("package/bin/pg_ctl"), "#!/bin/sh\nexit 0\n");
    fs::create_dir_all(f.p("package19/bin")).unwrap();
    for name in ["pg_ctl", "initdb", "pg_upgrade", "pg_verifybackup"] {
        stub(
            &f.p(&format!("package19/bin/{name}")),
            "#!/bin/sh\nexit 0\n",
        );
    }
    stub(
        &f.p("package19/bin/pg_controldata"),
        "#!/bin/sh\nprintf 'Database system identifier: 67890\\n'\n",
    );
    fs::copy(f.p("package/bin/psql"), f.p("package19/bin/psql")).unwrap();
    let mut upgrade_db = f.config.clone();
    upgrade_db["major"] = json!("19");
    upgrade_db["data_dir"] = json!(f.p("data19"));
    upgrade_db["package"] = json!(f.p("package19"));
    upgrade_db["upgrade"] = json!({
        "data_dir": f.p("data"),
        "major": "18",
        "package": f.p("package"),
        "validate_records": true,
    });
    let write_db = |db: &Value| durable::write_json(&f.p("database.json"), db).unwrap();
    write_db(&upgrade_db);
    config["switch_adoption_identifier"] = Value::Null;
    let expected = codec::file_digest(&f.snapshot_path()).unwrap();
    let script = "import json,sys; from harbor_db import cutover\ntry: print(json.dumps(cutover.check_resource(json.loads(sys.argv[1]),phase=sys.argv[2],now=int(sys.argv[3]))))\nexcept Exception as e: print(json.dumps({'error':str(e)}))";
    let check = |config: &Value, phase: &str| {
        let native = cutover::check_resource(config, phase, Some(f.now), None)
            .unwrap_or_else(|error| json!({"error": error.to_string()}));
        let python = f.python_check(
            script,
            vec![config.to_string(), phase.into(), f.now.to_string()],
        );
        assert_eq!(python, native, "{phase}: {python}");
        native
    };
    let rejected = |config: &Value, phases: &[&str], reason: &str| {
        for phase in phases {
            let error = check(config, phase)["error"]
                .as_str()
                .unwrap_or("")
                .to_owned();
            assert!(error.contains(reason), "{phase}: {error}");
        }
    };
    let before = unchanged_files(f.root.path());
    // Pending upgrade: preflight & activate validate the adopted source cluster,
    // while startup & certify stay strictly bound to the target.
    for phase in ["preflight", "activate"] {
        assert_eq!(check(&config, phase)["database_snapshot_sha256"], expected);
    }
    rejected(&config, &["startup", "certify"], "identity mismatch");
    // Routine inspect-backup / preflight also validate the source backup while pending.
    assert_eq!(
        recovery::check(&upgrade_db, Some(f.now)).unwrap()["status"],
        "ready"
    );
    assert_eq!(
        recovery::preflight(&upgrade_db, Some(f.now)).unwrap()["status"],
        "preflight-ready"
    );
    assert_eq!(unchanged_files(f.root.path()), before);
    // An empty destination directory (e.g. from tmpfiles) is still admitted.
    fs::create_dir(f.p("data19")).unwrap();
    for phase in ["preflight", "activate"] {
        assert_eq!(check(&config, phase)["database_snapshot_sha256"], expected);
    }
    // Non-empty destination or leftover staging/source-copy dirs fail closed.
    fs::write(f.p("data19/PG_VERSION"), "19\n").unwrap();
    rejected(
        &config,
        &["preflight", "activate"],
        "unregistered destination",
    );
    assert!(recovery::check(&upgrade_db, Some(f.now)).is_err());
    assert!(recovery::preflight(&upgrade_db, Some(f.now)).is_err());
    fs::remove_dir_all(f.p("data19")).unwrap();
    for leftover in ["data19.harbor-staging", "data19.harbor-source"] {
        fs::create_dir(f.p(leftover)).unwrap();
        rejected(
            &config,
            &["preflight", "activate"],
            "unregistered destination",
        );
        fs::remove_dir(f.p(leftover)).unwrap();
    }
    // Unfinished upgrade journal blocks all phases and inspect-backup.
    durable::write_json(&f.p("state/upgrade.json"), &json!({"phase": "building"})).unwrap();
    rejected(&config, &["preflight", "activate"], "unfinished upgrade");
    assert!(recovery::check(&upgrade_db, Some(f.now)).is_err());
    fs::remove_file(f.p("state/upgrade.json")).unwrap();
    // Same-major or downgrade upgrade declarations are rejected.
    let mut downgrade = upgrade_db.clone();
    downgrade["upgrade"]["major"] = json!("19");
    write_db(&downgrade);
    rejected(
        &config,
        &["preflight", "activate"],
        "newer PostgreSQL major",
    );
    write_db(&upgrade_db);
    // Combining switchAdoption with a staged upgrade is rejected.
    config["switch_adoption_identifier"] = json!("12345");
    rejected(
        &config,
        &["preflight", "activate"],
        "cannot combine switch adoption",
    );
    config["switch_adoption_identifier"] = Value::Null;
    // Manifest namespace validation protects upgrade.data_dir from custody overlap.
    let overlap_manifest = json!({
        "version": 1,
        "enforced": true,
        "host": "fixture",
        "resources": {
            "postgresql": {"user": "postgres", "kind": "postgres", "config": f.p("database.json"), "switch_adoption_identifier": null},
            "corpus": {
                "kind": "filesystem",
                "user": "archive",
                "runtime_units": ["archive.service"],
                "custody_file": f.p("corpus-state/custody.json"),
                "transition_manifest": null,
                "login_shell": null,
                "database_resource": null,
                "max_age_seconds": 3600,
                "authority": {
                    "resource": "corpus",
                    "state_dir": f.p("corpus-state"),
                    "directories": [f.p("data")],
                    "binding": {"backend": "files"}
                }
            }
        }
    });
    assert!(
        cutover::validate_manifest(&overlap_manifest, "fixture")
            .unwrap_err()
            .to_string()
            .contains("globally disjoint")
    );
    // Unadopted cluster is never admitted by an upgrade declaration.
    let saved_identity = fs::read(f.p("state/identity.json")).unwrap();
    fs::remove_file(f.p("state/identity.json")).unwrap();
    rejected(&config, &["preflight", "activate"], "not adopted");
    // Mismatched identity (neither source nor target) fails closed.
    let mut foreign = f.config.clone();
    foreign["resource"] = json!("replacement");
    durable::write_json(
        &f.p("state/identity.json"),
        &pg_core::identity(&foreign, "12345").unwrap(),
    )
    .unwrap();
    rejected(&config, &["preflight", "activate"], "identity mismatch");
    // Once published to the upgraded target, admission switches strictly to target.
    fs::create_dir(f.p("data19")).unwrap();
    fs::write(f.p("data19/PG_VERSION"), "19\n").unwrap();
    durable::write_json(
        &f.p("state/identity.json"),
        &pg_core::identity(&upgrade_db, "67890").unwrap(),
    )
    .unwrap();
    // startup now succeeds for PG 19 target, while preflight/activate reject
    // because the live primary still reports the old PG 18 endpoint.
    assert_eq!(check(&config, "startup"), json!({}));
    rejected(&config, &["preflight", "activate"], "live endpoint differs");
    fs::write(f.p("state/identity.json"), saved_identity).unwrap();
}

#[test]
fn source_local_transition_binds_selected_snapshot_and_rejects_changed_resume() {
    let mut f = Fixture::new();
    f.copied_source();
    durable::write_json(&f.p("database.json"), &f.config).unwrap();
    let admitted = recovery::live_check(
        &f.config,
        std::path::Path::new("/run/postgresql"),
        5432,
        Some(f.now),
    )
    .unwrap();
    let expected = codec::file_digest(&f.snapshot_path()).unwrap();
    let config = json!({"postgres_manifest":f.p("database.json"),"storage_package":"/unused","postgres_socket":"/run/postgresql","postgres_port":5432});
    let mut record = json!({"writer_fence_token":f.meta["writer_fence_token"]});
    let script = "import json,sys; from unittest.mock import patch; from harbor_db import application_transition\nc,r,accepted=map(json.loads,sys.argv[1:])\ntry:\n with patch.object(application_transition,'worker',return_value=accepted): print(json.dumps(application_transition.primary_evidence(c,r,[])))\nexcept Exception as e: print(json.dumps({'error':str(e)}))";
    for legacy in [
        None,
        Some(json!({"writer_fence_token":"unrelated", "records":{}})),
    ] {
        if let Some(value) = legacy {
            durable::write_json(&f.p("backup/evidence/snapshot.json"), &value).unwrap();
        }
        let result = f.python_check(
            script,
            vec![config.to_string(), record.to_string(), admitted.to_string()],
        );
        assert_eq!(result, expected);
    }
    record["primary_snapshot_sha256"] = json!("0".repeat(64));
    let result = f.python_check(
        script,
        vec![config.to_string(), record.to_string(), admitted.to_string()],
    );
    assert!(
        result["error"]
            .as_str()
            .unwrap()
            .contains("changed during transition resume")
    );
}
