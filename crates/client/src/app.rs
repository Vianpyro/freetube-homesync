//! The testable parts of the `ftsync` commands; `main.rs` only wires them to the OS.
use std::path::{Path, PathBuf};

use chrono::{DateTime, Local};
use ftsync_core::merge::Change;
use ftsync_core::model::{Collection, Entries};

use crate::auth::AuthError;
use crate::config::{
    Config, ConfigError, current_os, freetube_data_dir_candidates, without_trailing_slash,
};
use crate::engine::{EngineError, Report, start_over};
use crate::server::{SyncError, TokenSource};
use crate::state::{State, StateError, Store};
use crate::sync::Phase;

/// No single FreeTube data directory to sync.
#[derive(thiserror::Error, Debug)]
pub enum NoDataDir {
    #[error(
        "Dossier de données FreeTube introuvable. Emplacements essayés : {0}. Indiquez `data_dir` dans config.toml."
    )]
    Missing(String),
    /// Two installs (Linux: native and Flatpak): syncing the wrong one would look like a
    /// mass deletion, so the user picks.
    #[error(
        "Plusieurs dossiers de données FreeTube : {0}. Indiquez lequel synchroniser dans `data_dir` (config.toml)."
    )]
    Ambiguous(String),
}

/// What a failed `ftsync login` reports: a taken callback port is the one failure the user
/// fixes by hand, so it says how.
pub fn login_failure(e: AuthError) -> Box<dyn std::error::Error> {
    match e {
        AuthError::PortInUse(p) => {
            format!("Le port {p} est déjà utilisé : changez `callback_port` dans config.toml.")
                .into()
        }
        e => e.into(),
    }
}

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// FreeTube's folder for the current user (see `resolve_data_dir`).
///
/// # Errors
/// `NoDataDir` when none exists.
pub fn user_data_dir(config: &Config) -> Result<PathBuf, NoDataDir> {
    let home = dirs::home_dir().unwrap_or_default();
    let candidates =
        freetube_data_dir_candidates(current_os(), &home, dirs::config_dir().as_deref());
    resolve_data_dir(config, &candidates)
}

/// `data_dir` from the config, else the one candidate that exists.
///
/// # Errors
/// `Missing`, listing the candidates, when none exists; `Ambiguous` when several do.
pub fn resolve_data_dir(config: &Config, candidates: &[PathBuf]) -> Result<PathBuf, NoDataDir> {
    if let Some(dir) = &config.data_dir {
        return Ok(dir.clone());
    }
    let list = |ps: &[&PathBuf]| {
        let names: Vec<_> = ps.iter().map(|p| p.display().to_string()).collect();
        names.join(", ")
    };
    let found: Vec<_> = candidates.iter().filter(|p| p.is_dir()).collect();
    match found[..] {
        [one] => Ok(one.clone()),
        [] => Err(NoDataDir::Missing(list(
            &candidates.iter().collect::<Vec<_>>(),
        ))),
        _ => Err(NoDataDir::Ambiguous(list(&found))),
    }
}

/// The URL rules of `Config`: https, or http on loopback, no credentials. Returns the URL
/// without trailing slashes.
///
/// # Errors
/// `Invalid` naming the rule.
pub fn check_url(url: &str) -> Result<String, ConfigError> {
    let url = without_trailing_slash(url);
    let mut table = toml::Table::new();
    table.insert("server_url".into(), url.into());
    Config::parse(&table.to_string())?;
    Ok(url.to_owned())
}

/// Writes `server_url` into the config file, keeping its other keys. The file is parsed and
/// written back as TOML, so its comments and layout are lost; the result is validated first.
///
/// # Errors
/// `Invalid` for a bad URL or an unreadable config, `Io` when the file cannot be read or written.
pub fn save_server_url(path: &Path, url: &str) -> Result<(), ConfigError> {
    let io = |source| ConfigError::Io {
        path: path.to_owned(),
        source,
    };
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(io(e)),
    };
    let invalid = |e: &dyn std::fmt::Display| ConfigError::Invalid(e.to_string());
    let mut table: toml::Table = toml::from_str(&text).map_err(|e| invalid(&e))?;
    table.insert("server_url".into(), without_trailing_slash(url).into());
    let out = toml::to_string(&table).map_err(|e| invalid(&e))?;
    Config::parse(&out)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(io)?;
    }
    std::fs::write(path, out).map_err(io)
}

