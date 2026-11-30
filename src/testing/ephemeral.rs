//! Disposable, test-only PostgreSQL cluster harness with template-database cloning.
//!
//! Strictly gated under the `testing` feature and completely separate from the
//! production `harbor-db-postgres` lifecycle runtime (which enforces `fsync=on`,
//! `full_page_writes=on`, `synchronous_commit=on`, and writer fencing).

use std::ffi::CString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use thiserror::Error;

const DEFAULT_MAX_CONNECTIONS: u32 = 400;
const DEFAULT_SHARED_BUFFERS: &str = "256MB";
const DEFAULT_WORK_MEM: &str = "32MB";
const DEFAULT_MAX_LOCKS_PER_TRANSACTION: u32 = 128;
const DEFAULT_TMPFS_MIN_FREE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const DEFAULT_READY_TIMEOUT: Duration = Duration::from_secs(15);
const DEV_SHM_PATH: &str = "/dev/shm";

static INSTANCE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Error)]
pub enum EphemeralClusterError {
    #[error("invalid PostgreSQL identifier `{0}`")]
    InvalidIdentifier(String),
    #[error("unix socket directory path is too long ({len} bytes, max {max}): {path}")]
    SocketPathTooLong {
        path: PathBuf,
        len: usize,
        max: usize,
    },
    #[error("I/O error during {context}: {source}")]
    Io {
        context: &'static str,
        #[source]
        source: io::Error,
    },
    #[error("PostgreSQL command `{command}` failed (status {status:?}): {stderr}")]
    CommandFailed {
        command: String,
        status: Option<i32>,
        stderr: String,
    },
    #[error("PostgreSQL cluster at {0} did not become ready before timeout")]
    ReadyTimeout(PathBuf),
    #[error("leaked ephemeral test databases with prefix `{prefix}`: {databases:?}")]
    LeakedDatabases {
        prefix: String,
        databases: Vec<String>,
    },
}

/// Configuration for a disposable, test-only PostgreSQL cluster.
#[derive(Debug, Clone)]
pub struct EphemeralClusterConfig {
    /// Explicit base directory for the cluster (`data/` + socket dir).
    /// When `None`, prefers `/dev/shm` if it has at least `tmpfs_min_free_bytes`
    /// available, otherwise falls back to `std::env::temp_dir()`.
    pub base_dir: Option<PathBuf>,
    /// Minimum free bytes required on `/dev/shm` to place the disposable cluster in RAM.
    pub tmpfs_min_free_bytes: u64,
    /// Optional directory containing PostgreSQL binaries (`initdb`, `pg_ctl`, `psql`, `pg_isready`).
    pub pg_bin_dir: Option<PathBuf>,
    /// Superuser name created by `initdb`.
    pub superuser: String,
    /// `max_connections` written to `postgresql.conf`.
    pub max_connections: u32,
    /// `shared_buffers` written to `postgresql.conf`.
    pub shared_buffers: String,
    /// `work_mem` written to `postgresql.conf`.
    pub work_mem: String,
    /// `max_locks_per_transaction` written to `postgresql.conf`.
    pub max_locks_per_transaction: u32,
    /// Startup readiness timeout.
    pub ready_timeout: Duration,
}

impl Default for EphemeralClusterConfig {
    fn default() -> Self {
        Self {
            base_dir: None,
            tmpfs_min_free_bytes: DEFAULT_TMPFS_MIN_FREE_BYTES,
            pg_bin_dir: None,
            superuser: "postgres".to_owned(),
            max_connections: DEFAULT_MAX_CONNECTIONS,
            shared_buffers: DEFAULT_SHARED_BUFFERS.to_owned(),
            work_mem: DEFAULT_WORK_MEM.to_owned(),
            max_locks_per_transaction: DEFAULT_MAX_LOCKS_PER_TRANSACTION,
            ready_timeout: DEFAULT_READY_TIMEOUT,
        }
    }
}

/// Disposable local PostgreSQL cluster cleaned up automatically on `Drop`.
#[derive(Debug)]
pub struct EphemeralCluster {
    root_dir: PathBuf,
    data_dir: PathBuf,
    socket_dir: PathBuf,
    pg_bin_dir: Option<PathBuf>,
    superuser: String,
    owns_root_dir: bool,
    stopped: bool,
}

/// Handle to a database cloned from a sealed template database.
/// Drops active connections and removes the cloned database on `Drop`.
#[derive(Debug)]
pub struct ClonedDatabase {
    socket_dir: PathBuf,
    pg_bin_dir: Option<PathBuf>,
    superuser: String,
    database_name: String,
    dropped: bool,
}

