//! The `ftsync` commands. They reach the OS (keychain, FreeTube's folder and process,
//! browser, terminal, signals) only through `Host`, so they run in tests.
use std::{error::Error, future::Future, path::Path, path::PathBuf, time::Duration};

use clap::{Parser, Subcommand};
use ftsync_core::model::Collection;
use tokio::sync::watch;

use crate::app::{
    Anonymous, NoDataDir, check_url, collection_name, confirm_deletions, format_status,
    format_tick, login_failure, now_ms, restore, save_server_url, server_changed,
};
use crate::auth::{self, OidcTokens, SecretStore, check_store};
use crate::config::{Config, ConfigError, client_dir, state_dir};
use crate::daemon::{self, Line, Session, TickError, TickResult, Ticker, locked_tick};
use crate::datadir::DataDir;
use crate::engine::{Engine, EngineError};
use crate::lock::{DEFAULT_WAIT, LockError, lock_instance_wait};
use crate::probe::FreeTubeProbe;
use crate::server::{HttpServer, SyncError, SyncServer};
use crate::state::Store;
use crate::sync::{Phase, tick};

pub type CliError = Box<dyn Error>;

#[derive(Parser)]
#[command(
    name = "ftsync",
    version,
    about = "Synchronise les données FreeTube entre vos appareils"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Subcommand, Clone, Debug, PartialEq, Eq)]
pub enum Cmd {
    /// Se connecter au serveur de synchronisation
    Login {
        /// Adresse du serveur, par exemple https://sync.exemple.fr
        server_url: String,
    },
    /// Synchroniser une fois (écrit dans FreeTube s'il est fermé)
    Sync,
    /// Synchroniser en continu jusqu'à Ctrl-C
    Run,
    /// Afficher l'état de la synchronisation
    Status,
    /// Autoriser les suppressions massives à la prochaine synchro
    ConfirmDeletions,
    /// Renoncer aux suppressions bloquées : récupérer la copie du serveur
    Restore,
    /// Oublier la connexion (l'état local est conservé)
    Logout,
}

/// Where `ftsync` keeps its files.
#[derive(Clone, Debug)]
pub struct Paths {
    /// `config.toml`.
    pub config: PathBuf,
    /// The state, the backups of FreeTube's files and the instance lock.
    pub state: PathBuf,
    /// How long a one-shot command waits for a `run` tick to let go of the lock.
    pub lock_wait: Duration,
}

impl Paths {
    /// The current user's: the config in the config directory, the rest in the local data
    /// directory.
    ///
    /// # Errors
    /// `NoConfigDir` on a system without those directories.
    pub fn of_user() -> Result<Self, ConfigError> {
        Ok(Self::new(&client_dir()?, &state_dir()?, DEFAULT_WAIT))
    }

    /// Explicit directories and lock wait, for tests.
    pub fn new(config_dir: &Path, state_dir: &Path, lock_wait: Duration) -> Self {
        Self {
            config: config_dir.join("config.toml"),
            state: state_dir.to_owned(),
            lock_wait,
        }
    }

    pub fn store(&self) -> Store {
        Store {
            dir: self.state.clone(),
        }
    }
}

/// The OS around the commands.
pub trait Host {
    type Secrets: SecretStore;
    type Data: DataDir;
    type Probe: FreeTubeProbe;
    /// The keychain entries of the login to `url`.
    fn secret_store(&self, url: &str) -> Self::Secrets;
    /// # Errors
    /// `NoDataDir` when FreeTube's folder cannot be found.
    fn data_dir(&self, config: &Config) -> Result<Self::Data, NoDataDir>;
    fn probe(&self, config: &Config) -> Self::Probe;
    /// Shows `url` in a browser; false when none could be opened.
    fn open_browser(&self, url: &str) -> bool;
    fn print(&self, line: Line);
    /// Resolves when `run` must stop (Ctrl-C, SIGTERM).
    fn shutdown(&self) -> impl Future<Output = ()> + Send + 'static;
    /// Called with every tick `run` makes, skipped ones included (`Ok(None)`).
    fn tick_seen(&self, _result: &TickResult) {}
    /// Waits `delay` between two ticks of `run`; a host can wake `run` early or watch the delays.
    fn sleep(&self, delay: Duration) -> impl Future<Output = ()> + Send {
        tokio::time::sleep(delay)
    }
}

