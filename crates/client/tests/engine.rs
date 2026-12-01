mod common;

use std::{
    cell::Cell,
    collections::{BTreeMap, VecDeque},
    fs,
    path::PathBuf,
    sync::atomic::Ordering,
};

use common::{MemDataDir, StoreServer};
use ftsync_client::{
    datadir::{DataDir, DataDirError, FsDataDir},
    engine::{Engine, EngineError, extract_all},
    probe::FreeTubeProbe,
    server::SyncError,
    state::{State, Store},
};
use ftsync_core::{
    api::MAX_PULL_LIMIT,
    merge::Change,
    model::{Collection, EntryKey, FileKind},
    nedb::Datafile,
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
    assert_eq!(e.store.last_sync(), Some(t1()));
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
    state.allow_deletions.clone_from(&state.blocked);
    e.store.save(&state, &base).unwrap();
    let r = e.observe().await.unwrap();
    assert_eq!((r.pushed, r.blocked.len()), (6, 0));
    assert!(pushed_since(&e, SEEDED).iter().all(|c| c.doc.is_none()));
    let (state, base) = e.store.load().unwrap();
    assert!(state.allow_deletions.is_empty() && state.blocked.is_empty());
    assert_eq!(base.len(), SEEDED - 6);
    let gone = EntryKey {
        collection: Collection::Playlists,
        parent: None,
        id: "pl-music".into(),
    };
    assert_eq!(e.server.latest(&gone).unwrap().doc, None);
}

#[tokio::test]
async fn confirming_some_collections_still_guards_the_others() {
    let (_t, e) = synced().await;
    e.data.clear(FileKind::Playlists);
    e.observe().await.unwrap();
    app_confirm(&e);
    // Before the next sync, the profiles go too: they were not confirmed.
    e.data.clear(FileKind::Profiles);
    let r = e.observe().await.unwrap();
    assert_eq!(r.blocked, [Collection::Profiles, Collection::Subscriptions]);
    let sent = pushed_since(&e, SEEDED);
    assert_eq!(sent.len(), 6, "the playlists' deletions only");
    assert!(sent.iter().all(|c| c.key.collection < Collection::Profiles));
    let state = e.store.load().unwrap().0;
    assert!(state.allow_deletions.is_empty(), "used once");
}

#[tokio::test]
async fn restore_brings_the_servers_copy_back() {
    let (_t, mut e) = synced().await;
    e.data.clear(FileKind::Playlists);
    e.observe().await.unwrap();
    // Offline, an edit to keep.
    e.data.put(FileKind::History, history("vid1", 300));
    e.server.down.store(true, Ordering::SeqCst);
    e.clock = t2;
    assert!(e.observe().await.is_err());

    let restored = ftsync_client::app::restore(&e.store).unwrap();
    assert_eq!(restored, [Collection::Playlists, Collection::PlaylistItems]);
    let (state, base) = e.store.load().unwrap();
    assert!(base.is_empty() && state.blocked.is_empty() && !state.first_sync_done);
    assert_eq!(
        (state.cursor, state.outbox.len()),
        (0, 1),
        "the outbox is kept"
    );
    assert!(ftsync_client::app::restore(&e.store).unwrap().is_empty());

    e.server.down.store(false, Ordering::SeqCst);
    e.clock = t3;
    let r = e.apply(&closed()).await.unwrap();
    assert!(r.applied && r.blocked.is_empty(), "{r:?}");
    let files = e.data.files.lock().unwrap().clone();
    let playlists = &files[&FileKind::Playlists].docs;
    assert!(playlists.contains_key("pl-music") && playlists.contains_key("pl-later"));
    assert_eq!(
        e.server.latest(&hkey("vid1")).unwrap().doc,
        Some(history("vid1", 300)),
        "the queued edit kept its time and won"
    );
    assert!(
        e.server.pushed().iter().all(|c| c.doc.is_some()),
        "no deletion sent"
    );
}

fn app_confirm(e: &TestEngine) {
    let blocked = ftsync_client::app::confirm_deletions(&e.store).unwrap();
    assert_eq!(blocked, [Collection::Playlists, Collection::PlaylistItems]);
}

fn favorites(videos: &[&str]) -> Value {
    let mut fav = playlist("favorites", "Favorites", videos);
    fav["protected"] = json!(true);
    fav
}

fn kids() -> Value {
    let mut kids = profile();
    kids["_id"] = json!("kids");
    kids["name"] = json!("Kids");
    kids
}