impl EphemeralCluster {
    /// Initialize and start a disposable PostgreSQL cluster tuned for fast tests.
    pub fn start(config: EphemeralClusterConfig) -> Result<Self, EphemeralClusterError> {
        validate_identifier(&config.superuser)?;
        let (root_dir, owns_root_dir) = resolve_cluster_root(&config)?;
        let data_dir = root_dir.join("data");
        let socket_dir = root_dir.join("sock");
        // Linux sun_path is 108 bytes; leave room for `.s.PGSQL.5432.lock`.
        const MAX_SOCKET_DIR_LEN: usize = 80;
        let sock_len = socket_dir.as_os_str().as_bytes().len();
        if sock_len > MAX_SOCKET_DIR_LEN {
            if owns_root_dir {
                let _ = fs::remove_dir_all(&root_dir);
            }
            return Err(EphemeralClusterError::SocketPathTooLong {
                path: socket_dir,
                len: sock_len,
                max: MAX_SOCKET_DIR_LEN,
            });
        }

        fs::create_dir_all(&socket_dir).map_err(|source| EphemeralClusterError::Io {
            context: "create socket directory",
            source,
        })?;

        let mut cluster = Self {
            root_dir,
            data_dir,
            socket_dir,
            pg_bin_dir: config.pg_bin_dir.clone(),
            superuser: config.superuser.clone(),
            owns_root_dir,
            stopped: true,
        };

        run_checked(
            cluster
                .pg_cmd("initdb")
                .arg("-D")
                .arg(&cluster.data_dir)
                .arg("--auth=trust")
                .arg("--no-locale")
                .arg("-E")
                .arg("UTF8")
                .arg("-U")
                .arg(&cluster.superuser),
            "initdb",
        )?;

        let conf_path = cluster.data_dir.join("postgresql.conf");
        let existing =
            fs::read_to_string(&conf_path).map_err(|source| EphemeralClusterError::Io {
                context: "read postgresql.conf",
                source,
            })?;
        let overrides = render_ephemeral_conf(&cluster.socket_dir, &config);
        fs::write(&conf_path, format!("{existing}\n{overrides}")).map_err(|source| {
            EphemeralClusterError::Io {
                context: "write postgresql.conf",
                source,
            }
        })?;

        let log_path = cluster.root_dir.join("postgres.log");
        run_checked(
            cluster
                .pg_cmd("pg_ctl")
                .arg("-D")
                .arg(&cluster.data_dir)
                .arg("-l")
                .arg(&log_path)
                .arg("-w")
                .arg("start"),
            "pg_ctl start",
        )?;
        cluster.stopped = false;
        cluster.wait_ready(config.ready_timeout)?;
        Ok(cluster)
    }

    /// Unix socket directory used by this cluster.
    #[must_use]
    pub fn socket_dir(&self) -> &Path {
        &self.socket_dir
    }

    /// Data directory (`PGDATA`) used by this cluster.
    #[must_use]
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Libpq/sqlx-compatible connection URL for a database in this cluster.
    pub fn database_url(&self, database: &str) -> Result<String, EphemeralClusterError> {
        validate_identifier(database)?;
        Ok(format!(
            "postgres://{}@localhost/{database}?host={}",
            self.superuser,
            self.socket_dir.display()
        ))
    }

