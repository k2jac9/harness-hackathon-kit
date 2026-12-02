use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    os::fd::AsRawFd,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub(crate) struct RecoveryLock {
    _file: File,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionRecord {
    pub execution_id: String,
    pub container_name: String,
    pub state: ExecutionState,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub exit_code: Option<i32>,
    pub failure_reason: Option<String>,
    pub owner_pid: u32,
    pub owner_start_time_ticks: Option<u64>,
    pub owner_boot_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionState {
    Prepared,
    Running,
    Terminating,
    Succeeded,
    Failed,
}

impl ExecutionState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Prepared => "prepared",
            Self::Running => "running",
            Self::Terminating => "terminating",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
        }
    }

    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "prepared" => Ok(Self::Prepared),
            "running" => Ok(Self::Running),
            "terminating" => Ok(Self::Terminating),
            "succeeded" => Ok(Self::Succeeded),
            "failed" => Ok(Self::Failed),
            _ => Err(format!("unknown persisted execution state: {value}")),
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed)
    }
}

/// Durable local execution journal. SQLite WAL is suitable for one host and
/// must not be shared between Cloud Run instances or other multi-host workers.
pub struct ExecutionRegistry {
    path: PathBuf,
}

impl ExecutionRegistry {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref().to_path_buf();
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("{}: {error}", parent.display()))?;
        let parent_metadata = std::fs::symlink_metadata(parent)
            .map_err(|error| format!("inspect execution registry directory: {error}"))?;
        if parent_metadata.file_type().is_symlink() || !parent_metadata.is_dir() {
            return Err("execution registry parent must be a real directory, not a symlink".into());
        }
        let canonical_parent = parent
            .canonicalize()
            .map_err(|error| format!("resolve execution registry directory: {error}"))?;
        let canonical_parent_metadata = std::fs::metadata(&canonical_parent)
            .map_err(|error| format!("inspect canonical registry directory: {error}"))?;
        let directory_mode = canonical_parent_metadata.mode();
        // A sticky shared directory (for example /tmp) is safe for per-user
        // mode-0600 files; a non-sticky group/world-writable parent is not.
        if directory_mode & 0o022 != 0 && directory_mode & 0o1000 == 0 {
            return Err(
                "execution registry parent must not be shared-writable without the sticky bit"
                    .into(),
            );
        }
        let file_name = path
            .file_name()
            .ok_or_else(|| "execution registry path must name a file".to_string())?;
        let path = canonical_parent.join(file_name);

        let mut database_options = OpenOptions::new();
        database_options
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW);
        let database_file = database_options.open(&path).map_err(|error| {
            format!(
                "open private execution registry {}: {error}",
                path.display()
            )
        })?;
        let database_metadata = database_file
            .metadata()
            .map_err(|error| format!("inspect execution registry: {error}"))?;
        if !database_metadata.is_file() || database_metadata.uid() != unsafe { libc::geteuid() } {
            return Err(
                "execution registry must be a regular file owned by the runner user".into(),
            );
        }
        database_file
            .set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|error| format!("secure execution registry permissions: {error}"))?;
        drop(database_file);

        let registry = Self { path };
        let connection = registry.connect()?;
        connection
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS executions (
                    execution_id TEXT PRIMARY KEY,
                    container_name TEXT NOT NULL UNIQUE,
                    state TEXT NOT NULL CHECK (state IN (
                        'prepared', 'running', 'terminating', 'succeeded', 'failed'
                    )),
                    created_at_ms INTEGER NOT NULL,
                    updated_at_ms INTEGER NOT NULL,
                    exit_code INTEGER,
                    failure_reason TEXT,
                    owner_pid INTEGER NOT NULL DEFAULT 0,
                    owner_start_time_ticks INTEGER,
                    owner_boot_id TEXT
                );
                CREATE INDEX IF NOT EXISTS executions_by_state
                    ON executions(state, updated_at_ms);",
            )
            .map_err(|error| format!("initialize execution registry: {error}"))?;
        for (column, definition) in [
            ("owner_pid", "INTEGER NOT NULL DEFAULT 0"),
            ("owner_start_time_ticks", "INTEGER"),
            ("owner_boot_id", "TEXT"),
        ] {
            if !Self::has_column(&connection, column)? {
                connection
                    .execute(
                        &format!("ALTER TABLE executions ADD COLUMN {column} {definition}"),
                        [],
                    )
                    .map_err(|error| format!("migrate execution registry {column}: {error}"))?;
            }
        }
        Ok(registry)
    }

    fn has_column(connection: &Connection, wanted: &str) -> Result<bool, String> {
        let mut statement = connection
            .prepare("PRAGMA table_info(executions)")
            .map_err(|error| format!("inspect execution registry schema: {error}"))?;
        let columns = statement
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(|error| format!("read execution registry schema: {error}"))?;
        for column in columns {
            if column.map_err(|error| format!("read execution registry column: {error}"))? == wanted
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn connect(&self) -> Result<Connection, String> {
        let connection = Connection::open(&self.path)
            .map_err(|error| format!("{}: {error}", self.path.display()))?;
        connection
            .busy_timeout(Duration::from_secs(10))
            .map_err(|error| format!("configure execution registry busy timeout: {error}"))?;
        connection
            .pragma_update(None, "journal_mode", "WAL")
            .map_err(|error| format!("enable execution registry WAL: {error}"))?;
        connection
            .pragma_update(None, "synchronous", "FULL")
            .map_err(|error| format!("configure execution registry durability: {error}"))?;
        Ok(connection)
    }

    fn now_ms() -> Result<i64, String> {
        let elapsed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| format!("system clock precedes Unix epoch: {error}"))?;
        i64::try_from(elapsed.as_millis())
            .map_err(|_| "execution registry clock overflow".to_string())
    }

    pub(crate) fn validate_identity(
        execution_id: &str,
        container_name: &str,
    ) -> Result<(), String> {
        if execution_id.trim().is_empty() || execution_id.len() > 256 {
            return Err("execution ID must be non-empty and at most 256 bytes".into());
        }
        let valid_name = container_name
            .strip_prefix("harness-")
            .is_some_and(|suffix| {
                suffix.len() == 24
                    && suffix
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            });
        if !valid_name {
            return Err("container name is not a canonical Harness Arena name".into());
        }
        let expected = Self::container_name_for(execution_id)?;
        if container_name != expected {
            return Err("container name does not match the execution ID".into());
        }
        Ok(())
    }

    pub fn container_name_for(execution_id: &str) -> Result<String, String> {
        if execution_id.trim().is_empty() || execution_id.len() > 256 {
            return Err("execution ID must be non-empty and at most 256 bytes".into());
        }
        let digest = Sha256::digest(execution_id.as_bytes());
        Ok(format!(
            "harness-{}",
            digest[..12]
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        ))
    }

    fn decode(row: &rusqlite::Row<'_>) -> rusqlite::Result<ExecutionRecord> {
        let state: String = row.get(2)?;
        let state = ExecutionState::parse(&state).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                2,
                rusqlite::types::Type::Text,
                Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, error)),
            )
        })?;
        Ok(ExecutionRecord {
            execution_id: row.get(0)?,
            container_name: row.get(1)?,
            state,
            created_at_ms: row.get(3)?,
            updated_at_ms: row.get(4)?,
            exit_code: row.get(5)?,
            failure_reason: row.get(6)?,
            owner_pid: u32::try_from(row.get::<_, i64>(7)?).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    7,
                    rusqlite::types::Type::Integer,
                    Box::new(error),
                )
            })?,
            owner_start_time_ticks: row
                .get::<_, Option<i64>>(8)?
                .map(u64::try_from)
                .transpose()
                .map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        8,
                        rusqlite::types::Type::Integer,
                        Box::new(error),
                    )
                })?,
            owner_boot_id: row.get(9)?,
        })
    }

    pub fn register_launch(
        &self,
        execution_id: &str,
        container_name: &str,
    ) -> Result<ExecutionRecord, String> {
        self.register_launch_for_pid(execution_id, container_name, std::process::id())
    }

    /// Register a launch with an explicit owner PID. The alternate form is
    /// primarily useful for replay and deterministic recovery tests.
    pub fn register_launch_for_pid(
        &self,
        execution_id: &str,
        container_name: &str,
        owner_pid: u32,
    ) -> Result<ExecutionRecord, String> {
        Self::validate_identity(execution_id, container_name)?;
        if owner_pid == 0 {
            return Err("execution owner PID must be positive".into());
        }
        let (owner_start_time_ticks, owner_boot_id) = process_identity(owner_pid);
        let now = Self::now_ms()?;
        let connection = self.connect()?;
        connection
            .execute(
                "INSERT INTO executions (
                    execution_id, container_name, state, created_at_ms,
                    updated_at_ms, owner_pid, owner_start_time_ticks, owner_boot_id
                 ) VALUES (?1, ?2, 'prepared', ?3, ?3, ?4, ?5, ?6)",
                params![
                    execution_id,
                    container_name,
                    now,
                    owner_pid,
                    owner_start_time_ticks.and_then(|value| i64::try_from(value).ok()),
                    owner_boot_id
                ],
            )
            .map_err(|error| format!("persist execution launch intent: {error}"))?;
        self.get(execution_id)?
            .ok_or_else(|| "execution record disappeared after insert".into())
    }

    pub fn mark_running(&self, execution_id: &str) -> Result<(), String> {
        self.transition(
            execution_id,
            "UPDATE executions SET state = 'running', updated_at_ms = ?1
             WHERE execution_id = ?2 AND state = 'prepared'",
            "prepared",
        )
    }

    pub fn mark_terminating(&self, execution_id: &str) -> Result<(), String> {
        self.transition(
            execution_id,
            "UPDATE executions SET state = 'terminating', updated_at_ms = ?1
             WHERE execution_id = ?2 AND state IN ('prepared', 'running')",
            "prepared or running",
        )
    }

    fn transition(&self, execution_id: &str, sql: &str, expected: &str) -> Result<(), String> {
        let connection = self.connect()?;
        let changed = connection
            .execute(sql, params![Self::now_ms()?, execution_id])
            .map_err(|error| format!("transition execution state: {error}"))?;
        if changed != 1 {
            return Err(format!(
                "execution {execution_id} was not in the required {expected} state"
            ));
        }
        Ok(())
    }

    pub fn mark_terminal(
        &self,
        execution_id: &str,
        succeeded: bool,
        exit_code: Option<i32>,
        failure_reason: Option<&str>,
    ) -> Result<(), String> {
        if succeeded && (exit_code != Some(0) || failure_reason.is_some()) {
            return Err("successful execution requires exit code 0 and no failure reason".into());
        }
        if !succeeded && failure_reason.is_none_or(|reason| reason.trim().is_empty()) {
            return Err("failed execution requires a non-empty failure reason".into());
        }
        if failure_reason.is_some_and(|reason| reason.len() > 4096) {
            return Err("execution failure reason exceeds 4096 bytes".into());
        }
        let state = if succeeded { "succeeded" } else { "failed" };
        let connection = self.connect()?;
        let changed = connection
            .execute(
                "UPDATE executions
                 SET state = ?1, updated_at_ms = ?2, exit_code = ?3, failure_reason = ?4
                 WHERE execution_id = ?5 AND state IN ('prepared', 'running', 'terminating')",
                params![
                    state,
                    Self::now_ms()?,
                    exit_code,
                    failure_reason,
                    execution_id
                ],
            )
            .map_err(|error| format!("finalize execution record: {error}"))?;
        if changed != 1 {
            return Err(format!(
                "execution {execution_id} is missing or already terminal"
            ));
        }
        Ok(())
    }

    /// Acquire an OS advisory lock so only one recovery sweep can reconcile the
    /// local registry at a time. The kernel releases this lock if the process dies.
    pub(crate) fn acquire_recovery_lock(&self) -> Result<RecoveryLock, String> {
        let mut lock_name = self.path.as_os_str().to_os_string();
        lock_name.push(".recovery.lock");
        let lock_path = PathBuf::from(lock_name);
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true);
        options
            .mode(0o600)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW);
        let file = options
            .open(&lock_path)
            .map_err(|error| format!("open recovery lock {}: {error}", lock_path.display()))?;
        let metadata = file
            .metadata()
            .map_err(|error| format!("inspect recovery lock: {error}"))?;
        if !metadata.is_file()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o077 != 0
        {
            return Err(
                "recovery lock must be a private regular file owned by the current user".into(),
            );
        }
        let locked = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if locked != 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::WouldBlock {
                return Err("another recovery sweep already holds the registry lock".into());
            }
            return Err(format!("acquire recovery lock: {error}"));
        }
        Ok(RecoveryLock { _file: file })
    }

    pub fn get(&self, execution_id: &str) -> Result<Option<ExecutionRecord>, String> {
        let connection = self.connect()?;
        connection
            .query_row(
                "SELECT execution_id, container_name, state, created_at_ms,
                        updated_at_ms, exit_code, failure_reason, owner_pid,
                        owner_start_time_ticks, owner_boot_id
                 FROM executions WHERE execution_id = ?1",
                params![execution_id],
                Self::decode,
            )
            .optional()
            .map_err(|error| format!("read execution record: {error}"))
    }

    /// Records in these states may have a container requiring reconciliation.
    /// The recovery worker must inspect only these registry-owned names.
    pub fn unresolved(&self) -> Result<Vec<ExecutionRecord>, String> {
        let connection = self.connect()?;
        let mut statement = connection
            .prepare(
                "SELECT execution_id, container_name, state, created_at_ms,
                        updated_at_ms, exit_code, failure_reason, owner_pid,
                        owner_start_time_ticks, owner_boot_id
                 FROM executions
                 WHERE state IN ('prepared', 'running', 'terminating')
                 ORDER BY created_at_ms ASC",
            )
            .map_err(|error| format!("prepare unresolved execution query: {error}"))?;
        let rows = statement
            .query_map([], Self::decode)
            .map_err(|error| format!("query unresolved executions: {error}"))?;
        let mut records = Vec::new();
        for row in rows {
            let record = row.map_err(|error| format!("read unresolved execution: {error}"))?;
            if record.state.is_terminal() {
                return Err("invalid terminal state in unresolved execution query".into());
            }
            records.push(record);
        }
        Ok(records)
    }
}