#[tokio::test]
async fn reinstall_keeping_only_the_recreated_entries_is_blocked() {
    let (_t, e) = seeded();
    e.data.put(FileKind::Playlists, favorites(&["vid1"]));
    e.data.put(FileKind::Profiles, kids());
    e.observe().await.unwrap();
    let before = e.server.pushed().len();

    // A fresh FreeTube: an empty favorites playlist and an `allChannels` without subscriptions.
    e.data.clear(FileKind::Playlists);
    e.data.clear(FileKind::Profiles);
    e.data.put(FileKind::Playlists, favorites(&[]));
    let mut all = profile();
    all["subscriptions"] = json!([]);
    e.data.put(FileKind::Profiles, all);
    let r = e.observe().await.unwrap();
    let held = [
        Collection::Playlists,
        Collection::PlaylistItems,
        Collection::Profiles,
        Collection::Subscriptions,
    ];
    assert_eq!(r.blocked, held);
    assert_eq!(pushed_since(&e, before), [], "nothing pushed");
    assert_eq!(e.store.load().unwrap().0.blocked, held);
}

#[tokio::test]
async fn a_parent_is_held_with_its_mass_deleted_children() {
    let (_t, e) = synced().await;
    // One playlist of two gone, but every item gone: the items are flagged, so is the playlist.
    e.data.clear(FileKind::Playlists);
    e.data
        .put(FileKind::Playlists, playlist("pl-later", "Plus tard", &[]));
    let r = e.observe().await.unwrap();
    assert_eq!(
        r.blocked,
        [Collection::Playlists, Collection::PlaylistItems]
    );
    assert_eq!(
        pushed_since(&e, SEEDED),
        [],
        "the playlist's tombstone is held"
    );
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

/// FreeTube starts at the `at`-th check (1-based) and keeps running.
struct StartsAt {
    at: usize,
    checks: Cell<usize>,
}

impl FreeTubeProbe for StartsAt {
    fn running(&self) -> bool {
        self.checks.set(self.checks.get() + 1);
        self.checks.get() >= self.at
    }
}

fn starts_at(at: usize) -> StartsAt {
    StartsAt {
        at,
        checks: Cell::new(0),
    }
}

fn closed() -> StartsAt {
    starts_at(usize::MAX)
}

fn history_doc(e: &TestEngine, id: &str) -> Option<Value> {
    history_doc_in(&e.data, id)
}

fn history_doc_in(data: &MemDataDir, id: &str) -> Option<Value> {
    data.files.lock().unwrap()[&FileKind::History]
        .docs
        .get(id)
        .cloned()
}

fn pkey(collection: Collection, parent: Option<&str>, id: &str) -> EntryKey {
    EntryKey {
        collection,
        parent: parent.map(str::to_owned),
        id: id.into(),
    }
}

#[tokio::test]
async fn pending_is_written_and_cleared() {
    let (_t, mut e) = synced().await;
    e.server.remote(&[
        from_other_device(hkey("vid1"), Some(history("vid1", 999)), t2()),
        from_other_device(hkey("vid2"), None, t2()),
        from_other_device(hkey("vid9"), Some(history("vid9", 5)), t2()),
    ]);
    e.clock = t2;
    let probe = closed();
    let r = e.apply(&probe).await.unwrap();
    assert_eq!((r.pushed, r.pulled, r.applied), (0, 3, true));
    assert_eq!(
        probe.checks.get(),
        3,
        "before, just before and just after writing"
    );
    assert_eq!(history_doc(&e, "h-vid1"), Some(history("vid1", 999)));
    assert_eq!(history_doc(&e, "h-vid2"), None);
    assert_eq!(history_doc(&e, "h-vid9"), Some(history("vid9", 5)));
    let files = e.data.files.lock().unwrap().clone();
    assert_eq!(files[&FileKind::Settings].docs["useProxy"]["value"], true);
    let (state, base) = e.store.load().unwrap();
    assert!(state.pending.is_empty());
    assert_eq!(base, extract_all(&files));
    assert_eq!(state.cursor, SEEDED as i64 + 3);

    // Written files are no local edit, and nothing is left to write.
    let probe = closed();
    let r = e.apply(&probe).await.unwrap();
    assert_eq!((r.pushed, r.pulled, r.applied), (0, 0, false));
    assert_eq!(probe.checks.get(), 1);
    assert_eq!(e.server.pushed().len(), SEEDED);
}

#[tokio::test]
async fn freetube_started_during_write_keeps_pending() {
    // Started just before the write (nothing written) or during it (written, not committed).
    for (at, written) in [(2, false), (3, true)] {
        let (_t, mut e) = synced().await;
        let theirs = history("vid1", 999);
        e.server
            .remote(&[from_other_device(hkey("vid1"), Some(theirs.clone()), t2())]);
        e.clock = t2;
        let r = e.apply(&starts_at(at)).await.unwrap();
        assert_eq!((r.pulled, r.applied), (1, false));
        let (state, base) = e.store.load().unwrap();
        assert_eq!(state.pending[&hkey("vid1")].doc, Some(theirs.clone()));
        assert_eq!(base[&hkey("vid1")], history("vid1", 10));
        let on_disk = history_doc(&e, "h-vid1").unwrap();
        assert_eq!(on_disk == theirs, written, "FreeTube started at check {at}");
    }
}

#[tokio::test]
async fn refuses_while_running() {
    let (_t, e) = synced().await;
    e.server.remote(&[from_other_device(
        hkey("vid1"),
        Some(history("vid1", 999)),
        t2(),
    )]);
    e.data.put(FileKind::History, history("vid2", 300));
    let state = state_bytes(&e);
    let files = e.data.files.lock().unwrap().clone();
    let probe = starts_at(1);
    let err = e.apply(&probe).await.unwrap_err();
    assert!(matches!(err, EngineError::FreeTubeRunning));
    assert_eq!(probe.checks.get(), 1);
    assert_eq!(state_bytes(&e), state);
    assert_eq!(*e.data.files.lock().unwrap(), files);
    assert_eq!(e.server.pulls.lock().unwrap().len(), 1, "no sync either");
    assert_eq!(e.server.pushed().len(), SEEDED);
}

#[tokio::test]
async fn protected_playlist_survives_a_tombstone() {
    let (_t, e) = seeded();
    let mut fav = playlist("pl-fav", "Favoris", &["vid1", "vid2"]);
    fav["protected"] = json!(true);
    e.data.put(FileKind::Playlists, fav);
    e.observe().await.unwrap();
    let gone = |key| from_other_device(key, None, t2());
    e.server.remote(&[
        gone(pkey(Collection::Playlists, None, "pl-fav")),
        gone(pkey(
            Collection::PlaylistItems,
            Some("pl-fav"),
            "pl-fav-vid1",
        )),
        gone(pkey(Collection::Playlists, None, "pl-music")),
    ]);

    let r = e.apply(&closed()).await.unwrap();
    assert_eq!((r.pulled, r.applied), (3, true));
    let docs = e.data.files.lock().unwrap()[&FileKind::Playlists]
        .docs
        .clone();
    let videos: Vec<_> = docs["pl-fav"]["videos"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["videoId"].clone())
        .collect();
    assert_eq!(videos, [json!("vid2")], "its items still follow the others");
    assert!(!docs.contains_key("pl-music") && docs.contains_key("pl-later"));
    let (state, _) = e.store.load().unwrap();
    assert!(
        state.pending.is_empty(),
        "the tombstone is dropped, not retried"
    );
    let r = e.observe().await.unwrap();
    assert_eq!((r.pushed, r.pulled), (0, 0));

    // A tombstone that is only dropped is still saved as gone.
    e.server.remote(&[from_other_device(
        pkey(Collection::Playlists, None, "pl-fav"),
        None,
        t3(),
    )]);
    e.apply(&closed()).await.unwrap();
    assert!(e.store.load().unwrap().0.pending.is_empty());
    assert!(
        e.data.files.lock().unwrap()[&FileKind::Playlists]
            .docs
            .contains_key("pl-fav")
    );
}

#[tokio::test]
async fn pull_failure_midway_persists_nothing_it_pulled() {
    let (_t, mut e) = synced().await;
    let earlier = from_other_device(hkey("vid1"), Some(history("vid1", 999)), t2());
    e.server.remote(std::slice::from_ref(&earlier));
    e.observe().await.unwrap();
    let (before, base_before) = e.store.load().unwrap();
    let files = e.data.files.lock().unwrap().clone();

    e.server.remote(&[
        from_other_device(hkey("vid2"), None, t2()),
        from_other_device(hkey("vid9"), Some(history("vid9", 5)), t2()),
    ]);
    e.server.info.lock().unwrap().max_pull_limit = 1;
    *e.server.pages_left.lock().unwrap() = Some(1);
    e.data.put(FileKind::History, history("vid3", 300));
    e.clock = t2;
    let err = e.apply(&closed()).await.unwrap_err();
    assert!(matches!(err, EngineError::Sync(SyncError::Unreachable(_))));

    // Nothing of the failed pull is on disk: the detection checkpoint (the edit queued, the
    // base at the files read), then the write of what was already pending.
    let (after, base) = e.store.load().unwrap();
    assert_eq!(
        after,
        State {
            outbox: after.outbox.clone(),
            pending: Default::default(),
            ..before
        }
    );
    let queued: Vec<_> = after
        .outbox
        .values()
        .map(|c| (c.key.clone(), c.doc.clone(), c.changed_at, c.device_id))
        .collect();
    assert_eq!(
        queued,
        [(
            hkey("vid3"),
            Some(history("vid3", 300)),
            t2(),
            before.device_id
        )]
    );
    let mut want = base_before;
    want.insert(hkey("vid3"), history("vid3", 300));
    want.insert(hkey("vid1"), history("vid1", 999));
    assert_eq!(base, want);
    let mut edited = files;
    let docs = &mut edited.get_mut(&FileKind::History).unwrap().docs;
    docs.insert("h-vid3".into(), history("vid3", 300));
    docs.insert("h-vid1".into(), history("vid1", 999));
    edited.entry(FileKind::SearchHistory).or_default(); // the rebuild writes every file
    assert_eq!(
        *e.data.files.lock().unwrap(),
        edited,
        "only the earlier pending is written"
    );
}

#[tokio::test]
async fn server_down_still_writes_what_was_pending() {
    let (_t, e) = synced().await;
    let theirs = from_other_device(hkey("vid1"), Some(history("vid1", 999)), t2());
    e.server.remote(std::slice::from_ref(&theirs));
    e.observe().await.unwrap();

    e.server.down.store(true, Ordering::SeqCst);
    let err = e.apply(&closed()).await.unwrap_err();
    assert!(matches!(err, EngineError::Sync(SyncError::Unreachable(_))));
    assert_eq!(history_doc(&e, "h-vid1"), Some(history("vid1", 999)));
    let (state, base) = e.store.load().unwrap();
    assert!(state.pending.is_empty());
    assert_eq!(base[&hkey("vid1")], history("vid1", 999));

    // Other failures still write nothing.
    e.server.down.store(false, Ordering::SeqCst);
    e.server.remote(&[from_other_device(
        hkey("vid2"),
        Some(history("vid2", 999)),
        t3(),
    )]);
    e.observe().await.unwrap();
    e.data.corrupt.store(true, Ordering::SeqCst);
    assert!(matches!(
        e.apply(&closed()).await,
        Err(EngineError::Data(_))
    ));
    assert_eq!(e.store.load().unwrap().0.pending.len(), 1);
}

#[tokio::test]
async fn aborted_apply_where_freetube_kept_new_files_does_not_repush() {
    let (_t, mut e) = synced().await;
    let theirs = from_other_device(hkey("vid1"), Some(history("vid1", 999)), t2());
    e.server.remote(std::slice::from_ref(&theirs));
    e.clock = t2;
    assert!(!e.apply(&starts_at(3)).await.unwrap().applied);

    // FreeTube loaded the new files and keeps them; the user also watches vid2.
    e.data.put(FileKind::History, history("vid2", 300));
    e.clock = t3;
    let r = e.observe().await.unwrap();
    assert_eq!(r.pushed, 1);
    let sent: Vec<_> = pushed_since(&e, SEEDED)
        .into_iter()
        .map(|c| c.key)
        .collect();
    assert_eq!(sent, [hkey("vid2")]);
    // While FreeTube runs, the written value is left out: not pushed, not absorbed.
    let (state, base) = e.store.load().unwrap();
    assert_eq!(state.pending.keys().collect::<Vec<_>>(), [&hkey("vid1")]);
    assert_eq!(base[&hkey("vid1")], history("vid1", 10));

    // Closed, it is absorbed.
    e.clock = t4;
    let r = e.apply(&closed()).await.unwrap();
    assert_eq!((r.pushed, r.applied), (0, false));
    assert_eq!(e.server.latest(&hkey("vid1")).unwrap(), theirs);
    let (state, base) = e.store.load().unwrap();
    assert!(state.pending.is_empty());
    assert_eq!(base[&hkey("vid1")], history("vid1", 999));
}

#[tokio::test]
async fn aborted_apply_absorbs_a_doc_that_took_the_local_id() {
    let (_t, mut e) = synced().await;
    let mut doc = history("vid1", 999);
    doc["_id"] = json!("their-vid1");
    let theirs = from_other_device(hkey("vid1"), Some(doc), t2());
    e.server.remote(std::slice::from_ref(&theirs));
    e.clock = t2;
    assert!(!e.apply(&starts_at(3)).await.unwrap().applied);
    // The rebuilt file kept our `_id` for vid1.
    assert_eq!(history_doc(&e, "h-vid1"), Some(history("vid1", 999)));

    e.clock = t3;
    let r = e.apply(&closed()).await.unwrap();
    assert_eq!((r.pushed, r.applied), (0, false));
    assert_eq!(e.server.latest(&hkey("vid1")).unwrap(), theirs);
    let (state, base) = e.store.load().unwrap();
    assert!(state.pending.is_empty());
    assert_eq!(base[&hkey("vid1")], history("vid1", 999));
}

#[tokio::test]
async fn freetube_compacting_its_old_copy_back_pushes_nothing() {
    let (_t, mut e) = synced().await;
    let theirs = from_other_device(hkey("vid1"), Some(history("vid1", 999)), t2());
    e.server.remote(std::slice::from_ref(&theirs));
    e.clock = t2;
    // FreeTube started right after the write, having loaded the old files.
    assert!(!e.apply(&starts_at(3)).await.unwrap().applied);
    assert_eq!(history_doc(&e, "h-vid1"), Some(history("vid1", 999)));

    // Running, the new file is seen: nothing pushed, the pending change kept.
    e.clock = t3;
    let r = e.observe().await.unwrap();
    assert_eq!((r.pushed, r.pulled), (0, 0));
    assert_eq!(e.server.pushed().len(), SEEDED);
    assert_eq!(e.store.load().unwrap().0.pending.len(), 1);

    // FreeTube compacts its old copy back over the write, then closes: nothing pushed, the
    // pending change written again.
    e.data.put(FileKind::History, history("vid1", 10));
    e.clock = t4;
    let r = e.apply(&closed()).await.unwrap();
    assert_eq!((r.pushed, r.applied), (0, true));
    assert_eq!(e.server.pushed().len(), SEEDED);
    assert_eq!(e.server.latest(&hkey("vid1")).unwrap(), theirs);
    assert_eq!(history_doc(&e, "h-vid1"), Some(history("vid1", 999)));
    assert!(e.store.load().unwrap().0.pending.is_empty());
}

#[tokio::test]
async fn blocked_collection_file_is_not_rewritten_by_apply() {
    let (_t, mut e) = synced().await;
    e.data.clear(FileKind::Playlists);
    let blocked = vec![Collection::Playlists, Collection::PlaylistItems];
    let mut meta = playlist("pl-music", "Renommée", &[]);
    meta.as_object_mut().unwrap().remove("videos");
    let pl = pkey(Collection::Playlists, None, "pl-music");
    e.server.remote(&[
        from_other_device(pl.clone(), Some(meta), t2()),
        from_other_device(hkey("vid1"), Some(history("vid1", 999)), t2()),
    ]);
    e.clock = t2;

    let r = e.apply(&closed()).await.unwrap();
    assert_eq!((r.pulled, r.applied, &r.blocked), (2, true, &blocked));
    assert_eq!(history_doc(&e, "h-vid1"), Some(history("vid1", 999)));
    assert!(
        !e.data
            .files
            .lock()
            .unwrap()
            .contains_key(&FileKind::Playlists),
        "playlists.db is not written"
    );
    let (state, base) = e.store.load().unwrap();
    assert_eq!(state.pending.keys().collect::<Vec<_>>(), [&pl]);
    assert_eq!(state.blocked, blocked);
    assert_eq!(base.len(), SEEDED, "the blocked deletions stay in the base");
    assert_eq!(base[&hkey("vid1")], history("vid1", 999));

    // Still blocked, still waiting: only confirming or restoring the playlists clears it.
    let r = e.apply(&closed()).await.unwrap();
    assert_eq!((r.pushed, r.applied, &r.blocked), (0, false, &blocked));
    assert!(
        !e.data
            .files
            .lock()
            .unwrap()
            .contains_key(&FileKind::Playlists)
    );
    assert_eq!(e.store.load().unwrap().0.pending.len(), 1);
}

#[tokio::test]
async fn reverting_to_the_pending_value_replaces_the_queued_edit() {
    let (_t, mut e) = synced().await;
    let theme = pkey(Collection::Settings, None, "baseTheme");
    let value = |v: &str| json!({"_id": "baseTheme", "value": v});
    e.server.remote(&[from_other_device(
        theme.clone(),
        Some(value("light")),
        t1() + 1,
    )]);
    e.observe().await.unwrap();

    // Offline, the user picks another theme, then goes back to the one received.
    e.data.put(FileKind::Settings, value("system"));
    e.server.down.store(true, Ordering::SeqCst);
    e.clock = t2;
    assert!(e.observe().await.is_err());
    e.data.put(FileKind::Settings, value("light"));
    e.server.down.store(false, Ordering::SeqCst);
    e.clock = t3;
    e.observe().await.unwrap();

    let latest = e.server.latest(&theme).unwrap();
    assert_eq!(
        (latest.doc, latest.changed_at),
        (Some(value("light")), t3())
    );
    let (state, _) = e.store.load().unwrap();
    assert!(state.pending.is_empty() && state.outbox.is_empty());
}

#[tokio::test]
async fn edit_made_during_observe_is_not_overwritten() {
    let (_t, mut e) = synced().await;
    e.server.remote(&[from_other_device(
        hkey("vid1"),
        Some(history("vid1", 999)),
        t2(),
    )]);
    e.clock = t2;
    // FreeTube starts, records vid2 and quits while observe talks to the server.
    *e.data.before_read.lock().unwrap() =
        VecDeque::from([None, Some((FileKind::History, history("vid2", 300)))]);
    let r = e.apply(&closed()).await.unwrap();
    assert_eq!((r.pulled, r.applied), (1, false));
    assert_eq!(
        history_doc(&e, "h-vid1"),
        Some(history("vid1", 10)),
        "nothing written"
    );
    assert_eq!(history_doc(&e, "h-vid2"), Some(history("vid2", 300)));
    let (state, base) = e.store.load().unwrap();
    assert!(state.pending.contains_key(&hkey("vid1")));
    assert_eq!(base[&hkey("vid2")], history("vid2", 10));

    e.clock = t3;
    let r = e.apply(&closed()).await.unwrap();
    assert_eq!((r.pushed, r.applied), (1, true));
    let sent: Vec<_> = pushed_since(&e, SEEDED)
        .into_iter()
        .map(|c| (c.key, c.changed_at))
        .collect();
    assert_eq!(sent, [(hkey("vid2"), t3())]);
    assert_eq!(history_doc(&e, "h-vid1"), Some(history("vid1", 999)));
    assert_eq!(history_doc(&e, "h-vid2"), Some(history("vid2", 300)));
}

type FsEngine<'a> = Engine<FsDataDir, &'a StoreServer>;

fn fs_device<'a>(t: &TempDir, name: &str, server: &'a StoreServer) -> FsEngine<'a> {
    let root = t.path().join(name);
    fs::create_dir_all(root.join("data")).unwrap();
    Engine {
        data: FsDataDir {
            dir: root.join("data"),
            backup_dir: root.join("backups"),
        },
        server,
        store: Store {
            dir: root.join("state"),
        },
        clock: t1,
    }
}