    /// Create a fresh database on this cluster.
    pub fn create_database(&self, database: &str) -> Result<(), EphemeralClusterError> {
        validate_identifier(database)?;
        self.exec_sql("postgres", &format!(r#"CREATE DATABASE "{database}""#))
    }

    /// Seal a database as an immutable template (`IS_TEMPLATE = true`, `ALLOW_CONNECTIONS = false`)
    /// after terminating any remaining sessions on it.
    pub fn seal_template(&self, template: &str) -> Result<(), EphemeralClusterError> {
        validate_identifier(template)?;
        self.exec_sql(
            "postgres",
            &format!(
                "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
                 WHERE datname = '{template}' AND pid <> pg_backend_pid()"
            ),
        )?;
        self.exec_sql(
            "postgres",
            &format!(
                "ALTER DATABASE \"{template}\" WITH IS_TEMPLATE = true ALLOW_CONNECTIONS = false"
            ),
        )
    }

    /// Clone a new database from a sealed template using `CREATE DATABASE ... TEMPLATE`.
    pub fn clone_from_template(
        &self,
        template: &str,
        clone_prefix: &str,
    ) -> Result<ClonedDatabase, EphemeralClusterError> {
        validate_identifier(template)?;
        validate_identifier(clone_prefix)?;
        let seq = INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
        let name = format!("{clone_prefix}_{}_{seq}", std::process::id());
        validate_identifier(&name)?;
        self.exec_sql(
            "postgres",
            &format!(r#"CREATE DATABASE "{name}" TEMPLATE "{template}""#),
        )?;
        Ok(ClonedDatabase {
            socket_dir: self.socket_dir.clone(),
            pg_bin_dir: self.pg_bin_dir.clone(),
            superuser: self.superuser.clone(),
            database_name: name,
            dropped: false,
        })
    }

    /// Execute SQL against a database in this cluster using `psql -v ON_ERROR_STOP=1`.
    pub fn exec_sql(&self, database: &str, sql: &str) -> Result<(), EphemeralClusterError> {
        validate_identifier(database)?;
        run_checked(
            self.pg_cmd("psql")
                .arg("-h")
                .arg(&self.socket_dir)
                .arg("-U")
                .arg(&self.superuser)
                .arg("-d")
                .arg(database)
                .arg("-X")
                .arg("-q")
                .arg("-v")
                .arg("ON_ERROR_STOP=1")
                .arg("-c")
                .arg(sql),
            "psql",
        )?;
        Ok(())
    }

    /// Query single-column output lines from `psql -At`.
    pub fn query_lines(
        &self,
        database: &str,
        sql: &str,
    ) -> Result<Vec<String>, EphemeralClusterError> {
        validate_identifier(database)?;
        let output = run_checked(
            self.pg_cmd("psql")
                .arg("-h")
                .arg(&self.socket_dir)
                .arg("-U")
                .arg(&self.superuser)
                .arg("-d")
                .arg(database)
                .arg("-X")
                .arg("-A")
                .arg("-t")
                .arg("-v")
                .arg("ON_ERROR_STOP=1")
                .arg("-c")
                .arg(sql),
            "psql",
        )?;
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect())
    }

    /// Assert that no cloned databases starting with `clone_prefix` remain on the cluster.
    pub fn assert_no_leaked_clones(&self, clone_prefix: &str) -> Result<(), EphemeralClusterError> {
        validate_identifier(clone_prefix)?;
        let like_pattern = format!("{clone_prefix}_%");
        let sql = format!(
            "SELECT datname FROM pg_database WHERE datname LIKE '{like_pattern}' ORDER BY datname"
        );
        let leaked = self.query_lines("postgres", &sql)?;
        if leaked.is_empty() {
            Ok(())
        } else {
            Err(EphemeralClusterError::LeakedDatabases {
                prefix: clone_prefix.to_owned(),
                databases: leaked,
            })
        }
    }

    /// Stop the cluster immediately. Called automatically on `Drop`.
    pub fn stop(&mut self) {
        if !self.stopped {
            let _ = self
                .pg_cmd("pg_ctl")
                .arg("-D")
                .arg(&self.data_dir)
                .arg("-m")
                .arg("immediate")
                .arg("stop")
                .output();
            self.stopped = true;
        }
        if self.owns_root_dir {
            let _ = fs::remove_dir_all(&self.root_dir);
        }
    }

    fn wait_ready(&self, timeout: Duration) -> Result<(), EphemeralClusterError> {
        let deadline = Instant::now() + timeout;
        loop {
            let status = self
                .pg_cmd("pg_isready")
                .arg("-h")
                .arg(&self.socket_dir)
                .arg("-U")
                .arg(&self.superuser)
                .arg("-q")
                .status()
                .map_err(|source| EphemeralClusterError::Io {
                    context: "pg_isready",
                    source,
                })?;
            if status.success() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(EphemeralClusterError::ReadyTimeout(self.socket_dir.clone()));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn pg_cmd(&self, tool: &str) -> Command {
        pg_command(self.pg_bin_dir.as_deref(), tool)
    }
}

impl Drop for EphemeralCluster {
    fn drop(&mut self) {
        self.stop();
    }
}

impl ClonedDatabase {
    /// Name of the cloned database.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.database_name
    }

    /// Connection URL for the cloned database.
    #[must_use]
    pub fn database_url(&self) -> String {
        format!(
            "postgres://{}@localhost/{}?host={}",
            self.superuser,
            self.database_name,
            self.socket_dir.display()
        )
    }

    /// Terminate active sessions and drop the cloned database immediately.
    pub fn drop_now(&mut self) -> Result<(), EphemeralClusterError> {
        if self.dropped {
            return Ok(());
        }
        self.dropped = true;
        let sql = format!(
            "DROP DATABASE IF EXISTS \"{db}\" WITH (FORCE)",
            db = self.database_name
        );
        run_checked(
            pg_command(self.pg_bin_dir.as_deref(), "psql")
                .arg("-h")
                .arg(&self.socket_dir)
                .arg("-U")
                .arg(&self.superuser)
                .arg("-d")
                .arg("postgres")
                .arg("-X")
                .arg("-q")
                .arg("-v")
                .arg("ON_ERROR_STOP=1")
                .arg("-c")
                .arg(sql),
            "drop cloned database",
        )?;
        Ok(())
    }
}

impl Drop for ClonedDatabase {
    fn drop(&mut self) {
        let _ = self.drop_now();
    }
}

/// Validate a conservative unquoted PostgreSQL identifier (`[a-z_][a-z0-9_]*`, max 63 bytes).
pub fn validate_identifier(name: &str) -> Result<(), EphemeralClusterError> {
    let bytes = name.as_bytes();
    let valid = !bytes.is_empty()
        && bytes.len() <= 63
        && (bytes[0].is_ascii_lowercase() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_');
    if valid {
        Ok(())
    } else {
        Err(EphemeralClusterError::InvalidIdentifier(name.to_owned()))
    }
}

/// Render disposable-only `postgresql.conf` overrides.
#[must_use]
pub fn render_ephemeral_conf(socket_dir: &Path, config: &EphemeralClusterConfig) -> String {
    let escaped_socket = socket_dir.display().to_string().replace('\'', "''");
    format!(
        "# harbor-db ephemeral test cluster (NON-PRODUCTION ONLY)\n\
         listen_addresses = ''\n\
         unix_socket_directories = '{escaped_socket}'\n\
         fsync = off\n\
         synchronous_commit = off\n\
         full_page_writes = off\n\
         max_connections = {}\n\
         shared_buffers = '{}'\n\
         work_mem = '{}'\n\
         max_locks_per_transaction = {}\n",
        config.max_connections,
        config.shared_buffers.replace('\'', "''"),
        config.work_mem.replace('\'', "''"),
        config.max_locks_per_transaction,
    )
}

/// Return available bytes on the filesystem hosting `path` via `statvfs`.
#[must_use]
pub fn available_bytes(path: &Path) -> Option<u64> {
    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `c_path` is NUL-terminated and `stats` points to valid writable storage.
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), stats.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    // SAFETY: `statvfs` returned 0 and initialized `stats`.
    let stats = unsafe { stats.assume_init() };
    #[allow(clippy::unnecessary_cast)]
    Some((stats.f_bavail as u64).saturating_mul(stats.f_frsize as u64))
}

/// Choose `/dev/shm` when available space is at least `min_free_bytes`, else `fallback`.
#[must_use]
pub fn select_ephemeral_parent(min_free_bytes: u64, fallback: PathBuf) -> PathBuf {
    let shm = Path::new(DEV_SHM_PATH);
    if shm.is_dir() && available_bytes(shm).is_some_and(|free| free >= min_free_bytes) {
        shm.to_path_buf()
    } else {
        fallback
    }
}

fn resolve_cluster_root(
    config: &EphemeralClusterConfig,
) -> Result<(PathBuf, bool), EphemeralClusterError> {
    let seq = INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
    let unique = format!("hdb-pg-{}-{seq}", std::process::id());
    let (parent, owns) = match &config.base_dir {
        Some(dir) => (dir.clone(), true),
        None => (
            select_ephemeral_parent(config.tmpfs_min_free_bytes, std::env::temp_dir()),
            true,
        ),
    };
    let root = parent.join(unique);
    fs::create_dir_all(&root).map_err(|source| EphemeralClusterError::Io {
        context: "create ephemeral cluster root",
        source,
    })?;
    Ok((root, owns))
}

fn pg_command(pg_bin_dir: Option<&Path>, tool: &str) -> Command {
    match pg_bin_dir {
        Some(dir) => Command::new(dir.join(tool)),
        None => Command::new(tool),
    }
}

fn run_checked(cmd: &mut Command, label: &str) -> Result<Output, EphemeralClusterError> {
    let output = cmd.output().map_err(|source| EphemeralClusterError::Io {
        context: "spawn PostgreSQL tool",
        source,
    })?;
    if output.status.success() {
        Ok(output)
    } else {
        Err(EphemeralClusterError::CommandFailed {
            command: label.to_owned(),
            status: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn identifier_validation_accepts_safe_names_and_rejects_injection() {
        assert!(validate_identifier("test_template_1").is_ok());
        assert!(validate_identifier("_private").is_ok());
        assert!(validate_identifier("").is_err());
        assert!(validate_identifier("UpperCase").is_err());
        assert!(validate_identifier("bad-hyphen").is_err());
        assert!(validate_identifier("db\"; DROP DATABASE postgres; --").is_err());
        assert!(validate_identifier(&"a".repeat(64)).is_err());
    }

    #[test]
    fn ephemeral_conf_sets_disposable_tuning_and_escapes_socket_path() {
        let cfg = EphemeralClusterConfig {
            max_connections: 450,
            shared_buffers: "512MB".to_owned(),
            work_mem: "64MB".to_owned(),
            max_locks_per_transaction: 256,
            ..Default::default()
        };
        let conf = render_ephemeral_conf(Path::new("/tmp/o'brien/sock"), &cfg);
        assert!(conf.contains("listen_addresses = ''"));
        assert!(conf.contains("unix_socket_directories = '/tmp/o''brien/sock'"));
        assert!(conf.contains("fsync = off"));
        assert!(conf.contains("synchronous_commit = off"));
        assert!(conf.contains("full_page_writes = off"));
        assert!(conf.contains("max_connections = 450"));
        assert!(conf.contains("shared_buffers = '512MB'"));
        assert!(conf.contains("work_mem = '64MB'"));
        assert!(conf.contains("max_locks_per_transaction = 256"));
    }

    #[test]
    fn select_ephemeral_parent_falls_back_when_threshold_exceeds_shm() {
        let fallback = PathBuf::from("/tmp/fallback");
        assert_eq!(
            select_ephemeral_parent(u64::MAX, fallback.clone()),
            fallback
        );
    }

    #[test]
    fn live_ephemeral_cluster_template_clone_and_leak_check() {
        let pg_bin_dir = std::env::var_os("HARBOR_DB_TEST_POSTGRES")
            .map(|p| PathBuf::from(p).join("bin"))
            .filter(|p| p.join("initdb").is_file());
        if pg_bin_dir.is_none()
            && Command::new("initdb")
                .arg("--version")
                .output()
                .map(|o| !o.status.success())
                .unwrap_or(true)
        {
            return;
        }

        let mut cluster = EphemeralCluster::start(EphemeralClusterConfig {
            pg_bin_dir,
            max_connections: 200,
            ..Default::default()
        })
        .expect("start ephemeral cluster");

        let max_conn = cluster
            .query_lines("postgres", "SHOW max_connections;")
            .expect("show max_connections");
        assert_eq!(max_conn, vec!["200"]);

        let fsync = cluster
            .query_lines("postgres", "SHOW fsync;")
            .expect("show fsync");
        assert_eq!(fsync, vec!["off"]);

        cluster
            .create_database("tpl_seeded")
            .expect("create template");
        cluster
            .exec_sql(
                "tpl_seeded",
                "CREATE TABLE items (id integer PRIMARY KEY, label text NOT NULL); \
                 INSERT INTO items VALUES (1, 'alpha'), (2, 'beta');",
            )
            .expect("seed template");
        cluster.seal_template("tpl_seeded").expect("seal template");

        {
            let clone_a = cluster
                .clone_from_template("tpl_seeded", "clone_case")
                .expect("clone a");
            let clone_b = cluster
                .clone_from_template("tpl_seeded", "clone_case")
                .expect("clone b");
            assert_ne!(clone_a.name(), clone_b.name());
            assert!(clone_a.database_url().contains(clone_a.name()));

            cluster
                .exec_sql(clone_a.name(), "INSERT INTO items VALUES (3, 'only_a');")
                .expect("mutate clone a");
            let rows_a: BTreeSet<String> = cluster
                .query_lines(clone_a.name(), "SELECT label FROM items;")
                .expect("read clone a")
                .into_iter()
                .collect();
            let rows_b: BTreeSet<String> = cluster
                .query_lines(clone_b.name(), "SELECT label FROM items;")
                .expect("read clone b")
                .into_iter()
                .collect();
            assert_eq!(
                rows_a,
                BTreeSet::from(["alpha".to_owned(), "beta".to_owned(), "only_a".to_owned()])
            );
            assert_eq!(
                rows_b,
                BTreeSet::from(["alpha".to_owned(), "beta".to_owned()])
            );
            assert!(cluster.assert_no_leaked_clones("clone_case").is_err());
        }

        cluster
            .assert_no_leaked_clones("clone_case")
            .expect("all clones cleaned up on drop");
        cluster.stop();
    }
}
