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
        Anonymous, check_url, collection_name, confirm_deletions, format_report, format_status,
        now_ms, resolve_data_dir, save_server_url,
    },
    auth::{AuthError, KeyringStore, OidcTokens, SecretStore},
    config::{Config, client_dir, current_os, freetube_data_dir_candidates},
    datadir::FsDataDir,
    engine::{Engine, EngineError, Report},
    lock::{LockError, lock_instance},
    probe::SysinfoProbe,
    server::{HttpServer, SyncError, SyncServer},
    state::Store,
    sync::{Phase, classify, next_delay, notice_once, tick},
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
    // `status` only reads, so it runs beside a long-lived `run`.
    let _lock = (!matches!(command, Cmd::Status))
        .then(|| lock_instance(&dir))
        .transpose()?;
    dispatch(command, &config, &dir).await
}

async fn dispatch(command: Cmd, config: &Config, dir: &Path) -> Res<()> {
    let store = Store {
        dir: dir.to_owned(),
    };
    match command {
        Cmd::Login { server_url } => login(&server_url, &dir.join("config.toml")).await,
        Cmd::Sync => sync_once(config, dir).await,
        Cmd::Run => run(config, dir).await,
        Cmd::Status => status(config, &store),
        Cmd::ConfirmDeletions => confirm(&store),
        Cmd::Logout => logout(config),
    }
}

fn status(config: &Config, store: &Store) -> Res<()> {
    println!("{}", format_status(config, &store.load()?.0));
    Ok(())
}

fn server_url(config: &Config) -> Res<&str> {
    Ok(config
        .server_url
        .as_deref()
        .ok_or("Aucun serveur configuré : lancez `ftsync login <url>`.")?)
}

async fn login(url: &str, config_path: &Path) -> Res<()> {
    let info = checked_info(url).await?;
    authenticate(&info, url).await?;
    save_server_url(config_path, url)?;
    println!("Connecté à {url}.");
    Ok(())
}

async fn checked_info(url: &str) -> Res<ServerInfo> {
    check_url(url)?;
    Ok(HttpServer::new(url, Anonymous)?.info().await?)
}

/// The browser round trip; the refresh token lands in the keychain under the server URL.
async fn authenticate(info: &ServerInfo, url: &str) -> Result<(), AuthError> {
    let keyring = KeyringStore {
        account: url.to_owned(),
    };
    OidcTokens::login(info, keyring, |link| {
        println!("Ouvrez ce lien pour vous connecter : {link}");
        webbrowser::open(link).is_ok()
    })
    .await
    .map(drop)
}

async fn connect(url: &str) -> Result<Http, SyncError> {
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
    println!("{}", format_report(phase, &report?));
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
    let (mut engine, mut delay, mut last, mut shown) = (None, poll, None, false);
    while !*stop.borrow() {
        let result = run_once(&mut engine, (config, &data, dir), &probe, &mut last).await;
        let outcome = classify(&result);
        match &result {
            Ok((phase, report)) if *report != Report::default() => {
                println!("{}", format_report(*phase, report));
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("synchronisation échouée : {e}"),
        }
        if notice_once(&mut shown, outcome) {
            eprintln!("Reconnexion requise : lancez `ftsync login {url}`.");
        }
        delay = next_delay(delay, outcome, poll);
        tokio::select! {
            () = tokio::time::sleep(delay) => {}
            _ = stop.changed() => {}
        }
    }
    Ok(())
}

/// One tick, connecting first if the previous attempts could not.
async fn run_once(
    engine: &mut Option<Eng>,
    (config, data, dir): (&Config, &Path, &Path),
    probe: &SysinfoProbe,
    last: &mut Option<Phase>,
) -> Result<(Phase, Report), EngineError> {
    if engine.is_none() {
        let server = connect(config.server_url.as_deref().unwrap_or_default()).await?;
        *engine = Some(self::engine(server, data, dir));
    }
    let Some(engine) = engine.as_ref() else {
        return Err(SyncError::Unauthorized.into());
    };
    let (phase, report) = tick(engine, probe, *last).await;
    *last = Some(phase);
    report.map(|r| (phase, r))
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
    println!("La prochaine synchro autorisera les suppressions massives.");
    if !blocked.is_empty() {
        let names: Vec<_> = blocked.into_iter().map(collection_name).collect();
        println!("Collections concernées : {}.", names.join(", "));
    }
    Ok(())
}

fn logout(config: &Config) -> Res<()> {
    KeyringStore {
        account: server_url(config)?.to_owned(),
    }
    .clear()?;
    println!("Déconnecté. L'état local est conservé.");
    Ok(())
}
