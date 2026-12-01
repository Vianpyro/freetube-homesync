use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::PathBuf;

use ftsync_core::merge::Change;
use ftsync_core::model::{Collection, Entries, EntryKey};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

const VERSION: u32 = 1;
const FILE: &str = "state.json";
const LAST_SYNC: &str = "last_sync";

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct State {
    pub version: u32,
    pub device_id: Uuid,
    pub cursor: i64,
    pub epoch: Option<Uuid>,
    pub first_sync_done: bool,
    /// Remote changes not yet written to FreeTube's files (latest per key).
    #[serde(with = "pairs")]
    pub pending: BTreeMap<EntryKey, Change>,
    /// Local changes detected but not yet acknowledged by the server, stamped once at
    /// detection so a retry keeps its id and time (latest per key).
    #[serde(default, with = "pairs")]
    pub outbox: BTreeMap<EntryKey, Change>,
    /// What an apply wrote into FreeTube's files, saved before the write so that an aborted
    /// or crashed apply's values are not taken for local edits later. Cleared by a committed
    /// write and by the next observe with FreeTube closed; a key leaves it on a real edit.
    #[serde(default, with = "pairs")]
    pub written: BTreeMap<EntryKey, Option<Value>>,
    /// Rejected changes: shown by `status`, never sent again.
    pub held: Vec<Change>,
    /// Collections flagged by the mass-deletion guard.
    pub blocked: Vec<Collection>,
    /// The status the server refused the last push with; `None` once a push goes through.
    #[serde(default)]
    pub push_refused: Option<u16>,
    /// Blocked collections whose deletions `confirm-deletions` lets through, once.
    #[serde(default)]
    pub allow_deletions: Vec<Collection>,
    /// Written by older versions only; the time of the last sync now lives in `last_sync`.
    #[serde(default)]
    pub last_sync_ms: Option<i64>,
}

impl State {
    fn fresh() -> Self {
        Self {
            version: VERSION,
            device_id: Uuid::new_v4(),
            cursor: 0,
            epoch: None,
            first_sync_done: false,
            pending: BTreeMap::new(),
            outbox: BTreeMap::new(),
            written: BTreeMap::new(),
            held: Vec::new(),
            blocked: Vec::new(),
            allow_deletions: Vec::new(),
            push_refused: None,
            last_sync_ms: None,
        }
    }
}

/// Maps with non-string keys travel as `[[key, value], ...]`.
mod pairs {
    use std::collections::BTreeMap;

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<K: Serialize, V: Serialize, S: Serializer>(
        map: &BTreeMap<K, V>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        s.collect_seq(map)
    }

    pub fn deserialize<
        'de,
        K: Deserialize<'de> + Ord,
        V: Deserialize<'de>,
        D: Deserializer<'de>,
    >(
        d: D,
    ) -> Result<BTreeMap<K, V>, D::Error> {
        Vec::<(K, V)>::deserialize(d).map(|v| v.into_iter().collect())
    }
}

/// The whole persisted document: state and base in one file, so one rename commits both.
#[derive(Deserialize)]
struct OnDisk {
    #[serde(flatten)]
    state: State,
    #[serde(with = "pairs")]
    base: Entries,
    /// Older versions allowed every blocked collection at once.
    #[serde(default)]
    allow_deletions_once: bool,
}

/// `OnDisk` as written, borrowing: the base runs to megabytes.
#[derive(Serialize)]
struct OnDiskRef<'a> {
    #[serde(flatten)]
    state: &'a State,
    #[serde(serialize_with = "base_pairs")]
    base: &'a Entries,
}

fn base_pairs<S: serde::Serializer>(base: &&Entries, s: S) -> Result<S::Ok, S::Error> {
    pairs::serialize(base, s)
}

