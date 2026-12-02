use crate::{
    artifact_staging, cgroup_discovery, cgroup_v2,
    cgroup_v2::CgroupV2Snapshot,
    execution_runner::{ExecutionMeasurements, ExecutionResult, ExecutionSpec, RunnerError},
    host_preflight,
    output_capture::{capture_stream, CapturedStream, OutputBudget},
    podman_runsc::{self, PodmanRunscPlan},
};
use sha2::{Digest, Sha256};
use std::{
    io::Read,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

#[derive(Debug)]
pub struct SupervisedProcessResult {
    pub exit_code: Option<i32>,
    pub stdout: CapturedStream,
    pub stderr: CapturedStream,
    pub wall_time_ms: u64,
    pub timed_out: bool,
    pub output_limit_exceeded: bool,
    /// False means the supervisor could not confirm that Podman stopped the
    /// container. Callers must treat that execution as unresolved.
    pub container_termination_confirmed: bool,
    /// Last successfully sampled kernel snapshot. None means the short-lived
    /// container exited before a readable cgroup could be observed.
    pub cgroup_snapshot: Option<CgroupV2Snapshot>,
}

impl SupervisedProcessResult {
    /// Convert the process and kernel observations into the stable execution
    /// result contract. Missing cgroup data remains None, never a fabricated 0.
    pub fn into_execution_result(
        self,
        execution_id: String,
    ) -> Result<ExecutionResult, RunnerError> {
        if !self.container_termination_confirmed {
            return Err(RunnerError::Backend(
                "cannot finalize execution while container termination is unresolved".into(),
            ));
        }
        let output_bytes = self
            .stdout
            .observed_bytes
            .saturating_add(self.stderr.observed_bytes);
        let stdout_truncated = self.stdout.observed_bytes > self.stdout.bytes.len() as u64;
        let stderr_truncated = self.stderr.observed_bytes > self.stderr.bytes.len() as u64;
        let stdout_hex = encode_hex(&self.stdout.bytes);
        let stderr_hex = encode_hex(&self.stderr.bytes);
        let snapshot = self.cgroup_snapshot;
        let memory_limit_exceeded = snapshot
            .as_ref()
            .is_some_and(|sample| sample.memory_limit_events > 0 || sample.oom_kill_events > 0);
        let measurements = ExecutionMeasurements {
            wall_time_ms: self.wall_time_ms,
            peak_memory_bytes: snapshot.as_ref().map(|sample| sample.memory_peak_bytes),
            process_count: snapshot
                .as_ref()
                .map(|sample| sample.process_count_peak.min(u32::MAX as u64) as u32),
            cpu_usage_usec: snapshot.as_ref().map(|sample| sample.cpu_usage_usec),
            oom_kill_events: snapshot.as_ref().map(|sample| sample.oom_kill_events),
            output_bytes,
            timed_out: self.timed_out,
            memory_limit_exceeded,
        };
        Ok(ExecutionResult {
            execution_id,
            exit_code: self.exit_code,
            stdout_hex,
            stderr_hex,
            stdout_truncated,
            stderr_truncated,
            measurements,
        })
    }
}

/// Reserve an execution before staging or other filesystem side effects.
pub fn execute_registered(
    plan: &PodmanRunscPlan,
    spec: &ExecutionSpec,
    registry: &crate::execution_registry::ExecutionRegistry,
    staging_root: &Path,
) -> Result<ExecutionResult, RunnerError> {
    validate_plan_identity(plan, spec)?;
    registry
        .register_launch(&spec.execution_id, &plan.container_name)
        .map_err(RunnerError::Backend)?;
    execute_prepared(plan, spec, registry, staging_root)
}

fn validate_plan_identity(plan: &PodmanRunscPlan, spec: &ExecutionSpec) -> Result<(), RunnerError> {
    crate::execution_runner::validate_spec(spec)?;
    if plan.execution_digest != expected_execution_digest(&spec.execution_id) {
        return Err(RunnerError::InvalidSpec(
            "launch plan execution identity does not match the request".into(),
        ));
    }
    Ok(())
}

/// Execute only after a durable launch-intent record has been committed.
/// Artifacts are removed only after container termination is confirmed. If
/// cleanup fails, the registry remains non-terminal for a recovery retry.
pub fn execute_prepared(
    plan: &PodmanRunscPlan,
    spec: &ExecutionSpec,
    registry: &crate::execution_registry::ExecutionRegistry,
    staging_root: &Path,
) -> Result<ExecutionResult, RunnerError> {
    validate_plan_identity(plan, spec)?;
    registry
        .mark_running(&spec.execution_id)
        .map_err(RunnerError::Backend)?;

    let supervised = match execute(plan, spec.limits.wall_time_ms, spec.limits.max_output_bytes) {
        Ok(result) => result,
        Err(error) => {
            // Do not mark this failed: an error can occur while container
            // cleanup is unresolved. Recovery must inspect the owned name.
            let _ = registry.mark_terminating(&spec.execution_id);
            return Err(error);
        }
    };

    if !supervised.container_termination_confirmed {
        let _ = registry.mark_terminating(&spec.execution_id);
        return Err(RunnerError::Backend(
            "container termination is unresolved; execution remains recoverable".into(),
        ));
    }

    let result = match supervised.into_execution_result(spec.execution_id.clone()) {
        Ok(result) => result,
        Err(error) => {
            let _ = registry.mark_terminating(&spec.execution_id);
            return Err(RunnerError::Backend(error.to_string()));
        }
    };
    let measurements = &result.measurements;
    let failure_reason =
        if measurements.timed_out || measurements.wall_time_ms > spec.limits.wall_time_ms {
            Some("execution deadline exceeded".to_string())
        } else if measurements.output_bytes > spec.limits.max_output_bytes {
            Some("combined stdout/stderr output limit exceeded".to_string())
        } else if measurements.memory_limit_exceeded {
            Some("container memory limit was exceeded".to_string())
        } else if measurements
            .process_count
            .is_some_and(|count| count > spec.limits.max_processes)
        {
            Some("container process limit was exceeded".to_string())
        } else if result.exit_code != Some(0) {
            Some(format!(
                "workload exited with status {:?}",
                result.exit_code
            ))
        } else {
            None
        };
    let succeeded = failure_reason.is_none();

    registry
        .mark_terminating(&spec.execution_id)
        .map_err(RunnerError::Backend)?;
    artifact_staging::cleanup_execution(staging_root, &spec.execution_id)
        .map_err(|error| RunnerError::Backend(error.to_string()))?;
    registry
        .mark_terminal(
            &spec.execution_id,
            succeeded,
            result.exit_code,
            failure_reason.as_deref(),
        )
        .map_err(RunnerError::Backend)?;
    Ok(result)
}

fn expected_execution_digest(execution_id: &str) -> String {
    Sha256::digest(execution_id.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn encode_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len().saturating_mul(2));
    for byte in bytes {
        output.push(DIGITS[(byte >> 4) as usize] as char);
        output.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    output
}

pub fn execute(
    plan: &PodmanRunscPlan,
    wall_time_ms: u64,
    max_output_bytes: u64,
) -> Result<SupervisedProcessResult, RunnerError> {
    if wall_time_ms == 0 || max_output_bytes == 0 {
        return Err(RunnerError::InvalidSpec(
            "supervisor wall-time and output limits must be positive".into(),
        ));
    }

    let mut command = Command::new(&plan.executable);
    podman_runsc::sanitize_podman_command(&mut command);
    // Give the Podman client and any host-side helpers it starts a dedicated
    // process group. We can then close inherited capture pipes on every exit
    // path without touching the caller's process group.
    command.process_group(0);
    if plan.args.first().is_some_and(|argument| argument == "run") {
        command.arg("--remote=false");
    }
    command
        .args(&plan.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = command
        .spawn()
        .map_err(|error| RunnerError::Backend(format!("cannot start Podman: {error}")))?;
    let stdout = match child.stdout.take() {
        Some(stdout) => stdout,
        None => {
            host_preflight::kill_process_group(child.id());
            let _ = child.kill();
            let _ = child.wait();
            return Err(RunnerError::Backend(
                "Podman stdout pipe is unavailable".into(),
            ));
        }
    };
    let stderr = match child.stderr.take() {
        Some(stderr) => stderr,
        None => {
            host_preflight::kill_process_group(child.id());
            let _ = child.kill();
            let _ = child.wait();
            return Err(RunnerError::Backend(
                "Podman stderr pipe is unavailable".into(),
            ));
        }
    };

    let budget = Arc::new(OutputBudget::new(max_output_bytes));
    let stdout_budget = Arc::clone(&budget);
    let stderr_budget = Arc::clone(&budget);
    let stdout_reader = thread::spawn(move || capture_stream(stdout, &stdout_budget));
    let stderr_reader = thread::spawn(move || capture_stream(stderr, &stderr_budget));

    let started = Instant::now();
    let deadline = Duration::from_millis(wall_time_ms);
    let mut timed_out = false;
    let mut termination_confirmed = true;
    let mut cgroup_directory: Option<PathBuf> = None;
    let mut cgroup_snapshot: Option<CgroupV2Snapshot> = None;
    let mut next_cgroup_sample = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // The client may leave host-side helpers holding our output
                // pipes open. Reap that process group before joining readers.
                host_preflight::kill_process_group(child.id());
                // A Podman client can exit while a container remains running
                // (for example after an interrupted client lifecycle). Only
                // real Podman run plans are reconciled; unit-test shims are not.
                if plan.args.first().is_some_and(|argument| argument == "run")
                    && !reconcile_after_client_exit(plan)
                {
                    return Err(RunnerError::Backend(
                        "Podman client exited but container stop/removal could not be confirmed"
                            .into(),
                    ));
                }
                break status;
            }
            Ok(None) => {}
            Err(error) => {
                termination_confirmed = terminate_container(plan);
                host_preflight::kill_process_group(child.id());
                let _ = child.kill();
                let _ = child.wait();
                let _ = join_capture(stdout_reader, "stdout");
                let _ = join_capture(stderr_reader, "stderr");
                return Err(RunnerError::Backend(format!(
                    "cannot supervise Podman process: {error}; container termination confirmed: {termination_confirmed}"
                )));
            }
        }

        if Instant::now() >= next_cgroup_sample {
            if cgroup_directory.is_none() {
                cgroup_directory = cgroup_discovery::discover(
                    std::path::Path::new(&plan.executable),
                    &plan.container_name,
                )
                .ok();
            }
            if let Some(directory) = &cgroup_directory {
                if let Ok(snapshot) = cgroup_v2::read_snapshot(directory) {
                    cgroup_snapshot = Some(snapshot);
                }
            }
            next_cgroup_sample = Instant::now() + Duration::from_millis(50);
        }

        if budget.exceeded() {
            termination_confirmed = terminate_container(plan);
            host_preflight::kill_process_group(child.id());
            let _ = child.kill();
            let status = child
                .wait()
                .map_err(|error| RunnerError::Backend(format!("cannot reap Podman: {error}")))?;
            if !termination_confirmed {
                let _ = join_capture(stdout_reader, "stdout");
                let _ = join_capture(stderr_reader, "stderr");
                return Err(RunnerError::Backend(
                    "output limit exceeded and container termination could not be confirmed".into(),
                ));
            }
            break status;
        }

        if started.elapsed() >= deadline {
            timed_out = true;
            termination_confirmed = terminate_container(plan);
            host_preflight::kill_process_group(child.id());
            let _ = child.kill();
            let status = child
                .wait()
                .map_err(|error| RunnerError::Backend(format!("cannot reap Podman: {error}")))?;
            if !termination_confirmed {
                let _ = join_capture(stdout_reader, "stdout");
                let _ = join_capture(stderr_reader, "stderr");
                return Err(RunnerError::Backend(
                    "wall-time limit exceeded and container termination could not be confirmed"
                        .into(),
                ));
            }
            break status;
        }
        thread::sleep(Duration::from_millis(5));
    };

    let stdout = join_capture(stdout_reader, "stdout")?;
    let stderr = join_capture(stderr_reader, "stderr")?;
    let output_limit_exceeded = budget.exceeded();
    let wall_time_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;

    Ok(SupervisedProcessResult {
        exit_code: status_code(status),
        stdout,
        stderr,
        wall_time_ms,
        timed_out,
        output_limit_exceeded,
        container_termination_confirmed: termination_confirmed,
        cgroup_snapshot,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InspectedContainer {
    immutable_id: String,
    running: bool,
}

const MAX_PODMAN_INSPECT_BYTES: usize = 512;

fn run_podman_bounded(plan: &PodmanRunscPlan, args: &[&str]) -> Result<(i32, Vec<u8>), String> {
    let mut command = Command::new(&plan.executable);
    podman_runsc::sanitize_podman_command(&mut command);
    command.process_group(0);
    let mut child = command
        .arg("--remote=false")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("cannot start Podman lifecycle command: {error}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "Podman lifecycle stdout is unavailable".to_string())?;
    let reader = thread::spawn(move || {
        let mut limited = stdout.take((MAX_PODMAN_INSPECT_BYTES + 1) as u64);
        let mut bytes = Vec::new();
        limited.read_to_end(&mut bytes).map(|_| bytes)
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                host_preflight::kill_process_group(child.id());
                break status;
            }
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Ok(None) => {
                host_preflight::kill_process_group(child.id());
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Err("Podman lifecycle command exceeded its deadline".into());
            }
            Err(error) => {
                host_preflight::kill_process_group(child.id());
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Err(format!(
                    "cannot supervise Podman lifecycle command: {error}"
                ));
            }
        }
    };
    let bytes = reader
        .join()
        .map_err(|_| "Podman lifecycle output reader panicked".to_string())?
        .map_err(|error| format!("cannot read Podman lifecycle output: {error}"))?;
    if bytes.len() > MAX_PODMAN_INSPECT_BYTES {
        return Err("Podman lifecycle output exceeded its fixed bound".into());
    }
    Ok((status.code().unwrap_or(128), bytes))
}

fn container_exists(plan: &PodmanRunscPlan, locator: &str) -> Result<bool, String> {
    match run_podman_bounded(plan, &["container", "exists", locator])?.0 {
        0 => Ok(true),
        1 => Ok(false),
        code => Err(format!(
            "Podman container-exists returned unexpected status {code}"
        )),
    }
}

fn validate_container_identity(
    plan: &PodmanRunscPlan,
    immutable_id: &str,
    running: &str,
    managed: &str,
    execution_digest: &str,
) -> Result<InspectedContainer, String> {
    let valid_id = immutable_id.len() == 64
        && immutable_id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if !valid_id {
        return Err("Podman returned an invalid immutable container ID".into());
    }
    if managed != "true" || execution_digest != plan.execution_digest {
        return Err("container ownership labels do not match this execution".into());
    }
    let running = match running {
        "true" => true,
        "false" => false,
        _ => return Err("Podman returned an invalid container running state".into()),
    };
    Ok(InspectedContainer {
        immutable_id: immutable_id.to_string(),
        running,
    })
}

fn inspect_container(
    plan: &PodmanRunscPlan,
    locator: &str,
) -> Result<Option<InspectedContainer>, String> {
    let template = "{{.Id}}|{{.State.Running}}|{{index .Config.Labels \"io.harness-arena.managed\"}}|{{index .Config.Labels \"io.harness-arena.execution-sha256\"}}";
    let (code, output) = run_podman_bounded(plan, &["inspect", "--format", template, locator])?;
    if code != 0 {
        return if container_exists(plan, locator)? {
            Err(format!(
                "Podman inspect returned status {code} for an existing container"
            ))
        } else {
            Ok(None)
        };
    }
    let output = String::from_utf8(output)
        .map_err(|_| "Podman inspect returned non-UTF-8 identity data".to_string())?;
    let mut fields = output.trim().split('|');
    let identity = validate_container_identity(
        plan,
        fields.next().unwrap_or_default(),
        fields.next().unwrap_or_default(),
        fields.next().unwrap_or_default(),
        fields.next().unwrap_or_default(),
    )?;
    if fields.next().is_some() {
        return Err("Podman inspect returned malformed identity data".into());
    }
    Ok(Some(identity))
}

fn reconcile_after_client_exit(plan: &PodmanRunscPlan) -> bool {
    match inspect_container(plan, &plan.container_name) {
        Ok(None) => true,
        Ok(Some(identity)) if !identity.running => true,
        Ok(Some(identity)) => terminate_inspected_container(plan, &identity),
        Err(_) => false,
    }
}

fn terminate_container(plan: &PodmanRunscPlan) -> bool {
    match inspect_container(plan, &plan.container_name) {
        Ok(None) => true,
        Ok(Some(identity)) if !identity.running => true,
        Ok(Some(identity)) => terminate_inspected_container(plan, &identity),
        Err(_) => false,
    }
}

fn terminate_inspected_container(plan: &PodmanRunscPlan, identity: &InspectedContainer) -> bool {
    // Kill and subsequent inspections use the immutable container ID. The
    // original reusable name is never used after its labels are verified.
    let _ = run_podman_bounded(plan, &["kill", "--time", "1", &identity.immutable_id]);
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match inspect_container(plan, &identity.immutable_id) {
            Ok(None) => return true,
            Ok(Some(current))
                if current.immutable_id == identity.immutable_id && !current.running =>
            {
                return true;
            }
            Ok(Some(current)) if current.immutable_id != identity.immutable_id => return false,
            Ok(Some(_)) => {}
            Err(_) => return false,
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn join_capture(
    handle: thread::JoinHandle<std::io::Result<CapturedStream>>,
    stream: &str,
) -> Result<CapturedStream, RunnerError> {
    handle
        .join()
        .map_err(|_| RunnerError::Backend(format!("{stream} capture thread panicked")))?
        .map_err(|error| RunnerError::Backend(format!("cannot capture {stream}: {error}")))
}

fn status_code(status: ExitStatus) -> Option<i32> {
    status.code()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::podman_runsc::PodmanRunscPlan;

    fn plan(executable: &str, args: &[&str]) -> PodmanRunscPlan {
        PodmanRunscPlan {
            executable: executable.into(),
            args: args.iter().map(|value| (*value).into()).collect(),
            container_name: "harness-test-container".into(),
            execution_digest: "a".repeat(64),
        }
    }

    #[test]
    fn converts_supervised_output_and_kernel_metrics_into_execution_result() {
        let result = SupervisedProcessResult {
            exit_code: Some(3),
            stdout: CapturedStream {
                bytes: b"out".to_vec(),
                observed_bytes: 5,
            },
            stderr: CapturedStream {
                bytes: b"err".to_vec(),
                observed_bytes: 7,
            },
            wall_time_ms: 321,
            timed_out: false,
            output_limit_exceeded: false,
            container_termination_confirmed: true,
            cgroup_snapshot: Some(CgroupV2Snapshot {
                memory_current_bytes: 1024,
                memory_peak_bytes: 2048,
                process_count_current: 2,
                process_count_peak: 4,
                cpu_usage_usec: 900,
                oom_events: 1,
                oom_kill_events: 1,
                memory_limit_events: 1,
                process_limit_events: 0,
            }),
        };
        let execution = result.into_execution_result("exec-42".into()).unwrap();
        assert_eq!(execution.execution_id, "exec-42");
        assert_eq!(execution.exit_code, Some(3));
        assert_eq!(execution.measurements.output_bytes, 12);
        assert_eq!(execution.measurements.peak_memory_bytes, Some(2048));
        assert_eq!(execution.measurements.process_count, Some(4));
        assert_eq!(execution.measurements.cpu_usage_usec, Some(900));
        assert_eq!(execution.measurements.oom_kill_events, Some(1));
        assert!(execution.measurements.memory_limit_exceeded);
    }

    #[test]
    fn execution_result_preserves_bounded_streams_and_truncation_flags() {
        let result = SupervisedProcessResult {
            exit_code: Some(0),
            stdout: CapturedStream {
                bytes: b"hello".to_vec(),
                observed_bytes: 10,
            },
            stderr: CapturedStream {
                bytes: b"warn".to_vec(),
                observed_bytes: 4,
            },
            wall_time_ms: 15,
            timed_out: false,
            output_limit_exceeded: true,
            container_termination_confirmed: true,
            cgroup_snapshot: None,
        }
        .into_execution_result("output-test".into())
        .unwrap();

        assert_eq!(result.stdout_hex, "68656c6c6f");
        assert_eq!(result.stderr_hex, "7761726e");
        assert!(result.stdout_truncated);
        assert!(!result.stderr_truncated);
        assert_eq!(result.measurements.output_bytes, 14);
    }

    #[test]
    fn preserves_missing_cgroup_metrics_as_unavailable() {
        let result = SupervisedProcessResult {
            exit_code: Some(0),
            stdout: CapturedStream {
                bytes: vec![],
                observed_bytes: 0,
            },
            stderr: CapturedStream {
                bytes: vec![],
                observed_bytes: 0,
            },
            wall_time_ms: 10,
            timed_out: false,
            output_limit_exceeded: false,
            container_termination_confirmed: true,
            cgroup_snapshot: None,
        };
        let execution = result.into_execution_result("exec-43".into()).unwrap();
        assert_eq!(execution.measurements.peak_memory_bytes, None);
        assert_eq!(execution.measurements.process_count, None);
        assert_eq!(execution.measurements.cpu_usage_usec, None);
        assert!(!execution.measurements.memory_limit_exceeded);
    }

    #[test]
    fn refuses_to_finalize_execution_when_container_cleanup_is_unresolved() {
        let result = SupervisedProcessResult {
            exit_code: None,
            stdout: CapturedStream {
                bytes: vec![],
                observed_bytes: 0,
            },
            stderr: CapturedStream {
                bytes: vec![],
                observed_bytes: 0,
            },
            wall_time_ms: 10,
            timed_out: true,
            output_limit_exceeded: false,
            container_termination_confirmed: false,
            cgroup_snapshot: None,
        };
        assert!(result.into_execution_result("exec-44".into()).is_err());
    }

    #[test]
    fn container_identity_requires_matching_harness_labels_and_immutable_id() {
        let plan = plan("/usr/bin/podman", &[]);
        let digest = "a".repeat(64);
        let id = "b".repeat(64);
        assert!(validate_container_identity(&plan, &id, "true", "true", &digest).is_ok());
        assert!(validate_container_identity(&plan, &id, "true", "false", &digest).is_err());
        assert!(validate_container_identity(&plan, &id, "true", "true", &"c".repeat(64)).is_err());
        assert!(validate_container_identity(&plan, "not-an-id", "true", "true", &digest).is_err());
        assert!(validate_container_identity(&plan, &id, "maybe", "true", &digest).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn captures_both_streams_and_exit_code() {
        let result = execute(
            &plan("/bin/sh", &["-c", "printf out; printf err >&2; exit 7"]),
            2_000,
            64,
        )
        .unwrap();
        assert_eq!(result.exit_code, Some(7));
        assert_eq!(result.stdout.bytes, b"out");
        assert_eq!(result.stderr.bytes, b"err");
        assert!(!result.output_limit_exceeded);
    }

    #[cfg(unix)]
    #[test]
    fn closes_inherited_capture_pipes_when_podman_client_exits() {
        let started = Instant::now();
        let result = execute(
            &plan("/bin/sh", &["-c", "/bin/sleep 30 & printf done"]),
            2_000,
            64,
        )
        .unwrap();

        assert_eq!(result.exit_code, Some(0));
        assert_eq!(result.stdout.bytes, b"done");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "capture readers waited for a background descendant to close inherited pipes"
        );
    }

    #[cfg(unix)]
    #[test]
    fn container_environment_arguments_do_not_modify_host_environment() {
        use std::os::unix::fs::PermissionsExt;

        let script =
            std::env::temp_dir().join(format!("harness-env-isolation-{}.sh", std::process::id()));
        std::fs::write(
            &script,
            "#!/bin/sh\n/usr/bin/printenv HARNESS_ARENA_UNTRUSTED_TEST_ENV || /usr/bin/printf unset\n",
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(&script, permissions).unwrap();

        let launch = plan(
            script.to_str().unwrap(),
            &["--env=HARNESS_ARENA_UNTRUSTED_TEST_ENV=container-only"],
        );
        let result = execute(&launch, 2_000, 64).unwrap();
        assert_eq!(result.stdout.bytes, b"unset");
        std::fs::remove_file(script).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn rejects_zero_limits_before_spawning() {
        assert!(execute(&plan("/bin/true", &[]), 0, 64).is_err());
        assert!(execute(&plan("/bin/true", &[]), 100, 0).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn deadline_requests_container_termination_and_fails_closed_without_confirmation() {
        let error = execute(&plan("/bin/sh", &["-c", "sleep 1"]), 20, 64).unwrap_err();
        assert!(error.to_string().contains("wall-time limit exceeded"));
    }

    #[cfg(unix)]
    #[test]
    fn output_overflow_is_detected_and_retained_output_is_bounded() {
        let result = execute(
            &plan("/bin/sh", &["-c", "printf '%02000d' 0; sleep 1"]),
            2_000,
            128,
        );
        // /bin/sh is not a Podman shim, so container termination is expected
        // to fail closed rather than claiming that a workload was stopped.
        assert!(result.is_err());
    }
}
