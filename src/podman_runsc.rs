use crate::artifact_staging::StagedInput;
use crate::execution_registry::ExecutionRegistry;
use crate::execution_runner::{ExecutionSpec, RunnerError};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, env, fmt, path::Path, process::Command};

/// Prevent ambient environment variables from redirecting an explicitly local
/// Podman invocation or loading user-selected configuration into the runner.
pub fn sanitize_podman_command(command: &mut Command) {
    const ALLOWED_HOST_ENV: &[&str] = &[
        "HOME",
        "USER",
        "LOGNAME",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
        "XDG_RUNTIME_DIR",
        "DBUS_SESSION_BUS_ADDRESS",
        "LANG",
        "LC_ALL",
        "TZ",
    ];

    let host_environment: BTreeMap<_, _> = ALLOWED_HOST_ENV
        .iter()
        .filter_map(|key| env::var_os(key).map(|value| (*key, value)))
        .collect();

    command.env_clear();
    command.env(
        "PATH",
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
    );
    command.env("TMPDIR", "/tmp");
    command.envs(host_environment);
}

#[derive(Clone, PartialEq, Eq)]
pub struct PodmanRunscPlan {
    pub executable: String,
    pub args: Vec<String>,
    pub container_name: String,
    pub execution_digest: String,
}

impl fmt::Debug for PodmanRunscPlan {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PodmanRunscPlan")
            .field("executable", &self.executable)
            .field("args", &self.redacted_args())
            .field("container_name", &self.container_name)
            .field("execution_digest", &self.execution_digest)
            .finish()
    }
}

impl PodmanRunscPlan {
    pub fn redacted_args(&self) -> Vec<String> {
        self.args
            .iter()
            .map(|argument| {
                argument
                    .strip_prefix("--env=")
                    .and_then(|value| value.split_once('='))
                    .map(|(key, _)| format!("--env={key}=<redacted>"))
                    .unwrap_or_else(|| argument.clone())
            })
            .collect()
    }
}

/// Build a launch plan only when no inputs are requested. Use
/// build_plan_with_staged_inputs after resolving and verifying artifact references.
pub fn build_plan(
    spec: &ExecutionSpec,
    podman_binary: &str,
    runsc_binary: &str,
    seccomp_profile: &str,
) -> Result<PodmanRunscPlan, RunnerError> {
    if !spec.inputs.is_empty() {
        return Err(RunnerError::InvalidSpec(
            "artifact inputs must be resolved and digest-verified before planning mounts".into(),
        ));
    }
    build_plan_with_staged_inputs(
        spec,
        podman_binary,
        runsc_binary,
        seccomp_profile,
        Path::new("/"),
        &[],
    )
}

