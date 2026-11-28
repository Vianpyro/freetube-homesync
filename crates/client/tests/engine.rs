mod common;

use std::{fs, sync::atomic::Ordering};

use common::{MemDataDir, StoreServer};
use ftsync_client::{
    datadir::DataDirError,
    engine::{Engine, EngineError},
    server::SyncError,
    state::Store,
};
use ftsync_core::{
    api::MAX_PULL_LIMIT,
    merge::Change,
    model::{Collection, EntryKey, FileKind},
};
use serde_json::{Value, json};
use tempfile::TempDir;
use uuid::Uuid;

const E1: Uuid = Uuid::from_u128(0xE1);
const E2: Uuid = Uuid::from_u128(0xE2);
const OTHER_DEVICE: Uuid = Uuid::from_u128(0x0D);
/// Entries in `seed`: 3 history, 2 playlists with 4 items, 1 profile with 2 subscriptions,
/// 1 synced setting (the proxy one stays local).
const SEEDED: usize = 13;

fn t1() -> i64 {
    1_764_300_000_000
}
fn t2() -> i64 {
    1_764_300_060_000
}
fn t3() -> i64 {
    1_764_300_120_000
}
fn t4() -> i64 {
    1_764_300_180_000
}

type TestEngine = Engine<MemDataDir, StoreServer>;

fn history(video: &str, progress: u32) -> Value {
    json!({
        "_id": format!("h-{video}"),
        "videoId": video,
        "title": format!("Video {video}"),
        "author": "Some Channel",
        "authorId": "UCaaa",
        "lengthSeconds": 600,
        "watchProgress": progress,
        "timeWatched": 1_764_200_000_000_i64,
        "isLive": false,
        "type": "video",
    })
}

fn playlist(id: &str, name: &str, videos: &[&str]) -> Value {
    let items: Vec<Value> = videos
        .iter()
        .map(|v| {
            json!({
                "videoId": v,
                "title": format!("Video {v}"),
                "author": "Some Channel",
                "lengthSeconds": 300,
                "playlistItemId": format!("{id}-{v}"),
                "timeAdded": 1_764_100_000_000_i64,
            })
        })
        .collect();
    json!({
        "_id": id,
        "playlistName": name,
        "protected": false,
        "description": "",
        "createdAt": 1_764_000_000_000_i64,
        "lastUpdatedAt": 1_764_100_000_000_i64,
        "videos": items,
    })
}

fn profile() -> Value {
    json!({
        "_id": "allChannels",
        "name": "All Channels",
        "bgColor": "#000000",
        "textColor": "#FFFFFF",
        "subscriptions": [
            {"id": "UCaaa", "name": "Some Channel", "thumbnail": "https://yt3.example/a.jpg"},
            {"id": "UCbbb", "name": "Other Channel", "thumbnail": "https://yt3.example/b.jpg"},
        ],
    })
}

fn seed(data: &MemDataDir) {
    for v in ["vid1", "vid2", "vid3"] {
        data.put(FileKind::History, history(v, 10));
    }
    data.put(
        FileKind::Playlists,
        playlist("pl-music", "Musique", &["vid1", "vid2"]),
    );
    data.put(
        FileKind::Playlists,
        playlist("pl-later", "Plus tard", &["vid3", "vid4"]),
    );
    data.put(FileKind::Profiles, profile());
    data.put(
        FileKind::Settings,
        json!({"_id": "baseTheme", "value": "dark"}),
    );
    data.put(
        FileKind::Settings,
        json!({"_id": "useProxy", "value": true}),
    );
}

fn device(epoch: Uuid) -> (TempDir, TestEngine) {
    let t = tempfile::tempdir().unwrap();
    let engine = Engine {
        data: MemDataDir::default(),
        server: StoreServer::new(epoch),
        store: Store {
            dir: t.path().join("state"),
        },
        clock: t1,
    };
    (t, engine)
}

fn seeded() -> (TempDir, TestEngine) {
    let (t, e) = device(E1);
    seed(&e.data);
    (t, e)
}

/// A seeded device after one successful cycle at `t1`.
async fn synced() -> (TempDir, TestEngine) {
    let (t, e) = seeded();
    e.observe().await.unwrap();
    (t, e)
}

