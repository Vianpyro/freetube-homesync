use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::sync::Mutex;

use ftsync_core::{Change, Collection, EntryKey, Versioned};
use rusqlite::{Connection, OptionalExtension};
use uuid::Uuid;

#[derive(thiserror::Error, Debug)]
pub enum StoreError {
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error("quota exceeded")]
    QuotaExceeded,
    #[error("cursor ahead of the server")]
    CursorAhead,
}

pub struct PullPage {
    pub changes: Vec<Change>,
    pub next: i64,
    pub more: bool,
}

pub struct PushOutcome {
    pub seq: i64,
    pub superseded: Vec<Change>,
}

pub struct Store {
    conn: Mutex<Connection>,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS users (
    id INTEGER PRIMARY KEY, iss TEXT NOT NULL, sub TEXT NOT NULL, UNIQUE(iss, sub));
CREATE TABLE IF NOT EXISTS seen (
    user_id INTEGER NOT NULL, change_id TEXT NOT NULL, seen_at INTEGER NOT NULL,
    PRIMARY KEY(user_id, change_id));
CREATE INDEX IF NOT EXISTS seen_age ON seen(seen_at);
CREATE TABLE IF NOT EXISTS state (
    user_id INTEGER NOT NULL, collection TEXT NOT NULL, parent TEXT NOT NULL DEFAULT '',
    key_id TEXT NOT NULL, doc TEXT NULL, changed_at INTEGER NOT NULL, device_id TEXT NOT NULL,
    change_id TEXT NOT NULL, seq INTEGER NOT NULL,
    PRIMARY KEY(user_id, collection, parent, key_id));
CREATE INDEX IF NOT EXISTS state_seq ON state(user_id, seq);
CREATE TABLE IF NOT EXISTS counters (user_id INTEGER PRIMARY KEY, seq INTEGER NOT NULL);";

/// How long a change id is remembered for replay detection (a week of retries, in ms).
pub const SEEN_RETENTION_MS: i64 = 7 * 24 * 3_600_000;
/// A pull page stops before its docs exceed this many bytes (but holds at least one row).
const MAX_PULL_BYTES: usize = 8 * 1024 * 1024;

const COLUMNS: &str = "collection, parent, key_id, doc, changed_at, device_id, change_id";

fn conversion<E: std::error::Error + Send + Sync + 'static>(idx: usize, e: E) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(idx, rusqlite::types::Type::Text, Box::new(e))
}

/// Reads a row selected with `COLUMNS` back into the `Change` that was stored.
fn change_from_row(row: &rusqlite::Row) -> rusqlite::Result<Change> {
    let parent: String = row.get(1)?;
    let doc: Option<String> = row.get(3)?;
    Ok(Change {
        id: parse_uuid(row, 6)?,
        key: EntryKey {
            collection: parse_collection(row)?,
            parent: Some(parent).filter(|p| !p.is_empty()),
            id: row.get(2)?,
        },
        doc: doc.map(|d| parse_doc(&d)).transpose()?,
        changed_at: row.get(4)?,
        device_id: parse_uuid(row, 5)?,
    })
}

fn parse_collection(row: &rusqlite::Row) -> rusqlite::Result<Collection> {
    serde_json::from_value(serde_json::Value::String(row.get(0)?)).map_err(|e| conversion(0, e))
}

fn parse_doc(text: &str) -> rusqlite::Result<serde_json::Value> {
    serde_json::from_str(text).map_err(|e| conversion(3, e))
}

fn parse_uuid(row: &rusqlite::Row, idx: usize) -> rusqlite::Result<Uuid> {
    row.get::<_, String>(idx)?
        .parse()
        .map_err(|e| conversion(idx, e))
}

/// Applies one change; true when it lost or was replayed, so its key may need reporting.
fn apply(
    tx: &rusqlite::Transaction,
    user: i64,
    c: &Change,
    now_ms: i64,
    seq: &mut i64,
) -> rusqlite::Result<bool> {
    let fresh = tx.execute(
        "INSERT OR IGNORE INTO seen (user_id, change_id, seen_at) VALUES (?1, ?2, ?3)",
        rusqlite::params![user, c.id.to_string(), now_ms],
    )?;
    if fresh == 0 {
        return Ok(true);
    }
    let incoming = Change {
        changed_at: c.changed_at.min(now_ms),
        ..c.clone()
    };
    let lost = current(tx, user, &c.key)?.is_some_and(|cur| !incoming.beats(&versioned(&cur)));
    if !lost {
        *seq += 1;
        write_state(tx, user, &incoming, incoming.changed_at, *seq)?;
    }
    Ok(lost)
}

