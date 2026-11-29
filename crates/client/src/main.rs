//! `ftsync`: argument parsing and wiring to the OS; the logic lives in the library.
use std::{
    error::Error,
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

use clap::{Parser, Subcommand};
use ftsync_client::{
    app::{
        Anonymous, TickResult, blocked_in, check_url, collection_name, confirm_deletions,
        format_blocked, format_status, format_tick, login_failure, normalize_url, now_ms,
        resolve_data_dir, save_server_url, tick_line,
    },
    auth::{self, AuthError, KeyringStore, OidcTokens},
    config::{Config, client_dir, current_os, freetube_data_dir_candidates},
    datadir::FsDataDir,
    engine::Engine,
    lock::{LockError, lock_instance, lock_instance_wait, lock_wait},
    probe::SysinfoProbe,
    server::{HttpServer, SyncError, SyncServer},
    state::{StateError, Store},
    sync::{Outcome, Phase, classify, next_delay, notice_once, tick},
};
use ftsync_core::ServerInfo;
use tracing_subscriber::EnvFilter;

type Res<T> = Result<T, Box<dyn Error>>;
type Http = HttpServer<OidcTokens<KeyringStore>>;
type Eng = Engine<FsDataDir, Http>;

#[derive(Parser)]
#[command(
    name = "ftsync",
    version,
    about = "Synchronise les données FreeTube entre vos appareils"
)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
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
    /// Oublier la connexion (l'état local est conservé)
    Logout,
}

#[tokio::main]
async fn main() -> ExitCode {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
    match start(Cli::parse().command).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) if matches!(e.downcast_ref(), Some(LockError::Busy)) => {
            eprintln!("Une autre instance de ftsync est déjà en cours.");
            ExitCode::from(2)
        }
        Err(e) => {
            eprintln!("Erreur : {e}");
            ExitCode::FAILURE
        }
    }
}

async fn start(command: Cmd) -> Res<()> {
    let dir = client_dir()?;
    let config = Config::load(&dir.join("config.toml"))?;
    // `status` only reads; `run` locks each tick, so one-shot commands can slip in between
    // ticks and wait (up to a minute) when a tick is under way.
    let wait = lock_wait(std::env::var("FTSYNC_LOCK_WAIT_MS").ok().as_deref());
    let _lock = (!matches!(command, Cmd::Status | Cmd::Run))
        .then(|| lock_instance_wait(&dir, wait))
        .transpose()?;
    dispatch(command, &config, &dir).await
}

async fn dispatch(command: Cmd, config: &Config, dir: &Path) -> Res<()> {
    let store = Store {
        dir: dir.to_owned(),
    };
    match command {
        Cmd::Login { server_url } => login(&server_url, config, &dir.join("config.toml")).await,
        Cmd::Sync => sync_once(config, dir).await,
        Cmd::Run => run(config, dir).await,
        Cmd::Status => status(config, &store),
        Cmd::ConfirmDeletions => confirm(&store),
        Cmd::Logout => logout(config),
    }
}

fn status(config: &Config, store: &Store) -> Res<()> {
    println!(
        "{}",
        format_status(config, &store.load()?.0, store.last_sync())
    );
    Ok(())
}

fn server_url(config: &Config) -> Res<&str> {
    Ok(config
        .server_url
        .as_deref()
        .ok_or("Aucun serveur configuré : lancez `ftsync login <url>`.")?)
}

async fn login(url: &str, config: &Config, config_path: &Path) -> Res<()> {
    let url = check_url(url)?;
    let url = url.as_str();
    let info = checked_info(url).await?;
    authenticate(&info, url, config.callback_port)
        .await
        .map_err(login_failure)?;
    save_server_url(config_path, url)?;
    println!("Connecté à {url}.");
    Ok(())
}

async fn checked_info(url: &str) -> Res<ServerInfo> {
    Ok(HttpServer::new(url, Anonymous)?.info().await?)
}

/// The browser round trip; the refresh token lands in the keychain under the server URL.
async fn authenticate(info: &ServerInfo, url: &str, port: u16) -> Result<(), AuthError> {
    let keyring = KeyringStore {
        account: url.to_owned(),
    };
    OidcTokens::login(info, keyring, port, |link| {
        println!("Ouvrez ce lien pour vous connecter : {link}");
        webbrowser::open(link).is_ok()
    })
    .await
    .map(drop)
}

