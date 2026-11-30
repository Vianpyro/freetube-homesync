//! `ftsync`: argument parsing, logging and the OS behind `cli::Host`; the commands live in
//! the library.
use std::{future::Future, process::ExitCode};

use clap::Parser;
use ftsync_client::{
    app::NoDataDir,
    auth::KeyringStore,
    cli::{Cli, Host, Paths, execute, exit_status},
    config::Config,
    daemon::Line,
    datadir::FsDataDir,
    os::Os,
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

struct RealHost(Os);

impl RealHost {
    fn new(paths: &Paths) -> Self {
        Self(Os::new(paths))
    }
}

impl Host for RealHost {
    type Secrets = KeyringStore;
    type Data = FsDataDir;
    type Probe = SysinfoProbe;

    fn secret_store(&self, url: &str) -> KeyringStore {
        self.0.secret_store(url)
    }

    fn data_dir(&self, config: &Config) -> Result<FsDataDir, NoDataDir> {
        self.0.data_dir(config)
    }

    fn probe(&self, config: &Config) -> SysinfoProbe {
        self.0.probe(config)
    }

    fn open_browser(&self, url: &str) -> bool {
        self.0.open_browser(url)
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
