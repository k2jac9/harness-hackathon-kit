use crate::execution_runner::{ExecutionSpec, RunnerError};
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    os::fd::{AsRawFd, FromRawFd},
    os::unix::ffi::OsStrExt,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Component, Path, PathBuf},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedInput {
    pub host_path: PathBuf,
    pub target: String,
    pub sha256: String,
}

const MAX_ARTIFACT_BYTES: u64 = 512 * 1024 * 1024;
const MAX_TOTAL_STAGED_BYTES: u64 = 1024 * 1024 * 1024;

/// Resolve artifact:// references only beneath a trusted source root, verify their
/// digest, and copy them into a private staging directory before any container mount.
pub fn stage_inputs(
    spec: &ExecutionSpec,
    source_root: &Path,
    staging_root: &Path,
) -> Result<Vec<StagedInput>, RunnerError> {
    crate::execution_runner::validate_spec(spec)?;
    let source_metadata = fs::symlink_metadata(source_root)
        .map_err(|e| RunnerError::Backend(format!("cannot inspect artifact source root: {e}")))?;
    if source_metadata.file_type().is_symlink() || !source_metadata.is_dir() {
        return Err(RunnerError::InvalidSpec(
            "artifact source root must be a real directory, not a symlink".into(),
        ));
    }
    let source_root = source_root
        .canonicalize()
        .map_err(|e| RunnerError::Backend(format!("cannot resolve artifact source root: {e}")))?;
    if !source_root.is_dir() {
        return Err(RunnerError::InvalidSpec(
            "artifact source root must be a directory".into(),
        ));
    }
    match fs::symlink_metadata(staging_root) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(RunnerError::InvalidSpec(
                "artifact staging root must be a real directory, not a symlink".into(),
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(staging_root)
                .map_err(|e| RunnerError::Backend(format!("cannot create staging root: {e}")))?;
        }
        Err(error) => {
            return Err(RunnerError::Backend(format!(
                "cannot inspect staging root: {error}"
            )))
        }
    }
    let staging_root = staging_root
        .canonicalize()
        .map_err(|e| RunnerError::Backend(format!("cannot resolve staging root: {e}")))?;
    if !staging_root.is_dir() {
        return Err(RunnerError::InvalidSpec(
            "artifact staging root must be a directory".into(),
        ));
    }
    let staging_metadata = fs::metadata(&staging_root)
        .map_err(|e| RunnerError::Backend(format!("cannot inspect canonical staging root: {e}")))?;
    if staging_metadata.uid() != unsafe { libc::geteuid() } {
        return Err(RunnerError::InvalidSpec(
            "artifact staging root must be owned by the runner user".into(),
        ));
    }
    fs::set_permissions(&staging_root, fs::Permissions::from_mode(0o700))
        .map_err(|e| RunnerError::Backend(format!("cannot secure staging root: {e}")))?;

    let execution_dir = staging_root.join(execution_key(&spec.execution_id));
    match fs::symlink_metadata(&execution_dir) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(RunnerError::InvalidSpec(
                "execution staging path must be a real directory, not a symlink".into(),
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(&execution_dir).map_err(|e| {
                RunnerError::Backend(format!("cannot create execution staging directory: {e}"))
            })?;
        }
        Err(error) => {
            return Err(RunnerError::Backend(format!(
                "cannot inspect execution staging directory: {error}"
            )))
        }
    }
    let canonical_execution_dir = execution_dir.canonicalize().map_err(|e| {
        RunnerError::Backend(format!("cannot resolve execution staging directory: {e}"))
    })?;
    if canonical_execution_dir != execution_dir
        || !canonical_execution_dir.starts_with(&staging_root)
    {
        return Err(RunnerError::InvalidSpec(
            "staging directory escaped the trusted staging root".into(),
        ));
    }
    let execution_dir = canonical_execution_dir;
    #[cfg(unix)]
    fs::set_permissions(&execution_dir, fs::Permissions::from_mode(0o700))
        .map_err(|e| RunnerError::Backend(format!("cannot secure staging directory: {e}")))?;

    let mut staged = Vec::with_capacity(spec.inputs.len());
    let mut total_staged_bytes = 0u64;
    for input in &spec.inputs {
        let relative = artifact_relative_path(&input.artifact_uri)?;
        // Resolve each path component relative to an already-open directory
        // descriptor. O_NOFOLLOW on every component closes parent-symlink races.
        let mut source_file = open_file_beneath(&source_root, &relative)
            .map_err(|e| RunnerError::Backend(format!("cannot safely open artifact: {e}")))?;
        let source_size = source_file
            .metadata()
            .map_err(|e| RunnerError::Backend(format!("cannot inspect artifact size: {e}")))?
            .len();
        let remaining_total = MAX_TOTAL_STAGED_BYTES.saturating_sub(total_staged_bytes);
        let input_limit = MAX_ARTIFACT_BYTES.min(remaining_total);
        if source_size > input_limit {
            return Err(RunnerError::InvalidSpec(
                if remaining_total < MAX_ARTIFACT_BYTES {
                    "inputs exceed the 1 GiB total staging limit".into()
                } else {
                    "artifact exceeds the 512 MiB per-file staging limit".into()
                },
            ));
        }
        let actual = digest_reader(&mut source_file, input_limit)?;
        if actual != input.sha256 {
            return Err(RunnerError::InvalidSpec(format!(
                "artifact digest mismatch for {}",
                input.artifact_uri
            )));
        }

        // The destination name is derived only from the expected digest, not user input.
        let destination = execution_dir.join(format!("{}.blob", input.sha256));
        if destination.exists() {
            let metadata = fs::symlink_metadata(&destination).map_err(|e| {
                RunnerError::Backend(format!("cannot inspect staged artifact: {e}"))
            })?;
            if metadata.file_type().is_symlink()
                || !metadata.is_file()
                || metadata.len() > input_limit
                || digest_file(&destination)? != input.sha256
            {
                return Err(RunnerError::Backend(
                    "existing staged artifact is not trustworthy".into(),
                ));
            }
            total_staged_bytes = total_staged_bytes
                .checked_add(metadata.len())
                .ok_or_else(|| RunnerError::InvalidSpec("total artifact size overflow".into()))?;
        } else {
            source_file
                .seek(SeekFrom::Start(0))
                .map_err(|e| RunnerError::Backend(format!("cannot rewind artifact: {e}")))?;
            let mut destination_file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&destination)
                .map_err(|e| RunnerError::Backend(format!("cannot create staged artifact: {e}")))?;
            let copied = std::io::copy(
                &mut source_file.take(input_limit.saturating_add(1)),
                &mut destination_file,
            )
            .map_err(|e| RunnerError::Backend(format!("cannot stage artifact: {e}")))?;
            if copied > input_limit {
                let _ = fs::remove_file(&destination);
                return Err(RunnerError::InvalidSpec(
                    if remaining_total < MAX_ARTIFACT_BYTES {
                        "inputs grew beyond the 1 GiB total staging limit".into()
                    } else {
                        "artifact grew beyond the 512 MiB per-file staging limit".into()
                    },
                ));
            }
            destination_file
                .flush()
                .map_err(|e| RunnerError::Backend(format!("cannot flush staged artifact: {e}")))?;
            if digest_file(&destination)? != input.sha256 {
                let _ = fs::remove_file(&destination);
                return Err(RunnerError::Backend(
                    "staged artifact changed during copy".into(),
                ));
            }
            total_staged_bytes = total_staged_bytes
                .checked_add(copied)
                .ok_or_else(|| RunnerError::InvalidSpec("total artifact size overflow".into()))?;
        }

        #[cfg(unix)]
        fs::set_permissions(&destination, fs::Permissions::from_mode(0o400)).map_err(|e| {
            RunnerError::Backend(format!(
                "cannot make staged artifact private and read-only: {e}"
            ))
        })?;
        #[cfg(not(unix))]
        {
            let mut permissions = fs::metadata(&destination)
                .map_err(|e| RunnerError::Backend(format!("cannot inspect staged artifact: {e}")))?
                .permissions();
            permissions.set_readonly(true);
            fs::set_permissions(&destination, permissions).map_err(|e| {
                RunnerError::Backend(format!("cannot make staged artifact read-only: {e}"))
            })?;
        }

        staged.push(StagedInput {
            host_path: destination,
            target: input.target.clone(),
            sha256: input.sha256.clone(),
        });
    }
    Ok(staged)
}

