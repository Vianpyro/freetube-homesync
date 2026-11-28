//! Local HTTP stub: records every request, answers with a configurable status and body per path.
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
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
