//! Test doubles: a local HTTP stub, an in-memory FreeTube data directory and a sync server
//! backed by the real server store.
// Each test binary uses only some of these doubles.
#![allow(dead_code)]

pub mod idp;

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use axum::{
    Router,
    extract::State,
    http::{HeaderMap, StatusCode, Uri},
    response::IntoResponse,
};

#[derive(Clone)]
pub struct Hit {
    pub path: String,
    pub query: String,
    pub auth: Option<String>,
    pub body: String,
}

#[derive(Default)]
struct Inner {
    /// Popped per request; the last reply repeats.
    replies: HashMap<String, VecDeque<(u16, String)>>,
    /// Every request, in arrival order.
    hits: Vec<Hit>,
}

#[derive(Clone, Default)]
pub struct Stub(Arc<Mutex<Inner>>);

impl Stub {
    pub fn reply(&self, path: &str, status: u16, body: &str) {
        self.queue(path, &[(status, body)]);
    }

    pub fn queue(&self, path: &str, replies: &[(u16, &str)]) {
        let q = replies.iter().map(|&(s, b)| (s, b.to_owned())).collect();
        self.0.lock().unwrap().replies.insert(path.into(), q);
    }

    pub fn requests(&self, path: &str) -> Vec<Hit> {
        let inner = self.0.lock().unwrap();
        inner
            .hits
            .iter()
            .filter(|h| h.path == path)
            .cloned()
            .collect()
    }

    pub fn hits(&self, path: &str) -> Vec<Option<String>> {
        self.requests(path).into_iter().map(|h| h.auth).collect()
    }

    /// Serves on a free local port; returns the base URL.
    pub async fn serve(&self) -> String {
        let app = Router::new().fallback(handle).with_state(self.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }
}

async fn handle(
    State(s): State<Stub>,
    uri: Uri,
    headers: HeaderMap,
    body: String,
) -> impl IntoResponse {
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let mut inner = s.0.lock().unwrap();
    let path = uri.path().to_owned();
    let query = uri.query().unwrap_or_default().to_owned();
    inner.hits.push(Hit {
        path: path.clone(),
        query,
        auth,
        body,
    });
    let (status, body) = match inner.replies.get_mut(&path) {
        Some(q) if q.len() > 1 => q.pop_front().unwrap(),
        Some(q) => q.front().cloned().unwrap(),
        None => (404, "{}".into()),
    };
    (
        StatusCode::from_u16(status).unwrap(),
        [("content-type", "application/json")],
        body,
    )
}

use ftsync_client::{
    datadir::{DataDir, DataDirError},
    server::{SyncError, SyncServer},
};
use ftsync_core::{
    api::{PullResponse, PushResponse, ServerInfo},
    merge::Change,
    model::{EntryKey, FileKind},
    nedb::Datafile,
};
use ftsync_server::store::StoreError;
use serde_json::Value;
use uuid::Uuid;

/// FreeTube's files in memory; `corrupt` makes every read fail like a damaged file.
#[derive(Default)]
pub struct MemDataDir {
    pub files: Mutex<BTreeMap<FileKind, Datafile>>,
    pub corrupt: AtomicBool,
    /// Popped per read: a doc FreeTube puts just before that read.
    pub before_read: Mutex<VecDeque<Option<(FileKind, Value)>>>,
}

impl MemDataDir {
    /// Inserts or replaces the doc under its `_id`.
    pub fn put(&self, kind: FileKind, doc: Value) {
        let id = doc["_id"].as_str().unwrap().to_owned();
        let mut files = self.files.lock().unwrap();
        files.entry(kind).or_default().docs.insert(id, doc);
    }

    pub fn clear(&self, kind: FileKind) {
        self.files.lock().unwrap().remove(&kind);
    }
}

impl DataDir for MemDataDir {
    fn read_all(&self) -> Result<BTreeMap<FileKind, Datafile>, DataDirError> {
        let edit = self.before_read.lock().unwrap().pop_front().flatten();
        if let Some((kind, doc)) = edit {
            self.put(kind, doc);
        }
        if self.corrupt.load(Ordering::SeqCst) {
            return Err(DataDirError::Corrupt {
                file: "history.db",
                line: 3,
            });
        }
        let files = self.files.lock().unwrap();
        Ok(FileKind::ALL
            .into_iter()
            .map(|k| (k, files.get(&k).cloned().unwrap_or_default()))
            .collect())
    }

