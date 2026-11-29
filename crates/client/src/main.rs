//! `ftsync`: argument parsing, logging and the OS behind `cli::Host`; the commands live in
//! the library.
use std::{future::Future, path::PathBuf, process::ExitCode};

use clap::Parser;
use ftsync_client::{
    app::{NoDataDir, user_data_dir},
    auth::KeyringStore,
    cli::{Cli, Host, Paths, execute, exit_status},
    config::Config,
    daemon::Line,
    datadir::FsDataDir,
    probe::SysinfoProbe,
};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> ExitCode {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
    let command = Cli::parse().command;
    let result = match Paths::of_user() {
        Ok(paths) => execute(command, &paths, &RealHost::new(&paths)).await,
        Err(e) => Err(e.into()),
    };
    if let Ok(out) = &result
        && !out.is_empty()
    {
        println!("{out}");
    }
    let (code, message) = exit_status(&result);
    if let Some(message) = message {
        eprintln!("{message}");
    }
    ExitCode::from(code)
}

struct RealHost {
    backups: PathBuf,
}

impl RealHost {
    fn new(paths: &Paths) -> Self {
        Self {
            backups: paths.state.join("backups"),
        }
    }
}

impl Host for RealHost {
    type Secrets = KeyringStore;
    type Data = FsDataDir;
    type Probe = SysinfoProbe;

    fn secret_store(&self, url: &str) -> KeyringStore {
        KeyringStore {
            account: url.to_owned(),
        }
    }

    fn data_dir(&self, config: &Config) -> Result<FsDataDir, NoDataDir> {
        Ok(FsDataDir {
            dir: user_data_dir(config)?,
            backup_dir: self.backups.clone(),
        })
    }

    fn probe(&self, config: &Config) -> SysinfoProbe {
        SysinfoProbe {
            names: config.process_names.clone(),
        }
    }

    fn open_browser(&self, url: &str) -> bool {
        webbrowser::open(url).is_ok()
    }

    fn print(&self, line: Line) {
        line.show();
    }

    fn shutdown(&self) -> impl Future<Output = ()> + Send + 'static {
        shutdown_signal()
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
