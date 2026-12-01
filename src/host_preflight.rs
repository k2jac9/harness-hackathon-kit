use serde_json::Value;
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::{Command, Stdio}};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check { pub name: &'static str, pub passed: bool, pub detail: String }
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report { pub checks: Vec<Check> }
impl Report { pub fn passed(&self) -> bool { self.checks.iter().all(|check| check.passed) } }

pub fn run(podman: &Path, runsc: &Path, seccomp: &Path) -> Report {
    let mut checks = Vec::new();
    executable(&mut checks, "Podman binary", podman);
    executable(&mut checks, "gVisor runsc binary", runsc);
    let profile = fs::read(seccomp).ok().and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    checks.push(Check { name: "Seccomp profile", passed: matches!(profile, Some(Value::Object(_))), detail: format!("{} must be readable JSON object", seccomp.display()) });
    let uid_map = fs::read_to_string("/proc/self/uid_map").unwrap_or_default();
    let mapped = uid_map.lines().next().and_then(parse_map).is_some_and(|(inside,outside,len)| inside == 0 && outside != 0 && len > 0);
    checks.push(Check { name: "User namespace mapping", passed: mapped, detail: if mapped { "non-initial user namespace mapping found".into() } else { "rootless user namespace mapping not confirmed".into() } });
    let userns = fs::read_to_string("/proc/sys/user/max_user_namespaces").ok().and_then(|v| v.trim().parse::<u64>().ok()).is_some_and(|v| v > 0);
    checks.push(Check { name: "User namespace availability", passed: userns, detail: format!("max_user_namespaces > 0: {userns}") });
    let controllers = fs::read_to_string("/sys/fs/cgroup/cgroup.controllers").unwrap_or_default();
    let cgroups = ["cpu","memory","pids"].iter().all(|required| controllers.split_whitespace().any(|v| v == *required));
    checks.push(Check { name: "cgroup v2 controllers", passed: cgroups, detail: format!("available: {}", controllers.trim()) });
    let info = Command::new(podman).args(["info","--format","json"]).stdin(Stdio::null()).output();
    match info {
        Ok(output) if output.status.success() => match serde_json::from_slice::<Value>(&output.stdout) {
            Ok(json) => {
                let rootless = json.pointer("/host/security/rootless").and_then(Value::as_bool).unwrap_or(false);
                checks.push(Check { name: "Podman rootless mode", passed: rootless, detail: format!("reported rootless={rootless}") });
                let version = json.pointer("/host/cgroupVersion").and_then(Value::as_str).unwrap_or("unknown");
                checks.push(Check { name: "Podman cgroup version", passed: version == "v2", detail: format!("reported cgroup version {version}") });
            },
            Err(error) => checks.push(Check { name: "Podman info JSON", passed: false, detail: error.to_string() })
        },
        Ok(output) => checks.push(Check { name: "Podman info", passed: false, detail: format!("exit {}; {}", output.status, String::from_utf8_lossy(&output.stderr).trim()) }),
        Err(error) => checks.push(Check { name: "Podman info", passed: false, detail: error.to_string() })
    }
    match Command::new(runsc).arg("--version").stdin(Stdio::null()).output() {
        Ok(output) if output.status.success() => checks.push(Check { name: "gVisor runtime", passed: true, detail: String::from_utf8_lossy(&output.stdout).trim().into() }),
        Ok(output) => checks.push(Check { name: "gVisor runtime", passed: false, detail: format!("exit {}; {}", output.status, String::from_utf8_lossy(&output.stderr).trim()) }),
        Err(error) => checks.push(Check { name: "gVisor runtime", passed: false, detail: error.to_string() })
    }
    Report { checks }
}

fn executable(checks: &mut Vec<Check>, name: &'static str, path: &Path) {
    let passed = fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    checks.push(Check { name, passed, detail: if passed { format!("{} exists and is executable", path.display()) } else { format!("{} is missing or not executable", path.display()) } });
}
fn parse_map(line: &str) -> Option<(u64,u64,u64)> {
    let mut parts = line.split_whitespace();
    Some((parts.next()?.parse().ok()?,parts.next()?.parse().ok()?,parts.next()?.parse().ok()?))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn parses_user_namespace_mapping() {
        assert_eq!(parse_map("0 1000 65536"),Some((0,1000,65536)));
        assert_eq!(parse_map("bad map"),None);
    }
}