#[tokio::test]
async fn two_devices_converge_through_apply() {
    let t = tempfile::tempdir().unwrap();
    let server = StoreServer::new(E1);
    let mut a = fs_device(&t, "a", &server);
    let mut b = fs_device(&t, "b", &server);
    let mem = MemDataDir::default();
    seed(&mem);
    a.data.write_all(&mem.read_all().unwrap()).unwrap();

    assert!(
        !a.apply(&closed()).await.unwrap().applied,
        "nothing to receive"
    );
    let r = b.apply(&closed()).await.unwrap();
    assert_eq!((r.pulled, r.applied), (SEEDED, true));

    // B's user watches vid1, then closes FreeTube.
    let mut files = b.data.read_all().unwrap();
    let h = &mut files.get_mut(&FileKind::History).unwrap().docs;
    assert_eq!(h["h-vid1"], history("vid1", 10));
    h.insert("h-vid1".into(), history("vid1", 300));
    b.data.write_all(&files).unwrap();
    b.clock = t2;
    let r = b.apply(&closed()).await.unwrap();
    assert_eq!((r.pushed, r.applied), (1, false));
    a.clock = t2;
    let r = a.apply(&closed()).await.unwrap();
    assert_eq!((r.pulled, r.applied), (1, true));

    let entries = |e: &FsEngine| extract_all(&e.data.read_all().unwrap());
    assert_eq!(entries(&a), entries(&b));
    assert_eq!(entries(&a)[&hkey("vid1")], history("vid1", 300));
    let local = |e: &FsEngine| {
        e.data.read_all().unwrap()[&FileKind::Settings]
            .docs
            .contains_key("useProxy")
    };
    assert!(local(&a) && !local(&b), "device-local settings stay put");
    for e in [&a, &b] {
        let r = e.apply(&closed()).await.unwrap();
        assert_eq!((r.pushed, r.pulled, r.applied), (0, 0, false));
    }
}

