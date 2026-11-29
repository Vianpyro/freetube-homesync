use std::net::SocketAddr;

use axum::Router;
use axum::http::StatusCode;
use axum::routing::get;
use ftsync_server::health::{check, probe, probe_addr};
use tokio::net::TcpListener;

async fn serve(app: Router) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    addr
}

#[tokio::test]
async fn probe_ok_against_a_running_router() {
    let addr = serve(Router::new().route("/healthz", get(|| async { "ok" }))).await;
    assert!(probe(addr).await);
}

#[tokio::test]
async fn probe_fails_when_nothing_listens() {
    let addr = {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap()
    };
    assert!(!probe(addr).await);
}

#[tokio::test]
async fn probe_fails_on_non_200() {
    let addr = serve(Router::new().route(
        "/healthz",
        get(|| async { StatusCode::SERVICE_UNAVAILABLE }),
    ))
    .await;
    assert!(!probe(addr).await);
}

#[tokio::test]
async fn probe_fails_on_wrong_body() {
    let addr = serve(Router::new().route("/healthz", get(|| async { "nope" }))).await;
    assert!(!probe(addr).await);
}

#[tokio::test]
async fn probe_fails_on_redirect() {
    let app = Router::new()
        .route(
            "/healthz",
            get(|| async { axum::response::Redirect::to("/ok") }),
        )
        .route("/ok", get(|| async { "ok" }));
    assert!(!probe(serve(app).await).await);
}

#[test]
fn probe_addr_maps_wildcards_to_loopback() {
    for (bind, want) in [
        ("0.0.0.0:8080", "127.0.0.1:8080"),
        ("[::]:9000", "127.0.0.1:9000"),
        ("10.1.2.3:8081", "10.1.2.3:8081"),
        ("127.0.0.1:7", "127.0.0.1:7"),
    ] {
        let got = probe_addr(bind.parse().unwrap());
        assert_eq!(got, want.parse::<SocketAddr>().unwrap(), "{bind}");
    }
}

#[tokio::test]
async fn check_uses_bind_and_reports_errors() {
    let addr = serve(Router::new().route("/healthz", get(|| async { "ok" }))).await;
    assert_eq!(check(Some(&addr.to_string())).await, Ok(()));
    assert!(
        check(Some("not an address"))
            .await
            .unwrap_err()
            .contains("FTSYNC_BIND")
    );
    let dead = {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap()
    };
    assert!(
        check(Some(&dead.to_string()))
            .await
            .unwrap_err()
            .contains("unhealthy")
    );
}

#[tokio::test]
async fn check_defaults_to_port_8080() {
    // Nothing is expected on 8080 in the test container; the error proves the default was parsed.
    let err = check(None).await.unwrap_err();
    assert!(err.contains("127.0.0.1:8080"), "{err}");
}

#[test]
fn requested_only_for_the_healthcheck_word() {
    assert!(ftsync_server::health::requested(Some("healthcheck")));
    assert!(!ftsync_server::health::requested(Some("serve")));
    assert!(!ftsync_server::health::requested(None));
}
