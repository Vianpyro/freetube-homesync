//! Server settings, read once from `FTSYNC_*` environment variables.

use std::net::SocketAddr;
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::PathBuf;
use std::str::FromStr;

#[derive(Debug)]
pub struct ServerConfig {
    pub bind: SocketAddr,
    pub db_path: PathBuf,
    pub issuer: String,
    pub client_id: String,
    pub audience: String,
    pub required_claim: Option<(String, String)>,
    pub max_body_bytes: usize,
    pub quota_entries: usize,
    pub rate_per_min_user: u32,
    pub rate_per_min_ip: u32,
    /// Client address header (`FTSYNC_REAL_IP_HEADER`), rightmost element of a list. Only set
    /// it behind a proxy that sets or overwrites it, otherwise clients pick their own bucket.
    pub real_ip_header: Option<String>,
}

fn parsed<T: FromStr>(
    get: &impl Fn(&str) -> Option<String>,
    name: &str,
    default: &str,
) -> Result<T, String> {
    get(name)
        .as_deref()
        .unwrap_or(default)
        .parse()
        .map_err(|_| format!("{name} is invalid"))
}

fn rate(get: &impl Fn(&str) -> Option<String>, name: &str, default: &str) -> Result<u32, String> {
    Ok(parsed::<NonZeroU32>(get, name, default)?.get())
}

fn size(get: &impl Fn(&str) -> Option<String>, name: &str, default: &str) -> Result<usize, String> {
    Ok(parsed::<NonZeroUsize>(get, name, default)?.get())
}

fn required(get: &impl Fn(&str) -> Option<String>, name: &str) -> Result<String, String> {
    get(name).ok_or_else(|| format!("{name} is required"))
}

fn https_issuer(issuer: String) -> Result<String, String> {
    let host = issuer
        .strip_prefix("https://")
        .and_then(|rest| rest.split('/').next());
    if host.is_some_and(|h| !h.is_empty()) {
        Ok(issuer)
    } else {
        Err("FTSYNC_ISSUER must be an https:// URL with a host".into())
    }
}

fn optional_claim(
    get: &impl Fn(&str) -> Option<String>,
) -> Result<Option<(String, String)>, String> {
    get("FTSYNC_REQUIRED_CLAIM")
        .map(|raw| claim(&raw))
        .transpose()
}

fn claim(raw: &str) -> Result<(String, String), String> {
    match raw.split_once('=') {
        Some((name, value)) if !name.is_empty() && !value.is_empty() => {
            Ok((name.into(), value.into()))
        }
        _ => Err("FTSYNC_REQUIRED_CLAIM must be name=value".into()),
    }
}

/// Body cap, entry quota, per-user and per-IP requests per minute.
fn limits(get: &impl Fn(&str) -> Option<String>) -> Result<(usize, usize, u32, u32), String> {
    Ok((
        size(get, "FTSYNC_MAX_BODY_BYTES", "8388608")?,
        size(get, "FTSYNC_QUOTA_ENTRIES", "500000")?,
        rate(get, "FTSYNC_RATE_PER_MIN_USER", "120")?,
        rate(get, "FTSYNC_RATE_PER_MIN_IP", "300")?,
    ))
}

impl ServerConfig {
    /// Empty variables count as unset.
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let get = |name: &str| get(name).filter(|v| !v.is_empty());
        let issuer = https_issuer(required(&get, "FTSYNC_ISSUER")?)?;
        let client_id = required(&get, "FTSYNC_CLIENT_ID")?;
        let limits = limits(&get)?;
        Ok(Self {
            bind: parsed(&get, "FTSYNC_BIND", "0.0.0.0:8080")?,
            db_path: parsed(&get, "FTSYNC_DB", "/data/ftsync.sqlite3")?,
            issuer,
            audience: get("FTSYNC_AUDIENCE").unwrap_or_else(|| client_id.clone()),
            client_id,
            required_claim: optional_claim(&get)?,
            max_body_bytes: limits.0,
            quota_entries: limits.1,
            rate_per_min_user: limits.2,
            rate_per_min_ip: limits.3,
            real_ip_header: get("FTSYNC_REAL_IP_HEADER"),
        })
    }
}
