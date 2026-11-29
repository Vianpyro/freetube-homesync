//! Single-instance guard: two `ftsync` processes must not mutate the state at once.
use std::{fs::File, path::Path};

use fs4::fs_std::FileExt;

const FILE: &str = "ftsync.lock";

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
    let file = File::create(dir.join(FILE))?;
    if file.try_lock_exclusive()? {
        Ok(InstanceLock { _file: file })
    } else {
        Err(LockError::Busy)
    }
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
}
