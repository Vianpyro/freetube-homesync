//! The real OS behind `cli::Host`, shared by `ftsync` and the desktop app.
use std::path::PathBuf;

use crate::{
    app::{NoDataDir, user_data_dir},
    auth::KeyringStore,
    cli::Paths,
    config::Config,
    datadir::FsDataDir,
    probe::SysinfoProbe,
};

pub struct Os {
    /// Where FreeTube's files are backed up before a write.
    pub backups: PathBuf,
}

impl Os {
    pub fn new(paths: &Paths) -> Self {
        Self {
            backups: paths.state.join("backups"),
        }
    }

    pub fn secret_store(&self, url: &str) -> KeyringStore {
        KeyringStore {
            account: url.to_owned(),
        }
    }

    /// # Errors
    /// `NoDataDir` when FreeTube's folder cannot be found.
    pub fn data_dir(&self, config: &Config) -> Result<FsDataDir, NoDataDir> {
        Ok(FsDataDir {
            dir: user_data_dir(config)?,
            backup_dir: self.backups.clone(),
        })
    }

    pub fn probe(&self, config: &Config) -> SysinfoProbe {
        SysinfoProbe {
            names: config.process_names.clone(),
        }
    }

    /// Shows `url` in a browser; false when none could be opened.
    pub fn open_browser(&self, url: &str) -> bool {
        webbrowser::open(url).is_ok()
    }
}
