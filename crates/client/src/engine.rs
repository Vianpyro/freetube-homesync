//! The observe cycle: reads FreeTube's files, pushes local edits, pulls remote ones into
//! `pending`. Never writes FreeTube's files; commits state and base with one save at the end.
use std::collections::BTreeMap;

use ftsync_core::api::{MAX_PULL_LIMIT, PushResponse, ServerInfo};
use ftsync_core::merge::{Change, changes_from_diff, diff, first_sync_changes, mass_deletions};
use ftsync_core::model::{Collection, Entries, EntryKey, FileKind};
use ftsync_core::nedb::Datafile;
use serde_json::Value;
use uuid::Uuid;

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
/// Id of the change the server accepted for each key this cycle, to skip their echoes.
type Accepted = BTreeMap<EntryKey, Uuid>;

pub fn extract_all(files: &BTreeMap<FileKind, Datafile>) -> Entries {
    files
        .iter()
        .flat_map(|(kind, file)| ftsync_core::extract(*kind, file))
        .collect()
}

impl<D: DataDir, S: SyncServer> Engine<D, S> {
    /// One sync cycle, safe while FreeTube runs. A server that lost our changes (409) gets
    /// one first-sync-style redo from cursor 0; any error leaves the saved state untouched.
    pub async fn observe(&self) -> Result<Report, EngineError> {
        let (mut state, base) = self.store.load()?;
        match self.cycle(state.clone(), &base).await {
            Err(EngineError::Sync(SyncError::CursorAhead)) => {
                state.cursor = 0;
                state.first_sync_done = false;
                self.cycle(state, &base).await
            }
            other => other,
        }
    }

    async fn cycle(&self, mut state: State, base: &Entries) -> Result<Report, EngineError> {
        let info = self.server.info().await?;
        detect_epoch(&mut state, &info);
        let local = extract_all(&self.data.read_all()?);
        let (d, blocked) = guard(base, diff(base, &local), state.allow_deletions_once);
        let changes = local_changes(&state, base, &local, d, (self.clock)());
        let mut report = Report {
            blocked,
            ..Report::default()
        };
        let accepted = self
            .push_all(&info, changes, &mut state, &mut report)
            .await?;
        self.pull_all(&info, &accepted, &mut state, &mut report)
            .await?;
        let base = next_base(base, local, &report.blocked);
        commit(&mut state, &info, &report.blocked);
        self.store.save(&state, &base)?;
        Ok(report)
    }

    /// Step 5: invalid changes are held, the rest go out in batches sized to the server.
    async fn push_all(
        &self,
        info: &ServerInfo,
        changes: Vec<Change>,
        state: &mut State,
        report: &mut Report,
    ) -> Result<Accepted, SyncError> {
        let (valid, invalid): (Vec<_>, Vec<_>) = changes.into_iter().partition(Change::is_valid);
        for c in invalid {
            hold(state, report, c);
        }
        let mut accepted = Accepted::new();
        for b in batch::split(valid, info.max_changes_per_push, info.max_body_bytes) {
            let resp = self.server.push(&b).await?;
            settle(state, report, &mut accepted, b, resp);
        }
        Ok(accepted)
    }

    /// Step 6: every page from the cursor into `pending`, the latest per key, minus our echoes.
    async fn pull_all(
        &self,
        info: &ServerInfo,
        accepted: &Accepted,
        state: &mut State,
        report: &mut Report,
    ) -> Result<(), SyncError> {
        let limit = match info.max_pull_limit {
            0 => MAX_PULL_LIMIT,
            n => n,
        };
        loop {
            let page = self.server.pull(state.cursor, limit).await?;
            for c in page.changes {
                if accepted.get(&c.key) != Some(&c.id) {
                    report.pulled += 1;
                    state.pending.insert(c.key.clone(), c);
                }
            }
            state.cursor = page.next;
            if !page.more {
                return Ok(());
            }
        }
    }
}

/// Step 1: a new server epoch means it may have lost changes: redo a first-sync union from 0.
fn detect_epoch(state: &mut State, info: &ServerInfo) {
    if state.epoch.is_some_and(|e| e != info.epoch) {
        state.cursor = 0;
        state.first_sync_done = false;
    }
}

/// Step 3: drops the deletions of mass-deleted collections (unless confirmed once) and
/// returns those collections.
fn guard(base: &Entries, mut d: Diff, allow_deletions: bool) -> (Diff, Vec<Collection>) {
    if allow_deletions {
        return (d, Vec::new());
    }
    let flagged = mass_deletions(base, &d, GUARD_MIN_ENTRIES, GUARD_MAX_RATIO);
    d.retain(|(k, doc)| doc.is_some() || !flagged.contains(&k.collection));
    (d, flagged)
}

/// Step 4: a synced device stamps its diff now. Otherwise (new device, new epoch, 409) only
/// edits of base entries keep `now`; every other local entry goes at 0 so the server wins.
fn local_changes(state: &State, base: &Entries, local: &Entries, d: Diff, now: i64) -> Vec<Change> {
    if state.first_sync_done {
        return changes_from_diff(d, state.device_id, now);
    }
    let (edits, _): (Diff, Diff) = d.into_iter().partition(|(k, _)| base.contains_key(k));
    let mut rest = local.clone();
    for (k, _) in &edits {
        rest.remove(k);
    }
    let mut out = changes_from_diff(edits, state.device_id, now);
    out.extend(first_sync_changes(&rest, state.device_id));
    out
}

/// A newer held change replaces an older one for the same key.
fn hold(state: &mut State, report: &mut Report, c: Change) {
    state.held.retain(|h| h.key != c.key);
    state.held.push(c);
    report.held += 1;
}

/// Rejected changes are held; an accepted one drops the stale pending value of its key, then
/// the server's winners over ours take their place in `pending`.
fn settle(
    state: &mut State,
    report: &mut Report,
    accepted: &mut Accepted,
    batch: Vec<Change>,
    resp: PushResponse,
) {
    for c in batch {
        if resp.rejected.contains(&c.id) {
            hold(state, report, c);
        } else {
            report.pushed += 1;
            state.pending.remove(&c.key);
            accepted.insert(c.key, c.id);
        }
    }
    for c in resp.superseded {
        state.pending.insert(c.key.clone(), c);
    }
}

/// Step 7: the base becomes what was read, plus the blocked deletions so the next diff flags
/// them again. Held changes are in `local`, hence in the base, hence never re-sent.
fn next_base(old: &Entries, mut local: Entries, blocked: &[Collection]) -> Entries {
    for (k, v) in old {
        if blocked.contains(&k.collection) {
            local.entry(k.clone()).or_insert_with(|| v.clone());
        }
    }
    local
}

fn commit(state: &mut State, info: &ServerInfo, blocked: &[Collection]) {
    state.epoch = Some(info.epoch);
    state.first_sync_done = true;
    state.allow_deletions_once = false;
    state.blocked = blocked.to_vec();
}