/// An old mtime on the state file, so a rewrite shows whatever the clock's resolution.
fn age_state_file(e: &TestEngine) -> std::time::SystemTime {
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
    let f = fs::File::options()
        .write(true)
        .open(e.store.dir.join("state.json"))
        .unwrap();
    f.set_modified(old).unwrap();
    old
}

fn state_mtime(e: &TestEngine) -> std::time::SystemTime {
    fs::metadata(e.store.dir.join("state.json"))
        .unwrap()
        .modified()
        .unwrap()
}

#[tokio::test]
async fn an_idle_poll_does_not_rewrite_the_state() {
    let (_t, mut e) = synced().await;
    let old = age_state_file(&e);
    e.clock = t2;
    e.observe().await.unwrap();
    assert_eq!(state_mtime(&e), old, "observe");
    assert_eq!(e.store.last_sync(), Some(t2()));
    e.apply(&closed()).await.unwrap();
    assert_eq!(state_mtime(&e), old, "apply");

    // A pulled change moves the cursor: saved once, after the pull.
    e.server.remote(&[from_other_device(
        hkey("vid1"),
        Some(history("vid1", 999)),
        t2(),
    )]);
    e.observe().await.unwrap();
    assert_ne!(state_mtime(&e), old);
    assert_eq!(e.store.load().unwrap().0.cursor, SEEDED as i64 + 1);

    // A local edit is checkpointed before the network, even if the server is down.
    let old = age_state_file(&e);
    e.server.down.store(true, Ordering::SeqCst);
    e.data.put(FileKind::History, history("vid2", 300));
    assert!(e.observe().await.is_err());
    assert_ne!(state_mtime(&e), old);
}

