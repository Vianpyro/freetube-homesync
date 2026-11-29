//! Two real clients converge through the real HTTP server (in-memory store, Ed25519 test tokens).

use std::{collections::BTreeMap, net::SocketAddr, sync::Arc};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ed25519_dalek::{SigningKey, pkcs8::EncodePrivateKey};
use ftsync_client::{
    datadir::{DataDir, FsDataDir},
    engine::{Engine, extract_all},
    probe::FreeTubeProbe,
    server::{HttpServer, SyncError, TokenSource},
    state::Store,
};
use ftsync_core::{
    model::FileKind,
    nedb::{self, Datafile},
};
use ftsync_server::{
    api::{AppState, router},
    auth::{AuthConfig, Verifier},
    config::ServerConfig,
    store,
};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde_json::{Value, json};

const ISS: &str = "https://idp.example";
const AUD: &str = "freetube";

/// The same token for every call, as a refresh would hand out.
struct StaticToken(String);

impl TokenSource for StaticToken {
    async fn token(&self) -> Result<String, SyncError> {
        Ok(self.0.clone())
    }
    async fn refresh(&self) -> Result<String, SyncError> {
        Ok(self.0.clone())
    }
}

struct Closed;

impl FreeTubeProbe for Closed {
    fn running(&self) -> bool {
        false
    }
}

/// Serves the real router on a free port; returns its URL and a token it accepts.
async fn start_server() -> (String, String) {
    let signing = SigningKey::generate(&mut rand::rngs::OsRng);
    let der = signing.to_pkcs8_der().unwrap();
    let jwks = serde_json::from_value(json!({"keys": [{
        "kty": "OKP", "crv": "Ed25519", "alg": "EdDSA", "use": "sig", "kid": "k",
        "x": URL_SAFE_NO_PAD.encode(signing.verifying_key().as_bytes()),
    }]}))
    .unwrap();
    let mut header = Header::new(Algorithm::EdDSA);
    header.kid = Some("k".into());
    let exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600;
    let claims = json!({"iss": ISS, "aud": AUD, "sub": "family", "exp": exp});
    let token =
        jsonwebtoken::encode(&header, &claims, &EncodingKey::from_ed_der(der.as_bytes())).unwrap();

    let env = [("FTSYNC_ISSUER", ISS), ("FTSYNC_CLIENT_ID", AUD)];
    let cfg =
        ServerConfig::from_env(|k| env.iter().find(|(n, _)| *n == k).map(|(_, v)| (*v).into()))
            .unwrap();
    let auth = AuthConfig {
        issuer: ISS.into(),
        audience: AUD.into(),
        required_claim: None,
    };
    let state = AppState::new(
        Arc::new(store::Store::open_in_memory().unwrap()),
        Arc::new(Verifier::with_jwks(auth, jwks)),
        Arc::new(cfg),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = router(state).into_make_service_with_connect_info::<SocketAddr>();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, token)
}

type Device = Engine<FsDataDir, HttpServer<StaticToken>>;

fn t1() -> i64 {
    1_764_300_000_000
}
fn t2() -> i64 {
    1_764_300_060_000
}
fn t3() -> i64 {
    1_764_300_120_000
}

fn video(id: &str, progress: u32) -> Value {
    json!({
        "_id": format!("h-{id}"), "videoId": id, "title": format!("Video {id}"),
        "author": "Some Channel", "authorId": "UCaaa", "lengthSeconds": 600,
        "watchProgress": progress, "timeWatched": 1_764_200_000_000_i64,
        "isLive": false, "type": "video",
    })
}

fn playlist_video(id: &str) -> Value {
    json!({
        "videoId": id, "title": format!("Video {id}"), "author": "Some Channel",
        "lengthSeconds": 300, "playlistItemId": format!("pl-{id}"),
        "timeAdded": 1_764_100_000_000_i64,
    })
}

fn files(bounds: Value) -> BTreeMap<FileKind, Datafile> {
    let docs = |v: Vec<Value>| Datafile {
        docs: v
            .into_iter()
            .map(|d| (d["_id"].as_str().unwrap().to_owned(), d))
            .collect(),
        indexes: BTreeMap::new(),
    };
    BTreeMap::from([
        (
            FileKind::History,
            docs(["v1", "v2", "v3"].map(|v| video(v, 10)).to_vec()),
        ),
        (
            FileKind::Playlists,
            docs(vec![json!({
                "_id": "pl-music", "playlistName": "Musique", "protected": false,
                "description": "", "createdAt": 1_764_000_000_000_i64,
                "lastUpdatedAt": 1_764_100_000_000_i64,
                "videos": [playlist_video("v1")],
            })]),
        ),
        (
            FileKind::Profiles,
            docs(vec![json!({
                "_id": "allChannels", "name": "All Channels", "bgColor": "#000000",
                "textColor": "#FFFFFF",
                "subscriptions": [{"id": "UCaaa", "name": "A", "thumbnail": "https://yt3.example/a.jpg"}],
            })]),
        ),
        (
            FileKind::Settings,
            docs(vec![
                json!({"_id": "baseTheme", "value": "dark"}),
                json!({"_id": "bounds", "value": bounds}),
            ]),
        ),
    ])
}

