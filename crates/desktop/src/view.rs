//! What the tray shows, derived from plain data so it can be tested without a GUI.

use ftsync_client::app::{collection_name, local_time};
use ftsync_client::cli::Paths;
use ftsync_client::config::Config;
use ftsync_client::daemon::{TickError, TickResult, outcome};
use ftsync_client::engine::EngineError;
use ftsync_client::server::SyncError;
use ftsync_client::sync::{Outcome, notice_once};
use ftsync_core::model::Collection;
use serde::Deserialize;
use serde::de::IgnoredAny;
use std::path::Path;

/// A `TickResult` reduced to what the view needs; unlike `TickResult` it is `Send`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TickSummary {
    Skipped,
    Success,
    /// The server could not be reached (network failure or timeout).
    Unreachable,
    /// Any other failure worth retrying; the details are in the log.
    Failed,
    LoginRequired,
    Setup(String),
}

impl TickSummary {
    pub fn of(result: &TickResult) -> Self {
        match result {
            Ok(None) => Self::Skipped,
            Err(TickError::Setup(why)) => Self::Setup(why.clone()),
            Err(TickError::Engine(EngineError::Sync(SyncError::Unreachable(_)))) => {
                Self::Unreachable
            }
            _ => match outcome(result) {
                Outcome::Success => Self::Success,
                Outcome::Transient => Self::Failed,
                Outcome::LoginRequired => Self::LoginRequired,
            },
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum HealthKind {
    #[default]
    Unknown,
    Ok,
    Unreachable,
    Failed,
    LoginRequired,
    Setup(String),
}

/// The current health and when its streak started.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Health {
    pub since_ms: Option<i64>,
    pub kind: HealthKind,
}

impl Health {
    /// Folds a tick in; `since_ms` only moves when the kind changes.
    #[must_use]
    pub fn after(self, tick: &TickSummary, now_ms: i64) -> Self {
        let kind = match tick {
            TickSummary::Skipped => return self,
            TickSummary::Success => HealthKind::Ok,
            TickSummary::Unreachable => HealthKind::Unreachable,
            TickSummary::Failed => HealthKind::Failed,
            TickSummary::LoginRequired => HealthKind::LoginRequired,
            TickSummary::Setup(why) => HealthKind::Setup(why.clone()),
        };
        if kind == self.kind {
            self
        } else {
            Self {
                since_ms: Some(now_ms),
                kind,
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Update {
    pub version: String,
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    SyncNow,
    Login,
    ConfirmDeletions,
    Restore,
    OpenUpdate(String),
    ToggleAutostart,
    Quit,
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub configured: bool,
    pub health: Health,
    pub last_sync_ms: Option<i64>,
    pub blocked: Vec<Collection>,
    pub held: usize,
    /// HTTP status of a push the server refused for good (e.g. 413).
    pub push_refused: Option<u16>,
    pub update: Option<Update>,
    /// `None` when the autostart is managed elsewhere.
    pub autostart: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IconKind {
    Ok,
    Warning,
    Error,
}

#[derive(Clone, Debug)]
pub struct TrayView {
    pub icon: IconKind,
    pub tooltip: String,
    pub status: String,
    pub last_sync: String,
    pub items: Vec<(String, Action)>,
    pub autostart: Option<bool>,
}

fn item(label: &str, action: Action) -> (String, Action) {
    (label.to_owned(), action)
}

/// Status line and icon; precedence: unconfigured, login, refused push, setup, unreachable or
/// failed, blocked deletions, ok, unknown.
fn status(s: &Snapshot) -> (String, IconKind) {
    let since = || local_time(s.health.since_ms.unwrap_or_default());
    match (&s.health.kind, s.push_refused) {
        _ if !s.configured => ("Pas encore connecté".into(), IconKind::Warning),
        (HealthKind::LoginRequired, _) => ("Reconnexion requise".into(), IconKind::Error),
        (_, Some(code)) => (
            format!("Envoi refusé par le serveur (HTTP {code})"),
            IconKind::Error,
        ),
        (HealthKind::Setup(why), _) => (why.clone(), IconKind::Warning),
        (kind @ (HealthKind::Unreachable | HealthKind::Failed), _) => (
            failing(*kind == HealthKind::Failed, &since()),
            IconKind::Warning,
        ),
        _ if !s.blocked.is_empty() => (
            format!("Suppressions bloquées : {}", names(&s.blocked)),
            IconKind::Warning,
        ),
        (HealthKind::Ok, _) => ("Synchronisé".into(), IconKind::Ok),
        (HealthKind::Unknown, _) => ("Démarrage…".into(), IconKind::Ok),
    }
}

/// The status of a failure streak that started at `since`: the network, or anything else.
fn failing(other: bool, since: &str) -> String {
    if other {
        format!("Erreur de synchronisation depuis {since} (voir desktop.log)")
    } else {
        format!("Serveur injoignable depuis {since}")
    }
}

fn names(blocked: &[Collection]) -> String {
    blocked
        .iter()
        .map(|c| collection_name(*c))
        .collect::<Vec<_>>()
        .join(", ")
}

/// What the tray shows now: the config and state on disk, read again each time (defaults when
/// missing or unreadable), with what the app itself tracks.
pub fn snapshot(
    paths: &Paths,
    health: &Health,
    update: Option<&Update>,
    autostart: Option<bool>,
    unreadable: &mut bool,
) -> Snapshot {
    let store = paths.store();
    let head = read_head(&store.dir.join("state.json"));
    // One warning per streak of unreadable reads: the tray reads on every refresh.
    if notice_once(unreadable, head.is_err())
        && let Err(e) = &head
    {
        tracing::warn!("state unreadable for the tray: {e}");
    }
    let head = head.unwrap_or_default();
    Snapshot {
        configured: Config::load(&paths.config).is_ok_and(|c| c.server_url.is_some()),
        health: health.clone(),
        last_sync_ms: store.last_sync(),
        blocked: head.blocked,
        held: head.held.len(),
        push_refused: head.push_refused,
        update: update.cloned(),
        autostart,
    }
}

/// What the tray needs of `state.json`: its other fields (the base runs to megabytes) are
/// skipped without being built. The version is not checked: a format change that matters here
/// would rename these fields, and a missing one is an error, shown as unreadable.
#[derive(Default, Deserialize)]
struct Head {
    blocked: Vec<Collection>,
    /// Only counted.
    held: Vec<IgnoredAny>,
    #[serde(default)]
    push_refused: Option<u16>,
}

/// An absent file is the defaults; an unreadable one an error.
fn read_head(file: &Path) -> Result<Head, String> {
    match std::fs::File::open(file) {
        Ok(f) => serde_json::from_reader(std::io::BufReader::new(f)).map_err(|e| e.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Head::default()),
        Err(e) => Err(e.to_string()),
    }
}

/// The question before `ConfirmDeletions` (or, with `restore`, before `Restore`).
pub fn confirm_question(restore: bool, blocked: &[Collection]) -> String {
    let names = names(blocked);
    if restore {
        format!(
            "Récupérer la copie du serveur pour : {names} ?
Les suppressions faites sur cet appareil seront annulées."
        )
    } else {
        format!("Autoriser la prochaine synchro à supprimer dans : {names} ?")
    }
}

/// Windows keeps a tray tooltip in 128 UTF-16 units, the final NUL included.
const TOOLTIP_MAX: usize = 127;

/// The longest prefix of `s` that fits in `max` UTF-16 units, cut between chars.
pub fn utf16_prefix(s: &str, max: usize) -> &str {
    let mut units = 0;
    for (i, c) in s.char_indices() {
        units += c.len_utf16();
        if units > max {
            return &s[..i];
        }
    }
    s
}

/// True when the menu's entries differ, not just their texts or the checkbox's state: only
/// then must the menu be rebuilt.
pub fn menu_changed(old: &TrayView, new: &TrayView) -> bool {
    old.items != new.items || old.autostart.is_some() != new.autostart.is_some()
}

pub fn view(s: &Snapshot) -> TrayView {
    let (mut status, icon) = status(s);
    match s.held {
        0 => {}
        1 => status.push_str(" — 1 changement écarté"),
        n => status.push_str(&format!(" — {n} changements écartés")),
    }
    let mut items = Vec::new();
    if !s.configured || s.health.kind == HealthKind::LoginRequired {
        items.push(item("Se connecter…", Action::Login));
    }
    if s.configured {
        items.push(item("Synchroniser maintenant", Action::SyncNow));
    }
    if !s.blocked.is_empty() {
        items.push(item(
            "Autoriser les suppressions…",
            Action::ConfirmDeletions,
        ));
        items.push(item("Récupérer la copie du serveur…", Action::Restore));
    }
    if let Some(u) = &s.update {
        items.push((
            format!("Nouvelle version {} disponible", u.version),
            Action::OpenUpdate(u.url.clone()),
        ));
    }
    items.push(item("Quitter", Action::Quit));
    TrayView {
        icon,
        tooltip: utf16_prefix(&format!("FreeTube HomeSync — {status}"), TOOLTIP_MAX).to_owned(),
        last_sync: format!(
            "Dernière synchro : {}",
            s.last_sync_ms.map_or_else(|| "jamais".into(), local_time)
        ),
        status,
        items,
        autostart: s.autostart,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap() -> Snapshot {
        Snapshot {
            configured: true,
            health: Health::default(),
            last_sync_ms: None,
            blocked: vec![],
            held: 0,
            push_refused: None,
            update: None,
            autostart: None,
        }
    }

    fn engine_err(e: SyncError) -> TickResult {
        Err(TickError::Engine(EngineError::Sync(e)))
    }

    fn has(v: &TrayView, label: &str, a: Action) -> bool {
        v.items.contains(&(label.to_owned(), a))
    }

    fn with(kind: HealthKind) -> Snapshot {
        Snapshot {
            health: Health {
                since_ms: Some(0),
                kind,
            },
            ..snap()
        }
    }

    #[test]
    fn tick_summary_maps_every_result() {
        let of = |r: TickResult| TickSummary::of(&r);
        assert_eq!(of(Ok(None)), TickSummary::Skipped);
        assert_eq!(
            of(Err(TickError::Setup("x".into()))),
            TickSummary::Setup("x".into())
        );
        assert_eq!(
            of(engine_err(SyncError::Unreachable("x".into()))),
            TickSummary::Unreachable
        );
        assert_eq!(
            of(engine_err(SyncError::Unauthorized)),
            TickSummary::LoginRequired
        );
        assert_eq!(
            of(Err(TickError::Engine(EngineError::FreeTubeRunning))),
            TickSummary::Success
        );
    }

    #[test]
    fn skipped_changes_nothing() {
        let h = Health {
            since_ms: Some(5),
            kind: HealthKind::Ok,
        };
        assert_eq!(h.clone().after(&TickSummary::Skipped, 9), h);
    }

    #[test]
    fn only_network_failures_are_unreachable() {
        let of = |e: SyncError| TickSummary::of(&engine_err(e));
        assert_eq!(of(SyncError::Rejected(400)), TickSummary::Failed);
        assert_eq!(of(SyncError::Server(503)), TickSummary::Failed);
        assert_eq!(of(SyncError::Protocol), TickSummary::Failed);
        assert_eq!(
            TickSummary::of(&Err(TickError::Engine(EngineError::EpochChanged))),
            TickSummary::Failed
        );
        assert_eq!(
            of(SyncError::Unreachable("x".into())),
            TickSummary::Unreachable
        );
    }

    #[test]
    fn other_failures_keep_the_first_failure_time() {
        let fail = TickSummary::of(&engine_err(SyncError::Server(500)));
        let h = Health::default()
            .after(&TickSummary::Success, 1_000)
            .after(&fail, 2_000)
            .after(&fail, 3_000);
        let v = view(&Snapshot {
            health: h.clone(),
            ..snap()
        });
        assert_eq!(
            v.status,
            format!(
                "Erreur de synchronisation depuis {} (voir desktop.log)",
                local_time(2_000)
            )
        );
        assert_eq!(v.icon, IconKind::Warning);
        let v = view(&Snapshot {
            health: h.after(&TickSummary::Success, 4_000),
            ..snap()
        });
        assert_eq!((v.status.as_str(), v.icon), ("Synchronisé", IconKind::Ok));
    }

    #[test]
    fn tooltip_is_cut_to_127_utf16_units_on_a_char_boundary() {
        assert_eq!(utf16_prefix("court", 127), "court");
        let a = "a".repeat(200);
        assert_eq!(utf16_prefix(&a, 127), &a[..127]);
        // The emoji is two UTF-16 units: it would end at 128, so it goes.
        let s = format!("{}😀b", "a".repeat(126));
        assert_eq!(utf16_prefix(&s, 127), &s[..126]);
        let s = format!("{}😀b", "a".repeat(125));
        assert_eq!(utf16_prefix(&s, 127), &s[..129]);
        let v = view(&with(HealthKind::Setup("é".repeat(300))));
        assert!(v.tooltip.encode_utf16().count() <= 127);
        assert!(v.tooltip.starts_with("FreeTube HomeSync — éé"));
    }

    #[test]
    fn menu_changes_only_with_items_or_the_checkbox() {
        let base = view(&Snapshot {
            autostart: Some(true),
            ..with(HealthKind::Ok)
        });
        let texts_only = view(&Snapshot {
            autostart: Some(false),
            last_sync_ms: Some(5),
            held: 3,
            ..with(HealthKind::Unreachable)
        });
        assert!(!menu_changed(&base, &texts_only));
        let no_checkbox = TrayView {
            autostart: None,
            ..base.clone()
        };
        assert!(menu_changed(&base, &no_checkbox));
        let login = view(&Snapshot {
            autostart: Some(true),
            ..with(HealthKind::LoginRequired)
        });
        assert!(menu_changed(&base, &login));
    }

    #[test]
    fn unreachable_keeps_the_first_failure_time() {
        let fail = TickSummary::of(&engine_err(SyncError::Unreachable("x".into())));
        let h = Health::default()
            .after(&TickSummary::Success, 1_000)
            .after(&fail, 2_000)
            .after(&fail, 3_000);
        let v = view(&Snapshot {
            health: h.clone(),
            ..snap()
        });
        assert_eq!(
            v.status,
            format!("Serveur injoignable depuis {}", local_time(2_000))
        );
        assert_eq!(v.icon, IconKind::Warning);
        let v = view(&Snapshot {
            health: h.after(&TickSummary::Success, 4_000),
            ..snap()
        });
        assert_eq!((v.status.as_str(), v.icon), ("Synchronisé", IconKind::Ok));
    }

    #[test]
    fn login_required_offers_login() {
        let v = view(&with(HealthKind::LoginRequired));
        assert_eq!(
            (v.status.as_str(), v.icon),
            ("Reconnexion requise", IconKind::Error)
        );
        assert!(has(&v, "Se connecter…", Action::Login));
        assert!(has(&v, "Synchroniser maintenant", Action::SyncNow));
    }

    #[test]
    fn unconfigured_asks_to_connect() {
        let v = view(&Snapshot {
            configured: false,
            ..with(HealthKind::Ok)
        });
        assert_eq!(v.status, "Pas encore connecté");
        assert_eq!(v.items[0], ("Se connecter…".into(), Action::Login));
        assert!(v.items.iter().all(|(_, a)| *a != Action::SyncNow));
    }

    #[test]
    fn healthy_snapshot_has_no_login_item() {
        let v = view(&with(HealthKind::Ok));
        assert!(v.items.iter().all(|(_, a)| *a != Action::Login));
        assert_eq!(
            v.items[0],
            ("Synchroniser maintenant".into(), Action::SyncNow)
        );
    }

    #[test]
    fn unknown_health_is_starting() {
        let v = view(&snap());
        assert_eq!((v.status.as_str(), v.icon), ("Démarrage…", IconKind::Ok));
    }

    #[test]
    fn setup_missing_freetube_folder() {
        let v = view(&with(HealthKind::Setup(
            "Dossier FreeTube introuvable".into(),
        )));
        assert_eq!(
            (v.status.as_str(), v.icon),
            ("Dossier FreeTube introuvable", IconKind::Warning)
        );
    }

    #[test]
    fn blocked_deletions_add_two_items() {
        let v = view(&Snapshot {
            blocked: vec![Collection::History],
            ..with(HealthKind::Ok)
        });
        assert!(has(
            &v,
            "Autoriser les suppressions…",
            Action::ConfirmDeletions
        ));
        assert!(has(&v, "Récupérer la copie du serveur…", Action::Restore));
        assert_eq!(v.icon, IconKind::Warning);
        assert_eq!(v.status, "Suppressions bloquées : history");
        let v = view(&with(HealthKind::Ok));
        assert!(!has(
            &v,
            "Autoriser les suppressions…",
            Action::ConfirmDeletions
        ));
        assert!(!has(&v, "Récupérer la copie du serveur…", Action::Restore));
    }

    #[test]
    fn held_changes_are_counted() {
        let v = view(&Snapshot {
            held: 2,
            ..with(HealthKind::Ok)
        });
        assert_eq!(v.status, "Synchronisé — 2 changements écartés");
        assert_eq!(
            v.tooltip,
            "FreeTube HomeSync — Synchronisé — 2 changements écartés"
        );
        let v = view(&Snapshot {
            held: 1,
            ..with(HealthKind::Ok)
        });
        assert_eq!(v.status, "Synchronisé — 1 changement écarté");
    }

    #[test]
    fn push_refused_is_an_error() {
        let v = view(&Snapshot {
            push_refused: Some(413),
            ..with(HealthKind::Ok)
        });
        assert_eq!(v.status, "Envoi refusé par le serveur (HTTP 413)");
        assert_eq!(v.icon, IconKind::Error);
    }

    #[test]
    fn update_adds_link() {
        let v = view(&Snapshot {
            update: Some(Update {
                version: "0.2.0".into(),
                url: "u".into(),
            }),
            autostart: Some(true),
            ..with(HealthKind::Ok)
        });
        assert!(has(
            &v,
            "Nouvelle version 0.2.0 disponible",
            Action::OpenUpdate("u".into())
        ));
        assert_eq!(v.autostart, Some(true));
    }

    #[test]
    fn last_sync_line() {
        assert_eq!(view(&snap()).last_sync, "Dernière synchro : jamais");
        let v = view(&Snapshot {
            last_sync_ms: Some(86_400_000),
            ..snap()
        });
        assert_eq!(
            v.last_sync,
            format!("Dernière synchro : {}", local_time(86_400_000))
        );
    }

    #[test]
    fn snapshot_reads_config_and_state_and_tolerates_their_absence() {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::new(t.path(), t.path(), std::time::Duration::ZERO);
        let health = with(HealthKind::Ok).health;
        let s = snapshot(&paths, &health, None, Some(true), &mut false);
        assert!(!s.configured);
        assert_eq!((s.blocked.len(), s.held, s.push_refused), (0, 0, None));
        assert_eq!((s.last_sync_ms, s.autostart), (None, Some(true)));
        assert_eq!(s.health, health);

        std::fs::write(
            &paths.config,
            "server_url = \"https://sync.example\"
",
        )
        .unwrap();
        std::fs::write(t.path().join("state.json"), "not json").unwrap();
        paths.store().save_last_sync(42);
        let u = Update {
            version: "9".into(),
            url: "u".into(),
        };
        let s = snapshot(&paths, &health, Some(&u), None, &mut false);
        assert!(s.configured);
        assert_eq!(
            (s.last_sync_ms, s.update, s.autostart),
            (Some(42), Some(u), None)
        );
        assert!(s.blocked.is_empty());
    }

    /// A saved state with a big base, three held changes and a refusal, beside what the full
    /// loader reads from it.
    fn heavy_state(dir: &std::path::Path) -> ftsync_client::state::State {
        let paths = Paths::new(dir, dir, std::time::Duration::ZERO);
        let store = paths.store();
        let (state, base) = store.load().unwrap();
        store.save(&state, &base).unwrap();
        let file = dir.join("state.json");
        let mut doc: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        let key = |i: usize| serde_json::json!({"collection": "history", "parent": null, "id": i.to_string()});
        let change = |i: usize| {
            serde_json::json!({"id": uuid_of(i), "key": key(i), "doc": null,
                "changed_at": 7, "device_id": uuid_of(0)})
        };
        doc["blocked"] = serde_json::json!(["history", "playlists"]);
        doc["held"] = (0..3).map(change).collect();
        doc["push_refused"] = 413.into();
        doc["base"] = (0..20_000)
            .map(|i| serde_json::json!([key(i), {"videoId": i, "title": "x".repeat(40)}]))
            .collect();
        std::fs::write(&file, serde_json::to_vec(&doc).unwrap()).unwrap();
        store.load().unwrap().0
    }

    fn uuid_of(i: usize) -> String {
        format!("00000000-0000-4000-8000-{i:012}")
    }

    #[test]
    fn head_only_read_matches_the_full_load() {
        let t = tempfile::tempdir().unwrap();
        let full = heavy_state(t.path());
        let paths = Paths::new(t.path(), t.path(), std::time::Duration::ZERO);
        let s = snapshot(&paths, &Health::default(), None, None, &mut false);
        assert_eq!(s.blocked, full.blocked);
        assert_eq!(
            (s.held, s.push_refused),
            (full.held.len(), full.push_refused)
        );
        assert_eq!((s.blocked.len(), s.held, s.push_refused), (2, 3, Some(413)));
    }

    #[test]
    fn an_unreadable_state_is_warned_about_once_per_streak() {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::new(t.path(), t.path(), std::time::Duration::ZERO);
        let file = t.path().join("state.json");
        let mut warned = false;
        let read = |warned: &mut bool| snapshot(&paths, &Health::default(), None, None, warned);
        std::fs::write(&file, "not json").unwrap();
        read(&mut warned);
        assert!(warned);
        // A second unreadable read is the same streak: `notice_once` would not speak again.
        assert!(!notice_once(&mut warned, true));
        std::fs::remove_file(&file).unwrap();
        read(&mut warned);
        assert!(!warned);
    }

    #[test]
    fn snapshot_reads_blocked_held_and_refused() {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::new(t.path(), t.path(), std::time::Duration::ZERO);
        let store = paths.store();
        let (mut state, base) = store.load().unwrap();
        state.blocked = vec![Collection::History];
        state.push_refused = Some(413);
        store.save(&state, &base).unwrap();
        let s = snapshot(&paths, &Health::default(), None, None, &mut false);
        assert_eq!(s.blocked, [Collection::History]);
        assert_eq!(s.push_refused, Some(413));
    }

    #[test]
    fn confirm_questions_name_the_collections() {
        let both = [Collection::History, Collection::Playlists];
        assert_eq!(
            confirm_question(false, &both),
            "Autoriser la prochaine synchro à supprimer dans : history, playlists ?"
        );
        assert_eq!(
            confirm_question(true, &both[..1]),
            "Récupérer la copie du serveur pour : history ?
Les suppressions faites sur cet appareil seront annulées."
        );
    }

    #[test]
    fn quit_is_always_last() {
        let v = view(&Snapshot {
            update: Some(Update {
                version: "1".into(),
                url: "u".into(),
            }),
            blocked: vec![Collection::History],
            ..with(HealthKind::LoginRequired)
        });
        assert_eq!(v.items.last(), Some(&("Quitter".into(), Action::Quit)));
    }
}
