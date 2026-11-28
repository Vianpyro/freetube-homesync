use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Collection {
    History,
    Playlists,
    PlaylistItems,
    Profiles,
    Subscriptions,
    Settings,
    SearchHistory,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
#[serde(deny_unknown_fields)]
pub struct EntryKey {
    pub collection: Collection,
    pub parent: Option<String>,
    pub id: String,
}

pub type Entries = BTreeMap<EntryKey, Value>;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum FileKind {
    History,
    Playlists,
    Profiles,
    Settings,
    SearchHistory,
}

impl FileKind {
    pub const ALL: [FileKind; 5] = [
        FileKind::History,
        FileKind::Playlists,
        FileKind::Profiles,
        FileKind::Settings,
        FileKind::SearchHistory,
    ];

    pub fn file_name(self) -> &'static str {
        match self {
            FileKind::History => "history.db",
            FileKind::Playlists => "playlists.db",
            FileKind::Profiles => "profiles.db",
            FileKind::Settings => "settings.db",
            FileKind::SearchHistory => "search-history.db",
        }
    }

    pub fn collections(self) -> &'static [Collection] {
        match self {
            FileKind::History => &[Collection::History],
            FileKind::Playlists => &[Collection::Playlists, Collection::PlaylistItems],
            FileKind::Profiles => &[Collection::Profiles, Collection::Subscriptions],
            FileKind::Settings => &[Collection::Settings],
            FileKind::SearchHistory => &[Collection::SearchHistory],
        }
    }
}

/// Settings that stay on the device and are never synced.
pub const LOCAL_ONLY_SETTINGS: &[&str] = &[
    "useProxy",
    "proxyProtocol",
    "proxyHostname",
    "proxyPort",
    "proxyUsername",
    "proxyPassword",
    "externalPlayer",
    "externalPlayerExecutable",
    "externalPlayerIgnoreWarnings",
    "externalPlayerIgnoreDefaultArgs",
    "externalPlayerCustomArgs",
    "showAddedExternalPlayerCustomArgs",
    "disableSmoothScrolling",
    "hideToTrayOnMinimize",
    "screenshotAskPath",
    "screenshotFolderPath",
    "backendFallback",
    "backendPreference",
    "proxyVideos",
    "bounds",
    "uiScale",
];