fn process_identity(pid: u32) -> (Option<u64>, Option<String>) {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok();
    let start_time_ticks = stat.and_then(|stat| {
        let close = stat.rfind(')')?;
        stat[close + 1..]
            .split_whitespace()
            .nth(19)?
            .parse::<u64>()
            .ok()
    });
    let boot_id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    (start_time_ticks, boot_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

    fn registry() -> ExecutionRegistry {
        let path = std::env::temp_dir().join(format!(
            "harness-execution-registry-{}-{}.sqlite",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        ExecutionRegistry::open(path).unwrap()
    }

    fn container_name(execution_id: &str) -> String {
        let digest = Sha256::digest(execution_id.as_bytes());
        format!(
            "harness-{}",
            digest[..12]
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        )
    }

    #[test]
    fn persists_launch_intent_before_execution() {
        let registry = registry();
        let record = registry
            .register_launch("exec-1", &container_name("exec-1"))
            .unwrap();
        assert_eq!(record.state, ExecutionState::Prepared);
        assert_eq!(registry.unresolved().unwrap().len(), 1);
    }

    #[test]
    fn enforces_execution_state_transitions() {
        let registry = registry();
        registry
            .register_launch("exec-2", &container_name("exec-2"))
            .unwrap();
        registry.mark_running("exec-2").unwrap();
        assert!(registry.mark_running("exec-2").is_err());
        registry.mark_terminating("exec-2").unwrap();
        registry
            .mark_terminal("exec-2", false, Some(137), Some("deadline exceeded"))
            .unwrap();
        assert!(registry.unresolved().unwrap().is_empty());
        assert_eq!(
            registry.get("exec-2").unwrap().unwrap().state,
            ExecutionState::Failed
        );
    }

    #[test]
    fn refuses_unowned_or_noncanonical_container_names() {
        let registry = registry();
        assert!(registry
            .register_launch("exec-3", "unrelated-container")
            .is_err());
        assert!(registry
            .register_launch("exec-3", "harness-../../etc/passwd")
            .is_err());
        assert!(registry
            .register_launch("exec-3", "harness-aaaaaaaaaaaaaaaaaaaaaaaa")
            .is_err());
    }

    #[test]
    fn refuses_terminal_rewrite_and_ambiguous_failure() {
        let registry = registry();
        registry
            .register_launch("exec-4", &container_name("exec-4"))
            .unwrap();
        assert!(registry.mark_terminal("exec-4", false, None, None).is_err());
        registry
            .mark_terminal("exec-4", true, Some(0), None)
            .unwrap();
        assert!(registry
            .mark_terminal("exec-4", false, Some(1), Some("late rewrite"))
            .is_err());
    }

    #[test]
    fn migrates_existing_registry_without_owner_pid_column() {
        let path = std::env::temp_dir().join(format!(
            "harness-execution-legacy-{}-{}.sqlite",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        {
            let connection = Connection::open(&path).unwrap();
            connection
                .execute_batch(
                    "CREATE TABLE executions (
                        execution_id TEXT PRIMARY KEY,
                        container_name TEXT NOT NULL UNIQUE,
                        state TEXT NOT NULL,
                        created_at_ms INTEGER NOT NULL,
                        updated_at_ms INTEGER NOT NULL,
                        exit_code INTEGER,
                        failure_reason TEXT
                    );",
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO executions (
                        execution_id, container_name, state, created_at_ms, updated_at_ms
                     ) VALUES (?1, ?2, 'running', 1, 2)",
                    params!["legacy-exec", container_name("legacy-exec")],
                )
                .unwrap();
        }

        let registry = ExecutionRegistry::open(&path).unwrap();
        let migrated = registry.get("legacy-exec").unwrap().unwrap();
        assert_eq!(migrated.state, ExecutionState::Running);
        assert_eq!(migrated.owner_pid, 0);
        assert_eq!(registry.unresolved().unwrap().len(), 1);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn registry_database_is_private_and_rejects_symlink_paths() {
        let root = std::env::temp_dir().join(format!(
            "harness-registry-permissions-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&root).unwrap();
        let database = root.join("executions.sqlite");
        let registry = ExecutionRegistry::open(&database).unwrap();
        let metadata = std::fs::metadata(&database).unwrap();
        assert_eq!(metadata.mode() & 0o077, 0);
        drop(registry);

        #[cfg(unix)]
        {
            let target = root.join("real.sqlite");
            let _ = Connection::open(&target).unwrap();
            let link = root.join("linked.sqlite");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(ExecutionRegistry::open(&link).is_err());
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn registry_rejects_symlink_parent_directory() {
        let root = std::env::temp_dir().join(format!(
            "harness-registry-parent-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&root).unwrap();
        let real = root.join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = root.join("linked");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(ExecutionRegistry::open(link.join("executions.sqlite")).is_err());
        assert!(!real.join("executions.sqlite").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn recovery_lock_serializes_sweepers_and_releases_on_drop() {
        let path = std::env::temp_dir().join(format!(
            "harness-recovery-lock-{}-{}.sqlite",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let first_registry = ExecutionRegistry::open(&path).unwrap();
        let second_registry = ExecutionRegistry::open(&path).unwrap();
        let first_lock = first_registry.acquire_recovery_lock().unwrap();
        assert!(second_registry.acquire_recovery_lock().is_err());
        drop(first_lock);
        assert!(second_registry.acquire_recovery_lock().is_ok());
        let mut lock_path = path.as_os_str().to_os_string();
        lock_path.push(".recovery.lock");
        let _ = std::fs::remove_file(PathBuf::from(lock_path));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn registry_survives_reopen() {
        let path = std::env::temp_dir().join(format!(
            "harness-execution-reopen-{}-{}.sqlite",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        {
            let registry = ExecutionRegistry::open(&path).unwrap();
            registry
                .register_launch("exec-5", &container_name("exec-5"))
                .unwrap();
            registry.mark_running("exec-5").unwrap();
        }
        let reopened = ExecutionRegistry::open(path).unwrap();
        assert_eq!(
            reopened.unresolved().unwrap()[0].state,
            ExecutionState::Running
        );
    }
}