type Http<S> = HttpServer<OidcTokens<S>>;
type HostSession<H> = Session<<H as Host>::Data, Http<<H as Host>::Secrets>, <H as Host>::Probe>;

const NO_SERVER: &str = "Aucun serveur configuré : lancez `ftsync login <url>`.";

/// Loads the config and runs `command`, under the instance lock except for `status` (it only
/// reads) and `run` (it locks each tick, so one-shot commands slip in between ticks).
/// Returns what to print.
///
/// # Errors
/// Any failure of the command; `LockError::Busy` once `lock_wait` has passed.
pub async fn execute(command: Cmd, paths: &Paths, host: &impl Host) -> Result<String, CliError> {
    let config = Config::load(&paths.config)?;
    let _lock = (!matches!(command, Cmd::Status | Cmd::Run))
        .then(|| lock_instance_wait(&paths.state, paths.lock_wait))
        .transpose()?;
    dispatch(command, &config, paths, host).await
}

/// Runs `command` without taking the lock.
///
/// # Errors
/// Any failure of the command.
pub async fn dispatch(
    command: Cmd,
    config: &Config,
    paths: &Paths,
    host: &impl Host,
) -> Result<String, CliError> {
    let store = paths.store();
    match command {
        Cmd::Login { server_url } => login(&server_url, config, paths, host).await,
        Cmd::Sync => sync_once(config, paths, host).await,
        Cmd::Run => run(config, paths, host).await,
        Cmd::Status => Ok(format!(
            "{}
Configuration : {}
État : {}",
            format_status(config, &store.load()?.0, store.last_sync()),
            paths.config.display(),
            paths.state.display()
        )),
        Cmd::ConfirmDeletions => confirm(&store),
        Cmd::Restore => restore_blocked(&store),
        Cmd::Logout => logout(config, host),
    }
}

/// The exit code and the message for standard error.
pub fn exit_status(result: &Result<String, CliError>) -> (u8, Option<String>) {
    match result {
        Ok(_) => (0, None),
        Err(e) if matches!(e.downcast_ref(), Some(LockError::Busy)) => (
            2,
            Some("Une autre instance de ftsync est déjà en cours.".into()),
        ),
        Err(e) => (1, Some(format!("Erreur : {e}"))),
    }
}

async fn login(
    url: &str,
    config: &Config,
    paths: &Paths,
    host: &impl Host,
) -> Result<String, CliError> {
    let url = check_url(url)?;
    let store = host.secret_store(&url);
    check_store(&store)?;
    let info = HttpServer::new(&url, Anonymous)?.info().await?;
    let open = |link: &str| {
        host.print(Line::Out(format!(
            "Ouvrez ce lien pour vous connecter : {link}"
        )));
        host.open_browser(link)
    };
    OidcTokens::login(&info, store, config.callback_port, open)
        .await
        .map_err(login_failure)?;
    if config.server_url.as_deref() != Some(&*url) {
        server_changed(&paths.store())?;
    }
    save_server_url(&paths.config, &url)?;
    Ok(format!("Connecté à {url}."))
}

/// The sync server at `url`, with the login stored in `store`.
///
/// # Errors
/// The server's `/v1/config` failing, or no usable login (`Unauthorized`).
pub async fn connect<S: SecretStore>(url: &str, store: S) -> Result<Http<S>, SyncError> {
    let info = HttpServer::new(url, Anonymous)?.info().await?;
    HttpServer::new(url, OidcTokens::resume(&info, store).await?)
}

/// The engine and probe for `config`; `Setup` while there is no server or FreeTube folder.
async fn open_session<H: Host>(
    config: &Config,
    paths: &Paths,
    host: &H,
) -> Result<HostSession<H>, TickError> {
    let url = config
        .server_url
        .as_deref()
        .ok_or(TickError::Setup(NO_SERVER.into()))?;
    let data = host
        .data_dir(config)
        .map_err(|e| TickError::Setup(e.to_string()))?;
    let server = connect(url, host.secret_store(url))
        .await
        .map_err(EngineError::from)?;
    Ok(Session {
        engine: Engine {
            data,
            server,
            store: paths.store(),
            clock: now_ms,
        },
        probe: host.probe(config),
    })
}