#[tokio::test]
async fn a_refused_push_keeps_the_outbox_and_still_pulls() {
    let (_t, mut e) = synced().await;
    *e.server.reject_push.lock().unwrap() = Some(413);
    e.server.remote(&[from_other_device(
        hkey("vid9"),
        Some(history("vid9", 5)),
        t2(),
    )]);
    e.data.put(FileKind::History, history("vid1", 300));
    e.clock = t2;
    let r = e.observe().await.unwrap();
    assert_eq!((r.pushed, r.pulled, r.refused), (0, 1, Some(413)));
    let (state, _) = e.store.load().unwrap();
    assert_eq!(state.push_refused, Some(413));
    assert_eq!(state.outbox.keys().collect::<Vec<_>>(), [&hkey("vid1")]);
    assert_eq!(state.cursor, SEEDED as i64 + 1);

    *e.server.reject_push.lock().unwrap() = None;
    e.clock = t3;
    let r = e.observe().await.unwrap();
    assert_eq!((r.pushed, r.refused), (1, None));
    assert_eq!(e.server.latest(&hkey("vid1")).unwrap().changed_at, t2());
    let (state, _) = e.store.load().unwrap();
    assert!(state.push_refused.is_none() && state.outbox.is_empty());
}

#[tokio::test]
async fn a_refused_push_requeues_the_later_batches_too() {
    let (_t, e) = synced().await;
    e.server.info.lock().unwrap().max_changes_per_push = 1;
    *e.server.reject_push.lock().unwrap() = Some(507);
    for v in ["vid1", "vid2", "vid3"] {
        e.data.put(FileKind::History, history(v, 300));
    }
    assert_eq!(e.observe().await.unwrap().refused, Some(507));
    assert_eq!(e.store.load().unwrap().0.outbox.len(), 3);
}

