//! Two devices of one user edit concurrently through the real router and must converge.
mod common;

use std::collections::HashMap;
use std::ops::{Index, IndexMut};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use common::TestIdp;
use ftsync_core::api::{PullResponse, PushRequest, PushResponse};
use ftsync_core::nedb::Datafile;
use ftsync_core::{Change, Entries, FileKind, apply_pulled, diff, extract, rebuild};
use ftsync_server::api::{AppState, router};
use ftsync_server::auth::{AuthConfig, Verifier};
use ftsync_server::config::ServerConfig;
use ftsync_server::store::Store;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const ISS: &str = "https://idp.example";
const AUD: &str = "freetube";

struct Server {
    app: Router,
    token: String,
}

impl Server {
    fn new() -> Self {
        let idp = TestIdp::new();
        let env: HashMap<&str, &str> =
            HashMap::from([("FTSYNC_ISSUER", ISS), ("FTSYNC_CLIENT_ID", AUD)]);
        let cfg = ServerConfig::from_env(|k| env.get(k).map(|v| (*v).to_owned())).unwrap();
        let verifier = Verifier::with_jwks(
            AuthConfig {
                issuer: ISS.into(),
                audience: AUD.into(),
                required_claim: None,
            },
            idp.jwks.clone(),
        );
        let exp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 600;
        // One person, two devices: both use this same token (same `sub`).
        let token = idp.token(json!({"iss": ISS, "aud": AUD, "sub": "alice", "exp": exp}));
        let state = AppState::new(
            Arc::new(Store::open_in_memory().unwrap()),
            Arc::new(verifier),
            Arc::new(cfg),
        );
        Self {
            app: router(state),
            token,
        }
    }

    async fn call<T: DeserializeOwned>(&self, req: axum::http::request::Builder, body: Body) -> T {
        let req = req
            .header(header::AUTHORIZATION, format!("Bearer {}", self.token))
            .header(header::CONTENT_TYPE, "application/json")
            .body(body)
            .unwrap();
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        assert_eq!(
            status,
            StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&bytes)
        );
        serde_json::from_slice(&bytes).unwrap()
    }
}

#[derive(Clone)]
struct Files(Vec<(FileKind, Datafile)>);

impl Index<FileKind> for Files {
    type Output = Datafile;
    fn index(&self, kind: FileKind) -> &Datafile {
        &self.0.iter().find(|(k, _)| *k == kind).unwrap().1
    }
}

impl IndexMut<FileKind> for Files {
    fn index_mut(&mut self, kind: FileKind) -> &mut Datafile {
        &mut self.0.iter_mut().find(|(k, _)| *k == kind).unwrap().1
    }
}

fn extract_all(files: &Files) -> Entries {
    files.0.iter().flat_map(|(k, d)| extract(*k, d)).collect()
}

/// One FreeTube install: its files, the entries last agreed with the server, its cursor.
struct Device {
    id: Uuid,
    clock: i64,
    files: Files,
    base: Entries,
    cursor: i64,
}

impl Device {
    fn new(clock: i64, files: &Files) -> Self {
        Self {
            id: Uuid::new_v4(),
            clock,
            files: files.clone(),
            base: extract_all(files),
            cursor: 0,
        }
    }

    fn doc(&mut self, kind: FileKind, id: &str) -> &mut Value {
        self.files[kind].docs.get_mut(id).unwrap()
    }

    /// The client cycle: diff, push, apply superseded, pull (paged), rebuild files.
    async fn sync(&mut self, server: &Server) {
        let mut entries = extract_all(&self.files);
        let changes: Vec<Change> = diff(&self.base, &entries)
            .into_iter()
            .map(|(key, doc)| {
                self.clock += 1;
                Change {
                    id: Uuid::new_v4(),
                    key,
                    doc,
                    changed_at: self.clock,
                    device_id: self.id,
                }
            })
            .collect();
        let body = PushRequest {
            client_version: "0.1".into(),
            changes,
        };
        let pushed: PushResponse = server
            .call(
                Request::post("/v1/changes"),
                Body::from(serde_json::to_vec(&body).unwrap()),
            )
            .await;
        apply_pulled(&mut entries, &pushed.superseded);
        loop {
            let uri = format!("/v1/changes?since={}&limit=2", self.cursor);
            let page: PullResponse = server.call(Request::get(uri), Body::empty()).await;
            apply_pulled(&mut entries, &page.changes);
            self.cursor = page.next;
            if !page.more {
                break;
            }
        }
        for kind in FileKind::ALL {
            let rebuilt = rebuild(kind, &entries, &self.files[kind]);
            self.files[kind] = rebuilt;
        }
        self.base = extract_all(&self.files);
    }
}

fn df(docs: &[Value]) -> Datafile {
    Datafile {
        docs: docs
            .iter()
            .map(|d| (d["_id"].as_str().unwrap().to_owned(), d.clone()))
            .collect(),
        ..Datafile::default()
    }
}

