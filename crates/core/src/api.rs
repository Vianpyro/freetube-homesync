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
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct PushRequest {
    pub client_version: String,
    pub changes: Vec<Change>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct PushResponse {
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
