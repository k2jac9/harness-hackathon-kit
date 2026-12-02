use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const MAX_EXECUTION_OUTPUT_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NetworkPolicy {
    Deny,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct InputMount {
    /// Immutable artifact reference. The backend must verify its digest before mounting.
    pub artifact_uri: String,
    pub sha256: String,
    /// Absolute path inside the isolated container, never a host path.
    pub target: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ExecutionLimits {
    pub cpu_millis: u32,
    pub memory_bytes: u64,
    pub wall_time_ms: u64,
    pub max_processes: u32,
    pub max_output_bytes: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionSpec {
    pub execution_id: String,
    /// OCI image pinned by immutable sha256 digest, never a mutable tag.
    pub image: String,
    /// Direct argv invocation. Shell command strings are not accepted.
    pub argv: Vec<String>,
    /// Explicit non-secret environment. Credentials must be injected by the backend.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub inputs: Vec<InputMount>,
    pub limits: ExecutionLimits,
    pub network: NetworkPolicy,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BackendCapabilities {
    pub immutable_images: bool,
    pub cpu_limits: bool,
    pub memory_limits: bool,
    pub wall_time_limits: bool,
    pub process_limits: bool,
    pub output_limits: bool,
    pub read_only_inputs: bool,
    pub network_isolation: bool,
    pub read_only_rootfs: bool,
    pub non_root_user: bool,
    pub no_new_privileges: bool,
    pub seccomp_profile: bool,
    pub drop_all_capabilities: bool,
    pub no_host_mounts: bool,
    pub pid_namespace: bool,
    pub user_namespace: bool,
}

impl BackendCapabilities {
    fn supports_required_isolation(&self) -> bool {
        self.immutable_images
            && self.cpu_limits
            && self.memory_limits
            && self.wall_time_limits
            && self.process_limits
            && self.output_limits
            && self.read_only_inputs
            && self.network_isolation
            && self.read_only_rootfs
            && self.non_root_user
            && self.no_new_privileges
            && self.seccomp_profile
            && self.drop_all_capabilities
            && self.no_host_mounts
            && self.pid_namespace
            && self.user_namespace
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ExecutionMeasurements {
    pub wall_time_ms: u64,
    /// None when the kernel cgroup disappeared before a valid sample.
    pub peak_memory_bytes: Option<u64>,
    /// None when the kernel cgroup disappeared before a valid sample.
    pub process_count: Option<u32>,
    pub cpu_usage_usec: Option<u64>,
    pub oom_kill_events: Option<u64>,
    pub output_bytes: u64,
    pub timed_out: bool,
    pub memory_limit_exceeded: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ExecutionResult {
    pub execution_id: String,
    pub exit_code: Option<i32>,
    /// Retained stdout bytes encoded as lowercase hexadecimal.
    pub stdout_hex: String,
    /// Retained stderr bytes encoded as lowercase hexadecimal.
    pub stderr_hex: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub measurements: ExecutionMeasurements,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunnerError {
    InvalidSpec(String),
    IsolationUnavailable,
    Backend(String),
    LimitViolation(String),
}

impl std::fmt::Display for RunnerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidSpec(message) => write!(f, "invalid execution spec: {message}"),
            Self::IsolationUnavailable => write!(f, "backend does not provide required isolation"),
            Self::Backend(message) => write!(f, "execution backend error: {message}"),
            Self::LimitViolation(message) => write!(f, "execution limit violation: {message}"),
        }
    }
}

impl std::error::Error for RunnerError {}

/// An implementation must enforce each advertised capability outside the workload.
/// A capability declaration is an assertion by the backend, not proof of isolation.
pub trait ExecutionBackend {
    fn name(&self) -> &'static str;
    fn capabilities(&self) -> BackendCapabilities;
    fn execute(&self, spec: &ExecutionSpec) -> Result<ExecutionResult, RunnerError>;
}

pub fn validate_spec(spec: &ExecutionSpec) -> Result<(), RunnerError> {
    if spec.execution_id.trim().is_empty() || spec.execution_id.len() > 256 {
        return Err(RunnerError::InvalidSpec(
            "execution_id must be non-empty and at most 256 bytes".into(),
        ));
    }
    let (image_name, digest) = spec.image.rsplit_once("@sha256:").ok_or_else(|| {
        RunnerError::InvalidSpec("image must be pinned with @sha256:<64 lowercase hex>".into())
    })?;
    let valid_image_name = !image_name.is_empty()
        && image_name
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
        && image_name.bytes().all(|byte| {
            byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || matches!(byte, b'.' | b'_' | b'-' | b'/' | b':')
        })
        && !image_name.contains("//")
        && !image_name
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..");
    if !valid_image_name {
        return Err(RunnerError::InvalidSpec(
            "image name contains invalid OCI reference syntax or begins with an option prefix"
                .into(),
        ));
    }
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(RunnerError::InvalidSpec("image digest is malformed".into()));
    }
    if spec.argv.is_empty() || spec.argv[0].trim().is_empty() {
        return Err(RunnerError::InvalidSpec(
            "argv must include an executable".into(),
        ));
    }
    if spec.argv.len() > 4096
        || spec.argv.iter().map(|arg| arg.len() + 1).sum::<usize>() > 128 * 1024
    {
        return Err(RunnerError::InvalidSpec(
            "argv exceeds the argument count or size limit".into(),
        ));
    }
    if spec.argv.iter().any(|arg| arg.contains('\0')) {
        return Err(RunnerError::InvalidSpec(
            "argv must not contain NUL bytes".into(),
        ));
    }
    let executable = spec.argv[0].rsplit('/').next().unwrap_or(&spec.argv[0]);
    if [
        "sh",
        "bash",
        "dash",
        "zsh",
        "fish",
        "cmd",
        "powershell",
        "pwsh",
    ]
    .contains(&executable)
    {
        return Err(RunnerError::InvalidSpec(
            "shell interpreters are not accepted as the entrypoint".into(),
        ));
    }
    if spec.limits.cpu_millis == 0
        || spec.limits.memory_bytes == 0
        || spec.limits.wall_time_ms == 0
        || spec.limits.max_processes == 0
        || spec.limits.max_output_bytes == 0
    {
        return Err(RunnerError::InvalidSpec(
            "all execution limits must be positive".into(),
        ));
    }
    if spec.limits.max_output_bytes > MAX_EXECUTION_OUTPUT_BYTES {
        return Err(RunnerError::InvalidSpec(format!(
            "max_output_bytes exceeds the {} MiB output ceiling",
            MAX_EXECUTION_OUTPUT_BYTES / (1024 * 1024)
        )));
    }
    let environment_bytes = spec
        .env
        .iter()
        .map(|(key, value)| key.len().saturating_add(value.len()).saturating_add(2))
        .sum::<usize>();
    if environment_bytes > 64 * 1024 {
        return Err(RunnerError::InvalidSpec(
            "container environment exceeds the 64 KiB limit".into(),
        ));
    }
    for (key, value) in &spec.env {
        if key.is_empty()
            || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            || key.as_bytes()[0].is_ascii_digit()
            || value.contains('\0')
        {
            return Err(RunnerError::InvalidSpec(
                "environment contains an invalid key or value".into(),
            ));
        }
    }
    if spec.inputs.len() > 256 {
        return Err(RunnerError::InvalidSpec(
            "execution may declare at most 256 input artifacts".into(),
        ));
    }
    let mut targets = std::collections::HashSet::new();
    for input in &spec.inputs {
        if !(input.artifact_uri.starts_with("artifact://")
            || input.artifact_uri.starts_with("https://"))
        {
            return Err(RunnerError::InvalidSpec(
                "input must use artifact:// or https://".into(),
            ));
        }
        if input.artifact_uri.contains("..") || input.artifact_uri.contains('\\') {
            return Err(RunnerError::InvalidSpec(
                "input URI contains traversal syntax".into(),
            ));
        }
        if input.sha256.len() != 64
            || !input
                .sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(RunnerError::InvalidSpec(
                "input SHA-256 digest is malformed".into(),
            ));
        }
        let target_segments: Vec<_> = input.target.split('/').skip(1).collect();
        let valid_target = input.target.starts_with('/')
            && input.target != "/"
            && target_segments.iter().all(|part| {
                !part.is_empty()
                    && *part != "."
                    && *part != ".."
                    && part.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')
                    })
            });
        if !valid_target || !targets.insert(&input.target) {
            return Err(RunnerError::InvalidSpec(
                "input targets must be unique, absolute, and traversal-free".into(),
            ));
        }
    }
    Ok(())
}

pub fn execute_isolated<B: ExecutionBackend>(
    backend: &B,
    spec: &ExecutionSpec,
) -> Result<ExecutionResult, RunnerError> {
    validate_spec(spec)?;
    if !backend.capabilities().supports_required_isolation() {
        return Err(RunnerError::IsolationUnavailable);
    }
    let result = backend.execute(spec)?;
    if result.execution_id != spec.execution_id {
        return Err(RunnerError::Backend(
            "result execution_id does not match request".into(),
        ));
    }
    let m = &result.measurements;
    if m.wall_time_ms > spec.limits.wall_time_ms
        || m.peak_memory_bytes
            .is_some_and(|value| value > spec.limits.memory_bytes)
        || m.process_count
            .is_some_and(|value| value > spec.limits.max_processes)
        || m.output_bytes > spec.limits.max_output_bytes
        || m.timed_out
        || m.memory_limit_exceeded
    {
        return Err(RunnerError::LimitViolation(
            "backend-reported measurements exceed the requested limits".into(),
        ));
    }
    Ok(result)
}

/// Deliberately non-executing backend used to prove that missing isolation fails closed.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnavailableBackend;

impl ExecutionBackend for UnavailableBackend {
    fn name(&self) -> &'static str {
        "unavailable"
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            immutable_images: false,
            cpu_limits: false,
            memory_limits: false,
            wall_time_limits: false,
            process_limits: false,
            output_limits: false,
            read_only_inputs: false,
            network_isolation: false,
            read_only_rootfs: false,
            non_root_user: false,
            no_new_privileges: false,
            seccomp_profile: false,
            drop_all_capabilities: false,
            no_host_mounts: false,
            pid_namespace: false,
            user_namespace: false,
        }
    }

    fn execute(&self, _spec: &ExecutionSpec) -> Result<ExecutionResult, RunnerError> {
        Err(RunnerError::IsolationUnavailable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> ExecutionSpec {
        ExecutionSpec {
            execution_id: "exec-1".into(),
            image: format!("ghcr.io/example/runner@sha256:{}", "a".repeat(64)),
            argv: vec!["/usr/local/bin/check".into(), "--all".into()],
            env: BTreeMap::new(),
            inputs: vec![InputMount {
                artifact_uri: "artifact://inputs/source.tar".into(),
                sha256: "b".repeat(64),
                target: "/workspace/input".into(),
            }],
            limits: ExecutionLimits {
                cpu_millis: 1_000,
                memory_bytes: 512 * 1024 * 1024,
                wall_time_ms: 30_000,
                max_processes: 32,
                max_output_bytes: 1024 * 1024,
            },
            network: NetworkPolicy::Deny,
        }
    }

    struct TestBackend {
        measurements: ExecutionMeasurements,
    }

    impl ExecutionBackend for TestBackend {
        fn name(&self) -> &'static str {
            "test-only"
        }
        fn capabilities(&self) -> BackendCapabilities {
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
            Ok(ExecutionResult {
                execution_id: spec.execution_id.clone(),
                exit_code: Some(0),
                stdout_hex: String::new(),
                stderr_hex: String::new(),
                stdout_truncated: false,
                stderr_truncated: false,
                measurements: self.measurements.clone(),
            })
        }
    }

    struct WeakIsolationBackend;

    impl ExecutionBackend for WeakIsolationBackend {
        fn name(&self) -> &'static str {
            "weak-isolation-test"
        }
        fn capabilities(&self) -> BackendCapabilities {
            let mut capabilities = TestBackend {
                measurements: measurements(),
            }
            .capabilities();
            capabilities.seccomp_profile = false;
            capabilities
        }
        fn execute(&self, _spec: &ExecutionSpec) -> Result<ExecutionResult, RunnerError> {
            panic!("backend must not execute when a required capability is missing");
        }
    }

    fn measurements() -> ExecutionMeasurements {
        ExecutionMeasurements {
            wall_time_ms: 500,
            peak_memory_bytes: Some(1024),
            process_count: Some(1),
            cpu_usage_usec: Some(12_000),
            oom_kill_events: Some(0),
            output_bytes: 10,
            timed_out: false,
            memory_limit_exceeded: false,
        }
    }

    #[test]
    fn validates_digest_pinned_execution_spec() {
        assert!(validate_spec(&spec()).is_ok());
    }

    #[test]
    fn rejects_option_injection_and_malformed_image_names() {
        for image in [
            format!("--network=host@sha256:{}", "a".repeat(64)),
            format!(
                "ghcr.io/example/runner,--network=host@sha256:{}",
                "a".repeat(64)
            ),
            format!("ghcr.io/example/../host@sha256:{}", "a".repeat(64)),
            format!("ghcr.io/example runner@sha256:{}", "a".repeat(64)),
        ] {
            let mut execution = spec();
            execution.image = image;
            assert!(validate_spec(&execution).is_err());
        }
    }

    #[test]
    fn rejects_mount_option_delimiters_in_container_targets() {
        let mut execution = spec();
        execution.inputs[0].target = "/workspace/input,ro=false".into();
        assert!(validate_spec(&execution).is_err());

        execution.inputs[0].target = "/workspace/input:rw".into();
        assert!(validate_spec(&execution).is_err());
    }

    #[test]
    fn rejects_mutable_image_tags() {
        let mut spec = spec();
        spec.image = "ghcr.io/example/runner:latest".into();
        assert!(validate_spec(&spec).is_err());
    }

    #[test]
    fn rejects_output_allowance_above_result_serialization_ceiling() {
        let mut execution = spec();
        execution.limits.max_output_bytes = MAX_EXECUTION_OUTPUT_BYTES + 1;
        assert!(validate_spec(&execution)
            .unwrap_err()
            .to_string()
            .contains("output ceiling"));
    }

    #[test]
    fn rejects_oversized_container_environment_and_execution_identity() {
        let mut execution = spec();
        execution.env.insert("LARGE".into(), "x".repeat(64 * 1024));
        assert!(validate_spec(&execution)
            .unwrap_err()
            .to_string()
            .contains("64 KiB"));

        let mut execution = spec();
        execution.execution_id = "x".repeat(257);
        assert!(validate_spec(&execution).is_err());
    }

    #[test]
    fn rejects_shell_entrypoints() {
        let mut spec = spec();
        spec.argv[0] = "/bin/sh".into();
        assert!(validate_spec(&spec).is_err());
    }

    #[test]
    fn rejects_path_traversal_mounts() {
        let mut spec = spec();
        spec.inputs[0].target = "/workspace/../host".into();
        assert!(validate_spec(&spec).is_err());
    }

    #[test]
    fn fails_closed_without_isolation_capabilities() {
        assert_eq!(
            execute_isolated(&UnavailableBackend, &spec()).unwrap_err(),
            RunnerError::IsolationUnavailable
        );
    }

    #[test]
    fn refuses_backend_missing_one_hardening_capability() {
        assert_eq!(
            execute_isolated(&WeakIsolationBackend, &spec()).unwrap_err(),
            RunnerError::IsolationUnavailable
        );
    }

    #[test]
    fn accepts_results_within_enforced_limits() {
        let backend = TestBackend {
            measurements: measurements(),
        };
        assert!(execute_isolated(&backend, &spec()).is_ok());
    }

    #[test]
    fn permits_unavailable_kernel_measurements_without_fabricating_zeroes() {
        let mut measured = measurements();
        measured.peak_memory_bytes = None;
        measured.process_count = None;
        measured.cpu_usage_usec = None;
        measured.oom_kill_events = None;
        let backend = TestBackend {
            measurements: measured,
        };
        assert!(execute_isolated(&backend, &spec()).is_ok());
    }

    #[test]
    fn rejects_reported_resource_limit_breaches() {
        let mut measured = measurements();
        measured.peak_memory_bytes = Some(600 * 1024 * 1024);
        let backend = TestBackend {
            measurements: measured,
        };
        assert!(matches!(
            execute_isolated(&backend, &spec()),
            Err(RunnerError::LimitViolation(_))
        ));
    }
}
