//! Local HTTP stub: records every request, answers with a configurable status and body per path.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use axum::{
    Router,
    extract::State,
    http::{HeaderMap, StatusCode, Uri},
    response::IntoResponse,
};

#[derive(Default)]
struct Inner {
    replies: HashMap<String, (u16, String)>,
    /// `(path, Authorization header)` per request, in arrival order.
    hits: Vec<(String, Option<String>)>,
}

#[derive(Clone, Default)]
pub struct Stub(Arc<Mutex<Inner>>);

impl Stub {
    pub fn reply(&self, path: &str, status: u16, body: &str) {
        self.0
            .lock()
            .unwrap()
            .replies
            .insert(path.into(), (status, body.into()));
    }

    pub fn hits(&self, path: &str) -> Vec<Option<String>> {
        let inner = self.0.lock().unwrap();
        inner
            .hits
            .iter()
            .filter(|(p, _)| p == path)
            .map(|(_, a)| a.clone())
            .collect()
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

async fn handle(State(s): State<Stub>, uri: Uri, headers: HeaderMap) -> impl IntoResponse {
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let mut inner = s.0.lock().unwrap();
    inner.hits.push((uri.path().into(), auth));
    let (status, body) = inner
        .replies
        .get(uri.path())
        .cloned()
        .unwrap_or((404, "{}".into()));
    (
        StatusCode::from_u16(status).unwrap(),
        [("content-type", "application/json")],
        body,
    )
}
