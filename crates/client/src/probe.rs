//! Whether FreeTube is running: its files are only written while it is closed.
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, RefreshKind, System};

pub trait FreeTubeProbe {
    fn running(&self) -> bool;
}

/// Looks for a process named like one of `names` (see [`matches`]).
pub struct SysinfoProbe {
    pub names: Vec<String>,
}

impl FreeTubeProbe for SysinfoProbe {
    fn running(&self) -> bool {
        // Unable to list processes: assume FreeTube runs, so its files are left alone.
        let Ok(mut sys) = System::new_with_specifics(RefreshKind::nothing()) else {
            return true;
        };
        sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing(),
        );
        sys.processes()
            .values()
            .any(|p| matches(&p.name().to_string_lossy(), &self.names))
    }
}

/// Case-insensitive, with or without a trailing `.exe` on the process name.
pub fn matches(process_name: &str, names: &[String]) -> bool {
    let name = process_name.to_ascii_lowercase();
    let bare = name.strip_suffix(".exe").unwrap_or(&name);
    names
        .iter()
        .any(|n| n.eq_ignore_ascii_case(&name) || n.eq_ignore_ascii_case(bare))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_names_case_insensitively_with_or_without_exe() {
        let names = vec!["FreeTube".to_owned(), "io.freetubeapp.FreeTube".to_owned()];
        for hit in [
            "FreeTube",
            "freetube",
            "FREETUBE.EXE",
            "FreeTube.exe",
            "io.FreeTubeApp.freetube",
        ] {
            assert!(matches(hit, &names), "{hit}");
        }
        for miss in [
            "FreeTub",
            "FreeTube.ex",
            "FreeTube2",
            "FreeTube.exe.exe",
            "freetube-helper",
            "",
        ] {
            assert!(!matches(miss, &names), "{miss}");
        }
        let exe = vec!["FreeTube.exe".to_owned()];
        assert!(matches("freetube.EXE", &exe));
        assert!(!matches("anything", &[]));
    }
}