/// Allows the next sync to delete what the guard blocked; returns those collections. With
/// nothing blocked it changes nothing: a standing permission would defeat the guard.
///
/// # Errors
/// Any `StateError` from loading or saving.
pub fn confirm_deletions(store: &Store) -> Result<Vec<Collection>, StateError> {
    let (mut state, base) = store.load()?;
    if !state.blocked.is_empty() {
        state.allow_deletions.clone_from(&state.blocked);
        store.save(&state, &base)?;
    }
    Ok(state.blocked)
}

/// Gives up the blocked deletions instead: the base is forgotten (the outbox kept) and the
/// next sync is a first sync, where the server wins, so it brings back the server's copy of
/// what was deleted. Returns the collections that were blocked; with none it changes nothing.
///
/// # Errors
/// Any `StateError` from loading or saving.
pub fn restore(store: &Store) -> Result<Vec<Collection>, StateError> {
    let (mut state, _) = store.load()?;
    let blocked = std::mem::take(&mut state.blocked);
    if !blocked.is_empty() {
        state.allow_deletions.clear();
        forget_base(store, state)?;
    }
    Ok(blocked)
}

/// After a login to another server: what this device synced with the old one says nothing
/// about the new one, so the next sync is a first sync against an empty base. What came from
/// the old server (pending, held and refused changes, its epoch) goes; the local edits not
/// yet sent (the outbox) stay, for the new server.
///
/// # Errors
/// Any `StateError` from loading or saving.
pub fn server_changed(store: &Store) -> Result<(), StateError> {
    let mut state = store.load()?.0;
    state.pending.clear();
    state.held.clear();
    state.push_refused = None;
    state.epoch = None;
    forget_base(store, state)
}

/// The next sync is a first sync (the server wins) against an empty base.
fn forget_base(store: &Store, mut state: State) -> Result<(), StateError> {
    start_over(&mut state);
    store.save(&state, &Entries::new())
}

/// For the anonymous `GET /v1/config` that precedes any login.
pub struct Anonymous;

impl TokenSource for Anonymous {
    async fn token(&self) -> Result<String, SyncError> {
        Err(SyncError::Unauthorized)
    }
    async fn refresh(&self) -> Result<String, SyncError> {
        Err(SyncError::Unauthorized)
    }
}