/// Remove the private staging directory for one execution. The directory
/// name is derived from the execution ID, and symlink or path-boundary changes
/// are rejected. Returns false when no staging directory exists.
pub fn cleanup_execution(staging_root: &Path, execution_id: &str) -> Result<bool, RunnerError> {
    if execution_id.trim().is_empty() || execution_id.len() > 256 {
        return Err(RunnerError::InvalidSpec(
            "execution ID must be non-empty and at most 256 bytes".into(),
        ));
    }
    let root_metadata = match fs::symlink_metadata(staging_root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(RunnerError::Backend(format!(
                "cannot inspect staging root: {error}"
            )))
        }
    };
    if root_metadata.file_type().is_symlink() || !root_metadata.is_dir() {
        return Err(RunnerError::InvalidSpec(
            "staging root must be a real directory, not a symlink".into(),
        ));
    }
    let canonical_root = staging_root
        .canonicalize()
        .map_err(|error| RunnerError::Backend(format!("cannot resolve staging root: {error}")))?;
    let expected_dir = canonical_root.join(execution_key(execution_id));
    let metadata = match fs::symlink_metadata(&expected_dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(RunnerError::Backend(format!(
                "cannot inspect execution staging directory: {error}"
            )))
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(RunnerError::InvalidSpec(
            "execution staging path is not a real directory".into(),
        ));
    }
    let canonical_dir = expected_dir.canonicalize().map_err(|error| {
        RunnerError::Backend(format!(
            "cannot resolve execution staging directory: {error}"
        ))
    })?;
    if canonical_dir != expected_dir || !canonical_dir.starts_with(&canonical_root) {
        return Err(RunnerError::InvalidSpec(
            "execution staging directory escaped the trusted staging root".into(),
        ));
    }
    fs::remove_dir_all(&canonical_dir).map_err(|error| {
        RunnerError::Backend(format!("cannot clean execution artifacts: {error}"))
    })?;
    Ok(true)
}

