//! Single-instance guard: two `ftsync` processes must not mutate the state at once.
use std::{
    fs::{File, OpenOptions},
    path::Path,
    time::{Duration, Instant},
};

use fs4::fs_std::FileExt;

const FILE: &str = "ftsync.lock";
/// How long a one-shot command waits for a running instance (a `run` tick) to let go.
pub const DEFAULT_WAIT: Duration = Duration::from_secs(60);
const RETRY_EVERY: Duration = Duration::from_millis(250);

#[derive(thiserror::Error, Debug)]
pub enum LockError {
    #[error("another instance is running")]
    Busy,
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Holds the OS lock until dropped (or the process dies, so a crash never leaves it stuck).
#[derive(Debug)]
pub struct InstanceLock {
    _file: File,
}

/// # Errors
/// `Busy` when another holder has the lock, `Io` when the file cannot be created or locked.
pub fn lock_instance(dir: &Path) -> Result<InstanceLock, LockError> {
    std::fs::create_dir_all(dir)?;
    // No truncation: another process may hold the file locked (an error on Windows).
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(dir.join(FILE))?;
    if file.try_lock_exclusive()? {
        Ok(InstanceLock { _file: file })
    } else {
        Err(LockError::Busy)
    }
}

/// Like `lock_instance`, but retries while another instance holds the lock, up to `wait`.
///
/// # Errors
/// `Busy` once `wait` has passed, `Io` as for `lock_instance`.
pub fn lock_instance_wait(dir: &Path, wait: Duration) -> Result<InstanceLock, LockError> {
    let start = Instant::now();
    loop {
        match lock_instance(dir) {
            Err(LockError::Busy) if start.elapsed() < wait => std::thread::sleep(RETRY_EVERY),
            other => return other,
        }
    }
}

/// The wait from `FTSYNC_LOCK_WAIT_MS` (milliseconds; meant for tests), else `DEFAULT_WAIT`.
pub fn lock_wait(env: Option<&str>) -> Duration {
    env.and_then(|v| v.parse().ok())
        .map_or(DEFAULT_WAIT, Duration::from_millis)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_lock_fails_until_the_first_is_dropped() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("nested");
        let first = lock_instance(&dir).unwrap();
        assert!(matches!(lock_instance(&dir), Err(LockError::Busy)));
        drop(first);
        assert!(lock_instance(&dir).is_ok());
    }

    #[test]
    fn unusable_directory_is_an_io_error() {
        let t = tempfile::tempdir().unwrap();
        let file = t.path().join("f");
        std::fs::write(&file, "").unwrap();
        assert!(matches!(lock_instance(&file), Err(LockError::Io(_))));
    }

    #[test]
    fn waiting_succeeds_once_released_and_gives_up_after_the_window() {
        let t = tempfile::tempdir().unwrap();
        let first = lock_instance(t.path()).unwrap();
        let start = Instant::now();
        assert!(matches!(
            lock_instance_wait(t.path(), Duration::from_millis(300)),
            Err(LockError::Busy)
        ));
        assert!(start.elapsed() >= Duration::from_millis(300));
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            drop(first);
        });
        assert!(lock_instance_wait(t.path(), Duration::from_secs(10)).is_ok());
        releaser.join().unwrap();
    }

    #[test]
    fn wait_comes_from_the_environment_or_defaults_to_a_minute() {
        assert_eq!(lock_wait(None), DEFAULT_WAIT);
        assert_eq!(lock_wait(Some("junk")), DEFAULT_WAIT);
        assert_eq!(lock_wait(Some("250")), Duration::from_millis(250));
        assert_eq!(DEFAULT_WAIT, Duration::from_secs(60));
    }
}
