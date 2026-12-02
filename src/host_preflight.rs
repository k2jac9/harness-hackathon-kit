use serde_json::Value;
use std::{
    fs::{self, OpenOptions},
    io::Read,
    os::unix::{
        fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
        process::CommandExt,
    },
    path::Path,
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub name: &'static str,
    pub passed: bool,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub checks: Vec<Check>,
}

impl Report {
    pub fn passed(&self) -> bool {
        self.checks.iter().all(|check| check.passed)
    }
}

pub fn run(podman: &Path, runsc: &Path, seccomp: &Path) -> Report {
    let mut checks = Vec::new();
    executable(&mut checks, "Podman binary", podman);
    executable(&mut checks, "gVisor runsc binary", runsc);

    let profile = read_seccomp_profile(seccomp).ok();
    checks.push(Check {
        name: "Seccomp profile",
        passed: matches!(profile, Some(Value::Object(_))),
        detail: format!("{} must be readable JSON object", seccomp.display()),
    });

    let uid_map = fs::read_to_string("/proc/self/uid_map").unwrap_or_default();
    let host_mapping =
        uid_map
            .lines()
            .next()
            .and_then(parse_map)
            .is_some_and(|(inside, outside, len)| {
                inside == 0
                    && ((outside == 0 && len >= u32::MAX as u64) || (outside != 0 && len > 0))
            });
    checks.push(Check {
        name: "User namespace mapping",
        passed: host_mapping,
        detail: if host_mapping {
            "host user namespace mapping is readable; rootless Podman creates the container mapping"
                .into()
        } else {
            "host user namespace mapping could not be confirmed".into()
        },
    });

    let userns = fs::read_to_string("/proc/sys/user/max_user_namespaces")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .is_some_and(|value| value > 0);
    checks.push(Check {
        name: "User namespace availability",
        passed: userns,
        detail: format!("max_user_namespaces > 0: {userns}"),
    });

    check_subordinate_ids(&mut checks);

    let controllers = fs::read_to_string("/sys/fs/cgroup/cgroup.controllers").unwrap_or_default();
    let cgroups = ["cpu", "memory", "pids"].iter().all(|required| {
        controllers
            .split_whitespace()
            .any(|value| value == *required)
    });
    checks.push(Check {
        name: "cgroup v2 controllers",
        passed: cgroups,
        detail: format!("available: {}", controllers.trim()),
    });

    let mut podman_info = Command::new(podman);
    crate::podman_runsc::sanitize_podman_command(&mut podman_info);
    podman_info
        .arg("--remote=false")
        .args(["info", "--format", "json"]);
    let info = bounded_output(&mut podman_info, 1024 * 1024);
    match info {
        Ok(output) if output.status.success() => {
            match serde_json::from_slice::<Value>(&output.stdout) {
                Ok(json) => {
                    let rootless = json
                        .pointer("/host/security/rootless")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    checks.push(Check {
                        name: "Podman rootless mode",
                        passed: rootless,
                        detail: format!("reported rootless={rootless}"),
                    });
                    let version = json
                        .pointer("/host/cgroupVersion")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    checks.push(Check {
                        name: "Podman cgroup version",
                        passed: version == "v2",
                        detail: format!("reported cgroup version {version}"),
                    });
                }
                Err(error) => checks.push(Check {
                    name: "Podman info JSON",
                    passed: false,
                    detail: error.to_string(),
                }),
            }
        }
        Ok(output) => checks.push(Check {
            name: "Podman info",
            passed: false,
            detail: format!(
                "exit {}; {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        }),
        Err(error) => checks.push(Check {
            name: "Podman info",
            passed: false,
            detail: error.to_string(),
        }),
    }

    let mut runsc_version = Command::new(runsc);
    crate::podman_runsc::sanitize_podman_command(&mut runsc_version);
    runsc_version.arg("--version");
    match bounded_output(&mut runsc_version, 64 * 1024) {
        Ok(output) if output.status.success() => checks.push(Check {
            name: "gVisor runtime",
            passed: true,
            detail: String::from_utf8_lossy(&output.stdout).trim().into(),
        }),
        Ok(output) => checks.push(Check {
            name: "gVisor runtime",
            passed: false,
            detail: format!(
                "exit {}; {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        }),
        Err(error) => checks.push(Check {
            name: "gVisor runtime",
            passed: false,
            detail: error.to_string(),
        }),
    }

    Report { checks }
}

pub(crate) fn read_seccomp_profile(path: &Path) -> Result<Value, String> {
    const MAX_PROFILE_BYTES: u64 = 1024 * 1024;
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = options
        .open(path)
        .map_err(|error| format!("cannot safely open seccomp profile: {error}"))?;
    let metadata = file
        .metadata()
        .map_err(|error| format!("cannot inspect seccomp profile: {error}"))?;
    if !metadata.is_file() || metadata.len() > MAX_PROFILE_BYTES {
        return Err("seccomp profile must be a regular file no larger than 1 MiB".into());
    }
    let uid = metadata.uid();
    if uid != 0 && uid != unsafe { libc::geteuid() } {
        return Err("seccomp profile must be owned by root or the runner user".into());
    }
    if metadata.mode() & 0o022 != 0 {
        return Err("seccomp profile must not be group- or world-writable".into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_PROFILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read seccomp profile: {error}"))?;
    if bytes.len() as u64 > MAX_PROFILE_BYTES {
        return Err("seccomp profile exceeds the 1 MiB read limit".into());
    }
    let value = serde_json::from_slice::<Value>(&bytes)
        .map_err(|error| format!("seccomp profile is not valid JSON: {error}"))?;
    if !value.is_object() {
        return Err("seccomp profile must be a JSON object".into());
    }
    let default_action = value.get("defaultAction").and_then(Value::as_str);
    if !matches!(
        default_action,
        Some(
            "SCMP_ACT_ERRNO"
                | "SCMP_ACT_KILL"
                | "SCMP_ACT_KILL_PROCESS"
                | "SCMP_ACT_TRAP"
        )
    ) {
        return Err(
            "seccomp profile defaultAction must deny unlisted syscalls (SCMP_ACT_ERRNO, SCMP_ACT_KILL, SCMP_ACT_KILL_PROCESS, or SCMP_ACT_TRAP)"
                .into(),
        );
    }
    Ok(value)
}

pub(crate) fn kill_process_group(pid: u32) {
    // Kill descendants as well as the direct host-probe child; otherwise an
    // inherited pipe handle can keep reader threads blocked after a timeout.
    unsafe {
        libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
    }
}

fn read_pipe(pipe: impl Read, limit: usize) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    pipe.take((limit + 1) as u64).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Capture bounded output and enforce a wall-clock deadline for host tools.
pub(crate) fn bounded_output(command: &mut Command, max_output: usize) -> Result<Output, String> {
    bounded_output_with_timeout(command, max_output, Duration::from_secs(10))
}

fn bounded_output_with_timeout(
    command: &mut Command,
    max_output: usize,
    timeout: Duration,
) -> Result<Output, String> {
    if max_output == 0 || timeout.is_zero() {
        return Err("host command output limit and timeout must be positive".into());
    }
    command.process_group(0);
    let mut child: Child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("cannot start host preflight command: {error}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "host command stdout pipe is unavailable".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "host command stderr pipe is unavailable".to_string())?;
    let stdout_reader = thread::spawn(move || read_pipe(stdout, max_output));
    let stderr_reader = thread::spawn(move || read_pipe(stderr, max_output));
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                kill_process_group(child.id());
                break status;
            }
            Ok(None) if started.elapsed() < timeout => {
                thread::sleep(Duration::from_millis(10));
            }
            Ok(None) => {
                kill_process_group(child.id());
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Err("host preflight command exceeded its deadline".into());
            }
            Err(error) => {
                kill_process_group(child.id());
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Err(format!("cannot supervise host preflight command: {error}"));
            }
        }
    };
    let stdout = stdout_reader
        .join()
        .map_err(|_| "host stdout reader panicked".to_string())?
        .map_err(|error| format!("cannot read host stdout: {error}"))?;
    let stderr = stderr_reader
        .join()
        .map_err(|_| "host stderr reader panicked".to_string())?
        .map_err(|error| format!("cannot read host stderr: {error}"))?;
    if stdout.len().saturating_add(stderr.len()) > max_output {
        return Err(format!(
            "host preflight output exceeded the {}-byte capture limit",
            max_output
        ));
    }
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

fn executable(checks: &mut Vec<Check>, name: &'static str, path: &Path) {
    let passed = fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0);
    checks.push(Check {
        name,
        passed,
        detail: if passed {
            format!("{} exists and is executable", path.display())
        } else {
            format!("{} is missing or not executable", path.display())
        },
    });
}

fn parse_map(line: &str) -> Option<(u64, u64, u64)> {
    let mut parts = line.split_whitespace();
    Some((
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    ))
}

fn check_subordinate_ids(checks: &mut Vec<Check>) {
    let uid = fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find(|line| line.starts_with("Uid:"))
                .and_then(|line| line.split_whitespace().nth(1)?.parse::<u32>().ok())
        });
    let username = uid.and_then(|uid| {
        fs::read_to_string("/etc/passwd").ok().and_then(|passwd| {
            passwd.lines().find_map(|line| {
                let fields: Vec<_> = line.split(':').collect();
                (fields.len() >= 3 && fields[2].parse::<u32>().ok() == Some(uid))
                    .then(|| fields[0].to_owned())
            })
        })
    });
    let valid = username.as_deref().is_some_and(|name| {
        has_subordinate_range("/etc/subuid", name) && has_subordinate_range("/etc/subgid", name)
    });
    checks.push(Check {
        name: "Subordinate UID/GID ranges",
        passed: valid,
        detail: if valid {
            format!("65536+ subordinate IDs found for {}", username.unwrap())
        } else {
            "cannot confirm 65536+ subordinate UID and GID ranges for current user".into()
        },
    });
}

fn has_subordinate_range(path: &str, username: &str) -> bool {
    fs::read_to_string(path).ok().is_some_and(|content| {
        content.lines().any(|line| {
            let fields: Vec<_> = line.split(':').collect();
            fields.len() == 3
                && fields[0] == username
                && fields[1].parse::<u64>().is_ok()
                && fields[2].parse::<u64>().is_ok_and(|length| length >= 65536)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_initial_host_user_namespace_for_rootless_podman() {
        assert_eq!(parse_map("0 0 4294967295"), Some((0, 0, 4294967295)));
        assert_eq!(parse_map("0 1000 65536"), Some((0, 1000, 65536)));
    }

    #[test]
    fn seccomp_profile_uses_a_regular_private_non_symlink_file() {
        let root = std::env::temp_dir().join(format!(
            "harness-seccomp-profile-{}-regular",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let profile = root.join("profile.json");
        fs::write(&profile, br#"{"defaultAction":"SCMP_ACT_ERRNO"}"#).unwrap();
        let parsed = read_seccomp_profile(&profile).unwrap();
        assert!(parsed.is_object());

        #[cfg(unix)]
        {
            let link = root.join("profile-link.json");
            std::os::unix::fs::symlink(&profile, &link).unwrap();
            assert!(read_seccomp_profile(&link).is_err());
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn seccomp_profile_rejects_permissive_or_missing_default_action() {
        let root = std::env::temp_dir().join(format!(
            "harness-seccomp-profile-{}-deny",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let profile = root.join("profile.json");

        fs::write(&profile, br#"{"defaultAction":"SCMP_ACT_ALLOW"}"#).unwrap();
        let permissive = read_seccomp_profile(&profile).unwrap_err();
        assert!(permissive.contains("defaultAction must deny"));

        fs::write(&profile, b"{}").unwrap();
        let missing = read_seccomp_profile(&profile).unwrap_err();
        assert!(missing.contains("defaultAction must deny"));

        fs::write(&profile, br#"{"defaultAction":"SCMP_ACT_ERRNO"}"#).unwrap();
        assert!(read_seccomp_profile(&profile).is_ok());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn seccomp_profile_rejects_oversized_and_non_object_json() {
        let root = std::env::temp_dir().join(format!(
            "harness-seccomp-profile-{}-bounds",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let profile = root.join("profile.json");
        fs::write(&profile, b"[]").unwrap();
        assert!(read_seccomp_profile(&profile).is_err());
        fs::write(&profile, vec![b' '; 1024 * 1024 + 1]).unwrap();
        assert!(read_seccomp_profile(&profile).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bounded_output_rejects_excessive_stdout_and_stderr() {
        let mut stdout = Command::new("/bin/sh");
        stdout.args(["-c", "printf 123456"]);
        assert!(bounded_output_with_timeout(&mut stdout, 4, Duration::from_secs(1)).is_err());

        let mut stderr = Command::new("/bin/sh");
        stderr.args(["-c", "printf 123456 >&2"]);
        assert!(bounded_output_with_timeout(&mut stderr, 4, Duration::from_secs(1)).is_err());
    }

    #[test]
    fn bounded_output_terminates_commands_after_deadline() {
        let mut command = Command::new("/bin/sleep");
        command.arg("2");
        let started = Instant::now();
        let error =
            bounded_output_with_timeout(&mut command, 1024, Duration::from_millis(25)).unwrap_err();
        assert!(error.contains("deadline"));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn bounded_output_kills_descendants_after_parent_exits() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 20 & exit 0"]);
        let started = Instant::now();
        let output =
            bounded_output_with_timeout(&mut command, 1024, Duration::from_millis(100)).unwrap();
        assert!(output.status.success());
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn bounded_output_kills_descendants_on_timeout() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 20 & wait"]);
        let started = Instant::now();
        let result = bounded_output_with_timeout(&mut command, 1024, Duration::from_millis(25));
        assert!(result.is_err());
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn bounded_output_rejects_zero_limits() {
        let mut command = Command::new("/bin/true");
        assert!(bounded_output_with_timeout(&mut command, 0, Duration::from_secs(1)).is_err());
        assert!(bounded_output_with_timeout(&mut command, 1, Duration::ZERO).is_err());
    }

    #[test]
    fn parses_user_namespace_mapping() {
        assert_eq!(parse_map("0 1000 65536"), Some((0, 1000, 65536)));
        assert_eq!(parse_map("bad map"), None);
    }
}