fn hkey(video: &str) -> EntryKey {
    EntryKey {
        collection: Collection::History,
        parent: None,
        id: video.into(),
    }
}

fn state_bytes(e: &TestEngine) -> Vec<u8> {
    fs::read(e.store.dir.join("state.json")).unwrap()
}

fn from_other_device(key: EntryKey, doc: Option<Value>, changed_at: i64) -> Change {
    Change {
        id: Uuid::new_v4(),
        key,
        doc,
        changed_at,
        device_id: OTHER_DEVICE,
    }
}

fn pushed_since(e: &TestEngine, from: usize) -> Vec<Change> {
    e.server.pushed().split_off(from)
}

#[tokio::test]
async fn local_edit_is_pushed_and_base_advances() {
    let (_t, mut e) = seeded();
    let r = e.observe().await.unwrap();
    assert_eq!(
        (r.pushed, r.held, r.pulled, r.applied),
        (SEEDED, 0, 0, false)
    );
    assert!(e.server.pushed().iter().all(|c| c.changed_at == 0));
    assert_eq!(*e.server.pulls.lock().unwrap(), [(0, MAX_PULL_LIMIT)]);
    let (state, base) = e.store.load().unwrap();
    assert!(state.first_sync_done && state.pending.is_empty());
    assert_eq!(
        (state.cursor, state.epoch, base.len()),
        (SEEDED as i64, Some(E1), SEEDED)
    );

    let edited = history("vid1", 300);
    e.data.put(FileKind::History, edited.clone());
    e.clock = t2;
    let r = e.observe().await.unwrap();
    assert_eq!(r.pushed, 1);
    let out = pushed_since(&e, SEEDED);
    let shape: Vec<_> = out
        .iter()
        .map(|c| (c.key.clone(), c.doc.clone(), c.changed_at, c.device_id))
        .collect();
    assert_eq!(
        shape,
        [(hkey("vid1"), Some(edited.clone()), t2(), state.device_id)]
    );
    let (after, base) = e.store.load().unwrap();
    assert_eq!(base[&hkey("vid1")], edited);
    assert_eq!(after.cursor, SEEDED as i64 + 1);
    assert!(after.pending.is_empty(), "own echo is not pending");

    let r = e.observe().await.unwrap();
    assert_eq!(r.pushed, 0);
    assert_eq!(e.server.pushed().len(), SEEDED + 1);
}

fn queued(e: &TestEngine) -> Vec<Change> {
    e.store.load().unwrap().0.outbox.into_values().collect()
}

#[tokio::test]
async fn server_down_keeps_base_and_retries_everything_next_cycle() {
    let (_t, mut e) = synced().await;

    // Push gets through, the pull fails: the detection is kept, nothing else.
    e.clock = t2;
    e.data.put(FileKind::History, history("vid1", 300));
    e.server.pull_down.store(true, Ordering::SeqCst);
    let err = e.observe().await.unwrap_err();
    assert!(matches!(err, EngineError::Sync(SyncError::Unreachable(_))));
    let first = queued(&e);
    assert_eq!((first.len(), first[0].changed_at), (1, t2()));
    let (state, base) = e.store.load().unwrap();
    assert_eq!(state.cursor, SEEDED as i64);
    assert_eq!(base[&hkey("vid1")], history("vid1", 300));

    // Fully down for a while, with another edit.
    e.clock = t3;
    e.server.down.store(true, Ordering::SeqCst);
    e.data.put(FileKind::History, history("vid2", 500));
    let pushes = e.server.pushed().len();
    assert!(e.observe().await.is_err());
    assert_eq!(e.server.pushed().len(), pushes);
    let both = queued(&e);
    assert_eq!(both[0], first[0]);

    e.server.down.store(false, Ordering::SeqCst);
    e.server.pull_down.store(false, Ordering::SeqCst);
    e.clock = t4;
    let r = e.observe().await.unwrap();
    assert_eq!(r.pushed, 2);
    assert_eq!(pushed_since(&e, pushes), both, "same ids, detection times");
    assert_eq!(
        both.iter().map(|c| c.changed_at).collect::<Vec<_>>(),
        [t2(), t3()]
    );
    let (state, base) = e.store.load().unwrap();
    assert_eq!(base[&hkey("vid2")], history("vid2", 500));
    assert!(state.pending.is_empty() && state.outbox.is_empty());
    assert_eq!(state.cursor, SEEDED as i64 + 2);
}