pub fn build_plan_with_staged_inputs(
    spec: &ExecutionSpec,
    podman_binary: &str,
    runsc_binary: &str,
    seccomp_profile: &str,
    staging_root: &Path,
    staged_inputs: &[StagedInput],
) -> Result<PodmanRunscPlan, RunnerError> {
    crate::execution_runner::validate_spec(spec)?;
    for (label, value) in [
        ("Podman binary", podman_binary),
        ("runsc binary", runsc_binary),
        ("seccomp profile", seccomp_profile),
    ] {
        if !Path::new(value).is_absolute()
            || value.contains(',')
            || value.contains(':')
            || value.contains('\0')
            || value.contains('\n')
            || value.contains('\r')
        {
            return Err(RunnerError::InvalidSpec(format!(
                "{label} path must be absolute and must not contain Podman option delimiters"
            )));
        }
    }
    if staged_inputs.len() != spec.inputs.len() {
        return Err(RunnerError::InvalidSpec(
            "every declared input must have a verified staged artifact".into(),
        ));
    }
    let canonical_staging_root = if staged_inputs.is_empty() {
        None
    } else {
        Some(
            staging_root
                .canonicalize()
                .map_err(|e| RunnerError::Backend(format!("cannot resolve staging root: {e}")))?,
        )
    };
    for (input, staged) in spec.inputs.iter().zip(staged_inputs) {
        let metadata = std::fs::symlink_metadata(&staged.host_path)
            .map_err(|e| RunnerError::Backend(format!("cannot inspect staged artifact: {e}")))?;
        let canonical_path = staged
            .host_path
            .canonicalize()
            .map_err(|e| RunnerError::Backend(format!("cannot resolve staged artifact: {e}")))?;
        if input.sha256 != staged.sha256
            || input.target != staged.target
            || staged.host_path.to_string_lossy().contains(':')
            || staged.host_path.to_string_lossy().contains(',')
            || staged.target.contains(':')
            || staged.target.contains(',')
            || metadata.file_type().is_symlink()
            || !metadata.is_file()
            || !canonical_path.starts_with(
                canonical_staging_root
                    .as_ref()
                    .expect("root for staged inputs"),
            )
        {
            return Err(RunnerError::InvalidSpec(
                "staged artifact does not match its declared input or staging boundary".into(),
            ));
        }
    }

    let name_digest = Sha256::digest(spec.execution_id.as_bytes());
    let container_name = ExecutionRegistry::container_name_for(&spec.execution_id)
        .map_err(RunnerError::InvalidSpec)?;
    let execution_digest = hex_prefix(&name_digest, 64);
    let cpu = format!("{:.3}", spec.limits.cpu_millis as f64 / 1000.0);
    let memory = spec.limits.memory_bytes.to_string();
    let timeout_seconds = spec.limits.wall_time_ms.saturating_add(999) / 1000;
    let mut args = vec![
        "run".into(),
        "--rm".into(),
        format!("--name={container_name}"),
        "--label=io.harness-arena.managed=true".into(),
        format!("--label=io.harness-arena.execution-sha256={execution_digest}"),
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
    for staged in staged_inputs {
        args.push(format!(
            "--volume={}:{}:ro,rprivate",
            staged.host_path.display(),
            staged.target
        ));
    }
    for (key, value) in &spec.env {
        args.push(format!("--env={key}={value}"));
    }
    args.push(spec.image.clone());
    args.extend(spec.argv.iter().cloned());

    Ok(PodmanRunscPlan {
        executable: podman_binary.into(),
        args,
        container_name,
        execution_digest,
    })
}

fn hex_prefix(bytes: &[u8], length: usize) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(length);
    for byte in bytes.iter().take(length / 2) {
        output.push(DIGITS[(byte >> 4) as usize] as char);
        output.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    output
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
            env: BTreeMap::from([
                ("CI".into(), "true".into()),
                ("TOKEN".into(), "secret".into()),
            ]),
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
        let plan = build_plan(
            &spec(),
            "/usr/bin/podman",
            "/usr/bin/runsc",
            "/etc/harness/seccomp.json",
        )
        .unwrap();
        for required in [
            "--pull=never",
            "--label=io.harness-arena.managed=true",
            &format!(
                "--label=io.harness-arena.execution-sha256={}",
                hex_prefix(&Sha256::digest(spec().execution_id.as_bytes()), 64)
            ),
            "--runtime=/usr/bin/runsc",
            "--runtime-flag=network=none",
            "--runtime-flag=oci-seccomp",
            "--network=none",
            "--read-only",
            "--read-only-tmpfs=false",
            "--user=65534:65534",
            "--userns=auto:size=65536",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges",
            "--security-opt=seccomp=/etc/harness/seccomp.json",
            "--pids-limit=24",
            "--memory=268435456",
            "--cpus=1.500",
            "--timeout=13",
        ] {
            assert!(
                plan.args.iter().any(|arg| arg == required),
                "missing {required}"
            );
        }
        assert!(plan.container_name.starts_with("harness-"));
        assert!(plan
            .args
            .iter()
            .any(|arg| arg == "--label=io.harness-arena.managed=true"));
        assert!(plan
            .args
            .iter()
            .any(|arg| arg.starts_with("--label=io.harness-arena.execution-sha256=")));
        assert!(plan
            .args
            .iter()
            .any(|arg| arg == &format!("--name={}", plan.container_name)));
        assert_eq!(plan.args.last().unwrap(), "--suite");
    }

    #[cfg(unix)]
    #[test]
    fn sanitize_clears_arbitrary_ambient_host_variables() {
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(r#"printf '%s' "${HARNESS_ARENA_UNTRUSTED_TEST_ENV-unset}""#);
        command.env("HARNESS_ARENA_UNTRUSTED_TEST_ENV", "ambient-secret");
        sanitize_podman_command(&mut command);
        let output = command.output().unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"unset");
    }

    #[cfg(unix)]
    #[test]
    fn sanitize_removes_remote_and_config_overrides_from_host_commands() {
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                r#"printf '%s\n' "${CONTAINER_HOST-unset}" "${DOCKER_HOST-unset}" "${CONTAINERS_CONF-unset}""#,
            ])
            .env("CONTAINER_HOST", "tcp://untrusted.example")
            .env("DOCKER_HOST", "unix:///tmp/remote.sock")
            .env("CONTAINERS_CONF", "/tmp/untrusted-containers.conf");
        sanitize_podman_command(&mut command);
        let output = command.output().unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"unset\nunset\nunset\n");
    }

    #[test]
    fn refuses_relative_runtime_and_seccomp_paths() {
        assert!(build_plan(
            &spec(),
            "podman",
            "/usr/bin/runsc",
            "/etc/harness/seccomp.json"
        )
        .is_err());
        assert!(build_plan(
            &spec(),
            "/usr/bin/podman",
            "runsc",
            "/etc/harness/seccomp.json"
        )
        .is_err());
        assert!(build_plan(&spec(), "/usr/bin/podman", "/usr/bin/runsc", "seccomp.json").is_err());
    }

    #[test]
    fn refuses_inputs_without_staging() {
        let mut spec = spec();
        spec.inputs.push(InputMount {
            artifact_uri: "artifact://source.tar".into(),
            sha256: "b".repeat(64),
            target: "/workspace/source".into(),
        });
        assert!(build_plan(
            &spec,
            "/usr/bin/podman",
            "/usr/bin/runsc",
            "/etc/harness/seccomp.json"
        )
        .is_err());
    }

    #[test]
    fn adds_only_matching_read_only_staged_mounts() {
        let mut spec = spec();
        let digest = "b".repeat(64);
        spec.inputs.push(InputMount {
            artifact_uri: "artifact://source.tar".into(),
            sha256: digest.clone(),
            target: "/workspace/source".into(),
        });
        let root = std::env::temp_dir().join(format!("harness-plan-test-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("source.blob");
        std::fs::write(&path, b"staged").unwrap();
        let staged = StagedInput {
            host_path: path.clone(),
            target: "/workspace/source".into(),
            sha256: digest,
        };
        let plan = build_plan_with_staged_inputs(
            &spec,
            "/usr/bin/podman",
            "/usr/bin/runsc",
            "/etc/harness/seccomp.json",
            &root,
            &[staged],
        )
        .unwrap();
        assert!(plan.args.iter().any(|arg| arg
            == &format!("--volume={}: /workspace/source:ro,rprivate", path.display())
                .replace(": ", ":")));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn redacts_environment_values_from_logs() {
        let plan = build_plan(
            &spec(),
            "/usr/bin/podman",
            "/usr/bin/runsc",
            "/etc/harness/seccomp.json",
        )
        .unwrap();
        let redacted = plan.redacted_args();
        assert!(redacted.iter().any(|arg| arg == "--env=TOKEN=<redacted>"));
        assert!(!redacted.iter().any(|arg| arg.contains("secret")));
        assert!(plan.args.iter().any(|arg| arg == "--env=TOKEN=secret"));
        assert!(!format!("{plan:?}").contains("secret"));
    }
}