fn device(root: &std::path::Path, url: &str, token: &str, bounds: Value) -> Device {
    let data = FsDataDir {
        dir: root.join("data"),
        backup_dir: root.join("backups"),
    };
    std::fs::create_dir_all(&data.dir).unwrap();
    for (kind, file) in files(bounds) {
        std::fs::write(data.dir.join(kind.file_name()), nedb::serialize(&file)).unwrap();
    }
    Engine {
        data,
        server: HttpServer::new(url, StaticToken(token.into())).unwrap(),
        store: Store {
            dir: root.join("state"),
        },
        clock: t1,
    }
}

/// What the user does in FreeTube, then closes it.
fn edit(e: &Device, f: impl FnOnce(&mut BTreeMap<FileKind, Datafile>)) {
    let mut all = e.data.read_all().unwrap();
    f(&mut all);
    e.data.write_all(&all).unwrap();
}

fn doc<'a>(all: &'a mut BTreeMap<FileKind, Datafile>, kind: FileKind, id: &str) -> &'a mut Value {
    all.get_mut(&kind).unwrap().docs.get_mut(id).unwrap()
}

fn bounds(e: &Device) -> Value {
    e.data.read_all().unwrap()[&FileKind::Settings].docs["bounds"]["value"].clone()
}

#[tokio::test]
async fn two_clients_over_http_converge() {
    let (url, token) = start_server().await;
    let t = tempfile::tempdir().unwrap();
    let (a_bounds, b_bounds) = (
        json!({"x": 1, "width": 800}),
        json!({"x": 2, "width": 1200}),
    );
    let mut a = device(&t.path().join("a"), &url, &token, a_bounds.clone());
    let mut b = device(&t.path().join("b"), &url, &token, b_bounds.clone());

    // Same starting files on both devices, offered to the server once.
    a.apply(&Closed).await.unwrap();
    b.apply(&Closed).await.unwrap();

    edit(&a, |all| {
        doc(all, FileKind::History, "h-v1")["watchProgress"] = json!(300);
        doc(all, FileKind::Playlists, "pl-music")["videos"]
            .as_array_mut()
            .unwrap()
            .push(playlist_video("v9"));
        doc(all, FileKind::Settings, "baseTheme")["value"] = json!("light");
        doc(all, FileKind::Settings, "bounds")["value"] = json!({"x": 11});
    });
    edit(&b, |all| {
        all.get_mut(&FileKind::History).unwrap().docs.remove("h-v2");
        doc(all, FileKind::Profiles, "allChannels")["subscriptions"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id": "UCbbb", "name": "B", "thumbnail": "https://yt3.example/b.jpg"}));
        doc(all, FileKind::Settings, "baseTheme")["value"] = json!("black");
        doc(all, FileKind::Settings, "bounds")["value"] = json!({"x": 22});
    });
    a.clock = t3;
    b.clock = t2;

    a.apply(&Closed).await.unwrap();
    b.apply(&Closed).await.unwrap();
    a.apply(&Closed).await.unwrap();
    b.apply(&Closed).await.unwrap();

    let (ea, eb) = (
        extract_all(&a.data.read_all().unwrap()),
        extract_all(&b.data.read_all().unwrap()),
    );
    assert_eq!(ea, eb);
    let all = a.data.read_all().unwrap();
    for (name, files) in [("a", &all), ("b", &b.data.read_all().unwrap())] {
        let h = &files[&FileKind::History].docs;
        assert_eq!(h["h-v1"]["watchProgress"], 300, "{name}: A's progress");
        assert!(!h.contains_key("h-v2"), "{name}: B's deletion");
        assert_eq!(
            files[&FileKind::Settings].docs["baseTheme"]["value"],
            "light"
        );
        let videos = &files[&FileKind::Playlists].docs["pl-music"]["videos"];
        assert!(videos.to_string().contains("v9"), "{name}: playlist item");
        let subs = &files[&FileKind::Profiles].docs["allChannels"]["subscriptions"];
        assert!(subs.to_string().contains("UCbbb"), "{name}: subscription");
    }
    assert_eq!(
        (bounds(&a), bounds(&b)),
        (json!({"x": 11}), json!({"x": 22}))
    );
    assert_ne!(a_bounds, b_bounds);
}
