use std::{collections::HashMap, fs, path::Path};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CgroupV2Snapshot {
    pub memory_current_bytes: u64,
    pub memory_peak_bytes: u64,
    pub process_count_current: u64,
    pub process_count_peak: u64,
    pub cpu_usage_usec: u64,
    pub oom_events: u64,
    pub oom_kill_events: u64,
    pub memory_limit_events: u64,
    pub process_limit_events: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CgroupReadError {
    MissingFile(&'static str),
    Io(String),
    Malformed(&'static str),
    MissingKey {
        file: &'static str,
        key: &'static str,
    },
}

impl std::fmt::Display for CgroupReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingFile(file) => write!(f, "required cgroup v2 file is missing: {file}"),
            Self::Io(message) => write!(f, "cannot read cgroup v2 metrics: {message}"),
            Self::Malformed(file) => write!(f, "malformed cgroup v2 metrics file: {file}"),
            Self::MissingKey { file, key } => {
                write!(f, "cgroup v2 file {file} is missing key {key}")
            }
        }
    }
}

impl std::error::Error for CgroupReadError {}

/// Read authoritative kernel-maintained cgroup v2 counters. This deliberately
/// requires all files instead of silently substituting zero for unavailable data.
pub fn read_snapshot(directory: &Path) -> Result<CgroupV2Snapshot, CgroupReadError> {
    let memory_current = read_number(directory, "memory.current")?;
    let memory_peak = read_number(directory, "memory.peak")?;
    let process_count = read_number(directory, "pids.current")?;
    let process_count_peak = read_number(directory, "pids.peak")?;
    let cpu = read_key_values(directory, "cpu.stat")?;
    let memory_events = read_key_values(directory, "memory.events")?;
    let process_events = read_key_values(directory, "pids.events")?;

    Ok(CgroupV2Snapshot {
        memory_current_bytes: memory_current,
        memory_peak_bytes: memory_peak,
        process_count_current: process_count,
        process_count_peak,
        cpu_usage_usec: required(&cpu, "cpu.stat", "usage_usec")?,
        oom_events: required(&memory_events, "memory.events", "oom")?,
        oom_kill_events: required(&memory_events, "memory.events", "oom_kill")?,
        memory_limit_events: required(&memory_events, "memory.events", "max")?,
        process_limit_events: required(&process_events, "pids.events", "max")?,
    })
}

fn read_text(directory: &Path, name: &'static str) -> Result<String, CgroupReadError> {
    fs::read_to_string(directory.join(name)).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            CgroupReadError::MissingFile(name)
        } else {
            CgroupReadError::Io(format!("{name}: {error}"))
        }
    })
}

fn read_number(directory: &Path, name: &'static str) -> Result<u64, CgroupReadError> {
    read_text(directory, name)?
        .trim()
        .parse()
        .map_err(|_| CgroupReadError::Malformed(name))
}

fn read_key_values(
    directory: &Path,
    name: &'static str,
) -> Result<HashMap<String, u64>, CgroupReadError> {
    let content = read_text(directory, name)?;
    let mut values = HashMap::new();
    for line in content.lines() {
        let mut parts = line.split_whitespace();
        let key = parts.next().ok_or(CgroupReadError::Malformed(name))?;
        let value = parts.next().ok_or(CgroupReadError::Malformed(name))?;
        if parts.next().is_some() {
            return Err(CgroupReadError::Malformed(name));
        }
        let parsed = value
            .parse()
            .map_err(|_| CgroupReadError::Malformed(name))?;
        if values.insert(key.to_owned(), parsed).is_some() {
            return Err(CgroupReadError::Malformed(name));
        }
    }
    Ok(values)
}

fn required(
    values: &HashMap<String, u64>,
    file: &'static str,
    key: &'static str,
) -> Result<u64, CgroupReadError> {
    values
        .get(key)
        .copied()
        .ok_or(CgroupReadError::MissingKey { file, key })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };
    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn fixture() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "harness-cgroup-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("memory.current"), "4096\n").unwrap();
        fs::write(path.join("memory.peak"), "8192\n").unwrap();
        fs::write(path.join("pids.current"), "3\n").unwrap();
        fs::write(path.join("pids.peak"), "5\n").unwrap();
        fs::write(
            path.join("cpu.stat"),
            "usage_usec 2500\nuser_usec 1800\nsystem_usec 700\n",
        )
        .unwrap();
        fs::write(
            path.join("memory.events"),
            "low 0\nhigh 0\nmax 1\noom 0\noom_kill 0\n",
        )
        .unwrap();
        fs::write(path.join("pids.events"), "max 0\n").unwrap();
        path
    }

    #[test]
    fn reads_kernel_counters_without_inventing_values() {
        let path = fixture();
        let snapshot = read_snapshot(&path).unwrap();
        assert_eq!(snapshot.memory_peak_bytes, 8192);
        assert_eq!(snapshot.process_count_current, 3);
        assert_eq!(snapshot.process_count_peak, 5);
        assert_eq!(snapshot.cpu_usage_usec, 2500);
        assert_eq!(snapshot.memory_limit_events, 1);
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn fails_closed_when_required_counter_is_missing() {
        let path = fixture();
        fs::remove_file(path.join("memory.peak")).unwrap();
        assert_eq!(
            read_snapshot(&path).unwrap_err(),
            CgroupReadError::MissingFile("memory.peak")
        );
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn rejects_malformed_counter_files() {
        let path = fixture();
        fs::write(path.join("cpu.stat"), "usage_usec not-a-number\n").unwrap();
        assert_eq!(
            read_snapshot(&path).unwrap_err(),
            CgroupReadError::Malformed("cpu.stat")
        );
        fs::remove_dir_all(path).unwrap();
    }
}