/// Carries no document content: states hold the user's data.
#[derive(thiserror::Error, Debug)]
pub enum StateError {
    #[error("unsupported state version {0}")]
    UnknownVersion(u32),
    #[error("state file is corrupt")]
    Corrupt,
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub struct Store {
    pub dir: PathBuf,
}

impl Store {
    /// An absent file is a fresh state; an unreadable or unknown one is an error, never a reset.
    pub fn load(&self) -> Result<(State, Entries), StateError> {
        let text = match fs::read_to_string(self.dir.join(FILE)) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok((State::fresh(), Entries::new()));
            }
            Err(e) => return Err(e.into()),
        };
        let disk: OnDisk = serde_json::from_str(&text).map_err(|_| StateError::Corrupt)?;
        if disk.state.version != VERSION {
            return Err(StateError::UnknownVersion(disk.state.version));
        }
        let mut state = disk.state;
        if disk.allow_deletions_once {
            state.allow_deletions.clone_from(&state.blocked);
        }
        Ok((state, disk.base))
    }

    pub fn save(&self, state: &State, base: &Entries) -> Result<(), StateError> {
        fs::create_dir_all(&self.dir)?;
        let json =
            serde_json::to_vec(&OnDiskRef { state, base }).map_err(|_| StateError::Corrupt)?;
        let tmp = self.dir.join(format!("{FILE}.tmp"));
        let mut f = fs::File::create(&tmp)?;
        f.write_all(&json)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, self.dir.join(FILE))?;
        Ok(())
    }

    /// The time of the last successful sync, in its own small file so that recording it does
    /// not rewrite the state. Best effort: failing to record it only shows an older time, so
    /// it is logged and never fails the sync. Replaced by a rename, never left half written;
    /// not synced to disk.
    pub fn save_last_sync(&self, ms: i64) {
        if let Err(e) = self.write_last_sync(ms) {
            tracing::warn!("time of the last sync not recorded: {e}");
        }
    }

    fn write_last_sync(&self, ms: i64) -> std::io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        let tmp = self.dir.join(format!("{LAST_SYNC}.tmp"));
        fs::write(&tmp, ms.to_string())?;
        fs::rename(&tmp, self.dir.join(LAST_SYNC))
    }

    /// Milliseconds since the Unix epoch; `None` when never recorded or unreadable.
    pub fn last_sync(&self) -> Option<i64> {
        fs::read_to_string(self.dir.join(LAST_SYNC))
            .ok()?
            .parse()
            .ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn key(id: &str) -> EntryKey {
        EntryKey {
            collection: Collection::Profiles,
            parent: Some("p".into()),
            id: id.into(),
        }
    }

    fn change(id: &str, doc: Option<serde_json::Value>) -> Change {
        Change {
            id: Uuid::new_v4(),
            key: key(id),
            doc,
            changed_at: 7,
            device_id: Uuid::new_v4(),
        }
    }

    fn store() -> (tempfile::TempDir, Store) {
        let t = tempfile::tempdir().unwrap();
        let s = Store {
            dir: t.path().join("nested"),
        };
        (t, s)
    }

    #[test]
    fn fresh_state_has_random_device_id_and_empty_base() {
        let (_t, a) = store();
        let (_u, b) = store();
        let (sa, base) = a.load().unwrap();
        let (sb, _) = b.load().unwrap();
        assert!(base.is_empty());
        assert_ne!(sa.device_id, sb.device_id);
        assert_eq!(
            State {
                device_id: sb.device_id,
                ..sa
            },
            sb,
        );
        assert_eq!(sb.version, 1);
        assert_eq!(sb.cursor, 0);
        assert!(sb.epoch.is_none() && !sb.first_sync_done && sb.allow_deletions.is_empty());
        assert!(sb.pending.is_empty() && sb.held.is_empty() && sb.blocked.is_empty());
        assert!(sb.outbox.is_empty());
    }

    #[test]
    fn save_then_load_roundtrips() {
        let (_t, s) = store();
        let (mut st, _) = s.load().unwrap();
        st.cursor = 42;
        st.epoch = Some(Uuid::new_v4());
        st.first_sync_done = true;
        st.allow_deletions.push(Collection::Subscriptions);
        st.pending
            .insert(key("a"), change("a", Some(json!({"x": 1}))));
        st.held.push(change("h", Some(json!({"y": 2}))));
        st.outbox.insert(key("o"), change("o", None));
        st.written.insert(key("w"), None);
        st.written.insert(key("v"), Some(json!({"v": 1})));
        st.blocked.push(Collection::Profiles);
        let mut base = Entries::new();
        base.insert(key("b"), json!({"z": [1, 2]}));
        s.save(&st, &base).unwrap();
        assert_eq!(s.load().unwrap(), (st, base));
    }

    #[test]
    fn pending_with_null_doc_roundtrips() {
        let (_t, s) = store();
        let (mut st, base) = s.load().unwrap();
        st.pending.insert(key("a"), change("a", None));
        s.save(&st, &base).unwrap();
        let (loaded, _) = s.load().unwrap();
        assert_eq!(loaded.pending[&key("a")].doc, None);
    }

    #[test]
    fn state_without_outbox_loads_with_an_empty_one() {
        let (_t, s) = store();
        let (st, base) = s.load().unwrap();
        s.save(&st, &base).unwrap();
        let path = s.dir.join(FILE);
        let mut disk: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        disk.as_object_mut().unwrap().remove("outbox").unwrap();
        fs::write(&path, disk.to_string()).unwrap();
        assert_eq!(s.load().unwrap(), (st, base));
    }

    #[test]
    fn the_old_allow_once_flag_allows_what_is_blocked() {
        let (_t, s) = store();
        let (mut st, base) = s.load().unwrap();
        st.blocked = vec![Collection::Playlists, Collection::PlaylistItems];
        s.save(&st, &base).unwrap();
        let path = s.dir.join(FILE);
        let mut disk: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let fields = disk.as_object_mut().unwrap();
        fields.remove("allow_deletions").unwrap();
        fields.insert("allow_deletions_once".into(), true.into());
        fs::write(&path, disk.to_string()).unwrap();
        assert_eq!(s.load().unwrap().0.allow_deletions, st.blocked);
        fs::write(&path, disk.to_string().replace(":true", ":false")).unwrap();
        assert!(s.load().unwrap().0.allow_deletions.is_empty());
    }

    #[test]
    fn unknown_version_is_an_error() {
        let (_t, s) = store();
        let (mut st, base) = s.load().unwrap();
        st.version = 2;
        s.save(&st, &base).unwrap();
        assert!(matches!(s.load(), Err(StateError::UnknownVersion(2))));
    }

    #[test]
    fn corrupt_file_is_an_error_not_a_reset() {
        let (_t, s) = store();
        fs::create_dir_all(&s.dir).unwrap();
        fs::write(s.dir.join(FILE), "{ not json").unwrap();
        assert!(matches!(s.load(), Err(StateError::Corrupt)));
        assert_eq!(fs::read_to_string(s.dir.join(FILE)).unwrap(), "{ not json");
    }

    #[test]
    fn last_sync_has_its_own_file() {
        let (_t, s) = store();
        assert_eq!(s.last_sync(), None);
        s.save_last_sync(1_764_300_000_000);
        assert_eq!(s.last_sync(), Some(1_764_300_000_000));
        assert!(!s.dir.join(FILE).exists());
        fs::write(s.dir.join(LAST_SYNC), "junk").unwrap();
        assert_eq!(s.last_sync(), None);
        let blocked = Store {
            dir: s.dir.join(LAST_SYNC),
        };
        assert!(blocked.write_last_sync(1).is_err());
        blocked.save_last_sync(1); // logged, not an error
        fs::remove_file(s.dir.join(LAST_SYNC)).unwrap();
        fs::create_dir(s.dir.join(LAST_SYNC)).unwrap();
        assert!(s.write_last_sync(2).is_err(), "a directory in the way");
    }

    #[test]
    fn no_temp_files_left() {
        let (_t, s) = store();
        let (st, base) = s.load().unwrap();
        s.save(&st, &base).unwrap();
        s.save(&st, &base).unwrap();
        let names: Vec<_> = fs::read_dir(&s.dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from(FILE)]);
    }
}