/// Final winning rows of `contested` keys, except those written by this very batch.
fn superseded_rows(
    tx: &rusqlite::Transaction,
    user: i64,
    changes: &[Change],
    contested: &BTreeSet<&EntryKey>,
) -> rusqlite::Result<Vec<Change>> {
    let ids: HashSet<Uuid> = changes.iter().map(|c| c.id).collect();
    let mut out = Vec::new();
    for key in contested {
        out.extend(current(tx, user, key)?.filter(|w| !ids.contains(&w.id)));
    }
    Ok(out)
}

fn load_seq(tx: &rusqlite::Transaction, user: i64) -> rusqlite::Result<i64> {
    tx.execute(
        "INSERT OR IGNORE INTO counters (user_id, seq) VALUES (?1, 0)",
        [user],
    )?;
    tx.query_row("SELECT seq FROM counters WHERE user_id = ?1", [user], |r| {
        r.get(0)
    })
}

fn apply_batch(
    tx: &rusqlite::Transaction,
    user: i64,
    changes: &[Change],
    now_ms: i64,
    quota: usize,
) -> Result<PushOutcome, StoreError> {
    let mut seq = load_seq(tx, user)?;
    let before = row_count(tx, user)?;
    let mut contested = BTreeSet::new();
    for c in changes {
        if apply(tx, user, c, now_ms, &mut seq)? {
            contested.insert(&c.key);
        }
    }
    let superseded = superseded_rows(tx, user, changes, &contested)?;
    tx.execute(
        "UPDATE counters SET seq = ?2 WHERE user_id = ?1",
        [user, seq],
    )?;
    if over_quota(before, row_count(tx, user)?, quota) {
        return Err(StoreError::QuotaExceeded);
    }
    Ok(PushOutcome { seq, superseded })
}

fn row_count(tx: &rusqlite::Transaction, user: i64) -> rusqlite::Result<usize> {
    let n: i64 = tx.query_row(
        "SELECT COUNT(*) FROM state WHERE user_id = ?1",
        [user],
        |r| r.get(0),
    )?;
    Ok(usize::try_from(n).unwrap_or(usize::MAX))
}

/// Only growth past the quota is refused, so a user over a lowered quota can still update or delete.
fn over_quota(before: usize, after: usize, quota: usize) -> bool {
    after > before && after > quota
}

fn collection_name(key: &EntryKey) -> rusqlite::Result<String> {
    // Collection serializes to a plain string; its serde name is the stored form.
    serde_json::to_value(key.collection)
        .and_then(serde_json::from_value)
        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
}

fn current(
    tx: &rusqlite::Transaction,
    user: i64,
    key: &EntryKey,
) -> rusqlite::Result<Option<Change>> {
    tx.query_row(
        &format!(
            "SELECT {COLUMNS} FROM state
             WHERE user_id = ?1 AND collection = ?2 AND parent = ?3 AND key_id = ?4"
        ),
        rusqlite::params![
            user,
            collection_name(key)?,
            key.parent.as_deref().unwrap_or(""),
            key.id
        ],
        change_from_row,
    )
    .optional()
}

fn write_state(
    tx: &rusqlite::Transaction,
    user: i64,
    c: &Change,
    changed_at: i64,
    seq: i64,
) -> rusqlite::Result<()> {
    let doc = c.doc.as_ref().map(serde_json::Value::to_string);
    tx.execute(
        "INSERT OR REPLACE INTO state
         (user_id, collection, parent, key_id, doc, changed_at, device_id, change_id, seq)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        rusqlite::params![
            user,
            collection_name(&c.key)?,
            c.key.parent.as_deref().unwrap_or(""),
            c.key.id,
            doc,
            changed_at,
            c.device_id.to_string(),
            c.id.to_string(),
            seq
        ],
    )?;
    Ok(())
}

