use crate::podman_runsc;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscoveryError {
    Command(String),
    InvalidPid,
    MissingUnifiedEntry,
    MissingCgroup2Mount,
    OutsideMount,
    Io(String),
}

impl std::fmt::Display for DiscoveryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Command(value) => write!(f, "Podman inspect failed: {value}"),
            Self::InvalidPid => write!(f, "Podman returned an invalid container PID"),
            Self::MissingUnifiedEntry => write!(f, "container has no unified cgroup v2 entry"),
            Self::MissingCgroup2Mount => write!(f, "host mount table has no cgroup2 mount"),
            Self::OutsideMount => write!(
                f,
                "container cgroup path resolves outside the cgroup2 mount"
            ),
            Self::Io(value) => write!(f, "cannot resolve container cgroup: {value}"),
        }
    }
}

impl std::error::Error for DiscoveryError {}

pub fn discover(podman: &Path, container_name: &str) -> Result<PathBuf, DiscoveryError> {
    if container_name.is_empty()
        || container_name.chars().any(|character| {
            !(character.is_ascii_alphanumeric() || character == '-' || character == '_')
        })
    {
        return Err(DiscoveryError::Command(
            "container name contains unsupported characters".into(),
        ));
    }
    let mut command = Command::new(podman);
    podman_runsc::sanitize_podman_command(&mut command);
    let output = command
        .arg("--remote=false")
        .args(["inspect", "--format", "{{.State.Pid}}", container_name])
        .stdin(Stdio::null())
        .output()
        .map_err(|error| DiscoveryError::Command(error.to_string()))?;
    if !output.status.success() {
        return Err(DiscoveryError::Command(
            String::from_utf8_lossy(&output.stderr).trim().into(),
        ));
    }
    let pid = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u32>()
        .map_err(|_| DiscoveryError::InvalidPid)?;
    if pid == 0 {
        return Err(DiscoveryError::InvalidPid);
    }
    let cgroup = fs::read_to_string(format!("/proc/{pid}/cgroup"))
        .map_err(|error| DiscoveryError::Io(error.to_string()))?;
    let cgroup_path = parse_unified_path(&cgroup).ok_or(DiscoveryError::MissingUnifiedEntry)?;
    let mountinfo = fs::read_to_string("/proc/self/mountinfo")
        .map_err(|error| DiscoveryError::Io(error.to_string()))?;
    let (mount_root, mount_point) =
        parse_cgroup2_mount(&mountinfo).ok_or(DiscoveryError::MissingCgroup2Mount)?;
    let relative = cgroup_path
        .strip_prefix(&mount_root)
        .map_err(|_| DiscoveryError::OutsideMount)?;
    let mount_point = mount_point
        .canonicalize()
        .map_err(|error| DiscoveryError::Io(error.to_string()))?;
    let candidate = mount_point.join(relative.strip_prefix("/").unwrap_or(relative));
    let resolved = candidate
        .canonicalize()
        .map_err(|error| DiscoveryError::Io(error.to_string()))?;
    if !resolved.starts_with(&mount_point) {
        return Err(DiscoveryError::OutsideMount);
    }
    if !resolved.join("memory.current").is_file() {
        return Err(DiscoveryError::Io(
            "resolved directory lacks cgroup v2 memory.current".into(),
        ));
    }
    Ok(resolved)
}

fn parse_unified_path(content: &str) -> Option<PathBuf> {
    content.lines().find_map(|line| {
        let mut fields = line.splitn(3, ':');
        let hierarchy = fields.next()?;
        let controllers = fields.next()?;
        let path = fields.next()?;
        (hierarchy == "0"
            && controllers.is_empty()
            && path.starts_with('/')
            && !path.contains("/../"))
        .then(|| PathBuf::from(path))
    })
}

fn parse_cgroup2_mount(content: &str) -> Option<(PathBuf, PathBuf)> {
    content.lines().find_map(|line| {
        let (before, after) = line.split_once(" - ")?;
        let post: Vec<_> = after.split_whitespace().collect();
        if post.first().copied() != Some("cgroup2") {
            return None;
        }
        let fields: Vec<_> = before.split_whitespace().collect();
        Some((
            PathBuf::from(unescape_mount(fields.get(3)?)),
            PathBuf::from(unescape_mount(fields.get(4)?)),
        ))
    })
}

fn unescape_mount(value: &str) -> String {
    value
        .replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_unified_cgroup_entry() {
        assert_eq!(
            parse_unified_path("0::/user.slice/user-1000.slice/libpod-abc.scope\n"),
            Some(PathBuf::from(
                "/user.slice/user-1000.slice/libpod-abc.scope"
            ))
        );
        assert_eq!(parse_unified_path("2:cpu:/user.slice"), None);
    }

    #[test]
    fn parses_cgroup2_mount_and_unescapes_spaces() {
        let text =
            "29 23 0:26 / /sys/fs/cgroup rw,nosuid,nodev,noexec,relatime - cgroup2 cgroup rw\n";
        assert_eq!(
            parse_cgroup2_mount(text),
            Some((PathBuf::from("/"), PathBuf::from("/sys/fs/cgroup")))
        );
        assert_eq!(
            unescape_mount("/run/user/1000/a\\040b"),
            "/run/user/1000/a b"
        );
    }
}