fn fixture() -> Files {
    Files(vec![
        (
            FileKind::History,
            df(&[
                json!({"_id":"h1","videoId":"v1","title":"One","watchProgress":10,"timeWatched":1_700_000_000_000_i64}),
                json!({"_id":"h2","videoId":"v2","title":"Two","watchProgress":0,"timeWatched":1_700_000_100_000_i64}),
                json!({"_id":"h3","videoId":"v3","title":"Three","watchProgress":5,"timeWatched":1_700_000_200_000_i64}),
            ]),
        ),
        (
            FileKind::Playlists,
            df(&[
                json!({"_id":"p1","playlistName":"Favourites","protected":false,"videos":[
                {"videoId":"v1","playlistItemId":"i1","timeAdded":1_700_000_000_000_i64},
                {"videoId":"v2","playlistItemId":"i2","timeAdded":1_700_000_100_000_i64}]}),
            ]),
        ),
        (
            FileKind::Profiles,
            df(&[
                json!({"_id":"allChannels","name":"All channels","subscriptions":[
                {"id":"c1","name":"Alpha"},{"id":"c2","name":"Beta"}]}),
            ]),
        ),
        (
            FileKind::Settings,
            df(&[
                json!({"_id":"currentLocale","value":"fr"}),
                json!({"_id":"baseTheme","value":"dark"}),
                json!({"_id":"bounds","value":{"x":0,"y":0}}),
            ]),
        ),
        (
            FileKind::SearchHistory,
            df(&[json!({"_id":"rust","lastUpdatedAt":1_700_000_000_000_i64})]),
        ),
    ])
}

fn items<'a>(d: &'a Device, kind: FileKind, parent: &str, field: &str) -> &'a Vec<Value> {
    d.files[kind].docs[parent][field].as_array().unwrap()
}

#[tokio::test]
async fn two_devices_converge_without_loss() {
    let server = Server::new();
    let start = fixture();
    // A's timestamps are all later than B's, so A wins every overlapping key.
    let mut a = Device::new(2_000, &start);
    let mut b = Device::new(1_000, &start);

    // A: watches v1, adds v3 to the playlist, picks a theme.
    a.doc(FileKind::History, "h1")["watchProgress"] = json!(99.5);
    a.doc(FileKind::Playlists, "p1")["videos"]
        .as_array_mut()
        .unwrap()
        .push(json!({"videoId":"v3","playlistItemId":"i3","timeAdded":1_700_000_300_000_i64}));
    a.doc(FileKind::Settings, "baseTheme")["value"] = json!("light");
    // B, concurrently: drops v2, subscribes, picks another theme, moves its window.
    b.files[FileKind::History].docs.remove("h2");
    b.doc(FileKind::Profiles, "allChannels")["subscriptions"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"c3","name":"Gamma"}));
    b.doc(FileKind::Settings, "baseTheme")["value"] = json!("black");
    b.doc(FileKind::Settings, "bounds")["value"] = json!({"x":7,"y":8});

    // A pushes first, B second: arrival order is the opposite of the winner order.
    a.sync(&server).await;
    b.sync(&server).await;
    // B is now past A's v1 change; its older edit of v1 can only be corrected by `superseded`.
    b.doc(FileKind::History, "h1")["watchProgress"] = json!(50);
    a.sync(&server).await;
    b.sync(&server).await;

    for kind in FileKind::ALL {
        assert_eq!(
            extract(kind, &a.files[kind]),
            extract(kind, &b.files[kind]),
            "{kind:?} diverged"
        );
    }
    for d in [&a, &b] {
        let h = &d.files[FileKind::History].docs;
        assert_eq!(h["h1"]["watchProgress"], json!(99.5), "later edit wins");
        assert!(!h.contains_key("h2"), "deleted video is gone");
        assert!(h.contains_key("h3"));
        let videos = items(d, FileKind::Playlists, "p1", "videos");
        assert_eq!(videos.len(), 3);
        assert!(videos.iter().any(|v| v["videoId"] == "v3"));
        let subs = items(d, FileKind::Profiles, "allChannels", "subscriptions");
        assert_eq!(subs.len(), 3);
        assert!(subs.iter().any(|s| s["id"] == "c3"));
        let s = &d.files[FileKind::Settings].docs;
        assert_eq!(
            s["baseTheme"]["value"],
            json!("light"),
            "later changed_at wins"
        );
        assert_eq!(s["currentLocale"]["value"], json!("fr"));
    }
    // bounds is local-only: each device keeps its own.
    let bounds = |d: &Device| d.files[FileKind::Settings].docs["bounds"]["value"].clone();
    assert_eq!(bounds(&a), json!({"x":0,"y":0}));
    assert_eq!(bounds(&b), json!({"x":7,"y":8}));
}
