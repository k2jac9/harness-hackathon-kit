use crate::{
    artifact_staging,
    execution_registry::{ExecutionRecord, ExecutionRegistry},
    podman_runsc,
};
use sha2::{Digest, Sha256};
use std::{
    io::Read,
    os::unix::process::CommandExt,
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

fn kill_process_group(pid: u32) {
    unsafe {
        libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
    }
}

const MANAGED_LABEL: &str = "io.harness-arena.managed";
const EXECUTION_LABEL: &str = "io.harness-arena.execution-sha256";
const MAX_INSPECT_OUTPUT: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq)]
struct ContainerIdentity {
    id: String,
    managed: String,
    execution_digest: String,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    pub reconciled: usize,
    pub already_absent: usize,
    pub unresolved: Vec<String>,
}

trait ContainerAdmin {
    fn exists(&self, locator: &str) -> Result<bool, String>;
    fn inspect(&self, name: &str) -> Result<ContainerIdentity, String>;
    fn force_remove(&self, immutable_id: &str) -> Result<(), String>;
}

struct PodmanCli {
    executable: String,
    timeout: Duration,
}

impl PodmanCli {
    fn run(&self, args: &[&str]) -> Result<i32, String> {
        let mut command = Command::new(&self.executable);
        podman_runsc::sanitize_podman_command(&mut command);
        command.process_group(0);
        let mut child = command
            .arg("--remote=false")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| format!("cannot start Podman recovery command: {error}"))?;
        let started = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    kill_process_group(child.id());
                    return Ok(status.code().unwrap_or(128));
                },
                Ok(None) if started.elapsed() < self.timeout => {
                    thread::sleep(Duration::from_millis(10));
                }
                Ok(None) => {
                    kill_process_group(child.id());
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("Podman recovery command exceeded its deadline".into());
                }
                Err(error) => {
                    kill_process_group(child.id());
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("cannot supervise Podman recovery command: {error}"));
                }
            }
        }
    }

    fn run_capture(&self, args: &[&str]) -> Result<(i32, Vec<u8>), String> {
        let mut command = Command::new(&self.executable);
        podman_runsc::sanitize_podman_command(&mut command);
        command.process_group(0);
        let mut child = command
            .arg("--remote=false")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| format!("cannot start Podman inspect: {error}"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "Podman inspect stdout is unavailable".to_string())?;
        let reader = thread::spawn(move || {
            let mut limited = stdout.take((MAX_INSPECT_OUTPUT + 1) as u64);
            let mut bytes = Vec::new();
            limited.read_to_end(&mut bytes).map(|_| bytes)
        });
        let started = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    kill_process_group(child.id());
                    break status;
                },
                Ok(None) if started.elapsed() < self.timeout => {
                    thread::sleep(Duration::from_millis(10));
                }
                Ok(None) => {
                    kill_process_group(child.id());
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return Err("Podman inspect exceeded its deadline".into());
                }
                Err(error) => {
                    kill_process_group(child.id());
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return Err(format!("cannot supervise Podman inspect: {error}"));
                }
            }
        };
        let bytes = reader
            .join()
            .map_err(|_| "Podman inspect output reader panicked".to_string())?
            .map_err(|error| format!("cannot read Podman inspect output: {error}"))?;
        if bytes.len() > MAX_INSPECT_OUTPUT {
            return Err("Podman inspect output exceeded its fixed bound".into());
        }
        Ok((status.code().unwrap_or(128), bytes))
    }
}

impl ContainerAdmin for PodmanCli {
    fn exists(&self, locator: &str) -> Result<bool, String> {
        match self.run(&["container", "exists", locator])? {
            0 => Ok(true),
            1 => Ok(false),
            code => Err(format!(
                "Podman container-exists returned unexpected status {code}"
            )),
        }
    }

