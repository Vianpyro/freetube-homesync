use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::merge::Change;

pub const API_VERSION: u32 = 1;

/// Longest `EntryKey::id` or `parent` the server accepts, in chars.
pub const MAX_KEY_CHARS: usize = 2048;
/// Largest serialized `Change::doc` the server accepts, in bytes.
pub const MAX_DOC_BYTES: usize = 65_536;
/// More changes than this in one push is refused as a whole (413).
pub const MAX_CHANGES_PER_PUSH: usize = 5_000;
/// Largest `limit` a pull may ask for.
pub const MAX_PULL_LIMIT: usize = 5_000;

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct ServerInfo {
    pub issuer: String,
    pub client_id: String,
    pub api_version: u32,
    /// Random per server process: when it changes the server may have lost state (restore,
    /// crash), so the client resets its cursor to 0 and redoes a first-sync-style union.
    #[serde(default)]
    pub epoch: Uuid,
    /// The server's limits, so the client can split pushes and pulls to fit.
    #[serde(default)]
    pub max_body_bytes: usize,
    #[serde(default)]
    pub max_changes_per_push: usize,
    #[serde(default)]
    pub max_pull_limit: usize,
    #[serde(default)]
    pub max_key_chars: usize,
    #[serde(default)]
    pub max_doc_bytes: usize,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(deny_unknown_fields)]
pub struct PushRequest {
    pub client_version: String,
    pub changes: Vec<Change>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct PushResponse {
    /// The user's counter after this push. Not a pull cursor: changes from other devices
    /// below it may not have been pulled yet; keep using `PullResponse::next`.
    pub seq: i64,
    pub superseded: Vec<Change>,
    /// Ids of the changes refused by `Change::is_valid`; every other change was applied.
    #[serde(default)]
    pub rejected: Vec<Uuid>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct PullResponse {
    pub changes: Vec<Change>,
    pub next: i64,
    pub more: bool,
    /// Same as `ServerInfo::epoch`.
    #[serde(default)]
    pub epoch: Uuid,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responses_from_an_older_server_still_parse() {
        let info: ServerInfo =
            serde_json::from_str(r#"{"issuer":"i","client_id":"c","api_version":1}"#).unwrap();
        assert_eq!((info.epoch, info.max_body_bytes), (Uuid::nil(), 0));
        let push: PushResponse = serde_json::from_str(r#"{"seq":1,"superseded":[]}"#).unwrap();
        assert!(push.rejected.is_empty());
        let pull: PullResponse =
            serde_json::from_str(r#"{"changes":[],"next":0,"more":false}"#).unwrap();
        assert_eq!(pull.epoch, Uuid::nil());
    }

    #[test]
    fn push_request_refuses_unknown_fields() {
        let ok = r#"{"client_version":"1","changes":[]}"#;
        assert!(serde_json::from_str::<PushRequest>(ok).is_ok());
        let typo = r#"{"client_version":"1","changes":[],"chnages":[]}"#;
        assert!(serde_json::from_str::<PushRequest>(typo).is_err());
    }
}