#[tokio::test]
async fn offline_edit_keeps_detection_time() {
    let (_t, mut e) = synced().await;
    e.server.down.store(true, Ordering::SeqCst);
    e.data.put(FileKind::History, history("vid1", 300));
    e.clock = t2;
    assert!(e.observe().await.is_err());
    let detected = queued(&e);
    e.clock = t3;
    assert!(e.observe().await.is_err());
    assert_eq!(queued(&e), detected, "not re-stamped while offline");

    e.server.down.store(false, Ordering::SeqCst);
    e.clock = t4;
    e.observe().await.unwrap();
    let sent = pushed_since(&e, SEEDED);
    assert_eq!(sent, detected);
    assert_eq!(
        (sent[0].key.clone(), sent[0].changed_at),
        (hkey("vid1"), t2())
    );
}

#[tokio::test]
async fn accepted_batch_then_pull_failure_is_not_restamped() {
    let (_t, mut e) = synced().await;
    e.clock = t2;
    e.data.put(FileKind::History, history("vid1", 300));
    e.server.pull_down.store(true, Ordering::SeqCst);
    assert!(e.observe().await.is_err());

    // Another device edits the same video after our (accepted) push.
    let theirs = from_other_device(hkey("vid1"), Some(history("vid1", 999)), t2() + 1);
    e.server.remote(std::slice::from_ref(&theirs));
    e.server.pull_down.store(false, Ordering::SeqCst);
    e.clock = t3;
    e.observe().await.unwrap();
    assert_eq!(e.server.latest(&hkey("vid1")).unwrap(), theirs);
    let (state, _) = e.store.load().unwrap();
    assert_eq!(state.pending[&hkey("vid1")], theirs);
}

#[tokio::test]
async fn foreign_overwrite_before_the_pull_ends_in_pending() {
    let (_t, mut e) = synced().await;
    e.clock = t2;
    e.data.put(FileKind::History, history("vid1", 300));
    let theirs = from_other_device(hkey("vid1"), Some(history("vid1", 999)), t2() + 1);
    e.server.before_pull.lock().unwrap().push(theirs.clone());
    let r = e.observe().await.unwrap();
    assert_eq!((r.pushed, r.pulled), (1, 1));
    let (state, _) = e.store.load().unwrap();
    assert_eq!(state.pending[&hkey("vid1")], theirs);
}

#[tokio::test]
async fn remote_change_matching_local_clears_pending() {
    let (_t, mut e) = synced().await;
    e.server.remote(&[from_other_device(
        hkey("vid1"),
        Some(history("vid1", 999)),
        t2(),
    )]);
    e.observe().await.unwrap();
    assert!(
        e.store
            .load()
            .unwrap()
            .0
            .pending
            .contains_key(&hkey("vid1"))
    );

    // The other device goes back to our value: writing it would change nothing.
    e.server.remote(&[from_other_device(
        hkey("vid1"),
        Some(history("vid1", 10)),
        t3(),
    )]);
    e.clock = t3;
    let r = e.observe().await.unwrap();
    assert_eq!(r.pulled, 0);
    assert!(e.store.load().unwrap().0.pending.is_empty());
}

#[tokio::test]
async fn stuck_pull_is_a_protocol_error() {
    let (_t, e) = synced().await;
    e.server.stuck.store(true, Ordering::SeqCst);
    let err = e.observe().await.unwrap_err();
    assert!(matches!(err, EngineError::Sync(SyncError::Protocol)));
}

#[tokio::test]
async fn epoch_change_during_the_pull_saves_nothing_past_detection() {
    let (_t, e) = edited_after_sync().await;
    *e.server.pull_epoch.lock().unwrap() = Some(E2);
    let err = e.observe().await.unwrap_err();
    assert!(matches!(err, EngineError::EpochChanged));
    let (state, _) = e.store.load().unwrap();
    assert_eq!((state.cursor, state.epoch), (SEEDED as i64, Some(E1)));
    assert_eq!(state.outbox.len(), 1);
}