    fn inspect(&self, name: &str) -> Result<ContainerIdentity, String> {
        let template = format!(
            "{{{{.Id}}}}|{{{{index .Config.Labels \"{MANAGED_LABEL}\"}}}}|{{{{index .Config.Labels \"{EXECUTION_LABEL}\"}}}}"
        );
        let (code, output) = self.run_capture(&["inspect", "--format", &template, name])?;
        if code != 0 {
            return Err(format!("Podman inspect returned status {code}"));
        }
        let output = String::from_utf8(output)
            .map_err(|_| "Podman inspect returned non-UTF-8 identity data".to_string())?;
        let mut fields = output.trim().split('|');
        let identity = ContainerIdentity {
            id: fields.next().unwrap_or_default().to_string(),
            managed: fields.next().unwrap_or_default().to_string(),
            execution_digest: fields.next().unwrap_or_default().to_string(),
        };
        if fields.next().is_some() {
            return Err("Podman inspect returned malformed identity data".into());
        }
        Ok(identity)
    }

    fn force_remove(&self, immutable_id: &str) -> Result<(), String> {
        let code = self.run(&["rm", "--force", immutable_id])?;
        if code == 0 {
            Ok(())
        } else {
            Err(format!("Podman force-remove returned status {code}"))
        }
    }
}

