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
    let release: Release = client
        .get(URL)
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
    newer(env!("CARGO_PKG_VERSION"), &release.tag_name).then(|| Update {
        version: version.to_string(),
        url: release.html_url,
    })
}

#[cfg(test)]
mod tests {
    use super::newer;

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