/// An apply that FreeTube aborted after the write of vid1 = 999 (base 10); FreeTube keeps the
/// new file and keeps running while another device changes vid1 again.
async fn aborted_then_changed_remotely(again: Option<Value>) -> (TempDir, TestEngine) {
    let (t, mut e) = synced().await;
    e.server.remote(&[from_other_device(
        hkey("vid1"),
        Some(history("vid1", 999)),
        t2(),
    )]);
    e.clock = t2;
    assert!(!e.apply(&starts_at(3)).await.unwrap().applied);
    assert_eq!(history_doc(&e, "h-vid1"), Some(history("vid1", 999)));
    e.server
        .remote(&[from_other_device(hkey("vid1"), again, t3())]);
    e.clock = t3;
    let r = e.observe().await.unwrap();
    assert_eq!(
        (r.pushed, r.pulled),
        (0, 1),
        "the written value is not an edit"
    );
    assert_eq!(e.server.pushed().len(), SEEDED);
    (t, e)
}

#[tokio::test]
async fn a_newer_remote_change_after_an_aborted_apply_is_not_overwritten() {
    let (_t, mut e) = aborted_then_changed_remotely(Some(history("vid1", 1200))).await;
    e.observe().await.unwrap();
    assert_eq!(e.server.pushed().len(), SEEDED, "still not pushed");

    e.clock = t4;
    let r = e.apply(&closed()).await.unwrap();
    assert_eq!((r.pushed, r.applied), (0, true));
    assert_eq!(history_doc(&e, "h-vid1"), Some(history("vid1", 1200)));
    assert_eq!(e.server.latest(&hkey("vid1")).unwrap().changed_at, t3());
    let (state, _) = e.store.load().unwrap();
    assert!(state.pending.is_empty() && state.written.is_empty());
}

