use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use ftsync_server::api::{AppState, now_ms, router};
use ftsync_server::auth::{AuthConfig, Verifier, with_backoff};
use ftsync_server::config::ServerConfig;
use ftsync_server::store::Store;
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

// Kept thin on purpose: every function stays tiny because this file is not covered by unit
// tests (the Docker smoke test exercises it).

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    run().await.map_or_else(fail, |()| ExitCode::SUCCESS)
}

fn fail(e: String) -> ExitCode {
    eprintln!("ftsync-server: {e}");
    ExitCode::FAILURE
}

async fn run() -> Result<(), String> {
    if ftsync_server::health::requested(std::env::args().nth(1).as_deref()) {
        healthcheck().await
    } else {
        start().await
    }
}

async fn start() -> Result<(), String> {
    state(ServerConfig::from_env(|k| std::env::var(k).ok())?).await
}

async fn healthcheck() -> Result<(), String> {
    ftsync_server::health::check(std::env::var("FTSYNC_BIND").ok().as_deref()).await
}

async fn state(cfg: ServerConfig) -> Result<(), String> {
    let store = open_store(&cfg)?;
    with_store(cfg, store).await
}

async fn with_store(cfg: ServerConfig, store: Store) -> Result<(), String> {
    let verifier = verifier(&cfg).await?;
    listen(AppState::new(
        Arc::new(store),
        Arc::new(verifier),
        Arc::new(cfg),
    ))
    .await
}

async fn listen(state: AppState) -> Result<(), String> {
    tracing::info!(addr = %state.cfg.bind, "listening");
    maintenance(&state);
    let listener = bind(state.cfg.bind).await?;
    serve(listener, state).await
}

async fn bind(addr: SocketAddr) -> Result<TcpListener, String> {
    TcpListener::bind(addr)
        .await
        .map_err(|e| format!("cannot bind {addr}: {e}"))
}

async fn serve(listener: TcpListener, state: AppState) -> Result<(), String> {
    axum::serve(
        listener,
        router(state).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown())
    .await
    .map_err(|e| format!("server error: {e}"))
}

fn open_store(cfg: &ServerConfig) -> Result<Store, String> {
    let dir = cfg.db_path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(dir) = dir.filter(|d| !d.is_dir()) {
        return Err(format!(
            "FTSYNC_DB: directory {} does not exist",
            dir.display()
        ));
    }
    Store::open(&cfg.db_path).map_err(|e| format!("cannot open database: {e}"))
}

async fn verifier(cfg: &ServerConfig) -> Result<Verifier, String> {
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::limited(3))
        .build()
        .map_err(|e| format!("cannot build HTTP client: {e}"))?;
    // The IdP may boot after us: retry for 2 + 4 + ... + 64 s, about two minutes.
    with_backoff(
        || Verifier::discover_explained(auth_config(cfg), http.clone()),
        Duration::from_secs(2),
        6,
    )
    .await
    .map_err(|e| format!("cannot load the OIDC keys of {}: {e}", cfg.issuer))
}

fn auth_config(cfg: &ServerConfig) -> AuthConfig {
    AuthConfig {
        issuer: cfg.issuer.clone(),
        audience: cfg.audience.clone(),
        required_claim: cfg.required_claim.clone(),
    }
}

/// Every minute, starting now: drops limiter entries whose quota is fully replenished and
/// change ids past their replay retention.
fn maintenance(state: &AppState) {
    let (limits, store) = (state.limits.clone(), state.store.clone());
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(60));
        loop {
            tick.tick().await;
            limits.ip.retain_recent();
            limits.user.retain_recent();
            prune_seen(store.clone()).await;
        }
    });
}

async fn prune_seen(store: Arc<Store>) {
    let pruned = tokio::task::spawn_blocking(move || store.prune_seen(now_ms())).await;
    if let Ok(Err(e)) = pruned {
        tracing::error!(error = %e, "cannot prune seen change ids");
    }
}

async fn shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = term.recv() => {},
                _ = tokio::signal::ctrl_c() => {},
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
