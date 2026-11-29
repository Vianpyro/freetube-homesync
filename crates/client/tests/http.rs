mod common;

use std::sync::atomic::{AtomicUsize, Ordering};

use common::Stub;
use ftsync_client::server::{HttpServer, SyncError, SyncServer, TokenSource};
use ftsync_core::{
    api::PushRequest,
    merge::Change,
    model::{Collection, EntryKey},
};
use uuid::Uuid;

#[derive(Default)]
struct Tokens {
    refreshes: AtomicUsize,
    fail_refresh: bool,
}

impl TokenSource for Tokens {
    async fn token(&self) -> Result<String, SyncError> {
        Ok("old".into())
    }
    async fn refresh(&self) -> Result<String, SyncError> {
        self.refreshes.fetch_add(1, Ordering::SeqCst);
        if self.fail_refresh {
            Err(SyncError::Forbidden)
        } else {
            Ok("new".into())
        }
    }
}

fn change() -> Change {
    Change {
        id: Uuid::nil(),
        key: EntryKey {
            collection: Collection::History,
            parent: None,
            id: "v".into(),
        },
        doc: None,
        changed_at: 1,
        device_id: Uuid::nil(),
    }
}

const INFO: &str = r#"{"issuer":"i","client_id":"c","api_version":1}"#;
const PUSH: &str = r#"{"seq":7,"superseded":[]}"#;
const PULL: &str = r#"{"changes":[],"next":3,"more":true}"#;

async fn setup() -> (Stub, HttpServer<Tokens>) {
    let stub = Stub::default();
    let url = stub.serve().await;
    (
        stub,
        HttpServer::new(&format!("{url}/"), Tokens::default()).unwrap(),
    )
}

#[tokio::test]
async fn info_push_pull_roundtrip() {
    let (stub, server) = setup().await;
    stub.reply("/v1/config", 200, INFO);
    stub.reply("/v1/changes", 200, PUSH);
    assert_eq!(server.info().await.unwrap().client_id, "c");
    assert_eq!(server.push(&[change()]).await.unwrap().seq, 7);
    stub.reply("/v1/changes", 200, PULL);
    let pulled = server.pull(0, 10).await.unwrap();
    assert_eq!((pulled.next, pulled.more), (3, true));
    // info is anonymous; push and pull carry the bearer
    assert_eq!(stub.hits("/v1/changes"), vec![Some("Bearer old".into()); 2]);
    assert_eq!(stub.hits("/v1/config"), vec![None]);
}