fn execution_key(execution_id: &str) -> String {
    hex(&Sha256::digest(execution_id.as_bytes()))
}

fn artifact_relative_path(uri: &str) -> Result<PathBuf, RunnerError> {
    let raw = uri.strip_prefix("artifact://").ok_or_else(|| {
        RunnerError::InvalidSpec("only artifact:// inputs can be staged locally".into())
    })?;
    if raw.is_empty()
        || raw
            .chars()
            .any(|c| matches!(c, '?' | '#' | '%' | '\\' | ':'))
    {
        return Err(RunnerError::InvalidSpec(
            "artifact URI contains unsupported syntax".into(),
        ));
    }
    let mut relative = PathBuf::new();
    for segment in raw.split('/') {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || !segment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
        {
            return Err(RunnerError::InvalidSpec(
                "artifact URI contains an unsafe path segment".into(),
            ));
        }
        relative.push(segment);
    }
    if relative
        .components()
        .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(RunnerError::InvalidSpec(
            "artifact URI must be a relative path".into(),
        ));
    }
    Ok(relative)
}

fn open_file_beneath(root: &Path, relative: &Path) -> std::io::Result<File> {
    let mut root_options = OpenOptions::new();
    root_options
        .read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_DIRECTORY);
    let mut directory = root_options.open(root)?;
    let components: Vec<_> = relative.components().collect();
    if components.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "artifact path is empty",
        ));
    }

    for (index, component) in components.iter().enumerate() {
        let Component::Normal(segment) = component else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "artifact path is not normalized",
            ));
        };
        let name = std::ffi::CString::new(segment.as_bytes()).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "artifact path contains NUL",
            )
        })?;
        let final_component = index + 1 == components.len();
        let mut flags = libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_RDONLY | libc::O_NONBLOCK;
        if !final_component {
            flags |= libc::O_DIRECTORY;
        }
        let fd = unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let opened = unsafe { File::from_raw_fd(fd) };
        let metadata = opened.metadata()?;
        if final_component {
            if !metadata.is_file() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "artifact is not a regular file",
                ));
            }
            return Ok(opened);
        }
        if !metadata.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "artifact path component is not a directory",
            ));
        }
        directory = opened;
    }

    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        "artifact path did not resolve to a file",
    ))
}