async fn connect(url: &str) -> Result<Http, SyncError> {
    let url = normalize_url(url);
    let info = HttpServer::new(url, Anonymous)?.info().await?;
    let keyring = KeyringStore {
        account: url.to_owned(),
    };
    HttpServer::new(url, OidcTokens::resume(&info, keyring).await?)
}

fn data_dir(config: &Config) -> Res<PathBuf> {
    let home = dirs::home_dir().ok_or("Dossier personnel introuvable.")?;
    let candidates =
        freetube_data_dir_candidates(current_os(), &home, dirs::config_dir().as_deref());
    Ok(resolve_data_dir(config, &candidates)?)
}

fn engine(server: Http, data: &Path, dir: &Path) -> Eng {
    Engine {
        data: FsDataDir {
            dir: data.to_owned(),
            backup_dir: dir.join("backups"),
        },
        server,
        store: Store {
            dir: dir.to_owned(),
        },
        clock: now_ms,
    }
}

fn probe(config: &Config) -> SysinfoProbe {
    SysinfoProbe {
        names: config.process_names.clone(),
    }
}

async fn sync_once(config: &Config, dir: &Path) -> Res<()> {
    let engine = engine(connect(server_url(config)?).await?, &data_dir(config)?, dir);
    let (phase, report) = tick(&engine, &probe(config), None).await;
    println!("{}", format_tick(phase, report)?);
    Ok(())
}

async fn run(config: &Config, dir: &Path) -> Res<()> {
    let url = server_url(config)?;
    let poll = Duration::from_secs(config.poll_secs);
    let probe = probe(config);
    let data = data_dir(config)?;
    let (stop_tx, mut stop) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        shutdown_signal().await;
        let _ = stop_tx.send(true);
    });
    let (mut engine, mut delay, mut last) = (None, poll, None);
    let mut notices = Notices::default();
    while !*stop.borrow() {
        let result = run_once(&mut engine, (config, &data, dir), &probe, &mut last).await;
        let outcome = classify(&result);
        announce(&mut notices, url, &result, outcome);
        delay = next_delay(delay, outcome, poll);
        tokio::select! {
            () = tokio::time::sleep(delay) => {}
            _ = stop.changed() => {}
        }
    }
    Ok(())
}

/// Which notices are already on screen, so each shows once per streak.
#[derive(Default)]
struct Notices {
    login: bool,
    blocked: bool,
}

fn announce(notices: &mut Notices, url: &str, result: &TickResult, outcome: Outcome) {
    if let Some(line) = tick_line(result) {
        println!("{line}");
    }
    if let Err(e) = result {
        tracing::warn!("synchronisation échouée : {e}");
    }
    if notice_once(&mut notices.login, outcome == Outcome::LoginRequired) {
        eprintln!("Reconnexion requise : lancez `ftsync login {url}`.");
    }
    let blocked = blocked_in(result);
    if notice_once(&mut notices.blocked, !blocked.is_empty()) {
        println!("{}", format_blocked(blocked));
    }
}

/// One tick under the instance lock, connecting first if the previous attempts could not.
/// `None` when a one-shot command holds the lock: this tick is skipped.
async fn run_once(
    engine: &mut Option<Eng>,
    (config, data, dir): (&Config, &Path, &Path),
    probe: &SysinfoProbe,
    last: &mut Option<Phase>,
) -> TickResult {
    let _lock = match lock_instance(dir) {
        Ok(lock) => lock,
        Err(LockError::Busy) => {
            tracing::debug!("une autre commande ftsync est en cours : tick ignoré");
            return Ok(None);
        }
        Err(LockError::Io(e)) => return Err(StateError::Io(e).into()),
    };
    let ready = match engine.take() {
        Some(e) => e,
        None => self::engine(
            connect(config.server_url.as_deref().unwrap_or_default()).await?,
            data,
            dir,
        ),
    };
    let (phase, report) = tick(engine.insert(ready), probe, *last).await;
    *last = Some(phase);
    report.map(|r| Some((phase, r)))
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

fn confirm(store: &Store) -> Res<()> {
    let blocked = confirm_deletions(store)?;
    if blocked.is_empty() {
        println!("Aucune suppression bloquée.");
    } else {
        let names: Vec<_> = blocked.into_iter().map(collection_name).collect();
        println!(
            "La prochaine synchro supprimera dans : {}.",
            names.join(", ")
        );
    }
    Ok(())
}

fn logout(config: &Config) -> Res<()> {
    auth::logout(&KeyringStore {
        account: normalize_url(server_url(config)?).to_owned(),
    })?;
    println!("Déconnecté. L'état local est conservé.");
    Ok(())
}