fn expected_execution_digest(execution_id: &str) -> String {
    Sha256::digest(execution_id.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn valid_immutable_id(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn owner_process_is_alive(record: &ExecutionRecord) -> bool {
    // PID 0 and legacy rows without process-start identity are ambiguous.
    // Fail closed whenever a process with that PID could still be the owner.
    let pid = record.owner_pid;
    if pid == 0 {
        return true;
    }

    let stat = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    let Some(close) = stat.rfind(')') else {
        return true;
    };
    let fields: Vec<_> = stat[close + 1..].split_whitespace().collect();
    let Some(state) = fields.first() else {
        return true;
    };
    if *state == "Z" || *state == "X" {
        return false;
    }
    let current_start = fields.get(19).and_then(|value| value.parse::<u64>().ok());
    let (Some(expected_start), Some(expected_boot)) = (
        record.owner_start_time_ticks,
        record.owner_boot_id.as_deref(),
    ) else {
        return true;
    };
    let current_boot = match std::fs::read_to_string("/proc/sys/kernel/random/boot_id") {
        Ok(value) => value.trim().to_owned(),
        Err(_) => return true,
    };
    if current_boot != expected_boot {
        return false;
    }
    match current_start {
        Some(start) => start == expected_start,
        None => true,
    }
}

fn reconcile_record(
    admin: &impl ContainerAdmin,
    registry: &ExecutionRegistry,
    record: &ExecutionRecord,
    staging_root: Option<&Path>,
) -> Result<bool, String> {
    // Do not sweep a live worker. Recovery is intended for orphaned records
    // after the owning runner process has exited.
    if owner_process_is_alive(record) {
        return Err(format!(
            "runner process {} is alive or its owner PID is unknown; recovery is only safe after ownership is verified",
            record.owner_pid
        ));
    }
    // Revalidate persisted identifiers before invoking any container command.
    ExecutionRegistry::validate_identity(&record.execution_id, &record.container_name)?;
    let existed = admin.exists(&record.container_name)?;
    if existed {
        let identity = admin.inspect(&record.container_name)?;
        if !valid_immutable_id(&identity.id) {
            return Err("Podman returned an invalid immutable container ID".into());
        }
        if identity.managed != "true"
            || identity.execution_digest != expected_execution_digest(&record.execution_id)
        {
            return Err(
                "container ownership labels do not match this execution; refusing removal".into(),
            );
        }

        // Remove by immutable container ID, not by the reusable name. This
        // narrows the name-replacement race between inspect and rm.
        admin.force_remove(&identity.id)?;
        if admin.exists(&identity.id)? {
            return Err("container still exists after force-removal".into());
        }
    }

    // Artifact cleanup precedes terminalization. If cleanup fails, the record
    // remains unresolved and a later recovery pass can retry this cleanup.
    if let Some(root) = staging_root {
        artifact_staging::cleanup_execution(root, &record.execution_id)
            .map_err(|error| error.to_string())?;
    }
    let reason = if existed {
        "startup recovery removed an identity-verified orphan container"
    } else {
        "startup recovery found no container for the persisted launch intent"
    };
    registry.mark_terminal(&record.execution_id, false, None, Some(reason))?;
    Ok(existed)
}

/// Reconcile only containers named by unresolved records in the local durable
/// registry. Ownership labels and execution identity are verified before removal.
pub fn recover_unresolved(
    podman_binary: &Path,
    registry: &ExecutionRegistry,
    command_timeout: Duration,
    staging_root: Option<&Path>,
) -> Result<RecoveryReport, String> {
    if !podman_binary.is_absolute() || !podman_binary.is_file() {
        return Err("Podman recovery executable must be an existing absolute file".into());
    }
    if command_timeout.is_zero() {
        return Err("Podman recovery command timeout must be positive".into());
    }
    let admin = PodmanCli {
        executable: podman_binary.to_string_lossy().into_owned(),
        timeout: command_timeout,
    };
    recover_with_admin_and_cleanup(&admin, registry, staging_root)
}

fn recover_with_admin(
    admin: &impl ContainerAdmin,
    registry: &ExecutionRegistry,
) -> Result<RecoveryReport, String> {
    recover_with_admin_and_cleanup(admin, registry, None)
}

fn recover_with_admin_and_cleanup(
    admin: &impl ContainerAdmin,
    registry: &ExecutionRegistry,
    staging_root: Option<&Path>,
) -> Result<RecoveryReport, String> {
    // flock is released by the kernel if this process crashes or is killed.
    // Never let two sweepers race container reconciliation or artifact cleanup.
    let _recovery_lock = registry.acquire_recovery_lock()?;
    let records = registry.unresolved()?;
    let mut report = RecoveryReport::default();
    for record in records {
        match reconcile_record(admin, registry, &record, staging_root) {
            Ok(true) => report.reconciled += 1,
            Ok(false) => report.already_absent += 1,
            Err(error) => report
                .unresolved
                .push(format!("{}: {error}", record.execution_id)),
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_registry::ExecutionState;
    use std::{
        collections::HashMap,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Mutex,
        },
    };

    #[derive(Default)]
    struct FakeAdmin {
        existing: Mutex<HashMap<String, ContainerIdentity>>,
        removed: Mutex<Vec<String>>,
    }

    impl ContainerAdmin for FakeAdmin {
        fn exists(&self, locator: &str) -> Result<bool, String> {
            let existing = self.existing.lock().unwrap();
            Ok(existing.contains_key(locator)
                || existing.values().any(|identity| identity.id == locator))
        }

        fn inspect(&self, name: &str) -> Result<ContainerIdentity, String> {
            self.existing
                .lock()
                .unwrap()
                .get(name)
                .cloned()
                .ok_or_else(|| "container disappeared before inspect".to_string())
        }

        fn force_remove(&self, immutable_id: &str) -> Result<(), String> {
            let mut existing = self.existing.lock().unwrap();
            let name = existing
                .iter()
                .find_map(|(name, identity)| (identity.id == immutable_id).then(|| name.clone()))
                .ok_or_else(|| "immutable ID not found".to_string())?;
            existing.remove(&name);
            self.removed.lock().unwrap().push(immutable_id.to_string());
            Ok(())
        }
    }

    static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

    fn registry() -> ExecutionRegistry {
        let path = std::env::temp_dir().join(format!(
            "harness-recovery-{}-{}.sqlite",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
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

    fn identity(execution_id: &str, suffix: char) -> ContainerIdentity {
        ContainerIdentity {
            id: suffix.to_string().repeat(64),
            managed: "true".into(),
            execution_digest: expected_execution_digest(execution_id),
        }
    }

    #[test]
    fn removes_only_registered_containers_with_matching_ownership_labels() {
        let registry = registry();
        let container_a = container_name("a");
        registry
            .register_launch_for_pid("a", &container_a, u32::MAX)
            .unwrap();
        registry.mark_running("a").unwrap();
        let container_b = container_name("b");
        registry
            .register_launch_for_pid("b", &container_b, u32::MAX)
            .unwrap();

        let admin = FakeAdmin::default();
        admin
            .existing
            .lock()
            .unwrap()
            .insert(container_a.clone(), identity("a", 'a'));
        admin.existing.lock().unwrap().insert(
            "unowned-container".into(),
            ContainerIdentity {
                id: "f".repeat(64),
                managed: "false".into(),
                execution_digest: "0".repeat(64),
            },
        );

        let report = recover_with_admin(&admin, &registry).unwrap();
        assert_eq!(report.reconciled, 1);
        assert_eq!(report.already_absent, 1);
        assert!(report.unresolved.is_empty());
        assert_eq!(admin.removed.lock().unwrap().as_slice(), &["a".repeat(64)]);
        assert!(admin
            .existing
            .lock()
            .unwrap()
            .contains_key("unowned-container"));
        assert!(registry.unresolved().unwrap().is_empty());
        assert_eq!(
            registry.get("a").unwrap().unwrap().state,
            ExecutionState::Failed
        );
    }

    #[test]
    fn recovery_skips_legacy_records_with_unknown_owner_pid() {
        let path = std::env::temp_dir().join(format!(
            "harness-recovery-unknown-owner-{}-{}.sqlite",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let registry = ExecutionRegistry::open(&path).unwrap();
        let name = container_name("unknown-owner");
        registry
            .register_launch_for_pid("unknown-owner", &name, u32::MAX)
            .unwrap();
        // Simulate a record upgraded from a schema that did not store an owner.
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute(
                "UPDATE executions SET owner_pid = 0 WHERE execution_id = ?1",
                rusqlite::params!["unknown-owner"],
            )
            .unwrap();
        let admin = FakeAdmin::default();
        admin
            .existing
            .lock()
            .unwrap()
            .insert(name.clone(), identity("unknown-owner", 'e'));

        let report = recover_with_admin(&admin, &registry).unwrap();
        assert_eq!(report.unresolved.len(), 1);
        assert!(report.unresolved[0].contains("unknown"));
        assert!(admin.removed.lock().unwrap().is_empty());
        assert_eq!(registry.unresolved().unwrap().len(), 1);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn process_start_identity_detects_pid_reuse() {
        let registry = registry();
        let name = container_name("pid-reuse");
        let mut record = registry.register_launch("pid-reuse", &name).unwrap();
        assert!(owner_process_is_alive(&record));
        record.owner_start_time_ticks = record
            .owner_start_time_ticks
            .map(|ticks| ticks.saturating_add(1));
        assert!(!owner_process_is_alive(&record));
    }

    #[test]
    fn recovery_skips_execution_owned_by_a_live_runner_process() {
        let registry = registry();
        let name = container_name("live-runner");
        registry.register_launch("live-runner", &name).unwrap();
        let admin = FakeAdmin::default();
        admin
            .existing
            .lock()
            .unwrap()
            .insert(name, identity("live-runner", 'd'));

        let report = recover_with_admin(&admin, &registry).unwrap();
        assert_eq!(report.unresolved.len(), 1);
        assert!(report.unresolved[0].contains("alive or its owner PID is unknown"));
        assert!(admin.removed.lock().unwrap().is_empty());
        assert_eq!(registry.unresolved().unwrap().len(), 1);
    }

    #[test]
    fn refuses_to_remove_container_with_mismatched_execution_label() {
        let registry = registry();
        let name = container_name("mismatch");
        registry
            .register_launch_for_pid("mismatch", &name, u32::MAX)
            .unwrap();
        let admin = FakeAdmin::default();
        admin
            .existing
            .lock()
            .unwrap()
            .insert(name, identity("another-execution", 'b'));

        let report = recover_with_admin(&admin, &registry).unwrap();
        assert_eq!(report.unresolved.len(), 1);
        assert!(admin.removed.lock().unwrap().is_empty());
        assert_eq!(registry.unresolved().unwrap().len(), 1);
    }

    #[test]
    fn recovery_cleans_staged_artifacts_before_terminalizing() {
        let registry = registry();
        let name = container_name("with-artifacts");
        registry
            .register_launch_for_pid("with-artifacts", &name, u32::MAX)
            .unwrap();
        let staging = std::env::temp_dir().join(format!(
            "harness-recovery-artifacts-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let execution_dir = staging.join(expected_execution_digest("with-artifacts"));
        std::fs::create_dir_all(&execution_dir).unwrap();
        std::fs::write(execution_dir.join("input.blob"), b"staged").unwrap();

        let report =
            recover_with_admin_and_cleanup(&FakeAdmin::default(), &registry, Some(&staging))
                .unwrap();
        assert_eq!(report.already_absent, 1);
        assert!(report.unresolved.is_empty());
        assert!(!execution_dir.exists());
        assert!(registry.unresolved().unwrap().is_empty());
        std::fs::remove_dir_all(staging).unwrap();
    }

    #[test]
    fn recovery_keeps_record_unresolved_when_artifact_cleanup_fails() {
        let registry = registry();
        let name = container_name("cleanup-retry");
        registry
            .register_launch_for_pid("cleanup-retry", &name, u32::MAX)
            .unwrap();
        let staging = std::env::temp_dir().join(format!(
            "harness-recovery-invalid-root-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&staging).unwrap();
        let execution_dir = staging.join(expected_execution_digest("cleanup-retry"));
        // A regular file at the expected directory path must fail cleanup.
        std::fs::write(&execution_dir, b"not a directory").unwrap();

        let first =
            recover_with_admin_and_cleanup(&FakeAdmin::default(), &registry, Some(&staging))
                .unwrap();
        assert_eq!(first.unresolved.len(), 1);
        assert_eq!(registry.unresolved().unwrap().len(), 1);

        std::fs::remove_file(&execution_dir).unwrap();
        std::fs::create_dir_all(&execution_dir).unwrap();
        std::fs::write(execution_dir.join("input.blob"), b"staged").unwrap();
        let second =
            recover_with_admin_and_cleanup(&FakeAdmin::default(), &registry, Some(&staging))
                .unwrap();
        assert_eq!(second.already_absent, 1);
        assert!(second.unresolved.is_empty());
        assert!(!execution_dir.exists());
        std::fs::remove_dir_all(staging).unwrap();
    }

    #[test]
    fn leaves_record_unresolved_when_container_remains() {
        struct StubbornAdmin {
            name: String,
            identity: ContainerIdentity,
        }
        impl ContainerAdmin for StubbornAdmin {
            fn exists(&self, locator: &str) -> Result<bool, String> {
                Ok(locator == self.name || locator == self.identity.id)
            }
            fn inspect(&self, _: &str) -> Result<ContainerIdentity, String> {
                Ok(self.identity.clone())
            }
            fn force_remove(&self, _: &str) -> Result<(), String> {
                Ok(())
            }
        }

        let registry = registry();
        let name = container_name("stuck");
        registry
            .register_launch_for_pid("stuck", &name, u32::MAX)
            .unwrap();
        let admin = StubbornAdmin {
            name,
            identity: identity("stuck", 'c'),
        };
        let report = recover_with_admin(&admin, &registry).unwrap();
        assert_eq!(report.unresolved.len(), 1);
        assert_eq!(registry.unresolved().unwrap().len(), 1);
    }
}
