use crate::execution_runner::{ExecutionSpec, RunnerError};
use std::path::Path;

/// Build a rootless Podman invocation that delegates the container boundary to gVisor's
/// OCI runtime. This is a reviewed launch plan, not proof that the host is configured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PodmanRunscPlan {
    pub executable: String,
    pub args: Vec<String>,
    pub environment: Vec<(String, String)>,
}

impl PodmanRunscPlan {
    /// A redacted view suitable for CLI output and logs.
    pub fn redacted_args(&self) -> Vec<String> {
        let mut args = self.args.clone();
        for arg in &mut args {
            if let Some((key, _)) = arg.strip_prefix("--env=").and_then(|v| v.split_once('=')) {
                *arg = format!("--env={key}=<redacted>");
            }
        }
        args
    }
}

/// Produce an argv-only Podman command. No shell is involved and no host paths from
/// the workload specification are accepted. Artifact staging is deliberately a
/// separate trusted subsystem; until it exists, specs with inputs are rejected.
pub fn build_plan(
    spec: &ExecutionSpec,
    podman_binary: &str,
    runsc_binary: &str,
    seccomp_profile: &str,
) -> Result<PodmanRunscPlan, RunnerError> {
    crate::execution_runner::validate_spec(spec)?;
    for (label, value) in [
        ("Podman binary", podman_binary),
        ("runsc binary", runsc_binary),
        ("seccomp profile", seccomp_profile),
    ] {
        if !Path::new(value).is_absolute() {
            return Err(RunnerError::InvalidSpec(format!("{label} path must be absolute")));
        }
    }
    if !spec.inputs.is_empty() {
        return Err(RunnerError::InvalidSpec(
            "artifact input staging is not implemented; refusing host-path mounts".into(),
        ));
    }

    let cpu = format!("{:.3}", spec.limits.cpu_millis as f64 / 1000.0);
    let memory = spec.limits.memory_bytes.to_string();
    let timeout_seconds = spec.limits.wall_time_ms.saturating_add(999) / 1000;
    let mut args = vec![
        "run".into(),
        "--rm".into(),
        "--pull=never".into(),
        format!("--runtime={runsc_binary}"),
        "--runtime-flag=network=none".into(),
        "--runtime-flag=oci-seccomp".into(),
        "--network=none".into(),
        "--read-only".into(),
        "--read-only-tmpfs=false".into(),
        "--user=65534:65534".into(),
        "--userns=auto:size=65536".into(),
        "--cap-drop=ALL".into(),
        "--security-opt=no-new-privileges".into(),
        format!("--security-opt=seccomp={seccomp_profile}"),
        format!("--pids-limit={}", spec.limits.max_processes),
        format!("--memory={memory}"),
        format!("--cpus={cpu}"),
        format!("--timeout={timeout_seconds}"),
        "--tmpfs=/tmp:rw,noexec,nosuid,nodev,size=67108864".into(),
    ];
    let mut environment = Vec::with_capacity(spec.env.len());
    for (key, value) in &spec.env {
        args.push(format!("--env={key}={value}"));
        environment.push((key.clone(), value.clone()));
    }
    args.push(spec.image.clone());
    args.extend(spec.argv.iter().cloned());

    Ok(PodmanRunscPlan {
        executable: podman_binary.into(),
        args,
        environment,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_runner::{ExecutionLimits, InputMount, NetworkPolicy};
    use std::collections::BTreeMap;

    fn spec() -> ExecutionSpec {
        ExecutionSpec {
            execution_id: "plan-1".into(),
            image: format!("registry.example/checker@sha256:{}", "a".repeat(64)),
            argv: vec!["/usr/local/bin/check".into(), "--suite".into()],
            env: BTreeMap::from([("CI".into(), "true".into()), ("TOKEN".into(), "secret".into())]),
            inputs: vec![],
            limits: ExecutionLimits {
                cpu_millis: 1500,
                memory_bytes: 268435456,
                wall_time_ms: 12500,
                max_processes: 24,
                max_output_bytes: 4096,
            },
            network: NetworkPolicy::Deny,
        }
    }

    #[test]
    fn plan_enables_required_container_controls() {
        let plan = build_plan(&spec(), "/usr/bin/podman", "/usr/bin/runsc", "/etc/harness/seccomp.json").unwrap();
        for required in [
            "--pull=never",
            "--runtime=/usr/bin/runsc",
            "--runtime-flag=network=none",
            "--runtime-flag=oci-seccomp",
            "--network=none",
            "--read-only",
            "--read-only-tmpfs=false",
            "--user=65534:65534",
            "--userns=auto",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges",
            "--security-opt=seccomp=/etc/harness/seccomp.json",
            "--pids-limit=24",
            "--memory=268435456",
            "--cpus=1.500",
            "--timeout=13",
        ] {
            assert!(plan.args.iter().any(|arg| arg == required), "missing {required}");
        }
        assert_eq!(plan.args.last().unwrap(), "--suite");
    }

    #[test]
    fn refuses_relative_runtime_and_seccomp_paths() {
        assert!(build_plan(&spec(), "podman", "/usr/bin/runsc", "/etc/harness/seccomp.json").is_err());
        assert!(build_plan(&spec(), "/usr/bin/podman", "runsc", "/etc/harness/seccomp.json").is_err());
        assert!(build_plan(&spec(), "/usr/bin/podman", "/usr/bin/runsc", "seccomp.json").is_err());
    }

    #[test]
    fn refuses_unstaged_artifact_mounts() {
        let mut spec = spec();
        spec.inputs.push(InputMount {
            artifact_uri: "artifact://source.tar".into(),
            sha256: "b".repeat(64),
            target: "/workspace/source".into(),
        });
        assert!(build_plan(&spec, "/usr/bin/podman", "/usr/bin/runsc", "/etc/harness/seccomp.json").is_err());
    }

    #[test]
    fn redacts_environment_values_from_logs() {
        let plan = build_plan(&spec(), "/usr/bin/podman", "/usr/bin/runsc", "/etc/harness/seccomp.json").unwrap();
        let redacted = plan.redacted_args();
        assert!(redacted.iter().any(|arg| arg == "--env=TOKEN=<redacted>"));
        assert!(!redacted.iter().any(|arg| arg.contains("secret")));
        assert!(plan.environment.iter().any(|(key, value)| key == "TOKEN" && value == "secret"));
    }
}
