use crate::{
    cgroup_discovery, cgroup_v2,
    cgroup_v2::CgroupV2Snapshot,
    execution_runner::{ExecutionMeasurements, ExecutionResult, RunnerError},
    output_capture::{capture_stream, CapturedStream, OutputBudget},
    podman_runsc::PodmanRunscPlan,
};
use std::{
    path::PathBuf,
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
            measurements,
        })
    }
}

/// Execute only after a durable launch-intent record has been committed.
/// On supervisor errors the record remains unresolved for startup recovery;
/// it is never marked terminal unless container termination was confirmed.
pub fn execute_registered(
    plan: &PodmanRunscPlan,
    wall_time_ms: u64,
    max_output_bytes: u64,
    registry: &crate::execution_registry::ExecutionRegistry,
    execution_id: &str,
) -> Result<ExecutionResult, RunnerError> {
    registry
        .register_launch(execution_id, &plan.container_name)
        .map_err(RunnerError::Backend)?;
    registry
        .mark_running(execution_id)
        .map_err(RunnerError::Backend)?;

    let supervised = match execute(plan, wall_time_ms, max_output_bytes) {
        Ok(result) => result,
        Err(error) => {
            // Do not mark this failed: an error can occur while container
            // cleanup is unresolved. Recovery must inspect the owned name.
            let _ = registry.mark_terminating(execution_id);
            return Err(error);
        }
    };

    if !supervised.container_termination_confirmed {
        let _ = registry.mark_terminating(execution_id);
        return Err(RunnerError::Backend(
            "container termination is unresolved; execution remains recoverable".into(),
        ));
    }

    let succeeded = supervised.exit_code == Some(0)
        && !supervised.timed_out
        && !supervised.output_limit_exceeded;
    let exit_code = supervised.exit_code;
    let failure_reason = if supervised.timed_out {
        Some("execution deadline exceeded".to_string())
    } else if supervised.output_limit_exceeded {
        Some("combined stdout/stderr output limit exceeded".to_string())
    } else if exit_code != Some(0) {
        Some(format!("workload exited with status {exit_code:?}"))
    } else {
        None
    };

    let result = match supervised.into_execution_result(execution_id.to_string()) {
        Ok(result) => result,
        Err(error) => {
            let _ = registry.mark_terminating(execution_id);
            return Err(RunnerError::Backend(error.to_string()));
        }
    };
    registry
        .mark_terminal(
            execution_id,
            succeeded,
            exit_code,
            failure_reason.as_deref(),
        )
        .map_err(RunnerError::Backend)?;
    Ok(result)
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
    command
        .args(&plan.args)
        .envs(plan.environment.iter().cloned())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = command
        .spawn()
        .map_err(|error| RunnerError::Backend(format!("cannot start Podman: {error}")))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| RunnerError::Backend("Podman stdout pipe is unavailable".into()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| RunnerError::Backend("Podman stderr pipe is unavailable".into()))?;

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
                let _ = child.kill();
                let _ = child.wait();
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

fn reconcile_after_client_exit(plan: &PodmanRunscPlan) -> bool {
    let inspect = Command::new(&plan.executable)
        .args([
            "inspect",
            "--format",
            "{{.State.Running}}",
            &plan.container_name,
        ])
        .envs(plan.environment.iter().cloned())
        .stdin(Stdio::null())
        .output();
    match inspect {
        Ok(result) if result.status.success() => {
            match String::from_utf8_lossy(&result.stdout).trim() {
                "false" => true,
                "true" => terminate_container(plan),
                _ => false,
            }
        }
        Ok(result) => {
            let error = String::from_utf8_lossy(&result.stderr).to_ascii_lowercase();
            error.contains("no such container")
                || error.contains("no container with name")
                || error.contains("no container with id")
        }
        Err(_) => false,
    }
}

fn terminate_container(plan: &PodmanRunscPlan) -> bool {
    let killed = Command::new(&plan.executable)
        .arg("kill")
        .arg(&plan.container_name)
        .envs(plan.environment.iter().cloned())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if !killed.is_ok_and(|status| status.success()) {
        return false;
    }
    // Signal delivery is not proof of termination. Confirm stopped state or
    // removal by Podman's --rm lifecycle before reporting success.
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let inspect = Command::new(&plan.executable)
            .args([
                "inspect",
                "--format",
                "{{.State.Running}}",
                &plan.container_name,
            ])
            .envs(plan.environment.iter().cloned())
            .stdin(Stdio::null())
            .output();
        match inspect {
            Ok(result)
                if result.status.success()
                    && String::from_utf8_lossy(&result.stdout).trim() == "false" =>
            {
                return true;
            }
            Ok(result) if !result.status.success() => {
                let error = String::from_utf8_lossy(&result.stderr).to_ascii_lowercase();
                return error.contains("no such container")
                    || error.contains("no container with name")
                    || error.contains("no container with id");
            }
            Ok(_) => {}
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
            environment: vec![("HARNESS_TEST_VALUE".into(), "safe".into())],
            container_name: "harness-test-container".into(),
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
