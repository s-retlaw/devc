//! Crash-safe OS advisory file locking and atomic file writes.
//!
//! Uses `std::fs::File::try_lock()` (OS-level `flock`/`LockFileEx`) on a sibling
//! `*.lock` file. Because the kernel releases advisory locks automatically on
//! process exit or crash (`SIGKILL`), stale lock files can never wedge writers.
//! The sibling `*.lock` file is intentionally left on disk to avoid inode races
//! between concurrent processes.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const DEFAULT_LOCK_TIMEOUT: Duration = Duration::from_secs(10);
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Return the sibling lock file path (`<path>.lock`) for a given target file.
pub fn lock_path_for(path: &Path) -> PathBuf {
    let mut lock = path.as_os_str().to_owned();
    lock.push(".lock");
    PathBuf::from(lock)
}

/// Write `content` to `path` atomically via a same-directory temp file + rename.
///
/// Ensures readers never observe a partially written file if the writer crashes.
pub fn atomic_write(path: &Path, content: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or(Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(content)?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

struct FileLockGuard(File);

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Execute `f` while holding an exclusive OS advisory lock on `<path>.lock`.
///
/// Uses a bounded 10-second timeout so callers fail cleanly instead of hanging
/// indefinitely if another holder deadlocks.
pub fn with_path_lock<T, F>(path: &Path, f: F) -> std::io::Result<T>
where
    F: FnOnce() -> std::io::Result<T>,
{
    with_path_lock_timeout(path, DEFAULT_LOCK_TIMEOUT, f)
}

/// Execute `f` while holding an exclusive OS advisory lock on `<path>.lock`,
/// timing out with `io::ErrorKind::TimedOut` after `timeout`.
pub fn with_path_lock_timeout<T, F>(path: &Path, timeout: Duration, f: F) -> std::io::Result<T>
where
    F: FnOnce() -> std::io::Result<T>,
{
    let _lock = acquire_lock(path, timeout)?;
    f()
}

fn acquire_lock(path: &Path, timeout: Duration) -> std::io::Result<FileLockGuard> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }

    let lock_path = lock_path_for(path);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)?;

    let deadline = Instant::now() + timeout;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(FileLockGuard(file)),
            Err(TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("timed out waiting for lock {}", lock_path.display()),
                    ));
                }
                std::thread::sleep(LOCK_POLL_INTERVAL);
            }
            Err(TryLockError::Error(e)) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn test_stale_lock_file_does_not_block() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("state.json");
        let lock_path = lock_path_for(&path);

        // Simulate a stale lock file left behind after a crash / SIGKILL
        std::fs::write(&lock_path, b"").unwrap();
        assert!(lock_path.exists());

        let result = with_path_lock_timeout(&path, Duration::from_millis(200), || {
            atomic_write(&path, b"recovered")?;
            Ok(42)
        })
        .unwrap();

        assert_eq!(result, 42);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "recovered");
    }

    #[test]
    fn test_held_lock_times_out() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("state.json");
        let lock_path = lock_path_for(&path);

        let held = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        held.lock().unwrap();

        let err = with_path_lock_timeout(&path, Duration::from_millis(100), || Ok(())).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);

        held.unlock().unwrap();
        drop(held);

        // Now that the lock is released, acquisition succeeds immediately
        with_path_lock_timeout(&path, Duration::from_millis(200), || Ok(())).unwrap();
    }

    #[test]
    fn test_concurrent_threads_serialize() {
        let tmp = tempfile::tempdir().unwrap();
        let path = Arc::new(tmp.path().join("counter.txt"));
        atomic_write(&path, b"0").unwrap();

        let threads = 8;
        let increments_per_thread = 10;
        let mut handles = Vec::new();
        for _ in 0..threads {
            let p = Arc::clone(&path);
            handles.push(std::thread::spawn(move || {
                for _ in 0..increments_per_thread {
                    with_path_lock(&p, || {
                        let current: usize = std::fs::read_to_string(&*p)?.trim().parse().unwrap();
                        atomic_write(&p, (current + 1).to_string().as_bytes())?;
                        Ok(())
                    })
                    .unwrap();
                }
            }));
        }

        for h in handles {
            h.join().unwrap();
        }

        let final_val: usize = std::fs::read_to_string(&*path)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(final_val, threads * increments_per_thread);
    }
}
