//! Container health check: the distroless image has no shell or curl, so the binary probes itself.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

const DEFAULT_BIND: &str = "0.0.0.0:8080";

/// Wildcard bind hosts are reached through loopback; any other host is probed as is.
#[must_use]
pub fn probe_addr(bind: SocketAddr) -> SocketAddr {
    if bind.ip().is_unspecified() {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), bind.port())
    } else {
        bind
    }
}

/// True only for `200` with body `ok` within 3 s.
pub async fn probe(addr: SocketAddr) -> bool {
    fetch(addr)
        .await
        .is_ok_and(|(status, body)| status == reqwest::StatusCode::OK && body == "ok")
}

async fn fetch(addr: SocketAddr) -> reqwest::Result<(reqwest::StatusCode, String)> {
    let resp = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()?
        .get(format!("http://{addr}/healthz"))
        .send()
        .await?;
    Ok((resp.status(), resp.text().await?))
}

/// Probes the server configured by `FTSYNC_BIND` (only that variable is read).
///
/// # Errors
/// A message when the bind address is invalid or the server is unhealthy.
pub async fn check(bind: Option<&str>) -> Result<(), String> {
    let bind: SocketAddr = bind
        .unwrap_or(DEFAULT_BIND)
        .parse()
        .map_err(|e| format!("FTSYNC_BIND: {e}"))?;
    let addr = probe_addr(bind);
    if probe(addr).await {
        Ok(())
    } else {
        Err(format!("unhealthy: no 200 ok from http://{addr}/healthz"))
    }
}

/// Whether the first CLI argument asks for the health check instead of serving.
#[must_use]
pub fn requested(first_arg: Option<&str>) -> bool {
    first_arg == Some("healthcheck")
}
