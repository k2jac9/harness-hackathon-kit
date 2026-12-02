use crate::execution_registry::{ExecutionRecord, ExecutionRegistry};
use std::{
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    pub reconciled: usize,
    pub already_absent: usize,
    pub unresolved: Vec<String>,
}

trait ContainerAdmin {
    fn exists(&self, name: &str) -> Result<bool, String>;
    fn force_remove(&self, name: &str) -> Result<(), String>;
}

struct PodmanCli {
    executable: String,
    timeout: Duration,
}

impl PodmanCli {
    fn run(&self, args: &[&str]) -> Result<i32, String> {
        let mut child = Command::new(&self.executable)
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
                    return Ok(status.code().unwrap_or(128));
                }
                Ok(None) if started.elapsed() < self.timeout => {
                    thread::sleep(Duration::from_millis(10));
                }
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("Podman recovery command exceeded its deadline".into());
                }
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("cannot supervise Podman recovery command: {error}"));
                }
            }
        }
    }
}

impl ContainerAdmin for PodmanCli {
    fn exists(&self, name: &str) -> Result<bool, String> {
        match self.run(&["container", "exists", name])? {
            0 => Ok(true),
            1 => Ok(false),
            code => Err(format!(
                "Podman container-exists returned unexpected status {code}"
            )),
        }
    }

    fn force_remove(&self, name: &str) -> Result<(), String> {
        let code = self.run(&["rm", "--force", name])?;
        if code == 0 {
            Ok(())
        } else {
            Err(format!("Podman force-remove returned status {code}"))
        }
    }
}

fn reconcile_record(
    admin: &impl ContainerAdmin,
    registry: &ExecutionRegistry,
    record: &ExecutionRecord,
) -> Result<bool, String> {
    // Treat persisted container names as untrusted input. Never let a damaged
    // registry turn recovery into an arbitrary Podman command argument.
    ExecutionRegistry::validate_identity(&record.execution_id, &record.container_name)?;
    let existed = admin.exists(&record.container_name)?;
    if existed {
        admin.force_remove(&record.container_name)?;
        if admin.exists(&record.container_name)? {
            return Err("container still exists after force-removal".into());
        }
    }

    let reason = if existed {
        "startup recovery force-removed an unresolved container"
    } else {
        "startup recovery found no container for the persisted launch intent"
    };
    registry.mark_terminal(&record.execution_id, false, None, Some(reason))?;
    Ok(existed)
}

/// Reconcile only containers named by unresolved records in the local durable
/// registry. Unknown containers are never enumerated or removed.
pub fn recover_unresolved(
    podman_binary: &Path,
    registry: &ExecutionRegistry,
    command_timeout: Duration,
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
    recover_with_admin(&admin, registry)
}

fn recover_with_admin(
    admin: &impl ContainerAdmin,
    registry: &ExecutionRegistry,
) -> Result<RecoveryReport, String> {
    let records = registry.unresolved()?;
    let mut report = RecoveryReport::default();
    for record in records {
        match reconcile_record(admin, registry, &record) {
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
    use sha2::{Digest, Sha256};
    use crate::execution_registry::ExecutionState;
    use std::{
        collections::HashSet,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Mutex,
        },
    };

    #[derive(Default)]
    struct FakeAdmin {
        existing: Mutex<HashSet<String>>,
        removed: Mutex<Vec<String>>,
    }

    impl ContainerAdmin for FakeAdmin {
        fn exists(&self, name: &str) -> Result<bool, String> {
            Ok(self.existing.lock().unwrap().contains(name))
        }

        fn force_remove(&self, name: &str) -> Result<(), String> {
            self.existing.lock().unwrap().remove(name);
            self.removed.lock().unwrap().push(name.to_string());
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

    #[test]
    fn removes_only_registry_owned_unresolved_containers() {
        let registry = registry();
        let container_a = container_name("a");
        registry.register_launch("a", &container_a).unwrap();
        registry.mark_running("a").unwrap();
        let container_b = container_name("b");
        registry.register_launch("b", &container_b).unwrap();
        let admin = FakeAdmin::default();
        admin.existing.lock().unwrap().insert(container_a.clone());
        admin
            .existing
            .lock()
            .unwrap()
            .insert("unowned-container".into());

        let report = recover_with_admin(&admin, &registry).unwrap();
        assert_eq!(report.reconciled, 1);
        assert_eq!(report.already_absent, 1);
        assert!(report.unresolved.is_empty());
        assert_eq!(
            admin.removed.lock().unwrap().as_slice(),
            &[container_a]
        );
        assert!(admin.existing.lock().unwrap().contains("unowned-container"));
        assert!(registry.unresolved().unwrap().is_empty());
        assert_eq!(
            registry.get("a").unwrap().unwrap().state,
            ExecutionState::Failed
        );
    }

    #[test]
    fn leaves_record_unresolved_when_container_remains() {
        struct StubbornAdmin;
        impl ContainerAdmin for StubbornAdmin {
            fn exists(&self, _: &str) -> Result<bool, String> {
                Ok(true)
            }
            fn force_remove(&self, _: &str) -> Result<(), String> {
                Ok(())
            }
        }

        let registry = registry();
        registry
            .register_launch("stuck", &container_name("stuck"))
            .unwrap();
        let report = recover_with_admin(&StubbornAdmin, &registry).unwrap();
        assert_eq!(report.unresolved.len(), 1);
        assert_eq!(registry.unresolved().unwrap().len(), 1);
    }
}
