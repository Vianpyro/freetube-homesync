//! The sync cycle. `observe` reads FreeTube's files, queues local edits in a persistent
//! outbox, pushes it and pulls remote changes into `pending`, never writing the files;
//! `apply` writes `pending` into them while FreeTube is closed.
use std::collections::BTreeMap;

use ftsync_core::api::{MAX_PULL_LIMIT, PullResponse, PushResponse, ServerInfo};
use ftsync_core::merge::{
    Change, apply_pulled, changes_from_diff, diff, first_sync_changes, mass_deletions,
};
use ftsync_core::model::{Collection, Entries, EntryKey, FileKind};
use ftsync_core::nedb::Datafile;
use ftsync_core::rebuild;
use serde_json::Value;

use crate::batch;
use crate::datadir::{DataDir, DataDirError};
use crate::probe::FreeTubeProbe;
use crate::server::{SyncError, SyncServer};
use crate::state::{State, StateError, Store};
use crate::sync::Phase;

/// Mass-deletion guard: a collection this big (or emptied) losing more than this ratio is held.
const GUARD_MIN_ENTRIES: usize = 20;
const GUARD_MAX_RATIO: f64 = 0.5;

/// No variant carries document content.
#[derive(thiserror::Error, Debug)]
pub enum EngineError {
    #[error(transparent)]
    Data(#[from] DataDirError),
    #[error(transparent)]
    State(#[from] StateError),
    #[error(transparent)]
    Sync(#[from] SyncError),
    #[error("the server restarted during the sync")]
    EpochChanged,
    #[error("FreeTube is running")]
    FreeTubeRunning,
}

pub struct Engine<D: DataDir, S: SyncServer> {
    pub data: D,
    pub server: S,
    pub store: Store,
    /// Milliseconds since the Unix epoch.
    pub clock: fn() -> i64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    /// Changes the server accepted (won or superseded).
    pub pushed: usize,
    /// Changes set aside this cycle (invalid or rejected).
    pub held: usize,
    /// Remote changes added to `pending`.
    pub pulled: usize,
    /// Whether FreeTube's files were written; `observe` never does.
    pub applied: bool,
    pub blocked: Vec<Collection>,
    /// The status the server refused the push with (413, 507...); the outbox waits.
    pub refused: Option<u16>,
}

type Diff = Vec<(EntryKey, Option<Value>)>;

/// What detection left on disk, and what the network steps need from it.
struct Checkpoint {
    state: State,
    base: Entries,
    local: Entries,
    blocked: Vec<Collection>,
}

pub fn extract_all(files: &BTreeMap<FileKind, Datafile>) -> Entries {
    files
        .iter()
        .flat_map(|(kind, file)| ftsync_core::extract(*kind, file))
        .collect()
}

impl<D: DataDir, S: SyncServer> Engine<D, S> {
    /// One sync cycle, safe while FreeTube runs. A local value equal to its pending one is
    /// left out: it may be an aborted apply's write that FreeTube loaded, or FreeTube's own
    /// older copy about to be compacted back over it; the observe inside `apply` decides.
    pub async fn observe(&self) -> Result<Report, EngineError> {
        self.sync(Phase::Running).await
    }

    /// A server that lost our changes (409) gets one first-sync-style redo from cursor 0.
    async fn sync(&self, phase: Phase) -> Result<Report, EngineError> {
        match self.cycle(false, phase).await {
            Err(EngineError::Sync(SyncError::CursorAhead)) => self.cycle(true, phase).await,
            other => other,
        }
    }

    /// A full cycle, then `pending` written into FreeTube's files. FreeTube seen running
    /// just before or just after the write commits nothing: base and `pending` stay, the next
    /// apply writes again. FreeTube being closed, a local value equal to its pending one is
    /// that write, kept: it is absorbed instead of re-pushed.
    ///
    /// A network failure after the detection checkpoint still writes the `pending` already
    /// saved (an offline device catches up on what it had pulled), then returns that error.
    pub async fn apply(&self, probe: &impl FreeTubeProbe) -> Result<Report, EngineError> {
        if probe.running() {
            return Err(EngineError::FreeTubeRunning);
        }
        let (mut report, failure) = match self.sync(Phase::Closed).await {
            Ok(report) => (report, None),
            Err(EngineError::Sync(e)) => (Report::default(), Some(e)),
            Err(e) => return Err(e),
        };
        report.applied = self.write_pending(probe)?;
        match failure {
            Some(e) => Err(e.into()),
            None => Ok(report),
        }
    }

    /// `pending` as saved, written if anything applies; returns whether a write was committed.
    fn write_pending(&self, probe: &impl FreeTubeProbe) -> Result<bool, EngineError> {
        let (mut state, base) = self.store.load()?;
        // A file holding a blocked collection is left alone: writing it would undo deletions
        // awaiting confirmation.
        let skipped = held_back(&state.blocked);
        let before = state.pending.len();
        let changes = applicable(&mut state.pending, &state.outbox, &base, &skipped);
        if changes.is_empty() && state.pending.len() == before {
            return Ok(false);
        }
        self.write(probe, &mut state, &base, &changes, &skipped)
    }

    /// Rebuilds the files from the base plus `changes`, against the files as they are now;
    /// returns whether the write was committed.
    fn write(
        &self,
        probe: &impl FreeTubeProbe,
        state: &mut State,
        base: &Entries,
        changes: &[Change],
        skipped: &[Collection],
    ) -> Result<bool, EngineError> {
        let read = self.data.read_all()?;
        // FreeTube ran during `observe`: writing would overwrite its edit, the next cycle sends it.
        if !same_outside(base, &extract_all(&read), skipped) {
            return Ok(false);
        }
        let mut entries = base.clone();
        apply_pulled(&mut entries, changes);
        let files = rebuild_files(read, &entries, skipped);
        if probe.running() {
            return Ok(false);
        }
        // Saved before writing: after a crash, or with FreeTube keeping these values while
        // `pending` moves on, seeing them is not taken for an edit.
        state.written = changes
            .iter()
            .map(|c| (c.key.clone(), c.doc.clone()))
            .collect();
        self.store.save(state, base)?;
        self.data.write_all(&files)?;
        if probe.running() {
            return Ok(false);
        }
        state.written.clear();
        for c in changes {
            state.pending.remove(&c.key);
        }
        // FreeTube starting from here on loads the files just written, so committing them as
        // the base cannot see phantom deletions; its later edits show up in the next diff.
        self.store
            .save(state, &next_base(base, &extract_all(&files), skipped, &[]))?;
        Ok(true)
    }

    /// Steps 2–4, saved before any network call so an edit keeps the id and time it was
    /// detected with until the server acknowledges it. An idle poll changes nothing and writes
    /// nothing: the state file runs to megabytes.
    fn checkpoint(&self, restart: bool, phase: Phase) -> Result<Checkpoint, EngineError> {
        let (loaded, old_base) = self.store.load()?;
        let mut state = loaded.clone();
        if restart {
            start_over(&mut state);
        }
        let local = extract_all(&self.data.read_all()?);
        let (blocked, kept) = detect(&mut state, &old_base, &local, (self.clock)(), phase);
        let base = next_base(&old_base, &local, &blocked, &kept);
        if state != loaded || base != old_base {
            self.store.save(&state, &base)?;
        }
        Ok(Checkpoint {
            state,
            base,
            local,
            blocked,
        })
    }

    /// An error after the checkpoint keeps it; the state is saved again only if the server
    /// moved it.
    async fn cycle(&self, restart: bool, phase: Phase) -> Result<Report, EngineError> {
        let Checkpoint {
            mut state,
            base,
            local,
            blocked,
        } = self.checkpoint(restart, phase)?;
        let saved = state.clone();
        let info = self.server.info().await?;
        detect_epoch(&mut state, &info);
        union(&mut state, &local);
        let mut report = Report {
            blocked,
            ..Report::default()
        };
        self.push_all(&info, &base, &mut state, &mut report).await?;
        self.pull_all(&info, &base, &mut state, &mut report).await?;
        state.epoch = Some(info.epoch);
        state.first_sync_done = true;
        if state != saved {
            self.store.save(&state, &base)?;
        }
        self.store.save_last_sync((self.clock)());
        Ok(report)
    }

    /// Step 5: the whole outbox, invalid changes held, the rest in batches sized to the server.
    async fn push_all(
        &self,
        info: &ServerInfo,
        base: &Entries,
        state: &mut State,
        report: &mut Report,
    ) -> Result<(), SyncError> {
        let queued = std::mem::take(&mut state.outbox).into_values();
        let (valid, invalid): (Vec<_>, Vec<_>) = queued.partition(Change::is_valid);
        for c in invalid {
            hold(state, report, c);
        }
        let mut batches =
            batch::split(valid, info.max_changes_per_push, info.max_body_bytes).into_iter();
        while let Some(b) = batches.next() {
            match self.server.push(&b).await {
                Ok(resp) => settle(state, base, report, b, resp),
                // too large, over quota: no retry helps this cycle, but the pull still can
                Err(SyncError::Rejected(code)) => {
                    requeue(state, b.into_iter().chain(batches.flatten()));
                    report.refused = Some(code);
                    break;
                }
                Err(e) => return Err(e),
            }
        }
        state.push_refused = report.refused;
        Ok(())
    }

    /// Step 6: every page from the cursor into `pending`, the latest per key.
    async fn pull_all(
        &self,
        info: &ServerInfo,
        base: &Entries,
        state: &mut State,
        report: &mut Report,
    ) -> Result<(), EngineError> {
        let limit = match info.max_pull_limit {
            0 => MAX_PULL_LIMIT,
            n => n,
        };
        loop {
            let page = self.server.pull(state.cursor, limit).await?;
            check_page(&page, state.cursor, info)?;
            for c in page.changes {
                report.pulled += usize::from(offer(state, base, c));
            }
            state.cursor = page.next;
            if !page.more {
                return Ok(());
            }
        }
    }
}

/// Redo a first-sync union from cursor 0: the server may have lost changes, or the base is
/// given up.
pub fn start_over(state: &mut State) {
    state.cursor = 0;
    state.first_sync_done = false;
}

/// Step 1: a new server epoch means it may have lost changes.
fn detect_epoch(state: &mut State, info: &ServerInfo) {
    if state.epoch.is_some_and(|e| e != info.epoch) {
        start_over(state);
    }
}

/// Steps 2–4: queues the edits since the base, stamped once with `now`, replacing what was
/// queued for their keys. Returns the collections whose deletions the guard holds back, and
/// the keys left out while FreeTube runs (see `written`), whose base must stay as it was.
fn detect(
    state: &mut State,
    base: &Entries,
    local: &Entries,
    now: i64,
    phase: Phase,
) -> (Vec<Collection>, Vec<EntryKey>) {
    let (d, written) = split_written(state, diff(base, local), phase);
    let kept = match phase {
        Phase::Running => written.into_iter().map(|(k, _)| k).collect(),
        Phase::Closed => {
            for (k, doc) in written {
                if state
                    .pending
                    .get(&k)
                    .is_some_and(|c| same_doc(&c.doc, &doc))
                {
                    state.pending.remove(&k);
                }
            }
            state.written.clear();
            Vec::new()
        }
    };
    let (d, blocked) = guard(base, d, state);
    for c in changes_from_diff(d, state.device_id, now) {
        // Before the first sync only edits of known entries carry a time; `union` sends the rest.
        if state.first_sync_done || base.contains_key(&c.key) || state.outbox.contains_key(&c.key) {
            state.outbox.insert(c.key.clone(), c);
        }
    }
    // Used by this detection: the allowed deletions went through, or none are left to allow;
    // a standing permission would defeat the guard.
    state.allow_deletions.clear();
    state.blocked.clone_from(&blocked);
    (blocked, kept)
}

/// Splits off the local values an apply wrote: not edits, re-pushing one would restamp it
/// (or bring a deleted entry back). Such a value equals what an aborted or crashed apply wrote
/// (`State::written`), which FreeTube may have loaded and kept while `pending` moved on; with
/// FreeTube closed it may also equal its `pending` value. The split-off values are absorbed
/// with FreeTube closed; while it runs they are left out, their base kept: FreeTube may yet
/// compact its older copy back over them. A queued key is never split off: the user went back
/// to that value, and the queued edit must be replaced, not sent. An edit drops its key from
/// `written`: the user moved on, going back to the written value later is an edit too.
fn split_written(state: &mut State, d: Diff, phase: Phase) -> (Diff, Diff) {
    let (written, edits): (Diff, Diff) = d.into_iter().partition(|(k, doc)| {
        let was_written = state.written.get(k).is_some_and(|w| same_doc(w, doc));
        let is_pending =
            phase == Phase::Closed && state.pending.get(k).is_some_and(|c| same_doc(&c.doc, doc));
        !state.outbox.contains_key(k) && (was_written || is_pending)
    });
    for (k, _) in &edits {
        state.written.remove(k);
    }
    (edits, written)
}

/// Equal but for the top-level `_id`.
fn same_doc(a: &Option<Value>, b: &Option<Value>) -> bool {
    without_id(a) == without_id(b)
}

/// `rebuild` gives a doc the local `_id`, which may not be the one it was received with.
fn without_id(doc: &Option<Value>) -> Option<Value> {
    let mut doc = doc.clone();
    if let Some(Value::Object(fields)) = &mut doc {
        fields.remove("_id");
    }
    doc
}

/// Drops the deletions of mass-deleted collections, except those `allow_deletions` lets
/// through, and returns those collections. A blocked collection stays blocked while it still loses entries, even once new
/// entries (a reinstall filling up again) dilute the ratio. A file's collections are held
/// together: a parent deleted while its children are held would drop them everywhere.
fn guard(base: &Entries, mut d: Diff, state: &State) -> (Diff, Vec<Collection>) {
    let mut flagged = mass_deletions(base, &d, GUARD_MIN_ENTRIES, GUARD_MAX_RATIO);
    flagged.extend(state.blocked.iter().filter(|c| deletes_in(&d, **c)));
    // in collection order, each once: files list their collections in that order
    let mut flagged = held_back(&flagged);
    flagged.retain(|c| !state.allow_deletions.contains(c));
    d.retain(|(k, doc)| doc.is_some() || !flagged.contains(&k.collection));
    (d, flagged)
}

fn deletes_in(d: &Diff, collection: Collection) -> bool {
    d.iter()
        .any(|(k, doc)| doc.is_none() && k.collection == collection)
}

/// Before the first sync (new device, new epoch, 409) every local entry is offered at
/// `changed_at = 0` so the server's version wins; queued edits keep their time.
fn union(state: &mut State, local: &Entries) {
    if state.first_sync_done {
        return;
    }
    for c in first_sync_changes(local, state.device_id) {
        state.outbox.entry(c.key.clone()).or_insert(c);
    }
}

/// Back into the outbox, as detected.
fn requeue(state: &mut State, changes: impl Iterator<Item = Change>) {
    state.outbox.extend(changes.map(|c| (c.key.clone(), c)));
}

/// A newer held change replaces an older one for the same key.
fn hold(state: &mut State, report: &mut Report, c: Change) {
    state.held.retain(|h| h.key != c.key);
    state.held.push(c);
    report.held += 1;
}

/// Rejected changes are held; an accepted one clears its key from `pending` and `held`, then
/// the server's winners over ours are offered to `pending`.
fn settle(
    state: &mut State,
    base: &Entries,
    report: &mut Report,
    batch: Vec<Change>,
    resp: PushResponse,
) {
    for c in batch {
        if resp.rejected.contains(&c.id) {
            hold(state, report, c);
        } else {
            report.pushed += 1;
            state.pending.remove(&c.key);
            state.held.retain(|h| h.key != c.key);
        }
    }
    for c in resp.superseded {
        offer(state, base, c);
    }
}

/// Queues a remote change for writing; one that leaves the base as it is (our own echo, or a
/// value we already have) would be a no-op write and only clears a stale pending value.
fn offer(state: &mut State, base: &Entries, c: Change) -> bool {
    if base.get(&c.key) == c.doc.as_ref() {
        state.pending.remove(&c.key);
        return false;
    }
    state.pending.insert(c.key.clone(), c);
    true
}

/// A page from a restarted server, or one claiming more without moving on, is not trusted.
fn check_page(page: &PullResponse, since: i64, info: &ServerInfo) -> Result<(), EngineError> {
    if page.epoch != info.epoch {
        return Err(EngineError::EpochChanged);
    }
    if page.more && page.next <= since {
        return Err(SyncError::Protocol.into());
    }
    Ok(())
}

/// The base becomes what was read, plus the old entries of `blocked` collections, so the next
/// diff flags their deletions again. Held changes are in `local`, hence in the base, hence never
/// re-sent. The `kept` keys keep their old value (or absence).
fn next_base(old: &Entries, local: &Entries, blocked: &[Collection], kept: &[EntryKey]) -> Entries {
    let mut base = local.clone();
    for (k, v) in old {
        if blocked.contains(&k.collection) {
            base.entry(k.clone()).or_insert_with(|| v.clone());
        }
    }
    for k in kept {
        match old.get(k) {
            Some(v) => base.insert(k.clone(), v.clone()),
            None => base.remove(k),
        };
    }
    base
}

/// Whether `a` and `b` hold the same entries outside the `skipped` collections.
fn same_outside(a: &Entries, b: &Entries, skipped: &[Collection]) -> bool {
    let kept = |(k, _): &(&EntryKey, &Value)| !skipped.contains(&k.collection);
    a.iter().filter(kept).eq(b.iter().filter(kept))
}

/// Every file without a skipped collection, rebuilt from `entries` over its current content.
fn rebuild_files(
    read: BTreeMap<FileKind, Datafile>,
    entries: &Entries,
    skipped: &[Collection],
) -> BTreeMap<FileKind, Datafile> {
    read.into_iter()
        .filter(|(kind, _)| !kind.collections().iter().any(|c| skipped.contains(c)))
        .map(|(kind, file)| (kind, rebuild(kind, entries, &file)))
        .collect()
}

/// Every collection sharing a file with a blocked one.
fn held_back(blocked: &[Collection]) -> Vec<Collection> {
    FileKind::ALL
        .into_iter()
        .map(FileKind::collections)
        .filter(|cs| cs.iter().any(|c| blocked.contains(c)))
        .flatten()
        .copied()
        .collect()
}

/// Pending changes to write, in key order. A tombstone for a protected playlist is dropped:
/// FreeTube's protected playlists are never deleted locally. A key with an unacknowledged
/// local edit, or in a `skipped` collection, waits.
fn applicable(
    pending: &mut BTreeMap<EntryKey, Change>,
    outbox: &BTreeMap<EntryKey, Change>,
    base: &Entries,
    skipped: &[Collection],
) -> Vec<Change> {
    pending.retain(|k, c| c.doc.is_some() || !protected(k, base));
    pending
        .values()
        .filter(|c| !outbox.contains_key(&c.key) && !skipped.contains(&c.key.collection))
        .cloned()
        .collect()
}

fn protected(key: &EntryKey, base: &Entries) -> bool {
    key.collection == Collection::Playlists
        && base.get(key).is_some_and(|doc| doc["protected"] == true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use uuid::Uuid;

    fn change(id: &str, doc: Option<Value>) -> Change {
        Change {
            id: Uuid::new_v4(),
            key: EntryKey {
                collection: Collection::History,
                parent: None,
                id: id.into(),
            },
            doc,
            changed_at: 7,
            device_id: Uuid::new_v4(),
        }
    }

    /// A successful `observe` empties the outbox, so `apply` cannot reach this today; the
    /// rule keeps an unacknowledged local edit from ever being overwritten.
    #[test]
    fn outbox_key_is_not_overwritten_by_pending() {
        let mine = change("a", Some(json!({"n": 1})));
        let theirs = change("a", Some(json!({"n": 2})));
        let other = change("b", None);
        let mut pending = BTreeMap::from([
            (theirs.key.clone(), theirs),
            (other.key.clone(), other.clone()),
        ]);
        let outbox = BTreeMap::from([(mine.key.clone(), mine)]);
        assert_eq!(
            applicable(&mut pending, &outbox, &Entries::new(), &[]),
            [other]
        );
        assert_eq!(pending.len(), 2, "it stays pending");
    }
}