#[tokio::test]
async fn emptied_playlists_are_blocked_not_pushed() {
    let (_t, mut e) = synced().await;
    // A wrong data dir or a reinstall: the old playlists are gone, a new one appears.
    e.data.clear(FileKind::Playlists);
    e.data.put(
        FileKind::Playlists,
        playlist("pl-new", "Nouvelle", &["vid5", "vid6"]),
    );
    e.data.put(FileKind::History, history("vid1", 300));
    e.clock = t2;
    let blocked = vec![Collection::Playlists, Collection::PlaylistItems];

    let r = e.observe().await.unwrap();
    assert_eq!((r.pushed, &r.blocked), (4, &blocked));
    let sent = pushed_since(&e, SEEDED);
    assert!(sent.iter().all(|c| c.doc.is_some()), "no deletion sent");
    assert!(sent.iter().any(|c| c.key.id == "pl-new"));
    let (state, base) = e.store.load().unwrap();
    assert_eq!(state.blocked, blocked);
    assert_eq!(base.len(), SEEDED + 3, "blocked deletions stay in the base");
    assert_eq!(base[&hkey("vid1")], history("vid1", 300));

    // Still flagged next cycle, though the new playlist dilutes the ratio; nothing sent.
    let r = e.observe().await.unwrap();
    assert_eq!((r.pushed, r.blocked), (0, blocked));
    assert_eq!(e.server.pushed().len(), SEEDED + 4);

    // The right folder is back (and the new playlist renamed): nothing is blocked any more.
    e.data.put(
        FileKind::Playlists,
        playlist("pl-music", "Musique", &["vid1", "vid2"]),
    );
    e.data.put(
        FileKind::Playlists,
        playlist("pl-later", "Plus tard", &["vid3", "vid4"]),
    );
    e.data.put(
        FileKind::Playlists,
        playlist("pl-new", "Renommée", &["vid5", "vid6"]),
    );
    let r = e.observe().await.unwrap();
    assert_eq!((r.pushed, r.blocked.len()), (1, 0));
    assert!(e.store.load().unwrap().0.blocked.is_empty());
}

#[tokio::test]
async fn confirm_once_lets_them_through() {
    let (_t, e) = synced().await;
    e.data.clear(FileKind::Playlists);
    let blocked = vec![Collection::Playlists, Collection::PlaylistItems];
    assert_eq!(e.observe().await.unwrap().blocked, blocked);
    assert_eq!(e.observe().await.unwrap().blocked, blocked, "listed once");

    let (mut state, base) = e.store.load().unwrap();
    state.allow_deletions_once = true;
    e.store.save(&state, &base).unwrap();
    let r = e.observe().await.unwrap();
    assert_eq!((r.pushed, r.blocked.len()), (6, 0));
    assert!(pushed_since(&e, SEEDED).iter().all(|c| c.doc.is_none()));
    let (state, base) = e.store.load().unwrap();
    assert!(!state.allow_deletions_once && state.blocked.is_empty());
    assert_eq!(base.len(), SEEDED - 6);
    let gone = EntryKey {
        collection: Collection::Playlists,
        parent: None,
        id: "pl-music".into(),
    };
    assert_eq!(e.server.latest(&gone).unwrap().doc, None);
}

#[tokio::test]
async fn corrupt_file_pushes_nothing() {
    let (_t, e) = synced().await;
    let before = state_bytes(&e);
    e.data.put(FileKind::History, history("vid1", 300));
    e.data.corrupt.store(true, Ordering::SeqCst);
    let err = e.observe().await.unwrap_err();
    assert!(matches!(
        err,
        EngineError::Data(DataDirError::Corrupt {
            file: "history.db",
            ..
        })
    ));
    assert_eq!(e.server.pushed().len(), SEEDED);
    assert_eq!(state_bytes(&e), before);
}

fn huge(video: &str, progress: u32) -> Value {
    let mut doc = history(video, progress);
    doc["description"] = json!("x".repeat(70_000));
    doc
}