impl Store {
    fn with(conn: Connection) -> Result<Self, StoreError> {
        conn.execute_batch(SCHEMA)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn open(path: &Path) -> Result<Self, StoreError> {
        let conn = Connection::open(path)?;
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL;")?;
        Self::with(conn)
    }

    pub fn open_in_memory() -> Result<Self, StoreError> {
        Self::with(Connection::open_in_memory()?)
    }

    // The connection stays valid after a panic in another holder, so poisoning is ignored.
    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn user(&self, iss: &str, sub: &str) -> Result<i64, StoreError> {
        let conn = self.lock();
        conn.execute(
            "INSERT OR IGNORE INTO users (iss, sub) VALUES (?1, ?2)",
            [iss, sub],
        )?;
        Ok(conn.query_row(
            "SELECT id FROM users WHERE iss = ?1 AND sub = ?2",
            [iss, sub],
            |r| r.get(0),
        )?)
    }

    pub fn push(
        &self,
        user: i64,
        changes: &[Change],
        now_ms: i64,
        quota: usize,
    ) -> Result<PushOutcome, StoreError> {
        let mut conn = self.lock();
        // Dropped without commit on any early return, which rolls the whole batch back.
        let tx = conn.transaction()?;
        let outcome = apply_batch(&tx, user, changes, now_ms, quota)?;
        tx.commit()?;
        Ok(outcome)
    }

    /// `CursorAhead` when `since` is past the user's counter: the server lost changes.
    pub fn pull(&self, user: i64, since: i64, limit: usize) -> Result<PullPage, StoreError> {
        let conn = self.lock();
        let current: Option<i64> = conn
            .query_row("SELECT seq FROM counters WHERE user_id = ?1", [user], |r| {
                r.get(0)
            })
            .optional()?;
        if since > current.unwrap_or(0) {
            return Err(StoreError::CursorAhead);
        }
        let mut stmt = conn.prepare(&format!(
            "SELECT {COLUMNS}, seq FROM state WHERE user_id = ?1 AND seq > ?2
             ORDER BY seq LIMIT ?3"
        ))?;
        // One row beyond the limit tells whether more remain.
        let fetch = i64::try_from(limit).unwrap_or(i64::MAX).saturating_add(1);
        let rows = stmt.query_map(rusqlite::params![user, since, fetch], |r| {
            let size = r.get::<_, Option<String>>(3)?.map_or(0, |d| d.len());
            Ok((change_from_row(r)?, r.get::<_, i64>(7)?, size))
        })?;
        Ok(page(rows, since, limit)?)
    }

    /// Forgets change ids seen more than `SEEN_RETENTION_MS` before `now_ms`; returns how many.
    pub fn prune_seen(&self, now_ms: i64) -> Result<usize, StoreError> {
        Ok(self.lock().execute(
            "DELETE FROM seen WHERE seen_at < ?1",
            [now_ms - SEEN_RETENTION_MS],
        )?)
    }
}

type PulledRow = rusqlite::Result<(Change, i64, usize)>;

/// Rows in order until `limit` of them or `MAX_PULL_BYTES` of docs; the first always fits.
fn page(
    rows: impl Iterator<Item = PulledRow>,
    since: i64,
    limit: usize,
) -> rusqlite::Result<PullPage> {
    let (mut changes, mut bytes, mut next) = (Vec::new(), 0, since);
    for row in rows {
        let (change, seq, size) = row?;
        bytes += size;
        if changes.len() == limit || (!changes.is_empty() && bytes > MAX_PULL_BYTES) {
            return Ok(PullPage {
                changes,
                next,
                more: true,
            });
        }
        changes.push(change);
        next = seq;
    }
    Ok(PullPage {
        changes,
        next,
        more: false,
    })
}

fn versioned(c: &Change) -> Versioned {
    Versioned {
        doc: c.doc.clone(),
        changed_at: c.changed_at,
        device_id: c.device_id,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use uuid::Uuid;

    use super::*;

    const NOW: i64 = 1_000_000;

    fn change(n: u128, id: &str, doc: Option<Value>, at: i64, dev: u128) -> Change {
        Change {
            id: Uuid::from_u128(n),
            key: EntryKey {
                collection: Collection::History,
                parent: None,
                id: id.into(),
            },
            doc,
            changed_at: at,
            device_id: Uuid::from_u128(dev),
        }
    }

    fn store() -> (Store, i64) {
        let s = Store::open_in_memory().unwrap();
        let u = s.user("iss", "alice").unwrap();
        (s, u)
    }

    #[test]
    fn push_then_pull_since_zero_returns_compacted_state() {
        let (s, u) = store();
        let batch = [
            change(1, "a", Some(json!(1)), 10, 1),
            change(2, "a", Some(json!(2)), 20, 1),
            change(3, "b", None, 30, 1),
        ];
        let out = s.push(u, &batch, NOW, 100).unwrap();
        assert_eq!(out.seq, 3);
        assert!(out.superseded.is_empty());
        let page = s.pull(u, 0, 100).unwrap();
        assert_eq!(page.changes, vec![batch[1].clone(), batch[2].clone()]);
        assert_eq!((page.next, page.more), (3, false));
    }

    #[test]
    fn replayed_push_is_idempotent() {
        let (s, u) = store();
        let batch = [change(1, "a", Some(json!(1)), 10, 1)];
        let first = s.push(u, &batch, NOW, 100).unwrap();
        let before = s.pull(u, 0, 100).unwrap();
        let again = s.push(u, &batch, NOW, 100).unwrap();
        assert_eq!(again.seq, first.seq);
        assert!(again.superseded.is_empty());
        assert_eq!(s.pull(u, 0, 100).unwrap().changes, before.changes);
    }

    #[test]
    fn losing_change_is_returned_as_superseded() {
        let (s, u) = store();
        let winner = change(1, "a", Some(json!("new")), 20, 1);
        s.push(u, std::slice::from_ref(&winner), NOW, 100).unwrap();
        let loser = change(2, "a", Some(json!("old")), 10, 2);
        let out = s.push(u, &[loser], NOW, 100).unwrap();
        assert_eq!(out.seq, 1);
        assert_eq!(out.superseded, vec![winner.clone()]);
        assert_eq!(s.pull(u, 0, 100).unwrap().changes, vec![winner]);
    }

    #[test]
    fn equal_timestamp_is_broken_by_device_id() {
        let (s, u) = store();
        let low = change(1, "a", Some(json!("low")), 10, 1);
        let high = change(2, "a", Some(json!("high")), 10, 2);
        s.push(u, &[high.clone(), low], NOW, 100).unwrap();
        assert_eq!(s.pull(u, 0, 100).unwrap().changes, vec![high]);
    }

    #[test]
    fn future_timestamp_is_clamped_to_now() {
        let (s, u) = store();
        let hour = 3_600_000;
        let future = change(1, "a", Some(json!("future")), NOW + hour, 1);
        s.push(u, &[future], NOW, 100).unwrap();
        let later = NOW + 60_000;
        let second = change(2, "a", Some(json!("second")), later, 2);
        s.push(u, std::slice::from_ref(&second), later, 100)
            .unwrap();
        assert_eq!(s.pull(u, 0, 100).unwrap().changes, vec![second]);
        // the stored timestamp is the clamped one
        s.push(u, &[change(3, "b", None, NOW + hour, 1)], NOW, 100)
            .unwrap();
        assert_eq!(s.pull(u, 2, 100).unwrap().changes[0].changed_at, NOW);
    }

    #[test]
    fn users_are_isolated() {
        let (s, a) = store();
        let b = s.user("iss", "bob").unwrap();
        assert_ne!(a, b);
        assert_eq!(s.user("iss", "bob").unwrap(), b);
        s.push(a, &[change(1, "a", Some(json!(1)), 10, 1)], NOW, 100)
            .unwrap();
        assert!(s.pull(b, 0, 100).unwrap().changes.is_empty());
        // same change id and key for B is neither seen nor superseded by A's data
        let out = s
            .push(b, &[change(1, "a", Some(json!(2)), 5, 1)], NOW, 100)
            .unwrap();
        assert!(out.superseded.is_empty());
        assert_eq!(out.seq, 1);
        assert_eq!(s.pull(a, 0, 100).unwrap().changes[0].doc, Some(json!(1)));
    }

    #[test]
    fn quota_exceeded_rolls_back_whole_batch() {
        let (s, u) = store();
        s.push(u, &[change(1, "a", Some(json!(1)), 10, 1)], NOW, 1)
            .unwrap();
        let batch = [
            change(2, "b", Some(json!(2)), 10, 1),
            change(3, "c", Some(json!(3)), 10, 1),
        ];
        assert!(matches!(
            s.push(u, &batch, NOW, 2),
            Err(StoreError::QuotaExceeded)
        ));
        assert_eq!(s.pull(u, 0, 100).unwrap().changes.len(), 1);
        // not remembered as seen, counter untouched: the same batch applies once quota allows
        assert_eq!(s.push(u, &batch, NOW, 3).unwrap().seq, 3);
    }

    #[test]
    fn quota_equal_to_count_is_allowed() {
        let (s, u) = store();
        let batch = [
            change(1, "a", Some(json!(1)), 10, 1),
            change(2, "b", None, 10, 1),
        ];
        assert_eq!(s.push(u, &batch, NOW, 2).unwrap().seq, 2);
    }

    #[test]
    fn pull_pages_with_limit_and_more_flag() {
        let (s, u) = store();
        let batch: Vec<_> = (1..=3)
            .map(|n| change(n, &format!("k{n}"), Some(json!(n)), 10, 1))
            .collect();
        s.push(u, &batch, NOW, 100).unwrap();
        let p1 = s.pull(u, 0, 2).unwrap();
        assert_eq!(p1.changes, batch[..2].to_vec());
        assert_eq!((p1.next, p1.more), (2, true));
        let p2 = s.pull(u, p1.next, 2).unwrap();
        assert_eq!(p2.changes, batch[2..].to_vec());
        assert_eq!((p2.next, p2.more), (3, false));
        let p3 = s.pull(u, 3, 2).unwrap();
        assert!(p3.changes.is_empty());
        assert_eq!((p3.next, p3.more), (3, false));
        assert!(!s.pull(u, 0, 3).unwrap().more);
    }

    #[test]
    fn a_cursor_past_the_counter_is_refused() {
        let (s, u) = store();
        assert!(matches!(s.pull(u, 1, 10), Err(StoreError::CursorAhead)));
        s.push(u, &[change(1, "a", Some(json!(1)), 10, 1)], NOW, 10)
            .unwrap();
        assert!(s.pull(u, 1, 10).unwrap().changes.is_empty());
        assert!(matches!(s.pull(u, 2, 10), Err(StoreError::CursorAhead)));
    }

    #[test]
    fn pull_pages_stop_at_the_byte_cap() {
        let (s, u) = store();
        // 65_536 bytes once serialized: 128 of them are exactly MAX_PULL_BYTES
        let doc = json!("x".repeat(65_534));
        let batch: Vec<_> = (1..=130)
            .map(|n| change(n, &format!("k{n}"), Some(doc.clone()), 10, 1))
            .collect();
        s.push(u, &batch, NOW, 1000).unwrap();
        let p1 = s.pull(u, 0, 1000).unwrap();
        assert_eq!((p1.changes.len(), p1.next, p1.more), (128, 128, true));
        let p2 = s.pull(u, p1.next, 1000).unwrap();
        assert_eq!((p2.changes.len(), p2.next, p2.more), (2, 130, false));
    }

    #[test]
    fn a_doc_over_the_byte_cap_still_comes_alone() {
        let (s, u) = store();
        let huge = json!("x".repeat(MAX_PULL_BYTES));
        let batch = [
            change(1, "a", Some(huge.clone()), 10, 1),
            change(2, "b", Some(huge), 10, 1),
        ];
        s.push(u, &batch, NOW, 10).unwrap();
        let p1 = s.pull(u, 0, 10).unwrap();
        assert_eq!((p1.changes.len(), p1.next, p1.more), (1, 1, true));
    }

    #[test]
    fn seen_ids_are_forgotten_after_the_retention() {
        let (s, u) = store();
        s.push(u, &[change(1, "a", None, 10, 1)], NOW, 10).unwrap();
        s.push(u, &[change(2, "b", None, 10, 1)], NOW + 1, 10)
            .unwrap();
        assert_eq!(s.prune_seen(NOW + SEEN_RETENTION_MS).unwrap(), 0);
        assert_eq!(s.prune_seen(NOW + SEEN_RETENTION_MS + 1).unwrap(), 1);
        assert_eq!(s.prune_seen(NOW + SEEN_RETENTION_MS + 1).unwrap(), 0);
        assert_eq!(s.prune_seen(NOW + SEEN_RETENTION_MS + 2).unwrap(), 1);
    }

    #[test]
    fn key_parent_and_collection_roundtrip() {
        let (s, u) = store();
        let mut c = change(1, "i", Some(json!({"x": 1})), 10, 1);
        c.key.collection = Collection::PlaylistItems;
        c.key.parent = Some("pl".into());
        s.push(u, std::slice::from_ref(&c), NOW, 100).unwrap();
        assert_eq!(s.pull(u, 0, 10).unwrap().changes, vec![c]);
    }

    #[test]
    fn replayed_losing_change_still_reports_the_winner() {
        let (s, u) = store();
        let w = change(1, "a", Some(json!("w")), 20, 1);
        s.push(u, std::slice::from_ref(&w), NOW, 100).unwrap();
        let l = [change(2, "a", Some(json!("l")), 10, 2)];
        for _ in 0..2 {
            let out = s.push(u, &l, NOW, 100).unwrap();
            assert_eq!(out.superseded, vec![w.clone()]);
            assert_eq!(out.seq, 1);
        }
    }

    #[test]
    fn superseded_ignores_rows_written_by_the_same_batch() {
        let (s, u) = store();
        s.push(u, &[change(1, "a", Some(json!("c")), 7, 1)], NOW, 100)
            .unwrap();
        let batch = [
            change(2, "a", Some(json!("b")), 5, 1),
            change(3, "a", Some(json!("a")), 10, 1),
        ];
        assert!(s.push(u, &batch, NOW, 100).unwrap().superseded.is_empty());
    }

    #[test]
    fn two_losers_on_one_key_report_one_winner() {
        let (s, u) = store();
        let w = change(1, "a", Some(json!("w")), 20, 1);
        s.push(u, std::slice::from_ref(&w), NOW, 100).unwrap();
        let batch = [
            change(2, "a", Some(json!(2)), 5, 1),
            change(3, "a", Some(json!(3)), 6, 1),
        ];
        assert_eq!(s.push(u, &batch, NOW, 100).unwrap().superseded, vec![w]);
    }

    #[test]
    fn replayed_winner_is_not_reported_as_superseded() {
        let (s, u) = store();
        let w = [change(1, "a", Some(json!("w")), 20, 1)];
        s.push(u, &w, NOW, 100).unwrap();
        assert!(s.push(u, &w, NOW, 100).unwrap().superseded.is_empty());
    }

    #[test]
    fn over_quota_user_can_still_update_but_not_grow() {
        let (s, u) = store();
        let batch = [
            change(1, "a", Some(json!(1)), 10, 1),
            change(2, "b", Some(json!(2)), 10, 1),
        ];
        s.push(u, &batch, NOW, 100).unwrap();
        let tomb = change(3, "a", None, 20, 1);
        assert_eq!(s.push(u, &[tomb], NOW, 1).unwrap().seq, 3);
        let grow = change(4, "c", Some(json!(3)), 10, 1);
        assert!(matches!(
            s.push(u, &[grow], NOW, 1),
            Err(StoreError::QuotaExceeded)
        ));
    }

    #[test]
    fn duplicate_change_id_in_a_batch_is_applied_once() {
        let (s, u) = store();
        let c = change(1, "a", Some(json!(1)), 10, 1);
        let out = s.push(u, &[c.clone(), c.clone()], NOW, 100).unwrap();
        assert_eq!(out.seq, 1);
        assert!(out.superseded.is_empty());
        assert_eq!(s.pull(u, 0, 10).unwrap().changes, vec![c]);
    }

    #[test]
    fn corrupt_rows_are_reported_not_hidden() {
        for (column, bad) in [
            ("collection", "'nope'"),
            ("device_id", "'x'"),
            ("change_id", "'x'"),
            ("doc", "'{'"),
        ] {
            let (s, u) = store();
            s.push(u, &[change(1, "a", Some(json!(1)), 10, 1)], NOW, 10)
                .unwrap();
            s.lock()
                .execute(&format!("UPDATE state SET {column} = {bad}"), [])
                .unwrap();
            assert!(
                matches!(s.pull(u, 0, 10), Err(StoreError::Sqlite(_))),
                "{column}"
            );
        }
    }

    #[test]
    fn open_creates_a_persistent_database() {
        let path = std::env::temp_dir().join(format!("ftsync-store-{}.db", std::process::id()));
        {
            let s = Store::open(&path).unwrap();
            let u = s.user("iss", "alice").unwrap();
            s.push(u, &[change(1, "a", Some(json!(1)), 10, 1)], NOW, 10)
                .unwrap();
        }
        let s = Store::open(&path).unwrap();
        let u = s.user("iss", "alice").unwrap();
        assert_eq!(s.pull(u, 0, 10).unwrap().changes.len(), 1);
        // FULL: a committed push survives a power loss, so `seq` never rewinds
        let sync: i64 = s
            .lock()
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap();
        assert_eq!(sync, 2);
        drop(s);
        for suffix in ["", "-wal", "-shm"] {
            let mut p = path.clone().into_os_string();
            p.push(suffix);
            let _ = std::fs::remove_file(p);
        }
    }
}