#[tokio::test]
async fn a_remote_deletion_after_an_aborted_apply_is_not_undone() {
    let (_t, mut e) = aborted_then_changed_remotely(None).await;
    e.clock = t4;
    let r = e.apply(&closed()).await.unwrap();
    assert_eq!((r.pushed, r.applied), (0, true));
    assert_eq!(history_doc(&e, "h-vid1"), None);
    assert_eq!(
        e.server.latest(&hkey("vid1")).unwrap().doc,
        None,
        "not resurrected"
    );
    assert!(e.server.pushed().len() == SEEDED);
}

#[tokio::test]
async fn an_edit_of_a_written_value_is_still_pushed() {
    let (_t, mut e) = aborted_then_changed_remotely(Some(history("vid1", 1200))).await;
    // The user watches on: a real edit over the written value.
    e.data.put(FileKind::History, history("vid1", 1500));
    e.clock = t4;
    let r = e.observe().await.unwrap();
    assert_eq!(r.pushed, 1);
    assert_eq!(
        e.server.latest(&hkey("vid1")).unwrap().doc,
        Some(history("vid1", 1500))
    );
}

#[tokio::test]
async fn an_unrecordable_sync_time_does_not_fail_the_sync() {
    let (_t, mut e) = synced().await;
    fs::remove_file(e.store.dir.join("last_sync")).unwrap();
    fs::create_dir(e.store.dir.join("last_sync")).unwrap();
    e.data.put(FileKind::History, history("vid1", 300));
    e.clock = t2;
    assert_eq!(e.observe().await.unwrap().pushed, 1);
    assert!(e.apply(&closed()).await.is_ok());
    assert_eq!(e.store.last_sync(), None);
}

