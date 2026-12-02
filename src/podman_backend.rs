use crate::{
    artifact_staging,
    execution_runner::{
        BackendCapabilities, ExecutionBackend, ExecutionResult, ExecutionSpec, RunnerError,
    },
    host_preflight,
    podman_runsc,
    process_supervisor,
    sqlite_store::WorkflowStore,
    execution_registry::ExecutionRegistry,
};
use std::{
    path::{Path, PathBuf},
    process::Command,
};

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
        // Never pull an image implicitly. Operators must pre-stage the exact,
        // digest-pinned image and this check must succeed locally.
        let image = Command::new(&self.podman)
            .args(["image", "exists", &spec.image])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map_err(|error| RunnerError::Backend(format!("cannot check local image: {error}")))?;
        if !image.success() {
            return Err(RunnerError::Backend(
                "digest-pinned image is not available locally; automatic pulls are disabled".into(),
            ));
        }

        let staged = match artifact_staging::stage_inputs(
            spec,
            &self.artifact_source_root,
            &self.staging_root,
        ) {
            Ok(staged) => staged,
            Err(error) => {
                let _ = artifact_staging::cleanup_execution(&self.staging_root, &spec.execution_id);
                return Err(error);
            }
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
            Err(error) => {
                let _ = artifact_staging::cleanup_execution(&self.staging_root, &spec.execution_id);
                return Err(error);
            }
        };

        process_supervisor::execute_registered(
            &plan,
            spec,
            &self.registry,
            &self.staging_root,
        )
    }
}
