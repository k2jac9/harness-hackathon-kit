use std::{
    io::{self, Read},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

/// Shared byte budget for stdout and stderr. Both streams reserve from the same
/// cap so parallel readers cannot each consume the full output allowance.
#[derive(Debug)]
pub struct OutputBudget {
    limit: u64,
    stored_bytes: AtomicU64,
    observed_bytes: AtomicU64,
    exceeded: AtomicBool,
}

impl OutputBudget {
    pub fn new(limit: u64) -> Self {
        Self {
            limit,
            stored_bytes: AtomicU64::new(0),
            observed_bytes: AtomicU64::new(0),
            exceeded: AtomicBool::new(false),
        }
    }

    pub fn stored_bytes(&self) -> u64 {
        self.stored_bytes.load(Ordering::Acquire)
    }

    pub fn observed_bytes(&self) -> u64 {
        self.observed_bytes.load(Ordering::Acquire)
    }

    pub fn exceeded(&self) -> bool {
        self.exceeded.load(Ordering::Acquire)
    }

    fn reserve(&self, requested: usize) -> usize {
        let requested = requested as u64;
        let previous = self
            .stored_bytes
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                let available = self.limit.saturating_sub(used);
                Some(used.saturating_add(requested.min(available)))
            })
            .expect("reservation closure always returns a value");
        let reserved = requested.min(self.limit.saturating_sub(previous));
        if reserved < requested {
            self.exceeded.store(true, Ordering::Release);
        }
        reserved as usize
    }

    fn observe(&self, count: usize) {
        let count = count as u64;
        let _ = self
            .observed_bytes
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |total| {
                Some(total.saturating_add(count))
            });
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedStream {
    pub bytes: Vec<u8>,
    pub observed_bytes: u64,
}

/// Drain a stream completely while retaining no more than the shared output
/// budget. The caller must terminate the workload when budget.exceeded() turns
/// true; continuing to drain prevents blocked child-process pipes in the meantime.
pub fn capture_stream<R: Read>(mut reader: R, budget: &OutputBudget) -> io::Result<CapturedStream> {
    let mut retained = Vec::new();
    let mut buffer = [0u8; 8192];
    let mut observed = 0u64;
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        observed = observed.saturating_add(count as u64);
        budget.observe(count);
        let reserved = budget.reserve(count);
        retained.extend_from_slice(&buffer[..reserved]);
    }
    Ok(CapturedStream {
        bytes: retained,
        observed_bytes: observed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn truncates_retained_bytes_but_drains_the_entire_stream() {
        let payload = b"0123456789abcdefghijklmnop";
        let budget = OutputBudget::new(10);
        let captured = capture_stream(Cursor::new(payload), &budget).unwrap();
        assert_eq!(captured.bytes, b"0123456789");
        assert_eq!(captured.observed_bytes, payload.len() as u64);
        assert_eq!(budget.observed_bytes(), payload.len() as u64);
        assert_eq!(budget.stored_bytes(), 10);
        assert!(budget.exceeded());
    }

    #[test]
    fn stdout_and_stderr_share_one_concurrent_budget() {
        let budget = std::sync::Arc::new(OutputBudget::new(10));
        let stdout_budget = budget.clone();
        let stderr_budget = budget.clone();
        let stdout = std::thread::spawn(move || {
            capture_stream(Cursor::new(b"stdout!!"), &stdout_budget).unwrap()
        });
        let stderr = std::thread::spawn(move || {
            capture_stream(Cursor::new(b"stderr!!"), &stderr_budget).unwrap()
        });
        let stdout = stdout.join().unwrap();
        let stderr = stderr.join().unwrap();
        assert_eq!(stdout.bytes.len() + stderr.bytes.len(), 10);
        assert_eq!(budget.observed_bytes(), 16);
        assert!(budget.exceeded());
    }

    #[test]
    fn exact_limit_does_not_mark_output_as_exceeded() {
        let budget = OutputBudget::new(4);
        let captured = capture_stream(Cursor::new(b"four"), &budget).unwrap();
        assert_eq!(captured.bytes, b"four");
        assert!(!budget.exceeded());
    }
}
