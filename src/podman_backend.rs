use crate::{
    artifact_staging,
    execution_registry::ExecutionRegistry,
    execution_runner::{
        BackendCapabilities, ExecutionBackend, ExecutionResult, ExecutionSpec, RunnerError,
    },
    host_preflight, podman_runsc, process_supervisor,
};
use std::{
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

fn run_podman_status(binary: &Path, args: &[&str]) -> Result<ExitStatus, String> {
    const TIMEOUT: Duration = Duration::from_secs(10);
    let mut command = Command::new(binary);
    podman_runsc::sanitize_podman_command(&mut command);
    let mut child = command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("cannot start bounded Podman image check: {error}"))?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if started.elapsed() < TIMEOUT => thread::sleep(Duration::from_millis(10)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("Podman image check exceeded its 10-second deadline".into());
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("cannot supervise Podman image check: {error}"));
            }
        }
    }
}

/// Explicitly opt-in, local-only Podman + gVisor backend.
///
/// Construction requires a passing host preflight. This is not a cloud backend
/// and is not enabled by default; compatible-host integration testing is still
/// required before production use.
pub struct PodmanRunscBackend {
    podman: PathBuf,
    runsc: PathBuf,
    seccomp: PathBuf,
    artifact_source_root: PathBuf,
    staging_root: PathBuf,
    registry: ExecutionRegistry,
}

impl PodmanRunscBackend {
    pub fn new(
        podman: impl AsRef<Path>,
        runsc: impl AsRef<Path>,
        seccomp: impl AsRef<Path>,
        artifact_source_root: impl AsRef<Path>,
        staging_root: impl AsRef<Path>,
        registry: ExecutionRegistry,
        preflight: &host_preflight::Report,
    ) -> Result<Self, RunnerError> {
        if !preflight.passed() {
            return Err(RunnerError::IsolationUnavailable);
        }
        for (label, path) in [
            ("Podman executable", podman.as_ref()),
            ("gVisor executable", runsc.as_ref()),
            ("seccomp profile", seccomp.as_ref()),
        ] {
            if !path.is_absolute() {
                return Err(RunnerError::InvalidSpec(format!(
                    "{label} path must be absolute"
                )));
            }
        }
        Ok(Self {
            podman: podman.as_ref().to_path_buf(),
            runsc: runsc.as_ref().to_path_buf(),
            seccomp: seccomp.as_ref().to_path_buf(),
            artifact_source_root: artifact_source_root.as_ref().to_path_buf(),
            staging_root: staging_root.as_ref().to_path_buf(),
            registry,
        })
    }

    fn finalize_prelaunch_failure(&self, spec: &ExecutionSpec, error: RunnerError) -> RunnerError {
        let reason: String = error.to_string().chars().take(4000).collect();
        match artifact_staging::cleanup_execution(&self.staging_root, &spec.execution_id) {
            Ok(_) => {
                match self
                    .registry
                    .mark_terminal(&spec.execution_id, false, None, Some(&reason))
                {
                    Ok(()) => error,
                    Err(registry_error) => RunnerError::Backend(format!(
                        "{error}; could not finalize pre-launch failure record: {registry_error}"
                    )),
                }
            }
            Err(cleanup_error) => {
                let _ = self.registry.mark_terminating(&spec.execution_id);
                RunnerError::Backend(format!(
                    "{error}; artifact cleanup remains unresolved: {cleanup_error}"
                ))
            }
        }
    }
}

impl ExecutionBackend for PodmanRunscBackend {
    fn name(&self) -> &'static str {
        "experimental-rootless-podman-gvisor"
    }

    fn capabilities(&self) -> BackendCapabilities {
        // These capabilities describe the requested Podman configuration and
        // the preflighted host. They are not an attestation or a substitute for
        // end-to-end runtime tests on the target Linux host.
        BackendCapabilities {
            immutable_images: true,
            cpu_limits: true,
            memory_limits: true,
            wall_time_limits: true,
            process_limits: true,
            output_limits: true,
            read_only_inputs: true,
            network_isolation: true,
            read_only_rootfs: true,
            non_root_user: true,
            no_new_privileges: true,
            seccomp_profile: true,
            drop_all_capabilities: true,
            no_host_mounts: true,
            pid_namespace: true,
            user_namespace: true,
        }
    }

    fn execute(&self, spec: &ExecutionSpec) -> Result<ExecutionResult, RunnerError> {
        crate::execution_runner::validate_spec(spec)?;

        // Never pull an image implicitly. Operators must pre-stage the exact,
        // digest-pinned image and this check must succeed locally.
        let image = run_podman_status(
            &self.podman,
            &["--remote=false", "image", "exists", &spec.image],
        )
        .map_err(RunnerError::Backend)?;
        if !image.success() {
            return Err(RunnerError::Backend(
                "digest-pinned image is not available locally; automatic pulls are disabled".into(),
            ));
        }

        // Persist ownership before creating the per-execution staging directory.
        // A crash during staging is therefore visible to the recovery sweep.
        let container_name = ExecutionRegistry::container_name_for(&spec.execution_id)
            .map_err(RunnerError::InvalidSpec)?;
        self.registry
            .register_launch(&spec.execution_id, &container_name)
            .map_err(RunnerError::Backend)?;

        let staged = match artifact_staging::stage_inputs(
            spec,
            &self.artifact_source_root,
            &self.staging_root,
        ) {
            Ok(staged) => staged,
            Err(error) => return Err(self.finalize_prelaunch_failure(spec, error)),
        };
        let plan = match podman_runsc::build_plan_with_staged_inputs(
            spec,
            &self.podman.to_string_lossy(),
            &self.runsc.to_string_lossy(),
            &self.seccomp.to_string_lossy(),
            &self.staging_root,
            &staged,
        ) {
            Ok(plan) => plan,
            Err(error) => return Err(self.finalize_prelaunch_failure(spec, error)),
        };

        process_supervisor::execute_prepared(&plan, spec, &self.registry, &self.staging_root)
    }
}