#[tokio::test]
async fn unauthorized_refreshes_once_then_fails() {
    let (stub, server) = setup().await;
    stub.reply("/v1/changes", 401, r#"{"error":"unauthorized"}"#);
    assert!(matches!(
        server.push(&[change()]).await,
        Err(SyncError::Unauthorized)
    ));
    assert_eq!(server.tokens.refreshes.load(Ordering::SeqCst), 1);
    assert_eq!(
        stub.hits("/v1/changes"),
        vec![Some("Bearer old".into()), Some("Bearer new".into())]
    );
}

#[tokio::test]
async fn pull_also_refreshes_on_401() {
    let (stub, server) = setup().await;
    stub.reply("/v1/changes", 401, "{}");
    assert!(matches!(
        server.pull(0, 1).await,
        Err(SyncError::Unauthorized)
    ));
    assert_eq!(stub.hits("/v1/changes").len(), 2);
}

#[tokio::test]
async fn refresh_error_is_returned_as_is() {
    let stub = Stub::default();
    let url = stub.serve().await;
    let server = HttpServer::new(
        &url,
        Tokens {
            fail_refresh: true,
            ..Tokens::default()
        },
    )
    .unwrap();
    stub.reply("/v1/changes", 401, "{}");
    assert!(matches!(server.push(&[]).await, Err(SyncError::Forbidden)));
    assert_eq!(stub.hits("/v1/changes").len(), 1);
}

#[tokio::test]
async fn redirect_is_not_followed() {
    let elsewhere = Stub::default();
    let target = format!("{}/stolen", elsewhere.serve().await);
    let app = axum::Router::new().fallback(async move || {
        (
            axum::http::StatusCode::TEMPORARY_REDIRECT,
            [("location", target)],
        )
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let server = HttpServer::new(&url, Tokens::default()).unwrap();
    assert!(matches!(
        server.push(&[change()]).await,
        Err(SyncError::Unreachable(m)) if m == "redirect: configure the final URL"
    ));
    assert!(
        elsewhere.requests("/stolen").is_empty(),
        "body and bearer resent"
    );
}

#[tokio::test]
async fn statuses_map_to_variants() {
    let (stub, server) = setup().await;
    for (status, expect) in [
        (408u16, "Unreachable(\"request timed out (408)\")"),
        (409, "CursorAhead"),
        (429, "RateLimited"),
        (403, "Forbidden"),
        (413, "Rejected(413)"),
        (400, "Rejected(400)"),
        (503, "Server(503)"),
        (500, "Server(500)"),
    ] {
        stub.reply("/v1/changes", status, r#"{"error":"x"}"#);
        let err = server.pull(0, 1).await.unwrap_err();
        assert_eq!(format!("{err:?}"), expect, "status {status}");
    }
}

#[tokio::test]
async fn cursor_ahead_maps_to_variant() {
    let (stub, server) = setup().await;
    stub.reply("/v1/changes", 409, r#"{"error":"cursor_ahead"}"#);
    assert!(matches!(
        server.pull(99, 1).await,
        Err(SyncError::CursorAhead)
    ));
}

#[tokio::test]
async fn rate_limited_maps_to_variant() {
    let (stub, server) = setup().await;
    stub.reply("/v1/changes", 429, "{}");
    assert!(matches!(
        server.push(&[]).await,
        Err(SyncError::RateLimited)
    ));
}

#[tokio::test]
async fn forbidden_maps_to_variant() {
    let (stub, server) = setup().await;
    stub.reply("/v1/changes", 403, "{}");
    assert!(matches!(server.push(&[]).await, Err(SyncError::Forbidden)));
}

#[tokio::test]
async fn bad_json_is_protocol() {
    let (stub, server) = setup().await;
    stub.reply("/v1/config", 200, "not json");
    assert!(matches!(server.info().await, Err(SyncError::Protocol)));
}

#[tokio::test]
async fn unreachable_when_server_down() {
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let server = HttpServer::new(&format!("http://127.0.0.1:{port}"), Tokens::default()).unwrap();
    let err = server.info().await.unwrap_err();
    assert!(
        matches!(&err, SyncError::Unreachable(m) if !m.contains("old")),
        "{err:?}"
    );
}

#[tokio::test]
async fn push_succeeds_after_one_refresh() {
    let (stub, server) = setup().await;
    stub.queue("/v1/changes", &[(401, "{}"), (200, PUSH)]);
    assert_eq!(server.push(&[change()]).await.unwrap().seq, 7);
    assert_eq!(server.tokens.refreshes.load(Ordering::SeqCst), 1);
    assert_eq!(
        stub.hits("/v1/changes"),
        vec![Some("Bearer old".into()), Some("Bearer new".into())]
    );
}

#[tokio::test]
async fn pull_succeeds_after_one_refresh() {
    let (stub, server) = setup().await;
    stub.queue("/v1/changes", &[(401, "{}"), (200, PULL)]);
    assert_eq!(server.pull(0, 1).await.unwrap().next, 3);
    assert_eq!(stub.hits("/v1/changes")[1], Some("Bearer new".into()));
}

#[tokio::test]
async fn pull_sends_cursor_and_limit() {
    let (stub, server) = setup().await;
    stub.reply("/v1/changes", 200, PULL);
    server.pull(7, 42).await.unwrap();
    assert_eq!(stub.requests("/v1/changes")[0].query, "since=7&limit=42");
}

#[tokio::test]
async fn push_sends_version_and_changes() {
    let (stub, server) = setup().await;
    stub.reply("/v1/changes", 200, PUSH);
    let sent = vec![change()];
    server.push(&sent).await.unwrap();
    let body: PushRequest = serde_json::from_str(&stub.requests("/v1/changes")[0].body).unwrap();
    assert_eq!(
        body,
        PushRequest {
            client_version: env!("CARGO_PKG_VERSION").into(),
            changes: sent
        }
    );
}

#[tokio::test]
async fn info_refused_or_redirected_is_unreachable_not_a_lost_login() {
    let (stub, server) = setup().await;
    for (status, expect) in [
        (401u16, "refused by a proxy (401)"),
        (403, "refused by a proxy (403)"),
        (302, "redirect: configure the final URL"),
        (308, "redirect: configure the final URL"),
    ] {
        stub.reply("/v1/config", status, "{}");
        let err = server.info().await.unwrap_err();
        assert!(
            matches!(&err, SyncError::Unreachable(m) if m == expect),
            "status {status}: {err:?}"
        );
    }
    stub.reply("/v1/config", 503, "{}");
    assert!(matches!(server.info().await, Err(SyncError::Server(503))));
    // Authenticated endpoints keep their meaning.
    stub.reply("/v1/changes", 401, "{}");
    assert!(matches!(
        server.pull(0, 1).await,
        Err(SyncError::Unauthorized)
    ));
    stub.reply("/v1/changes", 403, "{}");
    assert!(matches!(server.pull(0, 1).await, Err(SyncError::Forbidden)));
    stub.reply("/v1/changes", 301, "{}");
    assert!(matches!(
        server.pull(0, 1).await,
        Err(SyncError::Unreachable(_))
    ));
}
