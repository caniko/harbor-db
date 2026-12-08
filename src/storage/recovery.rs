//! Read-only recovery admission and record-level executed acceptance evidence.
//! Source-local evidence is additionally bound to its selected immutable capture.
use super::{Result, codec, durable, invalid, pg_core, process, string, writer_fence};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Read, Write},
    os::{
        fd::RawFd,
        unix::fs::{MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use writer_fence::{exists, major, path};

fn clock(now: Option<i64>) -> Result<i64> {
    Ok(match now {
        Some(value) => value,
        None => SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| invalid("invalid system clock"))?
            .as_secs()
            .try_into()
            .map_err(|_| invalid("invalid system clock"))?,
    })
}
pub fn absolute(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute() {
        return Err(invalid("recovery path must be absolute and not redirected"));
    }
    // canonicalize existing prefixes too: output artifacts need not exist yet.
    let mut ancestor = path;
    let mut missing = Vec::new();
    while !exists(ancestor) {
        missing.push(
            ancestor
                .file_name()
                .ok_or_else(|| invalid("invalid recovery path"))?
                .to_owned(),
        );
        ancestor = ancestor
            .parent()
            .ok_or_else(|| invalid("invalid recovery path"))?;
    }
    let mut resolved = fs::canonicalize(ancestor)?;
    for component in missing.into_iter().rev() {
        resolved.push(component);
    }
    if resolved.as_os_str() != path.as_os_str() {
        return Err(invalid(format!(
            "recovery path must be absolute and not redirected: {}",
            path.display()
        )));
    }
    Ok(path.to_owned())
}
fn digest(path: &Path) -> Result<String> {
    codec::file_digest(&absolute(path)?)
}
pub fn fresh(timestamp: &Value, now: i64, max_age: i64) -> Result<()> {
    let timestamp = timestamp
        .as_i64()
        .ok_or_else(|| invalid("recovery evidence timestamp is stale, future or invalid"))?;
    if !now
        .checked_sub(timestamp)
        .is_some_and(|age| age >= 0 && age <= max_age)
    {
        return Err(invalid(
            "recovery evidence timestamp is stale, future or invalid",
        ));
    }
    Ok(())
}
pub fn policy(config: &Value) -> Result<&Value> {
    policy_for_executor(config, false)
}

fn validate_evidence_paths(config: &Value, settings: &Value, source_local: bool) -> Result<()> {
    for key in [
        "backup_root",
        "snapshot_file",
        "receipt_file",
        "off_host_receipt_file",
    ] {
        // Fence-only policy admission has no selected repository. Producers and
        // readers still require an explicit root before any evidence mutation.
        if key == "backup_root" && settings.get(key).is_none() && !source_local {
            continue;
        }
        if key == "off_host_receipt_file" && settings[key].is_null() {
            continue;
        }
        let raw = string(settings, key)?;
        if !raw.starts_with('/')
            || raw
                .split('/')
                .skip(1)
                .any(|part| matches!(part, "" | "." | ".."))
        {
            return Err(invalid(
                "recovery evidence must use normalized paths outside repository control paths",
            ));
        }
    }
    let snapshot = absolute(&path(settings, "snapshot_file")?)?;
    let mut controls: Vec<PathBuf> = if settings.get("backup_root").is_some() {
        let root = absolute(&path(settings, "backup_root")?)?;
        [
            "recovery",
            "base",
            "wal",
            "locks",
            "BACKUP_LOCK",
            "LAST_SUCCESS",
        ]
        .iter()
        .map(|name| root.join(name))
        .collect()
    } else {
        Vec::new()
    };
    let parent = snapshot
        .parent()
        .ok_or_else(|| invalid("invalid snapshot parent"))?;
    controls.extend(
        ["recovery.lock", "preparation.lock", "preparation.json"].map(|name| parent.join(name)),
    );
    let mut protected = Vec::new();
    for key in ["data_dir", "state_dir"] {
        if config.get(key).is_some() {
            protected.push(absolute(&path(config, key)?)?);
        }
    }
    if let Some(startup) = config
        .get("startup_inhibition")
        .filter(|value| !value.is_null())
    {
        protected.push(absolute(&path(startup, "state_dir")?)?);
    }
    for key in [
        "backup_root",
        "snapshot_file",
        "receipt_file",
        "off_host_receipt_file",
    ] {
        if key == "backup_root" && settings.get(key).is_none() && !source_local {
            continue;
        }
        if key == "off_host_receipt_file" && settings[key].is_null() {
            continue;
        }
        let evidence = absolute(&path(settings, key)?)?;
        if protected
            .iter()
            .any(|root| evidence.starts_with(root) || root.starts_with(&evidence))
        {
            return Err(invalid(
                "recovery evidence must stay outside PostgreSQL storage and policy trees",
            ));
        }
        if key != "backup_root"
            && controls
                .iter()
                .any(|control| evidence.starts_with(control) || control.starts_with(&evidence))
        {
            return Err(invalid(
                "recovery evidence must stay outside repository control paths",
            ));
        }
    }
    Ok(())
}

fn policy_for_executor(config: &Value, certifier: bool) -> Result<&Value> {
    let settings = config
        .get("recovery")
        .filter(|v| v.is_object())
        .ok_or_else(|| invalid("missing recovery policy"))?;
    let source_local = super::recovery_repository::source_local(settings)?;
    validate_evidence_paths(config, settings, source_local)?;
    if settings
        .get("require_writer_fence")
        .is_some_and(|v| !v.is_boolean())
    {
        return Err(invalid(
            "recovery writer fence requirement must be a boolean",
        ));
    }
    let snapshot = string(settings, "snapshot_file")?;
    // Certification may select its off-host output directly. It must prove
    // machine independence against the pinned source before querying a restore
    // or publishing anything. Capture/import/admission require distinct paths.
    if settings["off_host_receipt_file"]
        .as_str()
        .is_some_and(|remote| settings["receipt_file"].as_str() == Some(remote) && !certifier)
    {
        return Err(invalid(
            "local and off-host recovery receipts must be distinct",
        ));
    }
    if snapshot == string(settings, "receipt_file")?
        || settings
            .get("off_host_receipt_file")
            .and_then(Value::as_str)
            == Some(snapshot)
    {
        return Err(invalid(
            "recovery receipts must not overwrite the record snapshot",
        ));
    }
    if !writer_fence::valid_identifier(string(settings, "system_identifier")?) {
        return Err(invalid(
            "recovery requires an independently recorded system identifier",
        ));
    }
    if settings["max_age_seconds"].as_i64().is_none_or(|n| n <= 0) {
        return Err(invalid("recovery evidence age must be positive"));
    }
    let checks = settings["record_checks"]
        .as_array()
        .filter(|v| !v.is_empty())
        .ok_or_else(|| invalid("recovery requires uniquely named record checks"))?;
    let mut names = BTreeSet::new();
    for item in checks {
        for key in ["name", "database", "sql"] {
            let text = string(item, key)?;
            if text.trim().is_empty() || text.contains('\0') {
                return Err(invalid("invalid recovery record check"));
            }
        }
        if !names.insert(string(item, "name")?) {
            return Err(invalid("recovery requires uniquely named record checks"));
        }
    }
    Ok(settings)
}
pub fn contract(settings: &Value) -> Result<String> {
    Ok(codec::digest(&codec::encode(
        &settings["record_checks"],
        false,
    )?))
}
pub fn lsn(value: &Value) -> Result<u64> {
    let value = value
        .as_str()
        .ok_or_else(|| invalid("invalid recovery LSN"))?;
    let (high, low) = value
        .split_once('/')
        .ok_or_else(|| invalid("invalid recovery LSN"))?;
    let parse = |part: &str| -> Result<u64> {
        if part.is_empty() || part.len() > 8 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid("invalid recovery LSN"));
        }
        u64::from_str_radix(part, 16).map_err(|_| invalid("invalid recovery LSN"))
    };
    Ok((parse(high)? << 32) + parse(low)?)
}
fn age(settings: &Value) -> Result<i64> {
    settings["max_age_seconds"]
        .as_i64()
        .ok_or_else(|| invalid("invalid evidence age"))
}
fn backup(
    config: &Value,
    settings: &Value,
    now: i64,
    leases: &[RawFd],
) -> Result<(PathBuf, Value)> {
    let (directory, binding, _) = selected_backup(config, settings, now, leases)?;
    Ok((directory, binding))
}
fn selected_backup(
    config: &Value,
    settings: &Value,
    now: i64,
    leases: &[RawFd],
) -> Result<(
    PathBuf,
    Value,
    Option<super::recovery_repository::SelectedCapture>,
)> {
    if super::recovery_repository::source_local(settings)? {
        let selected = super::recovery_repository::select(config, settings, now)?;
        if pg_core::inspect_cluster_leased(
            &path(config, "package")?,
            selected.directory(),
            &major(config)?,
            leases,
        )? != string(settings, "system_identifier")?
        {
            return Err(invalid(
                "backup control-file identity differs from the primary",
            ));
        }
        return Ok((
            selected.directory().to_owned(),
            selected.binding().clone(),
            Some(selected),
        ));
    }
    let root = absolute(&path(settings, "backup_root")?)?;
    let marker = absolute(&root.join("LAST_SUCCESS"))?;
    let mut content = String::new();
    durable::open_regular(&marker, false)?
        .take(256)
        .read_to_string(&mut content)?;
    let identifier = content.trim();
    if identifier.is_empty()
        || identifier.len() > 128
        || !identifier.as_bytes()[0].is_ascii_alphanumeric()
        || !identifier
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        || identifier.ends_with(".partial")
    {
        return Err(invalid("invalid completed backup identifier"));
    }
    let directory = absolute(&root.join("base").join(identifier))?;
    let manifest = absolute(&directory.join("backup_manifest"))?;
    let metadata = absolute(&root.join("base").join(format!("{identifier}.meta.json")))?;
    let meta = durable::read_json(&metadata)?;
    if meta["backup_id"] != identifier
        || major(&json!({"major":meta["pg_major"]}))? != major(config)?
        || meta["system_identifier"] != settings["system_identifier"]
    {
        return Err(invalid(
            "backup identity does not match the declared primary",
        ));
    }
    if lsn(&meta["post_backup_lsn"])? <= lsn(&meta["backup_stop_lsn"])? {
        return Err(invalid("backup recovery point must follow its stop LSN"));
    }
    fresh(
        &json!(fs::metadata(&manifest)?.mtime()),
        now,
        age(settings)?,
    )?;
    if pg_core::inspect_cluster_leased(
        &path(config, "package")?,
        &directory,
        &major(config)?,
        leases,
    )? != string(settings, "system_identifier")?
    {
        return Err(invalid(
            "backup control-file identity differs from the primary",
        ));
    }
    if meta.get("epoch_id").is_none() {
        return Err(invalid("missing backup epoch"));
    }
    let manifest_sha256 = digest(&manifest)?;
    check_manifest_checksum(&meta, &manifest_sha256)?;
    Ok((
        directory,
        json!({"backup_id":identifier,"system_identifier":settings["system_identifier"],"major":major(config)?,"epoch_id":meta["epoch_id"],"manifest_sha256":manifest_sha256,"recovery_target_lsn":meta["post_backup_lsn"],"metadata_sha256":digest(&metadata)?}),
        None,
    ))
}
/// Finalization records the manifest digest; a manifest changed since is rejected.
/// Metas written before the field existed carry none and stay accepted.
fn check_manifest_checksum(meta: &Value, actual: &str) -> Result<()> {
    match meta.get("checksum") {
        None => Ok(()),
        Some(c) if c.as_str() == Some(actual) => Ok(()),
        Some(_) => Err(invalid("backup manifest changed after finalization")),
    }
}
fn verify_timeout(config: &Value) -> Result<Duration> {
    let seconds = config["recovery"]["verify_timeout_seconds"]
        .as_f64()
        .filter(|v| *v > 0.0)
        .ok_or_else(|| invalid("invalid backup verification timeout"))?;
    Duration::try_from_secs_f64(seconds).map_err(|_| invalid("invalid backup verification timeout"))
}
/// The record snapshot's producer (and an off-host certifier, whose copy
/// crossed hosts) recomputes every file checksum against the manifest. Every
/// later verification of that same local backup passes `checksums = false`:
/// the manifest, file set and sizes are still checked, the bytes not re-read.
fn verify_backup(
    config: &Value,
    directory: &Path,
    leases: &[RawFd],
    checksums: bool,
    timeout: Duration,
) -> Result<()> {
    let mut argv = vec![
        path(config, "package")?
            .join("bin/pg_verifybackup")
            .to_string_lossy()
            .into_owned(),
        "--no-parse-wal".into(),
    ];
    if !checksums {
        argv.push("--skip-checksums".into());
    }
    argv.push(directory.to_string_lossy().into_owned());
    let mut spec = process::CommandSpec::new(argv);
    spec.timeout = timeout;
    spec.leases = leases.to_vec();
    process::execute(&spec)?;
    Ok(())
}
pub fn query(
    config: &Value,
    socket: &Path,
    port: u16,
    database: &str,
    sql: &str,
) -> Result<String> {
    query_leased(config, socket, port, database, sql, &[])
}
pub fn query_leased(
    config: &Value,
    socket: &Path,
    port: u16,
    database: &str,
    sql: &str,
    leases: &[RawFd],
) -> Result<String> {
    let spec = query_spec(config, socket, port, database, sql, leases)?;
    process::text(&process::execute(&spec)?)
}
/// Record checks hash whole relations, so the generic 60 s bound kills them on
/// large clusters; bound them by the recovery verification timeout instead.
/// Auxiliary compatibility and inventory queries keep the short bound.
pub fn record_query_leased(
    config: &Value,
    socket: &Path,
    port: u16,
    database: &str,
    sql: &str,
    leases: &[RawFd],
) -> Result<String> {
    let mut spec = query_spec(config, socket, port, database, sql, leases)?;
    spec.timeout = verify_timeout(config)?;
    process::text(&process::execute(&spec)?)
}
fn query_spec(
    config: &Value,
    socket: &Path,
    port: u16,
    database: &str,
    sql: &str,
    leases: &[RawFd],
) -> Result<process::CommandSpec> {
    let mut spec =
        process::CommandSpec::new(query_argv(config, socket, port, database, sql, None)?);
    let mut env = std::env::vars()
        .filter(|(k, _)| !k.starts_with("PG"))
        .collect::<BTreeMap<_, _>>();
    env.insert("PGCONNECT_TIMEOUT".into(), "5".into());
    spec.environment = Some(env);
    spec.leases = leases.to_vec();
    Ok(spec)
}
/// One PostgreSQL-parsed statement inside a read-only boundary. Custody workers
/// reuse the same argv while retaining their account, environment and lease policy.
pub(super) fn query_argv(
    config: &Value,
    socket: &Path,
    port: u16,
    database: &str,
    sql: &str,
    statement_timeout_seconds: Option<u32>,
) -> Result<Vec<String>> {
    if !socket.is_absolute() || socket.to_string_lossy().contains(',') || port == 0 {
        return Err(invalid(
            "recovery queries require a local Unix socket and valid port",
        ));
    }
    // The explicit connection string carries only the escaped database name and
    // fixed session settings; inherited libpq routing/options remain scrubbed.
    let database = database.replace('\\', "\\\\").replace('\'', "\\'");
    // Preserve the endpoint's transaction default for recovery admission.
    // PREPARE only parses the selected statement; EXECUTE remains READ ONLY.
    let mut options = "-c TimeZone=UTC -c DateStyle=ISO,YMD -c bytea_output=hex -c standard_conforming_strings=on".to_owned();
    if let Some(seconds) = statement_timeout_seconds {
        options.push_str(&format!(" -c statement_timeout={seconds}s"));
    }
    Ok(vec![
        path(config, "package")?
            .join("bin/psql")
            .to_string_lossy()
            .into_owned(),
        "--no-psqlrc".into(),
        "--no-password".into(),
        "--quiet".into(),
        format!("--host={}", socket.display()),
        format!("--port={port}"),
        "--username=postgres".into(),
        format!("--dbname=dbname='{database}' connect_timeout=5 options='{options}'"),
        "--set=ON_ERROR_STOP=1".into(),
        "--tuples-only".into(),
        "--no-align".into(),
        // \bind uses the extended protocol even without parameters. Its Parse
        // message rejects multiple statements before any part can execute.
        // PREPARE accepts query/DML grammar, never transaction control or CALL/DO.
        "--command".into(),
        "\\bind".into(),
        "--command".into(),
        format!("PREPARE harbor_db_recovery_query AS {sql}"),
        "--command".into(),
        "BEGIN READ ONLY; SET LOCAL TimeZone = 'UTC'; SET LOCAL DateStyle = 'ISO,YMD'; SET LOCAL bytea_output = 'hex'; EXECUTE harbor_db_recovery_query; COMMIT;".into(),
    ])
}
/// Concurrent record-check queries (each its own psql backend).
const RECORD_WORKERS: usize = 4;
pub(crate) fn records(
    config: &Value,
    settings: &Value,
    socket: &Path,
    port: u16,
    leases: &[RawFd],
) -> Result<Value> {
    let checks = settings["record_checks"]
        .as_array()
        .ok_or_else(|| invalid("invalid record checks"))?;
    let digest = |item: &Value| -> Result<String> {
        let rows = record_query_leased(
            config,
            socket,
            port,
            string(item, "database")?,
            string(item, "sql")?,
            leases,
        )?;
        Ok(codec::digest(rows.as_bytes()))
    };
    // Workers take checks in order and stop taking new ones after a failure;
    // results are matched back to their checks by index.
    let (next, failed) = (AtomicUsize::new(0), AtomicBool::new(false));
    let mut digests: Vec<Option<Result<String>>> = checks.iter().map(|_| None).collect();
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..checks.len().min(RECORD_WORKERS))
            .map(|_| {
                scope.spawn(|| {
                    let mut done = Vec::new();
                    while !failed.load(Ordering::Relaxed) {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(item) = checks.get(index) else { break };
                        let result = digest(item);
                        failed.fetch_or(result.is_err(), Ordering::Relaxed);
                        done.push((index, result));
                    }
                    done
                })
            })
            .collect();
        for worker in workers {
            for (index, result) in worker.join().expect("record check worker panicked") {
                digests[index] = Some(result);
            }
        }
    });
    // A primary with fewer free connections than workers fails a concurrent
    // pass. The checks are read-only, so repeat any that did not succeed one
    // at a time: one free connection still suffices, as before.
    for (slot, item) in digests.iter_mut().zip(checks) {
        if !matches!(slot, Some(Ok(_))) {
            let retried = digest(item);
            let failed = retried.is_err();
            *slot = Some(retried);
            if failed {
                break;
            }
        }
    }
    let mut result = serde_json::Map::new();
    for (item, digest) in checks.iter().zip(digests) {
        let digest = digest.ok_or_else(|| invalid("record check was not executed"))??;
        result.insert(string(item, "name")?.into(), json!(digest));
    }
    Ok(Value::Object(result))
}
fn evidence(
    path: &Path,
    label: &str,
    binding: &Value,
    settings: &Value,
    now: i64,
) -> Result<Value> {
    let value = durable::read_json(&absolute(path)?)?;
    if value["version"] != 1
        || binding
            .as_object()
            .ok_or_else(|| invalid("invalid backup binding"))?
            .iter()
            .any(|(key, expected)| value.get(key) != Some(expected))
    {
        return Err(invalid(format!("{label} is for a different backup")));
    }
    if value["record_contract_sha256"] != contract(settings)? {
        return Err(invalid(format!("{label} record-check contract differs")));
    }
    fresh(&value["completed_at"], now, age(settings)?)?;
    Ok(value)
}
fn evidence_lease(settings: &Value, inspect: bool) -> Result<durable::Lease> {
    let snapshot = absolute(&path(settings, "snapshot_file")?)?;
    let anchor = snapshot
        .parent()
        .ok_or_else(|| invalid("invalid snapshot parent"))?
        .join("recovery.lock");
    if inspect && !exists(&anchor) {
        return Err(invalid(
            "missing record snapshot lease; execute record snapshot and restore certification",
        ));
    }
    durable::lock(&anchor, inspect, !inspect)
}
fn backup_lease(settings: &Value) -> Result<durable::Lease> {
    durable::lock(
        &absolute(&path(settings, "backup_root")?)?.join("locks/mutate"),
        true,
        false,
    )
}
fn backup_evidence_leases(
    settings: &Value,
    inspect: bool,
) -> Result<(durable::Lease, durable::Lease)> {
    let backup = backup_lease(settings)?;
    let evidence = evidence_lease(settings, inspect)?;
    Ok((backup, evidence))
}
/// Resolve source evidence while the caller retains its repository lease.
/// The configured path continues to determine legacy evidence and lock anchors.
pub fn source_snapshot_path(config: &Value, settings: &Value) -> Result<PathBuf> {
    if super::recovery_repository::source_local(settings)? {
        Ok(
            super::recovery_repository::select(config, settings, clock(None)?)?
                .snapshot_path()
                .to_owned(),
        )
    } else {
        path(settings, "snapshot_file")
    }
}
fn snapshot_evidence(config: &Value, settings: &Value, binding: &Value, now: i64) -> Result<Value> {
    let source = evidence(
        &source_snapshot_path(config, settings)?,
        "record snapshot",
        binding,
        settings,
        now,
    )?;
    validate_capture_source(config, settings, &source, now)?;
    Ok(source)
}
fn validate_capture_source(
    config: &Value,
    settings: &Value,
    source: &Value,
    now: i64,
) -> Result<()> {
    // Every caller retains the shared repository lease, including certifiers
    // without a local primary fence. The source token belongs to the capture.
    if super::recovery_repository::source_local(settings)? {
        let selected = super::recovery_repository::select(config, settings, now)?;
        if selected
            .binding()
            .as_object()
            .unwrap()
            .iter()
            .any(|(key, value)| source.get(key) != Some(value))
        {
            return Err(invalid("record snapshot is for a different backup"));
        }
        selected.validate_snapshot(source["writer_fence_token"].as_str(), &source["records"])?;
        if source["completed_at"] != selected.metadata()["completed_at"]
            || source["source_machine_sha256"] != selected.metadata()["source_machine_sha256"]
        {
            return Err(invalid(
                "source-local snapshot completion differs from its immutable capture",
            ));
        }
    }
    Ok(())
}
pub struct WriterExclusion {
    pub binding: Option<Value>,
    pub lease: Option<durable::Lease>,
}
pub fn writer_exclusion(
    config: &Value,
    socket: Option<&Path>,
    port: u16,
) -> Result<WriterExclusion> {
    writer_exclusion_leased(config, socket, port, &[])
}
fn writer_exclusion_leased(
    config: &Value,
    socket: Option<&Path>,
    port: u16,
    outer: &[RawFd],
) -> Result<WriterExclusion> {
    let settings = policy(config)?;
    let active = config.get("state_dir").is_some() && exists(&writer_fence::marker(config)?);
    if settings["require_writer_fence"] != true && !active {
        return Ok(WriterExclusion {
            binding: None,
            lease: None,
        });
    }
    pg_core::validate_config(config)?;
    let anchor = path(config, "state_dir")?.join("writer-fence.lock");
    if !exists(&anchor) {
        return Err(invalid(
            "required writer fence is absent; acquire it before recovery",
        ));
    }
    let lease = durable::lock(&anchor, true, false)?;
    let mut leases = outer.to_vec();
    leases.push(lease.fd());
    let record = writer_fence::startup_leased(config, &leases)?
        .ok_or_else(|| invalid("required writer fence does not bind the declared primary"))?;
    if record["system_identifier"] != settings["system_identifier"] {
        return Err(invalid(
            "required writer fence does not bind the declared primary",
        ));
    }
    if let Some(socket) = socket {
        writer_fence::inspect_live_leased(
            config,
            string(&record, "token")?,
            socket,
            port,
            &leases,
        )?;
    }
    Ok(WriterExclusion {
        binding: Some(
            json!({"token":record["token"],"system_identifier":record["system_identifier"],"hba_sha256":record["hba_sha256"]}),
        ),
        lease: Some(lease),
    })
}
fn source_fence<'a>(settings: &Value, source: &'a Value) -> Result<Option<&'a str>> {
    let binding = source.get("writer_fence_token").filter(|v| !v.is_null());
    if binding.is_some_and(|v| !v.as_str().is_some_and(writer_fence::valid_token)) {
        return Err(invalid("record snapshot writer fence binding is invalid"));
    }
    if settings["require_writer_fence"] == true && binding.is_none() {
        return Err(invalid(
            "record snapshot has no required writer fence binding",
        ));
    }
    Ok(binding.and_then(Value::as_str))
}
fn fds(fence: &WriterExclusion, backup: &durable::Lease, evidence: &durable::Lease) -> Vec<RawFd> {
    let mut result = vec![backup.fd(), evidence.fd()];
    if let Some(lease) = &fence.lease {
        result.push(lease.fd());
    }
    result
}
fn result(binding: &Value) -> Result<Value> {
    let mut result = binding.clone();
    let map = result
        .as_object_mut()
        .ok_or_else(|| invalid("invalid backup binding"))?;
    map.insert("version".into(), json!(1));
    Ok(result)
}
pub fn snapshot(config: &Value, socket: &Path, port: u16, now: Option<i64>) -> Result<Value> {
    snapshot_leased(config, socket, port, now, &[])
}
/// Outer action leases are borrowed and inherited by every nested worker.
pub fn snapshot_leased(
    config: &Value,
    socket: &Path,
    port: u16,
    now: Option<i64>,
    outer: &[RawFd],
) -> Result<Value> {
    let settings = policy(config)?;
    let captured = super::recovery_repository::source_local(settings)?;
    if captured && settings["require_writer_fence"] != true {
        return Err(invalid("source-local snapshots require the writer fence"));
    }
    let now = clock(now)?;
    let fence = writer_exclusion_leased(config, Some(socket), port, outer)?;
    let (backup_lease, evidence_lease) = backup_evidence_leases(settings, false)?;
    let mut leases = fds(&fence, &backup_lease, &evidence_lease);
    leases.extend_from_slice(outer);
    let (directory, binding, selected) = selected_backup(config, settings, now, &leases)?;
    pg_core::inspect_live_leased(
        config,
        string(settings, "system_identifier")?,
        socket,
        port,
        &leases,
    )?;
    verify_backup(config, &directory, &leases, true, verify_timeout(config)?)?;
    let mut result = result(&binding)?;
    result["completed_at"] = json!(now);
    result["record_contract_sha256"] = json!(contract(settings)?);
    result["source_machine_sha256"] = json!(super::application_backup::machine()?);
    result["records"] = records(config, settings, socket, port, &leases)?;
    if let Some(binding) = &fence.binding {
        result["writer_fence_token"] = binding["token"].clone();
    }
    if let Some(selected) = selected {
        if selected.metadata()["source_machine_sha256"] != result["source_machine_sha256"] {
            return Err(invalid(
                "source-local snapshot machine differs from its immutable capture",
            ));
        }
        selected.validate_snapshot(result["writer_fence_token"].as_str(), &result["records"])?;
        return snapshot_evidence(config, settings, &binding, now);
    }
    durable::write_json(&absolute(&path(settings, "snapshot_file")?)?, &result)?;
    Ok(result)
}
fn hostname() -> Result<String> {
    let mut buffer = [0u8; 256];
    if unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let end = buffer
        .iter()
        .position(|b| *b == 0)
        .ok_or_else(|| invalid("hostname exceeds limit"))?;
    String::from_utf8(buffer[..end].to_vec()).map_err(|_| invalid("hostname is not UTF-8"))
}
/// Reject aliases even when bind mounts leave canonical path spelling distinct.
/// Missing authoritative storage is expected on an independent executor.
pub(crate) fn storage_identities(
    path: &Path,
    identities: &mut BTreeSet<(u64, u64)>,
    primary: bool,
) -> Result<()> {
    storage_identities_until(path, identities, primary, None)
}
pub(crate) fn storage_identities_until(
    path: &Path,
    identities: &mut BTreeSet<(u64, u64)>,
    primary: bool,
    deadline: Option<Instant>,
) -> Result<()> {
    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        return Err(invalid("custody namespace inspection budget exhausted"));
    }
    let link = fs::symlink_metadata(path)?;
    // NixOS generates primary configuration as links into the immutable store.
    // Include those regular target inodes in the protected set. Copied backup
    // and restore trees must still contain only direct regular files/directories.
    let info = if primary && link.file_type().is_symlink() {
        let target = fs::metadata(path)?;
        if !target.is_file() {
            return Err(invalid("primary configuration link is not a regular file"));
        }
        target
    } else {
        link
    };
    if !info.is_dir() && !info.is_file() {
        return Err(invalid(
            "recovery cluster contains redirected or special storage",
        ));
    }
    if !identities.insert((info.dev(), info.ino())) {
        return Ok(());
    }
    if info.is_dir() {
        for entry in fs::read_dir(path)? {
            storage_identities_until(&entry?.path(), identities, primary, deadline)?;
        }
    }
    Ok(())
}
/// The source primary's path names storage on the certified host. On an
/// independent executor it is either absent or, when the executor runs its own
/// cluster there, unsearchable; a restore the executor can write cannot live
/// inside a tree it cannot search, so neither can alias the copy.
fn foreign_primary(error: &std::io::Error, independent: bool) -> bool {
    match error.kind() {
        std::io::ErrorKind::NotFound => true,
        // A local certifier must still scan its own primary; an unsearchable
        // path there could hide storage shared with the restored copy.
        std::io::ErrorKind::PermissionDenied => independent,
        _ => false,
    }
}
fn isolated_restore(
    restored: &Path,
    authoritative: &Path,
    backup: &Path,
    independent: bool,
) -> Result<()> {
    let restored_root = fs::symlink_metadata(restored)?;
    for root in [authoritative, backup] {
        match fs::symlink_metadata(root) {
            Ok(protected)
                if (protected.dev(), protected.ino())
                    == (restored_root.dev(), restored_root.ino()) =>
            {
                return Err(invalid(
                    "restored cluster aliases shared storage in the authoritative primary or selected backup",
                ));
            }
            Ok(_) => {}
            Err(error) if root == authoritative && foreign_primary(&error, independent) => {}
            Err(error) => return Err(error.into()),
        }
    }
    let mut primary = BTreeSet::new();
    match fs::symlink_metadata(authoritative) {
        Ok(_) => storage_identities(authoritative, &mut primary, true)?,
        Err(error) if foreign_primary(&error, independent) => {}
        Err(error) => return Err(error.into()),
    }
    let mut protected = BTreeSet::new();
    storage_identities(backup, &mut protected, false)?;
    if !primary.is_disjoint(&protected) {
        return Err(invalid(
            "selected backup aliases shared storage in the authoritative primary",
        ));
    }
    protected.extend(primary);
    let mut copy = BTreeSet::new();
    storage_identities(restored, &mut copy, false)?;
    if !protected.is_disjoint(&copy) {
        return Err(invalid(
            "restored cluster aliases shared storage in the authoritative primary or selected backup",
        ));
    }
    Ok(())
}
pub fn certify(
    config: &Value,
    data: &Path,
    socket: &Path,
    port: u16,
    now: Option<i64>,
    host: Option<&str>,
) -> Result<Value> {
    let executor = match host {
        Some(host) => host.to_owned(),
        None => hostname()?,
    };
    let settings = policy_for_executor(config, true)?;
    let executor_machine = super::application_backup::machine()?;
    let now = clock(now)?;
    let restored = absolute(data)?;
    if restored == absolute(&path(config, "data_dir")?)? {
        return Err(invalid(
            "cannot certify the authoritative primary as a restored copy",
        ));
    }
    let (backup_lease, evidence_lease) = backup_evidence_leases(settings, false)?;
    let leases = [backup_lease.fd(), evidence_lease.fd()];
    let (directory, binding) = backup(config, settings, now, &leases)?;
    isolated_restore(
        &restored,
        &absolute(&path(config, "data_dir")?)?,
        &directory,
        settings["source_hostname"].as_str() != Some(executor.as_str()),
    )?;
    let source = snapshot_evidence(config, settings, &binding, now)?;
    source_fence(settings, &source)?;
    let off_host = settings["source_hostname"].as_str() != Some(executor.as_str())
        || settings["receipt_file"] == settings["off_host_receipt_file"];
    machine_acceptance(&source, &json!(executor_machine), off_host)?;
    // Off host this is the end-to-end check of the transported bytes against
    // the primary's manifest; a local drill reads the snapshot's own backup.
    verify_backup(
        config,
        &directory,
        &leases,
        off_host,
        verify_timeout(config)?,
    )?;
    let observed =
        verify_restored_endpoint(config, settings, &binding, &restored, socket, port, &leases)?;
    let actual = records(config, settings, socket, port, &leases)?;
    if actual != source["records"] {
        return Err(invalid(
            "restored application records differ from the source snapshot",
        ));
    }
    let mut result = result(&binding)?;
    result["status"] = json!("ready");
    result["completed_at"] = json!(now);
    result["record_contract_sha256"] = json!(contract(settings)?);
    result["records"] = actual;
    result["snapshot_sha256"] = json!(digest(&source_snapshot_path(config, settings)?)?);
    result["executor_host"] = json!(executor);
    result["executor_machine_sha256"] = json!(executor_machine);
    result["source_machine_sha256"] = source["source_machine_sha256"].clone();
    result["restored_data_dir"] = json!(restored);
    result["replay_lsn"] = observed["replay_lsn"].clone();
    durable::write_json(&absolute(&path(settings, "receipt_file")?)?, &result)?;
    Ok(result)
}

