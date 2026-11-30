use crate::view::Update;
use serde::Deserialize;
use std::time::Duration;

const URL: &str = "https://api.github.com/repos/Vianpyro/freetube-homesync/releases/latest";

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    html_url: String,
}

/// Up to three numeric components (missing = 0); `None` on anything else.
fn parse(v: &str) -> Option<[u64; 3]> {
    let mut out = [0; 3];
    let mut parts = v.strip_prefix('v').unwrap_or(v).split('.');
    for slot in &mut out {
        if let Some(p) = parts.next() {
            *slot = p.parse().ok()?;
        }
    }
    parts.next().is_none().then_some(out)
}

pub fn newer(current: &str, tag: &str) -> bool {
    matches!((parse(current), parse(tag)), (Some(c), Some(t)) if t > c)
}

pub async fn latest(client: &reqwest::Client) -> Option<Update> {
    latest_from(client, URL, env!("CARGO_PKG_VERSION")).await
}

async fn latest_from(client: &reqwest::Client, url: &str, current: &str) -> Option<Update> {
    let release: Release = client
        .get(url)
        .header("User-Agent", "freetube-homesync")
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .json()
        .await
        .ok()?;
    let version = release
        .tag_name
        .strip_prefix('v')
        .unwrap_or(&release.tag_name);
    newer(current, &release.tag_name).then(|| Update {
        version: version.to_string(),
        url: release.html_url,
    })
}

#[cfg(test)]
mod tests {
    use super::{Update, latest_from, newer};
    use axum::{
        Router,
        http::{HeaderMap, StatusCode},
        routing::get,
    };

    /// Serves `/` on a local port; 200 JSON only for the expected user agent.
    async fn serve(status: StatusCode) -> String {
        let app = Router::new().route(
            "/",
            get(move |h: HeaderMap| async move {
                if status != StatusCode::OK || h["user-agent"] != "freetube-homesync" {
                    return (StatusCode::NOT_FOUND, String::new());
                }
                (
                    StatusCode::OK,
                    r#"{"tag_name":"v0.2.0","html_url":"https://x/r"}"#.to_string(),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        url
    }

    fn offer() -> Option<Update> {
        Some(Update {
            version: "0.2.0".into(),
            url: "https://x/r".into(),
        })
    }

    #[tokio::test]
    async fn latest_offers_a_newer_release() {
        let url = serve(StatusCode::OK).await;
        assert_eq!(
            latest_from(&reqwest::Client::new(), &url, "0.1.0").await,
            offer()
        );
    }

    #[tokio::test]
    async fn latest_ignores_the_same_version() {
        let url = serve(StatusCode::OK).await;
        assert_eq!(
            latest_from(&reqwest::Client::new(), &url, "0.2.0").await,
            None
        );
    }

    #[tokio::test]
    async fn latest_ignores_a_missing_release() {
        let url = serve(StatusCode::NOT_FOUND).await;
        assert_eq!(
            latest_from(&reqwest::Client::new(), &url, "0.1.0").await,
            None
        );
    }

    #[tokio::test]
    async fn latest_sends_a_user_agent() {
        // serve() answers 200 only when the header matches, so a newer offer proves it.
        let url = serve(StatusCode::OK).await;
        assert!(
            latest_from(&reqwest::Client::new(), &url, "0.1.0")
                .await
                .is_some()
        );
    }

    #[test]
    fn detects_newer_numerically() {
        assert!(newer("0.1.0", "v0.2.0"));
        assert!(newer("0.1.9", "0.1.10"));
        assert!(newer("0.1", "0.1.1"));
    }

    #[test]
    fn rejects_same_older_prerelease_garbage() {
        assert!(!newer("0.1.0", "v0.1.0"));
        assert!(!newer("0.2.0", "0.1.9"));
        assert!(!newer("0.1.0", "v0.2.0-rc1"));
        assert!(!newer("0.1.0", "garbage"));
        assert!(!newer("0.1.0", "0.1.0.1"));
    }
}