pub fn collection_name(c: Collection) -> String {
    serde_json::to_value(c)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn held_line(c: &Change) -> String {
    let key = &c.key;
    let id = key
        .parent
        .as_ref()
        .map_or(key.id.clone(), |p| format!("{p}/{}", key.id));
    format!("  - {id} ({})", collection_name(key.collection))
}

pub fn local_time(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms).map_or_else(
        || "inconnue".into(),
        |t| {
            t.with_timezone(&Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        },
    )
}

/// Whether a tick did anything worth a line.
pub fn has_news(report: &Report) -> bool {
    (report.pushed, report.pulled, report.held) != (0, 0, 0) || report.applied
}

/// What a tick moved.
pub fn format_report(phase: Phase, report: &Report) -> String {
    let mut out = format!(
        "Envoyés : {}, reçus : {}, écartés : {}.",
        report.pushed, report.pulled, report.held
    );
    if report.applied {
        out.push_str(" Écrits dans FreeTube.");
    } else if phase == Phase::Running && report.pulled > 0 {
        out.push_str(WRITE_ON_CLOSE);
    }
    if let Some(code) = report.refused {
        out.push_str(&refused_line(code));
    }
    out
}

/// What `sync` prints: the report and the blocked notice, or the write-on-close notice when
/// FreeTube opened mid-sync (not a failure).
///
/// # Errors
/// Any other `EngineError`.
pub fn format_tick(
    phase: Phase,
    result: Result<Report, EngineError>,
) -> Result<String, EngineError> {
    match result {
        Err(EngineError::FreeTubeRunning) => Ok(WRITE_ON_CLOSE.trim_start().to_owned()),
        Err(e) => Err(e),
        Ok(report) => {
            let mut out = format_report(phase, &report);
            if !report.blocked.is_empty() {
                out.push('\n');
                out.push_str(&format_blocked(&report.blocked));
            }
            Ok(out)
        }
    }
}

/// Shown when FreeTube opened between the probe and the write.
pub const WRITE_ON_CLOSE: &str = " FreeTube est ouvert : écriture à sa fermeture.";

fn refused_line(code: u16) -> String {
    format!(" Envoi refusé par le serveur ({code}) : les changements restent en attente.")
}

const RESTORE: &str = "ftsync restore";

/// The guard's notice for the collections it holds back.
pub fn format_blocked(blocked: &[Collection]) -> String {
    let names: Vec<_> = blocked.iter().map(|c| collection_name(*c)).collect();
    format!(
        "Suppressions bloquées ({}) : lancez `ftsync confirm-deletions` pour autoriser, ou `{RESTORE}` pour récupérer la copie du serveur.",
        names.join(", ")
    )
}

/// What `ftsync status` prints. Keys and collections only, never a document's content.
/// `last_sync` from `Store::last_sync`; older versions kept it in the state.
pub fn format_status(config: &Config, state: &State, last_sync: Option<i64>) -> String {
    let mut out = vec![
        format!(
            "Serveur : {}",
            config.server_url.as_deref().unwrap_or("non configuré")
        ),
        format!("Appareil : {}", state.device_id),
        format!(
            "Dernière synchro : {}",
            last_sync
                .or(state.last_sync_ms)
                .map_or_else(|| "jamais".into(), local_time)
        ),
        format!("À écrire dans FreeTube : {}", state.pending.len()),
        format!("À envoyer au serveur : {}", state.outbox.len()),
        format!("Changements écartés : {}", state.held.len()),
    ];
    out.extend(state.held.iter().map(held_line));
    out.extend(
        state
            .push_refused
            .map(|c| refused_line(c).trim_start().to_owned()),
    );
    if !state.blocked.is_empty() {
        out.push("Suppressions massives bloquées :".into());
        out.extend(
            state
                .blocked
                .iter()
                .map(|c| format!("  - {}", collection_name(*c))),
        );
        out.push(format!(
            "Lancez `ftsync confirm-deletions` pour autoriser, ou `{RESTORE}` pour récupérer la copie du serveur."
        ));
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ftsync_core::model::EntryKey;
    use serde_json::json;
    use uuid::Uuid;

    #[test]
    fn login_failure_explains_a_taken_port() {
        assert_eq!(
            login_failure(AuthError::PortInUse(47821)).to_string(),
            "Le port 47821 est déjà utilisé : changez `callback_port` dans config.toml."
        );
        assert_eq!(
            login_failure(AuthError::Timeout).to_string(),
            "login timed out"
        );
    }

    fn change(parent: Option<&str>, id: &str, collection: Collection) -> Change {
        Change {
            id: Uuid::new_v4(),
            key: EntryKey {
                collection,
                parent: parent.map(str::to_owned),
                id: id.into(),
            },
            doc: Some(json!({"title": "SECRET TITLE", "name": "SECRET NAME"})),
            changed_at: 1,
            device_id: Uuid::new_v4(),
        }
    }

    fn state() -> (tempfile::TempDir, Store, State) {
        let t = tempfile::tempdir().unwrap();
        let store = Store {
            dir: t.path().into(),
        };
        let (state, _) = store.load().unwrap();
        (t, store, state)
    }

    #[test]
    fn status_never_prints_doc_content() {
        let (_t, _s, mut st) = state();
        let c = change(None, "vid1", Collection::History);
        st.pending.insert(c.key.clone(), c);
        let c = change(None, "vid2", Collection::History);
        st.outbox.insert(c.key.clone(), c);
        st.held
            .push(change(Some("pl"), "vid3", Collection::PlaylistItems));
        st.blocked.push(Collection::Playlists);
        st.last_sync_ms = Some(1_700_000_000_000); // 2023, an older version's record
        let config = Config {
            server_url: Some("https://sync.example".into()),
            ..Config::default()
        };
        let text = format_status(&config, &st, Some(1_764_331_200_000)); // 2025-11-28 12:00 UTC
        assert!(!text.contains("SECRET"), "{text}");
        assert!(text.contains("Serveur : https://sync.example"), "{text}");
        assert!(text.contains(&st.device_id.to_string()), "{text}");
        assert!(text.contains("Dernière synchro : 2025-11-"), "{text}");
        let legacy = format_status(&config, &st, None);
        assert!(legacy.contains("Dernière synchro : 2023-"), "{legacy}");
        assert!(text.contains("À écrire dans FreeTube : 1"), "{text}");
        assert!(text.contains("À envoyer au serveur : 1"), "{text}");
        assert!(text.contains("Changements écartés : 1"), "{text}");
        assert!(text.contains("  - pl/vid3 (playlist_items)"), "{text}");
        assert!(text.contains("  - playlists"), "{text}");
        assert!(text.contains("`ftsync confirm-deletions`"), "{text}");
        assert!(text.contains("`ftsync restore`"), "{text}");
        assert!(!text.contains("Envoi refusé"), "{text}");
        st.push_refused = Some(413);
        let text = format_status(&config, &st, None);
        assert!(
            text.contains(
                "
Envoi refusé par le serveur (413)"
            ),
            "{text}"
        );
    }

    #[test]
    fn status_of_a_fresh_install() {
        let (_t, _s, st) = state();
        let text = format_status(&Config::default(), &st, None);
        assert!(text.contains("Serveur : non configuré"), "{text}");
        assert!(text.contains("Dernière synchro : jamais"), "{text}");
        assert!(!text.contains("confirm-deletions"), "{text}");
        assert!(!text.contains("  - "), "{text}");
        assert_eq!(local_time(i64::MAX), "inconnue");
        assert_eq!(
            held_line(&change(None, "v", Collection::History)),
            "  - v (history)"
        );
    }

    #[test]
    fn confirm_deletions_sets_the_flag_and_names_the_collections() {
        let (_t, store, mut st) = state();
        st.blocked.push(Collection::Playlists);
        store.save(&st, &Default::default()).unwrap();
        assert_eq!(confirm_deletions(&store).unwrap(), [Collection::Playlists]);
        let (after, _) = store.load().unwrap();
        assert_eq!(after.allow_deletions, [Collection::Playlists]);
        assert_eq!(after.blocked, [Collection::Playlists]);
    }

    #[test]
    fn a_new_server_keeps_only_the_outbox() {
        let (_t, store, mut st) = state();
        let c = change(None, "vid1", Collection::History);
        st.pending.insert(c.key.clone(), c);
        let c = change(None, "vid2", Collection::History);
        st.outbox.insert(c.key.clone(), c);
        st.held.push(change(None, "vid3", Collection::History));
        (st.push_refused, st.epoch) = (Some(413), Some(Uuid::new_v4()));
        (st.cursor, st.first_sync_done) = (9, true);
        let base = [(change(None, "b", Collection::History).key, json!(1))].into();
        store.save(&st, &base).unwrap();
        server_changed(&store).unwrap();
        let (after, base) = store.load().unwrap();
        assert!(base.is_empty());
        assert_eq!(
            after,
            State {
                pending: Default::default(),
                held: Vec::new(),
                push_refused: None,
                epoch: None,
                cursor: 0,
                first_sync_done: false,
                ..st
            }
        );
    }

    #[test]
    fn confirm_deletions_with_nothing_blocked_changes_nothing() {
        let (_t, store, _) = state();
        assert!(confirm_deletions(&store).unwrap().is_empty());
        assert!(!store.dir.join("state.json").exists());
        let (st, _) = store.load().unwrap();
        assert!(st.allow_deletions.is_empty());
    }

    #[test]
    fn data_dir_is_configured_else_first_existing_candidate() {
        let t = tempfile::tempdir().unwrap();
        let missing = t.path().join("missing");
        let there = t.path().join("there");
        let also = t.path().join("also");
        std::fs::create_dir(&there).unwrap();
        std::fs::create_dir(&also).unwrap();
        let cands = [missing.clone(), there.clone()];
        let none = Config::default();
        assert_eq!(resolve_data_dir(&none, &cands).unwrap(), there);
        let both = [missing.clone(), there.clone(), also.clone()];
        let e = resolve_data_dir(&none, &both).unwrap_err();
        assert!(
            matches!(&e, NoDataDir::Ambiguous(l) if l.contains("there") && l.contains("also") && !l.contains("missing")),
            "{e}"
        );
        assert!(e.to_string().contains("`data_dir`"), "{e}");
        let set = Config {
            data_dir: Some("/x".into()),
            ..Config::default()
        };
        assert_eq!(resolve_data_dir(&set, &cands).unwrap(), Path::new("/x"));
        let e = resolve_data_dir(&none, &[missing.clone(), t.path().join("m2")]).unwrap_err();
        assert!(
            matches!(&e, NoDataDir::Missing(l) if l.contains("missing") && l.contains(", ") && l.contains("m2")),
            "{e}"
        );
        assert!(resolve_data_dir(&none, &[]).is_err());
    }

    #[test]
    fn save_server_url_keeps_other_keys_and_validates() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("sub/config.toml");
        save_server_url(&path, "https://a.example").unwrap();
        assert_eq!(
            Config::load(&path).unwrap().server_url.as_deref(),
            Some("https://a.example")
        );
        std::fs::write(&path, "# note\npoll_secs = 7\n").unwrap();
        save_server_url(&path, "https://b.example/").unwrap();
        let c = Config::load(&path).unwrap();
        assert_eq!(
            (c.poll_secs, c.server_url.as_deref()),
            (7, Some("https://b.example"))
        );

        let before = std::fs::read_to_string(&path).unwrap();
        assert!(matches!(
            save_server_url(&path, "http://evil.example"),
            Err(ConfigError::Invalid(_))
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        std::fs::write(&path, "not = [toml").unwrap();
        assert!(matches!(
            save_server_url(&path, "https://a.example"),
            Err(ConfigError::Invalid(_))
        ));
        assert!(matches!(
            save_server_url(t.path(), "https://a.example"),
            Err(ConfigError::Io { .. })
        ));
        // parent is a file: cannot create the directory
        assert!(matches!(
            save_server_url(&path.join("x/config.toml"), "https://a.example"),
            Err(ConfigError::Io { .. })
        ));
    }

    #[test]
    fn report_line() {
        let r = Report {
            pushed: 2,
            pulled: 3,
            held: 1,
            ..Report::default()
        };
        assert_eq!(
            format_report(Phase::Closed, &r),
            "Envoyés : 2, reçus : 3, écartés : 1."
        );
        assert!(
            format_report(
                Phase::Closed,
                &Report {
                    applied: true,
                    ..r.clone()
                }
            )
            .ends_with("Écrits dans FreeTube.")
        );
        assert!(format_report(Phase::Running, &r).contains("à sa fermeture"));
        let refused = Report {
            refused: Some(507),
            ..r.clone()
        };
        assert!(
            format_report(Phase::Closed, &refused).ends_with(
                " Envoi refusé par le serveur (507) : les changements restent en attente."
            )
        );
        let quiet = Report::default();
        assert!(!format_report(Phase::Running, &quiet).contains("fermeture"));
        assert!(!has_news(&quiet));
        for news in [
            Report {
                pushed: 1,
                ..r.clone()
            },
            Report {
                pulled: 1,
                ..quiet.clone()
            },
            Report {
                held: 1,
                ..quiet.clone()
            },
            Report {
                applied: true,
                ..quiet.clone()
            },
        ] {
            assert!(has_news(&news), "{news:?}");
        }
        let text = format_blocked(&[Collection::Playlists, Collection::History]);
        assert!(
            text.contains("(playlists, history)")
                && text.contains("confirm-deletions")
                && text.contains("`ftsync restore`"),
            "{text}"
        );
    }

    #[test]
    fn sync_output() {
        let r = Report {
            blocked: vec![Collection::History],
            ..Report::default()
        };
        let text = format_tick(Phase::Closed, Ok(r)).unwrap();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        assert!(lines[1].starts_with("Suppressions bloquées"));
        let plain = format_tick(Phase::Closed, Ok(Report::default())).unwrap();
        assert_eq!(plain.lines().count(), 1);
        assert_eq!(
            format_tick(Phase::Closed, Err(EngineError::FreeTubeRunning)).unwrap(),
            "FreeTube est ouvert : écriture à sa fermeture."
        );
        assert!(matches!(
            format_tick(Phase::Closed, Err(EngineError::EpochChanged)),
            Err(EngineError::EpochChanged)
        ));
    }

    #[test]
    fn check_url_applies_the_config_rules_and_trims_the_slashes() {
        assert_eq!(check_url("https://a.example").unwrap(), "https://a.example");
        assert_eq!(
            check_url("https://a.example/").unwrap(),
            "https://a.example"
        );
        assert_eq!(
            check_url("https://a.example//").unwrap(),
            "https://a.example"
        );
        assert!(check_url("http://127.0.0.1:8080").is_ok());
        assert!(matches!(
            check_url("http://a.example"),
            Err(ConfigError::Invalid(_))
        ));
    }

    #[tokio::test]
    async fn anonymous_has_no_token() {
        assert!(matches!(
            Anonymous.token().await,
            Err(SyncError::Unauthorized)
        ));
        assert!(matches!(
            Anonymous.refresh().await,
            Err(SyncError::Unauthorized)
        ));
    }

    #[test]
    fn the_clock_is_now() {
        assert!(now_ms() > 1_764_000_000_000);
        assert!(now_ms() < 4_000_000_000_000);
    }
}
