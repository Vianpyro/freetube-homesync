//! One tray per user, and registration to start with the session.
use std::path::Path;

use ftsync_client::lock::{InstanceLock, LockError, lock_file};

const APP_NAME: &str = "freetube-homesync";

/// Held for the life of the tray; distinct from the per-tick `ftsync.lock`.
#[derive(Debug)]
pub struct AppLock {
    _lock: InstanceLock,
}

impl AppLock {
    /// `Ok(None)` when another tray already holds it.
    ///
    /// # Errors
    /// When the lock file cannot be created or locked.
    pub fn acquire(state_dir: &Path) -> Result<Option<Self>, std::io::Error> {
        match lock_file(state_dir, "desktop.lock") {
            Ok(l) => Ok(Some(Self { _lock: l })),
            Err(LockError::Busy) => Ok(None),
            Err(LockError::Io(e)) => Err(e),
        }
    }
}

/// True when a package manager owns session start (`FTSYNC_AUTOSTART_MANAGED=1`).
#[must_use]
pub fn managed(var: Option<&str>) -> bool {
    var == Some("1")
}

/// Whether to register session start now: once per install (`desktop.started` absent), unless
/// a package manager owns it.
#[must_use]
pub fn should_register(marker_exists: bool, managed: bool) -> bool {
    !marker_exists && !managed
}

/// Thin wrapper over the OS session-start registration; not unit-tested (writes to the user's session).
pub struct Autostart(auto_launch::AutoLaunch);

impl Autostart {
    /// # Errors
    /// Why session start cannot be registered, as text.
    pub fn for_current_exe() -> Result<Self, String> {
        let exe =
            std::env::current_exe().map_err(|e| format!("no path to this executable: {e}"))?;
        let path = exe
            .to_str()
            .ok_or_else(|| format!("executable path is not UTF-8: {}", exe.display()))?;
        auto_launch::AutoLaunchBuilder::new()
            .set_app_name(APP_NAME)
            .set_app_path(path)
            // The user's Run key only: the default tries HKLM first when it may.
            .set_windows_enable_mode(auto_launch::WindowsEnableMode::CurrentUser)
            .build()
            .map(Self)
            .map_err(|e| format!("auto-launch refused {path}: {e}"))
    }

    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.0.is_enabled().unwrap_or(false)
    }

    /// # Errors
    /// The registration failure, as text.
    pub fn set(&self, on: bool) -> Result<(), String> {
        let r = if on {
            self.0.enable()
        } else {
            self.0.disable()
        };
        r.map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_lock_is_refused() {
        let t = tempfile::tempdir().unwrap();
        let first = AppLock::acquire(t.path()).unwrap();
        assert!(first.is_some());
        assert!(AppLock::acquire(t.path()).unwrap().is_none());
        drop(first);
        assert!(AppLock::acquire(t.path()).unwrap().is_some());
    }

    #[test]
    fn registers_only_on_the_first_unmanaged_launch() {
        assert!(should_register(false, false));
        assert!(!should_register(true, false));
        assert!(!should_register(false, true));
        assert!(!should_register(true, true));
    }

    #[test]
    fn managed_only_for_1() {
        assert!(managed(Some("1")));
        assert!(!managed(None));
        assert!(!managed(Some("0")));
        assert!(!managed(Some("true")));
    }
}
