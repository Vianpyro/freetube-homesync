//! The log capture test, alone in its binary: tracing's callsite cache is process-wide, so tests
//! running in parallel in one binary can disable each other's callsites and flake this one.
mod common;

use std::sync::{Arc, Mutex};

use common::idp::*;
use ftsync_client::server::{SyncError, TokenSource};

/// Everything logged on this thread while the guard lives (tests run on a current-thread runtime).
#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Logs {
    fn capture() -> (Self, tracing::subscriber::DefaultGuard) {
        let logs = Self::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        (logs, tracing::subscriber::set_default(subscriber))
    }
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

#[tokio::test]
async fn refused_token_request_logs_only_the_oauth_error_code() {
    let (idp, info) = idp().await;
    let (tokens, _) = resumed(&idp, &info).await;
    let (logs, _guard) = Logs::capture();
    idp.knob(|k| {
        k.token_status = Some(400);
        k.token_body = Some(r#"{"error":"invalid_grant","error_description":"secret stuff"}"#);
    });
    assert!(matches!(tokens.token().await, Err(SyncError::Unauthorized)));
    let text = logs.text();
    assert!(
        text.contains("WARN") && text.contains("token endpoint refused"),
        "{text}"
    );
    assert!(
        text.contains("status=400") && text.contains("invalid_grant"),
        "{text}"
    );
    assert!(
        !text.contains("secret stuff") && !text.contains("rt-0"),
        "{text}"
    );

    idp.knob(|k| k.token_body = Some(r#"{"error":"<script>"}"#));
    let _ = tokens.token().await;
    let text = logs.text();
    assert!(
        text.contains("unknown") && !text.contains("<script>"),
        "{text}"
    );
}