#[tokio::test]
async fn invalid_and_rejected_changes_are_held_not_repushed() {
    let (_t, e) = seeded();
    e.data.put(FileKind::History, huge("vidbig", 1));
    e.server.refuse.lock().unwrap().push("vid3".into());

    let r = e.observe().await.unwrap();
    assert_eq!((r.pushed, r.held), (SEEDED - 1, 2));
    let sent: Vec<_> = e.server.pushed().into_iter().map(|c| c.key).collect();
    assert!(!sent.contains(&hkey("vidbig")) && sent.contains(&hkey("vid3")));
    assert!(e.server.latest(&hkey("vid3")).is_none());
    let (state, base) = e.store.load().unwrap();
    let held: Vec<_> = state.held.iter().map(|c| c.key.clone()).collect();
    assert_eq!(held, [hkey("vidbig"), hkey("vid3")]);
    assert!(base.contains_key(&hkey("vidbig")) && base.contains_key(&hkey("vid3")));

    let r = e.observe().await.unwrap();
    assert_eq!((r.pushed, r.held), (0, 0));
    assert_eq!(e.server.pushed().len(), SEEDED);

    // A newer invalid version replaces the held one instead of piling up.
    e.data.put(FileKind::History, huge("vidbig", 2));
    let r = e.observe().await.unwrap();
    assert_eq!((r.pushed, r.held), (0, 1));
    let (state, _) = e.store.load().unwrap();
    assert_eq!(state.held.len(), 2);
    let big = state.held.iter().find(|c| c.key == hkey("vidbig")).unwrap();
    assert_eq!(big.doc, Some(huge("vidbig", 2)));

    // Once the server takes vid3, it is no longer shown as held.
    e.server.refuse.lock().unwrap().clear();
    e.data.put(FileKind::History, history("vid3", 50));
    let r = e.observe().await.unwrap();
    assert_eq!((r.pushed, r.held), (1, 0));
    let (state, _) = e.store.load().unwrap();
    let held: Vec<_> = state.held.iter().map(|c| c.key.clone()).collect();
    assert_eq!(held, [hkey("vidbig")]);
}

#[tokio::test]
async fn local_win_after_pull_drops_stale_pending() {
    let (_t, mut e) = synced().await;
    let theirs = history("vid1", 999);
    e.server.remote(&[from_other_device(
        hkey("vid1"),
        Some(theirs.clone()),
        t1() + 1,
    )]);
    e.clock = t2;
    let r = e.observe().await.unwrap();
    assert_eq!(r.pulled, 1);
    let (state, _) = e.store.load().unwrap();
    assert_eq!(state.pending[&hkey("vid1")].doc, Some(theirs));

    // FreeTube still open: the user edits the same video before pending is applied.
    let mine = history("vid1", 400);
    e.data.put(FileKind::History, mine.clone());
    e.clock = t3;
    let r = e.observe().await.unwrap();
    assert_eq!((r.pushed, r.pulled), (1, 0));
    let (state, _) = e.store.load().unwrap();
    assert!(!state.pending.contains_key(&hkey("vid1")));
    assert_eq!(e.server.latest(&hkey("vid1")).unwrap().doc, Some(mine));
}

#[tokio::test]
async fn local_loss_after_pull_takes_superseded() {
    let (_t, mut e) = synced().await;
    let theirs = from_other_device(hkey("vid1"), Some(history("vid1", 999)), t3() + 1);
    e.server.remote(std::slice::from_ref(&theirs));
    e.clock = t2;
    e.observe().await.unwrap();

    e.data.put(FileKind::History, history("vid1", 400));
    e.clock = t3;
    let r = e.observe().await.unwrap();
    assert_eq!((r.pushed, r.pulled), (1, 0));
    let (state, base) = e.store.load().unwrap();
    assert_eq!(state.pending[&hkey("vid1")], theirs);
    assert_eq!(e.server.latest(&hkey("vid1")).unwrap(), theirs);
    assert_eq!(base[&hkey("vid1")], history("vid1", 400));
}

