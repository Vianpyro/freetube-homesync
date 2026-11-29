mod common;

use common::{MemDataDir, StoreServer};
use ftsync_client::{
    engine::Engine,
    probe::FreeTubeProbe,
    state::Store,
    sync::{Phase, tick},
};
use ftsync_core::{
    merge::Change,
    model::{Collection, EntryKey, FileKind},
};
use serde_json::json;
use uuid::Uuid;

struct Fixed(bool);

impl FreeTubeProbe for Fixed {
    fn running(&self) -> bool {
        self.0
    }
}

fn engine_with_remote_video() -> (tempfile::TempDir, Engine<MemDataDir, StoreServer>) {
    let t = tempfile::tempdir().unwrap();
    let e = Engine {
        data: MemDataDir::default(),
        server: StoreServer::new(Uuid::from_u128(1)),
        store: Store {
            dir: t.path().join("state"),
        },
        clock: || 1_764_300_000_000,
    };
    e.server.remote(&[Change {
        id: Uuid::new_v4(),
        key: EntryKey {
            collection: Collection::History,
            parent: None,
            id: "vid9".into(),
        },
        doc: Some(
            json!({"_id": "h-vid9", "videoId": "vid9", "title": "t", "author": "a",
            "authorId": "UC", "lengthSeconds": 1, "watchProgress": 0,
            "timeWatched": 1, "isLive": false, "type": "video"}),
        ),
        changed_at: 1_764_300_000_000,
        device_id: Uuid::from_u128(9),
    }]);
    (t, e)
}

fn written(e: &Engine<MemDataDir, StoreServer>) -> bool {
    e.data
        .files
        .lock()
        .unwrap()
        .get(&FileKind::History)
        .is_some_and(|f| f.docs.contains_key("h-vid9"))
}

#[tokio::test]
async fn tick_observes_while_running() {
    let (_t, e) = engine_with_remote_video();
    let (phase, report) = tick(&e, &Fixed(true), None).await;
    let report = report.unwrap();
    assert_eq!(phase, Phase::Running);
    assert_eq!((report.pulled, report.applied), (1, false));
    assert!(!written(&e));
    assert_eq!(e.store.load().unwrap().0.pending.len(), 1);
}

#[tokio::test]
async fn tick_applies_on_close() {
    let (_t, e) = engine_with_remote_video();
    let (phase, _) = tick(&e, &Fixed(true), None).await;
    assert_eq!(phase, Phase::Running);
    let (phase, report) = tick(&e, &Fixed(false), Some(Phase::Running)).await;
    assert_eq!(phase, Phase::Closed);
    assert!(report.unwrap().applied);
    assert!(written(&e));
}