    fn write_all(&self, files: &BTreeMap<FileKind, Datafile>) -> Result<(), DataDirError> {
        let mut mine = self.files.lock().unwrap();
        mine.extend(files.iter().map(|(k, d)| (*k, d.clone())));
        Ok(())
    }
}

/// The real server store (same LWW rules) without HTTP; records every push and pull.
pub struct StoreServer {
    store: ftsync_server::store::Store,
    user: i64,
    pub info: Mutex<ServerInfo>,
    /// Each pushed batch, in order.
    pub pushes: Mutex<Vec<Vec<Change>>>,
    /// `(since, limit)` of each pull, in order.
    pub pulls: Mutex<Vec<(i64, usize)>>,
    /// Every call fails as if the network were down.
    pub down: AtomicBool,
    /// Only pulls fail.
    pub pull_down: AtomicBool,
    /// Every pull answers 409, whatever the cursor.
    pub cursor_ahead: AtomicBool,
    /// Key ids this server refuses, as one with stricter limits than the client's would.
    pub refuse: Mutex<Vec<String>>,
    /// Every push fails with this status, like a body too large (413) or a full quota (507).
    pub reject_push: Mutex<Option<u16>>,
    /// Pulls claim more pages without moving the cursor.
    pub stuck: AtomicBool,
    /// Epoch announced by pull pages instead of `info`'s, as after a restart mid-cycle.
    pub pull_epoch: Mutex<Option<Uuid>>,
    /// Another device's changes, written just before the next pull.
    pub before_pull: Mutex<Vec<Change>>,
    /// Pages served before every pull fails like the network; `None` = no limit.
    pub pages_left: Mutex<Option<usize>>,
}

/// Far in the future, so the store never clamps a test's `changed_at`.
const SERVER_NOW: i64 = i64::MAX / 2;

fn sync_error(e: StoreError) -> SyncError {
    match e {
        StoreError::CursorAhead => SyncError::CursorAhead,
        StoreError::QuotaExceeded => SyncError::Rejected(507),
        StoreError::Sqlite(_) => SyncError::Server(500),
    }
}

impl StoreServer {
    pub fn new(epoch: Uuid) -> Self {
        let store = ftsync_server::store::Store::open_in_memory().unwrap();
        let user = store.user("https://idp.example", "family").unwrap();
        Self {
            store,
            user,
            info: Mutex::new(ServerInfo {
                issuer: "https://idp.example/".into(),
                client_id: "ftsync".into(),
                api_version: 1,
                epoch,
                max_body_bytes: 0,
                max_changes_per_push: 0,
                max_pull_limit: 0,
                max_key_chars: 0,
                max_doc_bytes: 0,
            }),
            pushes: Mutex::default(),
            pulls: Mutex::default(),
            down: AtomicBool::default(),
            pull_down: AtomicBool::default(),
            cursor_ahead: AtomicBool::default(),
            refuse: Mutex::default(),
            reject_push: Mutex::default(),
            stuck: AtomicBool::default(),
            pull_epoch: Mutex::default(),
            before_pull: Mutex::default(),
            pages_left: Mutex::default(),
        }
    }

    /// Another device's push, straight into the store and not recorded.
    pub fn remote(&self, changes: &[Change]) {
        self.store
            .push(self.user, changes, SERVER_NOW, usize::MAX)
            .unwrap();
    }

    /// The server's current change for `key`.
    pub fn latest(&self, key: &EntryKey) -> Option<Change> {
        let page = self.store.pull(self.user, 0, 1_000_000).unwrap();
        page.changes.into_iter().find(|c| &c.key == key)
    }

    /// Every change pushed so far, batches flattened.
    pub fn pushed(&self) -> Vec<Change> {
        self.pushes.lock().unwrap().concat()
    }

    fn up(&self) -> Result<(), SyncError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(SyncError::Unreachable("test server down".into()));
        }
        Ok(())
    }

    fn refused(&self, c: &Change) -> bool {
        !c.is_valid() || self.refuse.lock().unwrap().contains(&c.key.id)
    }
}

impl SyncServer for StoreServer {
    async fn info(&self) -> Result<ServerInfo, SyncError> {
        self.up()?;
        Ok(self.info.lock().unwrap().clone())
    }

    async fn push(&self, changes: &[Change]) -> Result<PushResponse, SyncError> {
        self.up()?;
        if let Some(code) = *self.reject_push.lock().unwrap() {
            return Err(SyncError::Rejected(code));
        }
        self.pushes.lock().unwrap().push(changes.to_vec());
        // The HTTP layer, not the store, sets invalid changes aside.
        let (rejected, valid): (Vec<_>, Vec<_>) =
            changes.iter().cloned().partition(|c| self.refused(c));
        let out = self
            .store
            .push(self.user, &valid, SERVER_NOW, usize::MAX)
            .map_err(sync_error)?;
        Ok(PushResponse {
            seq: out.seq,
            superseded: out.superseded,
            rejected: rejected.iter().map(|c| c.id).collect(),
        })
    }

    async fn pull(&self, since: i64, limit: usize) -> Result<PullResponse, SyncError> {
        self.up()?;
        self.pulls.lock().unwrap().push((since, limit));
        let mut left = self.pages_left.lock().unwrap();
        if self.pull_down.load(Ordering::SeqCst) || *left == Some(0) {
            return Err(SyncError::Unreachable("test server down".into()));
        }
        *left = left.map(|n| n - 1);
        drop(left);
        if self.cursor_ahead.load(Ordering::SeqCst) {
            return Err(SyncError::CursorAhead);
        }
        let foreign = std::mem::take(&mut *self.before_pull.lock().unwrap());
        self.remote(&foreign);
        let epoch = self
            .pull_epoch
            .lock()
            .unwrap()
            .unwrap_or(self.info.lock().unwrap().epoch);
        if self.stuck.load(Ordering::SeqCst) {
            return Ok(PullResponse {
                changes: Vec::new(),
                next: since,
                more: true,
                epoch,
            });
        }
        let page = self
            .store
            .pull(self.user, since, limit)
            .map_err(sync_error)?;
        Ok(PullResponse {
            changes: page.changes,
            next: page.next,
            more: page.more,
            epoch,
        })
    }
}

/// Lets several engines (devices) share one server.
impl SyncServer for &StoreServer {
    async fn info(&self) -> Result<ServerInfo, SyncError> {
        (**self).info().await
    }

    async fn push(&self, changes: &[Change]) -> Result<PushResponse, SyncError> {
        (**self).push(changes).await
    }

    async fn pull(&self, since: i64, limit: usize) -> Result<PullResponse, SyncError> {
        (**self).pull(since, limit).await
    }
}
