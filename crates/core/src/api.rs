use serde::{Deserialize, Serialize};

use crate::merge::Change;

pub const API_VERSION: u32 = 1;

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct ServerInfo {
    pub issuer: String,
    pub client_id: String,
    pub api_version: u32,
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
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct PullResponse {
    pub changes: Vec<Change>,
    pub next: i64,
    pub more: bool,
}