/// Writes the files, then the process dies before the state is saved: a directory where
/// `Store::save` puts its temporary file makes that save fail, as a crash would skip it.
struct DiesAfterWrite {
    inner: MemDataDir,
    blocker: PathBuf,
}

impl DataDir for DiesAfterWrite {
    fn read_all(&self) -> Result<BTreeMap<FileKind, Datafile>, DataDirError> {
        self.inner.read_all()
    }

    fn write_all(&self, files: &BTreeMap<FileKind, Datafile>) -> Result<(), DataDirError> {
        self.inner.write_all(files)?;
        fs::create_dir(&self.blocker).unwrap();
        Ok(())
    }
}

#[tokio::test]
async fn crash_after_write_does_not_restamp_the_written_values() {
    let (_t, e) = synced().await;
    e.server.remote(&[from_other_device(
        hkey("vid1"),
        Some(history("vid1", 999)),
        t2(),
    )]);
    let Engine {
        data,
        server,
        store,
        ..
    } = e;
    let blocker = store.dir.join("state.json.tmp");
    let e = Engine {
        data: DiesAfterWrite {
            inner: data,
            blocker: blocker.clone(),
        },
        server,
        store,
        clock: t2,
    };
    assert!(matches!(
        e.apply(&closed()).await,
        Err(EngineError::State(_))
    ));
    assert_eq!(
        history_doc_in(&e.data.inner, "h-vid1"),
        Some(history("vid1", 999))
    );

    // Restarted, with FreeTube running on the files just written.
    fs::remove_dir(&blocker).unwrap();
    let e = Engine { clock: t3, ..e };
    let r = e.observe().await.unwrap();
    assert_eq!(r.pushed, 0, "the written value is not an edit");
    assert_eq!(e.server.pushed().len(), SEEDED);
    assert!(e.store.load().unwrap().0.outbox.is_empty());
}

#[tokio::test]
async fn real_edit_drops_the_written_mark() {
    let (_t, mut e) = synced().await;
    e.server.remote(&[from_other_device(
        hkey("vid1"),
        Some(history("vid1", 999)),
        t2(),
    )]);
    e.clock = t2;
    assert!(!e.apply(&starts_at(3)).await.unwrap().applied);

    // FreeTube kept the written value; the user watches on, then goes back to it.
    e.data.put(FileKind::History, history("vid1", 1500));
    e.clock = t3;
    assert_eq!(e.observe().await.unwrap().pushed, 1);
    e.data.put(FileKind::History, history("vid1", 999));
    e.clock = t4;
    assert_eq!(
        e.observe().await.unwrap().pushed,
        1,
        "a return to it is an edit"
    );
    let latest = e.server.latest(&hkey("vid1")).unwrap();
    assert_eq!(
        (latest.doc, latest.changed_at),
        (Some(history("vid1", 999)), t4())
    );
}