#[tokio::test]
async fn first_sync_lets_the_server_win() {
    let (_t, e) = seeded();
    let newer = from_other_device(hkey("vid1"), Some(history("vid1", 777)), 5);
    let tomb = from_other_device(hkey("vid2"), None, 5);
    let added = from_other_device(hkey("vid9"), Some(history("vid9", 1)), 5);
    e.server
        .remote(&[newer.clone(), tomb.clone(), added.clone()]);
    {
        let mut info = e.server.info.lock().unwrap();
        info.max_pull_limit = 2;
        info.max_changes_per_push = 5;
    }

    let r = e.observe().await.unwrap();
    assert_eq!((r.pushed, r.pulled), (SEEDED, 3));
    let sizes: Vec<_> = e
        .server
        .pushes
        .lock()
        .unwrap()
        .iter()
        .map(Vec::len)
        .collect();
    assert_eq!(sizes, [5, 5, 3]);
    assert!(e.server.pushed().iter().all(|c| c.changed_at == 0));
    // 3 remote + 11 of ours accepted = 14 rows, 2 per page.
    let pulls = e.server.pulls.lock().unwrap().clone();
    let want: Vec<_> = (0..7).map(|p| (p * 2, 2)).collect();
    assert_eq!(pulls, want);

    let (state, base) = e.store.load().unwrap();
    assert_eq!(state.pending.len(), 3);
    assert_eq!(state.pending[&hkey("vid1")], newer);
    assert_eq!(state.pending[&hkey("vid2")], tomb);
    assert_eq!(state.pending[&hkey("vid9")], added);
    // Pending never enters the base before it is written to the files.
    assert_eq!(base[&hkey("vid1")], history("vid1", 10));
    assert!(base.contains_key(&hkey("vid2")) && !base.contains_key(&hkey("vid9")));
    assert_eq!(state.cursor, 14);
}

/// After a cycle at `t1` against E1, vid1 is edited and the next cycle runs at `t2`.
async fn edited_after_sync() -> (TempDir, TestEngine) {
    let (t, mut e) = synced().await;
    e.data.put(FileKind::History, history("vid1", 300));
    e.clock = t2;
    (t, e)
}

fn assert_union(changes: &[Change]) {
    assert_eq!(changes.len(), SEEDED);
    for c in changes {
        let want = if c.key == hkey("vid1") { t2() } else { 0 };
        assert_eq!(c.changed_at, want, "{:?}", c.key);
    }
}

#[tokio::test]
async fn epoch_change_resets_cursor_and_redoes_union() {
    let (_t, mut e) = edited_after_sync().await;
    e.server = StoreServer::new(E2);
    let r = e.observe().await.unwrap();
    assert_eq!(r.pushed, SEEDED);
    assert_union(&e.server.pushed());
    assert_eq!(*e.server.pulls.lock().unwrap(), [(0, MAX_PULL_LIMIT)]);
    let (state, _) = e.store.load().unwrap();
    assert_eq!(state.epoch, Some(E2));
    assert_eq!(state.cursor, SEEDED as i64);
    assert!(state.first_sync_done && state.pending.is_empty());
}

#[tokio::test]
async fn cursor_ahead_resets_and_redoes_union() {
    let (_t, mut e) = edited_after_sync().await;
    // Same epoch but the server lost our changes: its counter is behind our cursor.
    e.server = StoreServer::new(E1);
    e.observe().await.unwrap();
    let pulls = e.server.pulls.lock().unwrap().clone();
    assert_eq!(
        pulls,
        [(SEEDED as i64, MAX_PULL_LIMIT), (0, MAX_PULL_LIMIT)]
    );
    let pushed = e.server.pushed();
    assert_eq!(pushed[0].key, hkey("vid1"));
    assert_union(&pushed[1..]);
    assert!(
        pushed[1..].contains(&pushed[0]),
        "the redo replays the queued edit"
    );
    let (state, base) = e.store.load().unwrap();
    assert!(state.first_sync_done);
    assert!(state.pending.is_empty() && state.outbox.is_empty());
    // vid1 from the aborted attempt (replayed, not rewritten) + 12 from the redo.
    assert_eq!(state.cursor, SEEDED as i64);
    assert_eq!(base[&hkey("vid1")], history("vid1", 300));
}

#[tokio::test]
async fn repeated_cursor_ahead_is_an_error() {
    let (_t, e) = edited_after_sync().await;
    e.server.cursor_ahead.store(true, Ordering::SeqCst);
    let err = e.observe().await.unwrap_err();
    assert!(matches!(err, EngineError::Sync(SyncError::CursorAhead)));
    assert_eq!(e.server.pulls.lock().unwrap().len(), 3);
    let (state, _) = e.store.load().unwrap();
    assert_eq!(state.outbox.len(), 1, "the edit is still queued");
    assert_eq!(state.epoch, Some(E1));
}