fn open_regular_file_no_follow(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW);
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "artifact path is not a regular file",
        ));
    }
    Ok(file)
}

fn digest_file(path: &Path) -> Result<String, RunnerError> {
    let mut file = open_regular_file_no_follow(path)
        .map_err(|e| RunnerError::Backend(format!("cannot safely read artifact: {e}")))?;
    digest_reader(&mut file, MAX_ARTIFACT_BYTES)
}

fn digest_reader(reader: &mut impl Read, max_bytes: u64) -> Result<String, RunnerError> {
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let remaining_plus_one = max_bytes.saturating_sub(total).saturating_add(1);
        let read_limit =
            usize::try_from(remaining_plus_one.min(buffer.len() as u64)).unwrap_or(buffer.len());
        let count = reader
            .read(&mut buffer[..read_limit])
            .map_err(|e| RunnerError::Backend(format!("cannot hash artifact: {e}")))?;
        if count == 0 {
            break;
        }
        total = total
            .checked_add(count as u64)
            .ok_or_else(|| RunnerError::InvalidSpec("artifact size overflow".into()))?;
        if total > max_bytes {
            return Err(RunnerError::InvalidSpec(
                "artifact exceeds the 512 MiB per-file staging limit".into(),
            ));
        }
        hasher.update(&buffer[..count]);
    }
    Ok(hex(&hasher.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(DIGITS[(byte >> 4) as usize] as char);
        output.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_runner::{ExecutionLimits, InputMount, NetworkPolicy};
    use std::{
        collections::BTreeMap,
        sync::atomic::{AtomicU64, Ordering},
    };
    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn temp_root() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "harness-artifact-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn spec(uri: &str, digest: &str) -> ExecutionSpec {
        ExecutionSpec {
            execution_id: "artifact-test".into(),
            image: format!("registry.example/test@sha256:{}", "a".repeat(64)),
            argv: vec!["/bin/check".into()],
            env: BTreeMap::new(),
            inputs: vec![InputMount {
                artifact_uri: uri.into(),
                sha256: digest.into(),
                target: "/input/data".into(),
            }],
            limits: ExecutionLimits {
                cpu_millis: 1000,
                memory_bytes: 1024,
                wall_time_ms: 1000,
                max_processes: 2,
                max_output_bytes: 1024,
            },
            network: NetworkPolicy::Deny,
        }
    }

    #[test]
    fn stages_and_verifies_artifact_before_mounting() {
        let root = temp_root();
        let source = root.join("source");
        let staging = root.join("staging");
        fs::create_dir_all(source.join("inputs")).unwrap();
        fs::write(source.join("inputs/data.bin"), b"trusted payload").unwrap();
        let digest = hex(&Sha256::digest(b"trusted payload"));
        let result = stage_inputs(
            &spec("artifact://inputs/data.bin", &digest),
            &source,
            &staging,
        )
        .unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(fs::read(&result[0].host_path).unwrap(), b"trusted payload");
        assert!(fs::metadata(&result[0].host_path)
            .unwrap()
            .permissions()
            .readonly());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cleanup_removes_only_the_execution_directory_and_is_idempotent() {
        let root = temp_root();
        let staging = root.join("staging");
        fs::create_dir_all(staging.join(execution_key("artifact-test"))).unwrap();
        fs::write(
            staging
                .join(execution_key("artifact-test"))
                .join("input.blob"),
            b"payload",
        )
        .unwrap();
        fs::create_dir_all(staging.join(execution_key("another-execution"))).unwrap();

        assert!(cleanup_execution(&staging, "artifact-test").unwrap());
        assert!(!cleanup_execution(&staging, "artifact-test").unwrap());
        assert!(staging.join(execution_key("another-execution")).is_dir());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_refuses_symlinked_execution_directory() {
        let root = temp_root();
        let staging = root.join("staging");
        fs::create_dir_all(&staging).unwrap();
        let outside = root.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep.txt"), b"keep").unwrap();
        std::os::unix::fs::symlink(&outside, staging.join(execution_key("artifact-test"))).unwrap();

        assert!(cleanup_execution(&staging, "artifact-test").is_err());
        assert_eq!(fs::read(outside.join("keep.txt")).unwrap(), b"keep");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinked_staging_roots_and_execution_directories() {
        let root = temp_root();
        let source = root.join("source");
        let staging = root.join("staging");
        let outside = root.join("outside");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&staging).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let staging_link = root.join("staging-link");
        std::os::unix::fs::symlink(&staging, &staging_link).unwrap();
        let mut execution = spec("artifact://unused", &"a".repeat(64));
        execution.inputs.clear();
        assert!(stage_inputs(&execution, &source, &staging_link).is_err());

        let execution_dir = staging.join(execution_key(&execution.execution_id));
        std::os::unix::fs::symlink(&outside, &execution_dir).unwrap();
        assert!(stage_inputs(&execution, &source, &staging).is_err());
        assert!(fs::read_dir(&outside).unwrap().next().is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_artifact_source_root() {
        let root = temp_root();
        let real_source = root.join("real-source");
        let source_link = root.join("source-link");
        fs::create_dir_all(&real_source).unwrap();
        std::os::unix::fs::symlink(&real_source, &source_link).unwrap();
        let mut execution = spec("artifact://unused", &"a".repeat(64));
        execution.inputs.clear();
        let staging = root.join("staging");
        assert!(stage_inputs(&execution, &source_link, &staging).is_err());
        assert!(!staging.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn digest_reader_enforces_a_hard_byte_limit() {
        assert!(digest_reader(&mut &b"12345"[..], 4).is_err());
        assert!(digest_reader(&mut &b"1234"[..], 4).is_ok());
    }

    #[test]
    fn rejects_digest_mismatch() {
        let root = temp_root();
        let source = root.join("source");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("data.bin"), b"payload").unwrap();
        assert!(stage_inputs(
            &spec("artifact://data.bin", &"b".repeat(64)),
            &source,
            &root.join("stage")
        )
        .is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_traversal_and_symlinks() {
        assert!(artifact_relative_path("artifact://../secret").is_err());
        assert!(artifact_relative_path("artifact://folder/%2e%2e/secret").is_err());
        let root = temp_root();
        let source = root.join("source");
        fs::create_dir_all(&source).unwrap();
        fs::write(root.join("outside"), b"no").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("outside"), source.join("link")).unwrap();
            assert!(open_file_beneath(&source.canonicalize().unwrap(), Path::new("link")).is_err());

            let real_dir = root.join("real-dir");
            fs::create_dir_all(&real_dir).unwrap();
            fs::write(real_dir.join("data.bin"), b"outside").unwrap();
            std::os::unix::fs::symlink(&real_dir, source.join("linked-dir")).unwrap();
            assert!(open_file_beneath(
                &source.canonicalize().unwrap(),
                Path::new("linked-dir/data.bin")
            )
            .is_err());
        }
        fs::remove_dir_all(root).unwrap();
    }
}