async fn sync_once(config: &Config, paths: &Paths, host: &impl Host) -> Result<String, CliError> {
    let session = open_session(config, paths, host).await?;
    let (phase, report) = tick(&session.engine, &session.probe, None).await;
    Ok(format_tick(phase, report)?)
}

/// `run`'s ticks: the config is read again until a session opens, so `run` may start before
/// `ftsync login` and before FreeTube's first launch.
struct Runner<'a, H: Host> {
    host: &'a H,
    paths: &'a Paths,
    session: Option<HostSession<H>>,
    last: Option<Phase>,
    server: Option<String>,
}

impl<H: Host> Ticker for Runner<'_, H> {
    async fn tick(&mut self) -> TickResult {
        let (host, paths, server) = (self.host, self.paths, &mut self.server);
        let result = locked_tick(
            &paths.state,
            &mut self.session,
            &mut self.last,
            async || {
                let config =
                    Config::load(&paths.config).map_err(|e| TickError::Setup(e.to_string()))?;
                server.clone_from(&config.server_url);
                open_session(&config, paths, host).await
            },
        )
        .await;
        host.tick_seen(&result);
        result
    }

    fn server(&self) -> Option<&str> {
        self.server.as_deref()
    }
}

async fn run(config: &Config, paths: &Paths, host: &impl Host) -> Result<String, CliError> {
    let (stop_tx, stop) = watch::channel(false);
    let shutdown = host.shutdown();
    tokio::spawn(async move {
        shutdown.await;
        let _ = stop_tx.send(true);
    });
    let mut runner = Runner {
        host,
        paths,
        session: None,
        last: None,
        server: config.server_url.clone(),
    };
    let poll = Duration::from_secs(config.poll_secs);
    daemon::run(
        &mut runner,
        poll,
        stop,
        |d| host.sleep(d),
        |l| {
            host.print(l);
        },
    )
    .await;
    Ok(String::new())
}

fn confirm(store: &Store) -> Result<String, CliError> {
    Ok(unblocked(
        confirm_deletions(store)?,
        "La prochaine synchro supprimera dans",
    ))
}

fn restore_blocked(store: &Store) -> Result<String, CliError> {
    Ok(unblocked(
        restore(store)?,
        "La prochaine synchro récupère du serveur",
    ))
}

/// What `confirm-deletions` and `restore` say about the collections they unblocked.
fn unblocked(blocked: Vec<Collection>, what: &str) -> String {
    if blocked.is_empty() {
        return "Aucune suppression bloquée.".into();
    }
    let names: Vec<_> = blocked.into_iter().map(collection_name).collect();
    format!("{what} : {}.", names.join(", "))
}

fn logout(config: &Config, host: &impl Host) -> Result<String, CliError> {
    let url = config.server_url.as_deref().ok_or(NO_SERVER)?;
    auth::logout(&host.secret_store(url))?;
    Ok("Déconnecté. L'état local est conservé.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes() {
        assert_eq!(exit_status(&Ok("x".into())), (0, None));
        let busy: Result<String, CliError> = Err(LockError::Busy.into());
        assert_eq!(
            exit_status(&busy),
            (
                2,
                Some("Une autre instance de ftsync est déjà en cours.".into())
            )
        );
        let other: Result<String, CliError> = Err("boom".into());
        assert_eq!(exit_status(&other), (1, Some("Erreur : boom".into())));
    }

    #[test]
    fn paths_put_the_config_file_in_the_config_dir() {
        let p = Paths::new(Path::new("/c"), Path::new("/s"), Duration::from_millis(5));
        assert_eq!(p.config, Path::new("/c/config.toml"));
        assert_eq!(p.store().dir, Path::new("/s"));
        assert_eq!(p.lock_wait, Duration::from_millis(5));
    }
}
