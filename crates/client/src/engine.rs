//! The observe cycle: reads FreeTube's files, queues local edits in a persistent outbox,
//! pushes it, pulls remote changes into `pending`. Never writes FreeTube's files.
use std::collections::BTreeMap;

use ftsync_core::api::{MAX_PULL_LIMIT, PullResponse, PushResponse, ServerInfo};
use ftsync_core::merge::{Change, changes_from_diff, diff, first_sync_changes, mass_deletions};
use ftsync_core::model::{Collection, Entries, EntryKey, FileKind};
use ftsync_core::nedb::Datafile;
use serde_json::Value;

use crate::batch;
use crate::datadir::{DataDir, DataDirError};
use crate::server::{SyncError, SyncServer};
use crate::state::{State, StateError, Store};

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
}

pub struct Engine<D: DataDir, S: SyncServer> {
    pub data: D,
    pub server: S,
    pub store: Store,
    /// Milliseconds since the Unix epoch.
    pub clock: fn() -> i64,
}

#[derive(Debug, Default, PartialEq)]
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
}

type Diff = Vec<(EntryKey, Option<Value>)>;

pub fn extract_all(files: &BTreeMap<FileKind, Datafile>) -> Entries {
    files
        .iter()
        .flat_map(|(kind, file)| ftsync_core::extract(*kind, file))
        .collect()
}

impl<D: DataDir, S: SyncServer> Engine<D, S> {
    /// One sync cycle, safe while FreeTube runs. A server that lost our changes (409) gets
    /// one first-sync-style redo from cursor 0.
    pub async fn observe(&self) -> Result<Report, EngineError> {
        match self.cycle(false).await {
            Err(EngineError::Sync(SyncError::CursorAhead)) => self.cycle(true).await,
            other => other,
        }
    }

    /// Detection is saved before any network call, so an edit keeps the id and time it was
    /// detected with until the server acknowledges it; an error later keeps that checkpoint.
    async fn cycle(&self, restart: bool) -> Result<Report, EngineError> {
        let (mut state, base) = self.store.load()?;
        if restart {
            start_over(&mut state);
        }
        let local = extract_all(&self.data.read_all()?);
        let blocked = detect(&mut state, &base, &local, (self.clock)());
        let base = next_base(&base, &local, &blocked);
        self.store.save(&state, &base)?;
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
        self.store.save(&state, &base)?;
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
        for b in batch::split(valid, info.max_changes_per_push, info.max_body_bytes) {
            let resp = self.server.push(&b).await?;
            settle(state, base, report, b, resp);
        }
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

/// Redo a first-sync union from cursor 0: the server may have lost changes.
fn start_over(state: &mut State) {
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
/// queued for their keys; returns the collections whose deletions the guard holds back.
fn detect(state: &mut State, base: &Entries, local: &Entries, now: i64) -> Vec<Collection> {
    let (d, blocked) = guard(base, diff(base, local), state);
    for c in changes_from_diff(d, state.device_id, now) {
        // Before the first sync only edits of known entries carry a time; `union` sends the rest.
        if state.first_sync_done || base.contains_key(&c.key) || state.outbox.contains_key(&c.key) {
            state.outbox.insert(c.key.clone(), c);
        }
    }
    state.allow_deletions_once = false;
    state.blocked.clone_from(&blocked);
    blocked
}

/// Drops the deletions of mass-deleted collections (unless confirmed once) and returns those
/// collections. A blocked collection stays blocked while it still loses entries, even once new
/// entries (a reinstall filling up again) dilute the ratio.
fn guard(base: &Entries, mut d: Diff, state: &State) -> (Diff, Vec<Collection>) {
    if state.allow_deletions_once {
        return (d, Vec::new());
    }
    let mut flagged = mass_deletions(base, &d, GUARD_MIN_ENTRIES, GUARD_MAX_RATIO);
    flagged.extend(state.blocked.iter().filter(|c| deletes_in(&d, **c)));
    flagged.sort();
    flagged.dedup();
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

/// The base becomes what was read, plus the blocked deletions so the next diff flags them
/// again. Held changes are in `local`, hence in the base, hence never re-sent.
fn next_base(old: &Entries, local: &Entries, blocked: &[Collection]) -> Entries {
    let mut base = local.clone();
    for (k, v) in old {
        if blocked.contains(&k.collection) {
            base.entry(k.clone()).or_insert_with(|| v.clone());
        }
    }
    base
}