fn verify_restored_endpoint(
    config: &Value,
    settings: &Value,
    binding: &Value,
    restored: &Path,
    socket: &Path,
    port: u16,
    leases: &[RawFd],
) -> Result<Value> {
    let observed = super::codec::decode_str(&query_leased(
        config,
        socket,
        port,
        "postgres",
        "SELECT json_build_object('data_dir', current_setting('data_directory'), 'major', (current_setting('server_version_num')::int / 10000)::text, 'system_identifier', system_identifier::text, 'read_only', current_setting('default_transaction_read_only'), 'in_recovery', pg_is_in_recovery(), 'replay_lsn', pg_last_wal_replay_lsn()::text) FROM pg_control_system()",
        leases,
    )?)?;
    let expected = json!({"data_dir":restored,"major":major(config)?,"system_identifier":settings["system_identifier"],"read_only":"on","in_recovery":false});
    if expected
        .as_object()
        .unwrap()
        .iter()
        .any(|(key, v)| observed.get(key) != Some(v))
    {
        return Err(invalid(
            "restored endpoint is not the declared disposable read-only recovery",
        ));
    }
    if lsn(&observed["replay_lsn"])? < lsn(&binding["recovery_target_lsn"])? {
        return Err(invalid(
            "restored endpoint did not reach the recovery point",
        ));
    }
    Ok(observed)
}
fn machine_acceptance(source: &Value, executor: &Value, off_host: bool) -> Result<()> {
    // Old legacy snapshots can still establish local recovery; they cannot
    // establish a distinct failure domain without a fresh source capture.
    if source.get("source_machine_sha256").is_none() && !off_host {
        return Ok(());
    }
    let valid = |v: &Value| {
        v.as_str().is_some_and(|s| {
            s.len() == 64
                && s.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
    };
    let source_machine = &source["source_machine_sha256"];
    if !valid(source_machine) || !valid(executor) || (source_machine == executor) == off_host {
        return Err(invalid(if off_host {
            "off-host recovery must execute on an independent machine with a bound source machine identity"
        } else {
            "local recovery must execute on the captured source machine"
        }));
    }
    Ok(())
}
pub fn validate_receipt(
    config: &Value,
    settings: &Value,
    source: &Value,
    binding: &Value,
    receipt: &Value,
    label: &str,
) -> Result<()> {
    let completed = receipt["completed_at"]
        .as_i64()
        .ok_or_else(|| invalid("invalid receipt timestamp"))?;
    let source_completed = source["completed_at"]
        .as_i64()
        .ok_or_else(|| invalid("invalid snapshot timestamp"))?;
    if receipt["status"] != "ready"
        || receipt.get("records") != source.get("records")
        || receipt["snapshot_sha256"] != digest(&source_snapshot_path(config, settings)?)?
        || receipt["restored_data_dir"] == config["data_dir"]
        || receipt["restored_data_dir"]
            .as_str()
            .is_none_or(str::is_empty)
        || completed < source_completed
        || lsn(&receipt["replay_lsn"])? < lsn(&binding["recovery_target_lsn"])?
    {
        return Err(invalid(format!(
            "{label} is not complete record-level recovery evidence"
        )));
    }
    if label.starts_with("off-host")
        && (receipt["executor_host"].as_str().is_none_or(str::is_empty)
            || receipt["executor_host"] == settings["source_hostname"])
    {
        return Err(invalid(
            "off-host recovery must execute on an independent host",
        ));
    }
    if !label.starts_with("off-host")
        && (settings["source_hostname"]
            .as_str()
            .is_none_or(str::is_empty)
            || receipt["executor_host"] != settings["source_hostname"])
    {
        return Err(invalid(
            "local recovery must execute on the declared source host",
        ));
    }
    machine_acceptance(
        source,
        &receipt["executor_machine_sha256"],
        label.starts_with("off-host"),
    )?;
    if source.get("source_machine_sha256").is_some()
        && receipt["source_machine_sha256"] != source["source_machine_sha256"]
    {
        return Err(invalid(
            "recovery receipt differs from the source machine identity",
        ));
    }
    Ok(())
}
/// With an off-host receipt configured, the executor's certification is the
/// single restore proof: preparation runs no local drill and admission needs no
/// local receipt. Read from the policy itself, so callers that defer the
/// off-host receipt (by clearing it in their settings) keep this answer.
fn executor_certifies(config: &Value) -> bool {
    !config["recovery"]["off_host_receipt_file"].is_null()
}
fn check_evidence(
    config: &Value,
    settings: &Value,
    backup: (&Path, &Value),
    now: i64,
    verify_contents: bool,
    fence: Option<&Value>,
    leases: &[RawFd],
) -> Result<Value> {
    let (directory, binding) = backup;
    let source = snapshot_evidence(config, settings, binding, now)?;
    let recorded = source_fence(settings, &source)?;
    if settings["require_writer_fence"] == true
        && (fence.is_none() || recorded != fence.and_then(|v| v["token"].as_str()))
    {
        return Err(invalid(
            "record snapshot writer fence differs from the retained window",
        ));
    }
    let expected = settings["record_checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| string(v, "name"))
        .collect::<Result<BTreeSet<_>>>()?;
    let actual = source["records"]
        .as_object()
        .ok_or_else(|| invalid("record snapshot is incomplete"))?;
    if actual.keys().map(String::as_str).collect::<BTreeSet<_>>() != expected
        || actual.values().any(|v| {
            !v.as_str().is_some_and(|s| {
                s.len() == 64
                    && s.bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
        })
    {
        return Err(invalid("record snapshot is incomplete"));
    }
    let mut result = binding.clone();
    result["status"] = json!(if verify_contents {
        "ready"
    } else {
        "preflight-ready"
    });
    result["off_host"] = Value::Null;
    let mut paths = Vec::new();
    if !executor_certifies(config) {
        paths.push((path(settings, "receipt_file")?, "restore acceptance"));
    }
    if let Some(remote) = settings["off_host_receipt_file"]
        .as_str()
        .filter(|s| !s.is_empty())
    {
        paths.push((PathBuf::from(remote), "off-host restore acceptance"));
    }
    for (path, label) in paths {
        let receipt = evidence(&path, label, binding, settings, now)?;
        validate_receipt(config, settings, &source, binding, &receipt, label)?;
        if label.starts_with("off-host") {
            result["off_host"] = receipt["executor_host"].clone();
        }
    }
    // Receipts are cheap: a missing one fails before the backup is re-read.
    if verify_contents {
        verify_backup(config, directory, leases, false, verify_timeout(config)?)?;
    }
    Ok(result)
}
/// Retains every acceptance lease until authority publication has completed.
pub struct Admission {
    pub result: Value,
    pub fence: WriterExclusion,
    pub backup_lease: durable::Lease,
    /// Held only by evidence admission; routine backup admission takes none.
    pub evidence_lease: Option<durable::Lease>,
}
impl Admission {
    pub fn fds(&self) -> Vec<RawFd> {
        let mut result = vec![self.backup_lease.fd()];
        result.extend(self.evidence_lease.iter().map(|l| l.fd()));
        result.extend(self.fence.lease.iter().map(|l| l.fd()));
        result
    }
}
/// Routine admission: backup health only (LAST_SUCCESS binding, age, optional
/// content verification). Record-certified evidence only certifies a frozen
/// point, and the nightly base advances LAST_SUCCESS past it, so requiring it
/// here would block every routine rebuild; transitions use `evidence_admission`.
pub fn backup_admission(
    config: &Value,
    now: Option<i64>,
    verify_contents: bool,
    socket: Option<&Path>,
    port: u16,
) -> Result<Admission> {
    admission_with_outer(config, now, verify_contents, socket, port, &[], false)
}
/// Transition admission: the backup must also carry fresh record-certified evidence.
pub fn evidence_admission(
    config: &Value,
    now: Option<i64>,
    verify_contents: bool,
    socket: Option<&Path>,
    port: u16,
) -> Result<Admission> {
    admission_with_outer(config, now, verify_contents, socket, port, &[], true)
}
fn admission_with_outer(
    config: &Value,
    now: Option<i64>,
    verify_contents: bool,
    socket: Option<&Path>,
    port: u16,
    outer: &[RawFd],
    evidence: bool,
) -> Result<Admission> {
    let settings = policy(config)?;
    let now = clock(now)?;
    let fence = writer_exclusion_leased(config, socket, port, outer)?;
    let backup_lease = backup_lease(settings)?;
    let mut leases = outer.to_vec();
    leases.push(backup_lease.fd());
    if let Some(lease) = &fence.lease {
        leases.push(lease.fd());
    }
    let (directory, binding) = backup(config, settings, now, &leases)?;
    let (result, evidence_lease) = if evidence {
        let lease = evidence_lease(settings, true)?;
        leases.push(lease.fd());
        let result = check_evidence(
            config,
            settings,
            (&directory, &binding),
            now,
            verify_contents,
            fence.binding.as_ref(),
            &leases,
        )?;
        (result, Some(lease))
    } else {
        let timeout = verify_timeout(config)?;
        // No certified restore proves these bytes, so check data-file checksums.
        if verify_contents {
            verify_backup(config, &directory, &leases, true, timeout)?;
        }
        let mut result = result(&binding)?;
        result["status"] = json!(if verify_contents {
            "ready"
        } else {
            "preflight-ready"
        });
        (result, None)
    };
    Ok(Admission {
        result,
        fence,
        backup_lease,
        evidence_lease,
    })
}
fn routine_target(config: &Value) -> Result<std::borrow::Cow<'_, Value>> {
    if let Some(source) = super::postgres::pending_upgrade_source(config)? {
        policy(config)?;
        Ok(std::borrow::Cow::Owned(source))
    } else {
        Ok(std::borrow::Cow::Borrowed(config))
    }
}
pub fn check(config: &Value, now: Option<i64>) -> Result<Value> {
    let target = routine_target(config)?;
    Ok(backup_admission(target.as_ref(), now, true, None, 5432)?.result)
}
pub fn preflight(config: &Value, now: Option<i64>) -> Result<Value> {
    let target = routine_target(config)?;
    Ok(backup_admission(target.as_ref(), now, false, None, 5432)?.result)
}
/// `check` plus the record-certified evidence a transition requires.
pub fn evidence_check(config: &Value, now: Option<i64>) -> Result<Value> {
    Ok(evidence_admission(config, now, true, None, 5432)?.result)
}
pub fn live_check(config: &Value, socket: &Path, port: u16, now: Option<i64>) -> Result<Value> {
    let settings = policy(config)?;
    let accepted = evidence_admission(config, now, true, Some(socket), port)?;
    let source = durable::read_json(&absolute(&source_snapshot_path(config, settings)?)?)?;
    if super::recovery_repository::source_local(settings)? {
        validate_capture_source(config, settings, &source, clock(now)?)?;
    }
    if records(config, settings, socket, port, &accepted.fds())? != source["records"] {
        return Err(invalid(
            "live primary records differ from the accepted recovery snapshot",
        ));
    }
    let mut result = accepted.result.clone();
    result["snapshot_sha256"] = json!(digest(&source_snapshot_path(config, settings)?)?);
    Ok(result)
}
/// The largest off-host receipt staging (and the rollout coordinator) accepts.
pub(crate) const MAX_OFF_HOST_RECEIPT_BYTES: u64 = 16 << 20;

/// Root pins a trusted transported receipt before systemd snapshots it. The
/// destination is a fresh private root-controlled file, never a worker pathname.
pub fn stage_off_host_import(incoming: &Path, destination: &Path) -> Result<()> {
    if unsafe { libc::geteuid() } != 0 {
        return Err(invalid("off-host receipt staging requires root"));
    }
    let parent = destination
        .parent()
        .ok_or_else(|| invalid("missing off-host staging parent"))?;
    if !destination.is_absolute() {
        return Err(invalid("off-host staging destination must be absolute"));
    }
    for ancestor in parent.ancestors() {
        let info = fs::symlink_metadata(ancestor)?;
        if !info.is_dir() || info.uid() != 0 || info.mode() & 0o022 != 0 {
            return Err(invalid("untrusted off-host staging ancestor"));
        }
    }
    if fs::symlink_metadata(parent)?.mode() & 0o077 != 0 {
        return Err(invalid("off-host staging parent must be private"));
    }
    let mut source = super::application_publication::credential_source(incoming)?;
    let info = source.metadata()?;
    if info.nlink() != 1 || info.len() > MAX_OFF_HOST_RECEIPT_BYTES {
        return Err(invalid(
            "off-host import receipt must be a bounded single-link regular file",
        ));
    }
    let mut bytes = Vec::new();
    Read::by_ref(&mut source)
        .take(MAX_OFF_HOST_RECEIPT_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_OFF_HOST_RECEIPT_BYTES {
        return Err(invalid("off-host import receipt exceeds the byte limit"));
    }
    // Publish only complete bytes: write and sync a private temporary beside
    // the slot, then link it into place without replacing anything, so a
    // crash or a full disk never leaves a truncated slot behind.
    let name = destination
        .file_name()
        .ok_or_else(|| invalid("missing off-host staging name"))?;
    let (temporary, mut output) = durable::temporary_file(parent, name)?;
    let staged = (|| {
        output.write_all(&bytes)?;
        output.set_permissions(fs::Permissions::from_mode(0o400))?;
        output.sync_all()?;
        fs::hard_link(&temporary, destination)?;
        durable::sync_directory(parent)
    })();
    let _ = fs::remove_file(&temporary);
    staged
}

pub fn import_off_host(config: &Value, incoming: &Path, now: Option<i64>) -> Result<Value> {
    import_off_host_leased(config, incoming, now, &[])
}
fn import_off_host_leased(
    config: &Value,
    incoming: &Path,
    now: Option<i64>,
    outer: &[RawFd],
) -> Result<Value> {
    let settings = policy(config)?;
    let destination = path(settings, "off_host_receipt_file")?;
    let now = clock(now)?;
    let fence = writer_exclusion_leased(config, None, 5432, outer)?;
    let (backup_lease, evidence_lease) = backup_evidence_leases(settings, false)?;
    let mut leases = fds(&fence, &backup_lease, &evidence_lease);
    leases.extend_from_slice(outer);
    let (directory, binding) = backup(config, settings, now, &leases)?;
    let mut local = settings.clone();
    local["off_host_receipt_file"] = Value::Null;
    check_evidence(
        config,
        &local,
        (&directory, &binding),
        now,
        true,
        fence.binding.as_ref(),
        &leases,
    )?;
    let source = snapshot_evidence(config, settings, &binding, now)?;
    let receipt = evidence(
        incoming,
        "off-host restore acceptance",
        &binding,
        settings,
        now,
    )?;
    validate_receipt(
        config,
        settings,
        &source,
        &binding,
        &receipt,
        "off-host restore acceptance",
    )?;
    durable::write_json(&absolute(&destination)?, &receipt)?;
    Ok(receipt)
}
fn preparation_argv(preparation: &Value, key: &str) -> Result<Vec<String>> {
    let argv = preparation[key]
        .as_array()
        .filter(|v| !v.is_empty())
        .ok_or_else(|| invalid(format!("{key} must be explicit absolute executable argv")))?
        .iter()
        .map(|v| {
            v.as_str()
                .filter(|s| !s.is_empty() && !s.contains('\0'))
                .map(str::to_owned)
                .ok_or_else(|| invalid(format!("{key} must be explicit absolute executable argv")))
        })
        .collect::<Result<Vec<_>>>()?;
    if !argv.first().is_some_and(|s| Path::new(s).is_absolute()) {
        return Err(invalid(format!(
            "{key} must be explicit absolute executable argv"
        )));
    }
    Ok(argv)
}

struct PreparationCommands {
    readiness: Vec<String>,
    backup: Vec<String>,
    restore: Vec<String>,
    export: Option<Vec<String>>,
}

impl PreparationCommands {
    fn parse(preparation: &Value) -> Result<Self> {
        // Admit every worker before taking a lease or executing a side effect.
        let readiness = preparation_argv(preparation, "readiness_command")?;
        let backup = preparation_argv(preparation, "backup_command")?;
        let restore = preparation_argv(preparation, "restore_command")?;
        let export = if preparation
            .get("export_command")
            .is_none_or(|v| v.is_null() || v.as_array().is_some_and(Vec::is_empty))
        {
            None
        } else {
            Some(preparation_argv(preparation, "export_command")?)
        };
        Ok(Self {
            readiness,
            backup,
            restore,
            export,
        })
    }
}

fn preparation_command(argv: &[String], leases: &[RawFd]) -> Result<()> {
    let mut spec = process::CommandSpec::new(argv.to_vec());
    spec.leases = leases.to_vec();
    // Managed preparation units deliberately use TimeoutStartSec=infinity.
    // Backup, restore and export are not short probes; their owner controls
    // cancellation while these workers retain the preparation leases.
    spec.timeout = Duration::MAX;
    process::execute(&spec)?;
    Ok(())
}

fn require_producer_snapshot(
    config: &Value,
    settings: &Value,
    now: Option<i64>,
    fence: &WriterExclusion,
) -> Result<()> {
    let backup_lease = backup_lease(settings)?;
    let now = clock(now)?;
    if !exists(&absolute(&path(settings, "backup_root")?)?.join("recovery/SELECTED")) {
        return Err(invalid(
            "source-local preparation requires an explicitly published producer capture",
        ));
    }
    let mut held = vec![backup_lease.fd()];
    if let Some(lease) = &fence.lease {
        held.push(lease.fd());
    }
    let evidence_lease = evidence_lease(settings, true)?;
    held.push(evidence_lease.fd());
    let (_, binding) = backup(config, settings, now, &held)?;
    snapshot_evidence(config, settings, &binding, now)?;
    Ok(())
}

fn verify_prepared_snapshot(
    config: &Value,
    settings: &Value,
    now: Option<i64>,
    fence: &WriterExclusion,
    outer: &[RawFd],
) -> Result<()> {
    let (backup_lease, evidence_lease) = backup_evidence_leases(settings, true)?;
    let now = clock(now)?;
    let mut held = fds(fence, &backup_lease, &evidence_lease);
    held.extend_from_slice(outer);
    let (directory, binding) = backup(config, settings, now, &held)?;
    let source = snapshot_evidence(config, settings, &binding, now)?;
    if settings["require_writer_fence"] == true
        && source_fence(settings, &source)?
            != fence.binding.as_ref().and_then(|v| v["token"].as_str())
    {
        return Err(invalid(
            "record snapshot writer fence differs from the retained window",
        ));
    }
    verify_backup(config, &directory, &held, false, verify_timeout(config)?)
}

fn accept_prepared_restore(
    config: &Value,
    settings: &Value,
    now: Option<i64>,
    fence: &WriterExclusion,
    outer: &[RawFd],
) -> Result<()> {
    let (backup_lease, evidence_lease) = backup_evidence_leases(settings, true)?;
    let now = clock(now)?;
    let mut held = fds(fence, &backup_lease, &evidence_lease);
    held.extend_from_slice(outer);
    let (directory, binding) = backup(config, settings, now, &held)?;
    check_evidence(
        config,
        settings,
        (&directory, &binding),
        now,
        true,
        fence.binding.as_ref(),
        &held,
    )?;
    Ok(())
}

// Only bootstrap a missing snapshot. The backup lease spans journal binding and
// capture, while the caller's preparation and writer leases remain held.
fn capture_prepared_snapshot(
    config: &Value,
    settings: &Value,
    backup_command: &[String],
    journal: &Path,
    endpoint: (&Path, u16),
    now: Option<i64>,
    outer: &[RawFd],
) -> Result<()> {
    if !exists(journal) {
        for key in ["receipt_file", "off_host_receipt_file"] {
            if let Some(receipt) = settings[key].as_str()
                && exists(Path::new(receipt))
            {
                return Err(invalid(
                    "recovery receipts exist without their bound source snapshot",
                ));
            }
        }
        preparation_command(backup_command, outer)?;
    }
    let backup_lease = backup_lease(settings)?;
    let mut held = outer.to_vec();
    held.push(backup_lease.fd());
    let (_, binding) = backup(config, settings, clock(now)?, &held)?;
    if exists(journal) {
        if durable::read_json(&absolute(journal)?)? != binding {
            return Err(invalid(
                "managed preparation backup changed before snapshot; refusing replacement",
            ));
        }
    } else {
        durable::write_json(journal, &binding)?;
    }
    snapshot_leased(config, endpoint.0, endpoint.1, now, &held)?;
    Ok(())
}

pub fn prepare(config: &Value, preparation: &Value, socket: &Path, port: u16) -> Result<Value> {
    prepare_at(config, preparation, socket, port, None)
}
/// Explicit clock injection for deterministic bootstrap retry validation.
pub fn prepare_at(
    config: &Value,
    preparation: &Value,
    socket: &Path,
    port: u16,
    now: Option<i64>,
) -> Result<Value> {
    let settings = policy(config)?;
    let commands = PreparationCommands::parse(preparation)?;
    let anchor = absolute(&path(settings, "snapshot_file")?)?
        .parent()
        .unwrap()
        .join("preparation.lock");
    let fence = writer_exclusion(config, Some(socket), port)?;
    let source_local = super::recovery_repository::source_local(settings)?;
    if source_local {
        require_producer_snapshot(config, settings, now, &fence)?;
    }
    let preparation_lease = durable::lock(&anchor, false, true)?;
    let mut leases = vec![preparation_lease.fd()];
    if let Some(lease) = &fence.lease {
        leases.push(lease.fd());
    }
    pg_core::inspect_live_leased(
        config,
        string(settings, "system_identifier")?,
        socket,
        port,
        &leases,
    )?;
    preparation_command(&commands.readiness, &leases)?;
    let source_snapshot = if source_local {
        let _backup_lease = backup_lease(settings)?;
        source_snapshot_path(config, settings)?
    } else {
        path(settings, "snapshot_file")?
    };
    if source_local && !exists(&source_snapshot) {
        return Err(invalid(
            "source-local preparation requires an explicitly published producer snapshot",
        ));
    }
    if !exists(&source_snapshot) {
        capture_prepared_snapshot(
            config,
            settings,
            &commands.backup,
            &anchor.with_file_name("preparation.json"),
            (socket, port),
            now,
            &leases,
        )?;
    } else {
        verify_prepared_snapshot(config, settings, now, &fence, &leases)?;
    }
    // Without an executor the local drill and its receipt stay required.
    if !executor_certifies(config) {
        if !exists(&path(settings, "receipt_file")?) {
            preparation_command(&commands.restore, &leases)?;
        }
        accept_prepared_restore(config, settings, now, &fence, &leases)?;
    }
    if let Some(export) = &commands.export {
        preparation_command(export, &leases)?;
    }
    if let Some(credentials) = std::env::var_os("CREDENTIALS_DIRECTORY") {
        let incoming = PathBuf::from(credentials).join("recovery-off-host");
        if exists(&incoming) {
            import_off_host_leased(config, &incoming, now, &leases)?;
        }
    }
    Ok(admission_with_outer(config, now, true, None, 5432, &leases, true)?.result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_checksum_mismatch_is_rejected() {
        let meta = json!({"checksum": "aa"});
        assert!(check_manifest_checksum(&meta, "aa").is_ok());
        assert!(check_manifest_checksum(&meta, "bb").is_err());
        assert!(check_manifest_checksum(&json!({}), "bb").is_ok());
    }
    #[test]
    fn independent_executor_tolerates_an_unsearchable_source_primary_path() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let (restored, backup, locked) = (
            root.path().join("restored"),
            root.path().join("backup"),
            root.path().join("executor-postgresql"),
        );
        for dir in [&restored, &backup, &locked] {
            fs::create_dir(dir).unwrap();
        }
        fs::write(restored.join("PG_VERSION"), "17").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let independent = isolated_restore(&restored, &locked.join("17"), &backup, true);
        let local = isolated_restore(&restored, &locked.join("17"), &backup, false);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
        independent.unwrap();
        // Root searches any directory; only an unprivileged local certifier sees EACCES.
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            assert!(local.is_err(), "a local certifier must stay fail-closed");
        }
    }

    #[test]
    fn managed_backup_outlives_the_short_probe_deadline() {
        let root = tempfile::tempdir().unwrap();
        let ready = root.path().join("completed");
        let anchor = root.path().join("preparation.lock");
        let lease = durable::lock(&anchor, false, true).unwrap();
        let shell = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|path| path.join("sh"))
            .find(|path| path.is_file())
            .unwrap();
        let preparation = json!({"backup_command":[shell,"-c","sleep 61; printf 'completed' > \"$1\"","backup",ready]});
        preparation_command(
            &preparation_argv(&preparation, "backup_command").unwrap(),
            &[lease.fd()],
        )
        .unwrap();
        assert_eq!(fs::read(&ready).unwrap(), b"completed");
        assert!(durable::lock(&anchor, false, false).is_err());
    }
}
