use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::model::{Collection, Entries, EntryKey, FileKind, LOCAL_ONLY_SETTINGS};
use crate::nedb::Datafile;

fn str_field<'a>(doc: &'a Value, field: &str) -> Option<&'a str> {
    doc.get(field).and_then(Value::as_str)
}

fn doc_id(doc: &Value) -> &str {
    str_field(doc, "_id").unwrap_or_default()
}

/// A string id field; an empty one counts as missing.
fn id_field<'a>(doc: &'a Value, field: &str) -> Option<&'a str> {
    str_field(doc, field).filter(|s| !s.is_empty())
}

/// Fallback key of an item without a usable id: bounded and stable across devices.
fn json_key(item: &Value) -> String {
    format!("json:{:x}", Sha256::digest(item.to_string()))
}

fn playlist_item_id(item: &Value) -> String {
    id_field(item, "playlistItemId")
        .map(str::to_owned)
        .or_else(|| id_field(item, "videoId").map(|v| format!("video:{v}")))
        .unwrap_or_else(|| json_key(item))
}

fn subscription_id(sub: &Value) -> String {
    id_field(sub, "id").map_or_else(|| json_key(sub), str::to_owned)
}

fn key(collection: Collection, parent: Option<&str>, id: String) -> EntryKey {
    EntryKey {
        collection,
        parent: parent.map(str::to_owned),
        id,
    }
}

type Children = Vec<(String, Value)>;

/// Splits a parent doc into (doc without `children`, keyed child items).
/// A non-array `children` value stays in the meta doc untouched. Ids that repeat
/// within the parent get `#2`, `#3`, ... in array order so no item is lost.
fn split_children(
    doc: &Value,
    children: &str,
    child_id: fn(&Value) -> String,
) -> (Value, Children) {
    let mut meta = doc.clone();
    let items = match meta.get(children) {
        Some(Value::Array(_)) => match meta.as_object_mut().and_then(|m| m.remove(children)) {
            Some(Value::Array(a)) => a,
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };
    let mut seen = HashSet::new();
    let keyed = items
        .into_iter()
        // A null element carries no data; dropping it keeps every key derivable.
        .filter(|item| !item.is_null())
        .map(|item| {
            let base = child_id(&item);
            let mut id = base.clone();
            let mut n = 2;
            while !seen.insert(id.clone()) {
                id = format!("{base}#{n}");
                n += 1;
            }
            (id, item)
        })
        .collect();
    (meta, keyed)
}

pub fn extract(kind: FileKind, d: &Datafile) -> Entries {
    let mut out = Entries::new();
    let mut videos = HashSet::new();
    for (id, doc) in &d.docs {
        match kind {
            FileKind::History => {
                // The first doc (by `_id`) of a video owns the `videoId` key; duplicates
                // and docs without `videoId` are keyed by `_id` so none is lost.
                let id = match id_field(doc, "videoId") {
                    Some(v) if videos.insert(v) => v.to_owned(),
                    _ => format!("_id:{}", doc_id(doc)),
                };
                out.insert(key(Collection::History, None, id), doc.clone());
            }
            FileKind::Playlists => extract_parent(
                &mut out,
                id,
                doc,
                "videos",
                (Collection::Playlists, Collection::PlaylistItems),
                playlist_item_id,
            ),
            FileKind::Profiles => extract_parent(
                &mut out,
                id,
                doc,
                "subscriptions",
                (Collection::Profiles, Collection::Subscriptions),
                subscription_id,
            ),
            FileKind::Settings => {
                if !LOCAL_ONLY_SETTINGS.contains(&id.as_str()) {
                    out.insert(key(Collection::Settings, None, id.clone()), doc.clone());
                }
            }
            FileKind::SearchHistory => {
                out.insert(
                    key(Collection::SearchHistory, None, id.clone()),
                    doc.clone(),
                );
            }
        }
    }
    out
}

fn extract_parent(
    out: &mut Entries,
    id: &str,
    doc: &Value,
    children: &str,
    (parent_col, child_col): (Collection, Collection),
    child_id: fn(&Value) -> String,
) {
    let (meta, items) = split_children(doc, children, child_id);
    out.insert(key(parent_col, None, id.to_owned()), meta);
    for (child, item) in items {
        out.insert(key(child_col, Some(id), child), item);
    }
}

/// Child ids of each parent in `previous`, in file order.
type PreviousOrder = BTreeMap<String, Vec<String>>;
type NewOrder = fn(&(String, Value), &(String, Value)) -> Ordering;

fn previous_order(
    previous: &Datafile,
    children: &str,
    child_id: fn(&Value) -> String,
) -> PreviousOrder {
    previous
        .docs
        .iter()
        .map(|(id, d)| {
            let (_, kids) = split_children(d, children, child_id);
            (id.clone(), kids.into_iter().map(|(k, _)| k).collect())
        })
        .collect()
}

type OwnEntries<'a> = [(&'a EntryKey, &'a Value)];

pub fn rebuild(kind: FileKind, entries: &Entries, previous: &Datafile) -> Datafile {
    let mine = kind.collections();
    let own: Vec<_> = entries
        .iter()
        .filter(|(k, _)| mine.contains(&k.collection))
        .collect();
    let docs = match kind {
        FileKind::History => rebuild_history(&own, previous),
        FileKind::Playlists => rebuild_parents(
            &own,
            (Collection::Playlists, "videos"),
            &previous_order(previous, "videos", playlist_item_id),
            // shortcut: playlist order is not synced across devices; revisit if users ask
            playlist_new_order,
        ),
        FileKind::Profiles => rebuild_parents(
            &own,
            (Collection::Profiles, "subscriptions"),
            &previous_order(previous, "subscriptions", subscription_id),
            subscription_new_order,
        ),
        FileKind::Settings => rebuild_settings(&own, previous),
        FileKind::SearchHistory => rebuild_keyed(&own),
    };
    Datafile {
        docs,
        indexes: previous.indexes.clone(),
    }
}

/// Docs keyed and `_id`'d by their entry id, so a foreign `_id` cannot overwrite another doc.
/// A NeDB line must be an object: a non-object doc is dropped (unreachable through validated
/// channels, `Change::is_valid` refuses it).
fn rebuild_keyed(own: &OwnEntries) -> BTreeMap<String, Value> {
    own.iter()
        .filter(|(_, doc)| doc.is_object())
        .map(|(k, doc)| {
            let mut doc = (*doc).clone();
            set_id(&mut doc, &k.id);
            (k.id.clone(), doc)
        })
        .collect()
}

/// Synced settings from entries, plus the device-local ones kept from `previous`.
fn rebuild_settings(own: &OwnEntries, previous: &Datafile) -> BTreeMap<String, Value> {
    // never accept a device-local setting from elsewhere
    let synced: Vec<_> = own
        .iter()
        .filter(|(k, _)| !LOCAL_ONLY_SETTINGS.contains(&k.id.as_str()))
        .copied()
        .collect();
    let mut docs = rebuild_keyed(&synced);
    for id in LOCAL_ONLY_SETTINGS {
        if let Some(p) = previous.docs.get(*id) {
            docs.insert((*id).to_owned(), p.clone());
        }
    }
    docs
}

/// First free `_id` for `base`: `base` itself, else `base#2`, `base#3`, ...
fn free_id(docs: &BTreeMap<String, Value>, base: &str) -> String {
    let mut id = base.to_owned();
    let mut n = 2;
    while docs.contains_key(&id) {
        id = format!("{base}#{n}");
        n += 1;
    }
    id
}

fn set_id(doc: &mut Value, id: &str) {
    if let Some(obj) = doc.as_object_mut() {
        obj.insert("_id".into(), Value::String(id.to_owned()));
    }
}

/// The doc's `_id`, else one derived from its key: `_id:X` gives `X`, a video id itself.
fn history_doc_id<'a>(k: &'a EntryKey, doc: &'a Value) -> &'a str {
    match doc_id(doc) {
        "" => k.id.strip_prefix("_id:").unwrap_or(&k.id),
        id => id,
    }
}

fn rebuild_history(own: &OwnEntries, previous: &Datafile) -> BTreeMap<String, Value> {
    let mut local_ids: HashMap<&str, &str> = HashMap::new();
    for p in previous.docs.values() {
        if let Some(v) = id_field(p, "videoId") {
            local_ids.entry(v).or_insert_with(|| doc_id(p));
        }
    }
    // `_id`s kept by entries that do not adopt a local one: an adopter must not take them.
    let kept: HashSet<&str> = own
        .iter()
        .filter(|(k, _)| !local_ids.contains_key(k.id.as_str()))
        .map(|(k, d)| history_doc_id(k, d))
        .collect();
    let mut docs = BTreeMap::new();
    // As in `rebuild_keyed`, a non-object doc cannot be a NeDB line (unreachable once validated).
    for (k, doc) in own.iter().filter(|(_, d)| d.is_object()) {
        // Only the entry that owns the `videoId` key adopts the local `_id`;
        // duplicates (keyed by `_id`) keep theirs.
        let local = local_ids
            .get(k.id.as_str())
            .filter(|id| !kept.contains(*id));
        let base = local.map_or_else(|| history_doc_id(k, doc), |id| *id);
        // Last line of defence: never overwrite another doc, rename instead.
        let id = free_id(&docs, base);
        let mut doc = (*doc).clone();
        set_id(&mut doc, &id);
        docs.insert(id, doc);
    }
    docs
}

/// New playlist videos: numeric `timeAdded` (absent = 0), then item id.
fn playlist_new_order(a: &(String, Value), b: &(String, Value)) -> Ordering {
    let time = |v: &Value| v.get("timeAdded").and_then(Value::as_f64).unwrap_or(0.0);
    time(&a.1)
        .total_cmp(&time(&b.1))
        .then_with(|| a.0.cmp(&b.0))
}

/// New subscriptions: by name, then id.
fn subscription_new_order(a: &(String, Value), b: &(String, Value)) -> Ordering {
    let name = |v: &Value| str_field(v, "name").unwrap_or_default().to_owned();
    name(&a.1).cmp(&name(&b.1)).then_with(|| a.0.cmp(&b.0))
}

/// Items already in `previous` keep its order; new ones follow in `new_order`.
fn sort_children(children: &mut Children, previous: Option<&Vec<String>>, new_order: NewOrder) {
    let pos: HashMap<&str, usize> = previous
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(i, s)| (s.as_str(), i))
        .collect();
    children.sort_by(
        |a, b| match (pos.get(a.0.as_str()), pos.get(b.0.as_str())) {
            (Some(x), Some(y)) => x.cmp(y),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => new_order(a, b),
        },
    );
}

fn rebuild_parents(
    own: &OwnEntries,
    (parent_col, children_field): (Collection, &str),
    prev: &PreviousOrder,
    new_order: NewOrder,
) -> BTreeMap<String, Value> {
    let mut kids: BTreeMap<&str, Children> = BTreeMap::new();
    for (k, v) in own {
        if let (Some(p), true) = (&k.parent, k.collection != parent_col) {
            kids.entry(p)
                .or_default()
                .push((k.id.clone(), (*v).clone()));
        }
    }
    let mut docs = BTreeMap::new();
    for (k, meta) in own.iter().filter(|(k, _)| k.collection == parent_col) {
        let mut children = kids.remove(k.id.as_str()).unwrap_or_default();
        sort_children(&mut children, prev.get(&k.id), new_order);
        let mut doc: Map<String, Value> = meta.as_object().cloned().unwrap_or_default();
        // The key, not a foreign `_id`, names the doc (no overwrite on re-parse).
        doc.insert("_id".into(), Value::String(k.id.clone()));
        // A non-array value left in the meta doc by `extract` is preserved as is.
        if !children.is_empty() || !doc.contains_key(children_field) {
            let items = children.into_iter().map(|(_, v)| v).collect();
            doc.insert(children_field.to_owned(), Value::Array(items));
        }
        docs.insert(k.id.clone(), Value::Object(doc));
    }
    docs
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nedb::parse;
    use serde_json::json;

    fn key(collection: Collection, parent: Option<&str>, id: &str) -> EntryKey {
        EntryKey {
            collection,
            parent: parent.map(str::to_owned),
            id: id.to_owned(),
        }
    }

    fn df(docs: &[Value]) -> Datafile {
        let mut d = Datafile::default();
        for doc in docs {
            d.docs
                .insert(doc["_id"].as_str().unwrap().to_owned(), doc.clone());
        }
        d
    }

    fn fixture(kind: FileKind) -> Datafile {
        match kind {
            FileKind::History => df(&[
                json!({"_id":"h1","videoId":"v1","title":"A","watchProgress":12.5,"timeWatched":1700000000000_i64,"lengthSeconds":300}),
                json!({"_id":"h2","videoId":"v2","title":"B","watchProgress":0,"timeWatched":1700000100000_i64}),
            ]),
            FileKind::Playlists => df(&[
                json!({"_id":"p1","playlistName":"Fav","protected":false,"videos":[
                {"videoId":"v1","title":"A","timeAdded":1000,"playlistItemId":"i1"},
                {"videoId":"v2","title":"B","timeAdded":2000,"playlistItemId":"i2"}]}),
            ]),
            FileKind::Profiles => df(&[json!({"_id":"allChannels","name":"All","subscriptions":[
                {"id":"c2","name":"Zed","thumbnail":"z.png"},
                {"id":"c1","name":"Alpha","thumbnail":"a.png"}]})]),
            FileKind::Settings => df(&[
                json!({"_id":"currentLocale","value":"fr"}),
                json!({"_id":"proxyPort","value":"9050"}),
                json!({"_id":"bounds","value":{"x":1,"y":2}}),
            ]),
            FileKind::SearchHistory => {
                df(&[json!({"_id":"cats","lastUpdatedAt":1700000000000_i64})])
            }
        }
    }

    #[test]
    fn file_names_are_pinned() {
        let names: Vec<_> = FileKind::ALL.iter().map(|k| k.file_name()).collect();
        assert_eq!(
            names,
            [
                "history.db",
                "playlists.db",
                "profiles.db",
                "settings.db",
                "search-history.db"
            ]
        );
    }

    #[test]
    fn history_entries_sharing_an_id_are_both_kept() {
        let mut e = Entries::new();
        for (v, n) in [("v1", 1), ("v2", 2)] {
            e.insert(
                key(Collection::History, None, v),
                json!({"_id":"X","videoId":v,"n":n}),
            );
        }
        let out = rebuild(FileKind::History, &e, &Datafile::default());
        assert_eq!(out.docs.len(), 2);
        assert_eq!(out.docs["X"]["n"], 1);
        assert_eq!(out.docs["X#2"], json!({"_id":"X#2","videoId":"v2","n":2}));
    }

    #[test]
    fn roundtrip_is_identity_for_every_kind() {
        for k in FileKind::ALL {
            let d = fixture(k);
            let e = extract(k, &d);
            assert!(!e.is_empty(), "{k:?}");
            assert_eq!(extract(k, &rebuild(k, &e, &d)), e, "{k:?}");
            // Fixtures are in canonical order, so the datafile itself is identical too.
            assert_eq!(rebuild(k, &e, &d).docs, d.docs, "{k:?}");
        }
    }

    #[test]
    fn history_adoption_never_collides_with_a_kept_duplicate_id() {
        let previous = df(&[json!({"_id":"Y","videoId":"v"})]);
        let mut e = Entries::new();
        e.insert(
            key(Collection::History, None, "v"),
            json!({"_id":"R","videoId":"v","n":1}),
        );
        e.insert(
            key(Collection::History, None, "_id:Y"),
            json!({"_id":"Y","videoId":"v","n":2}),
        );
        let out = rebuild(FileKind::History, &e, &previous);
        assert_eq!(out.docs.len(), 2);
        assert_eq!(out.docs["R"]["n"], 1);
        assert_eq!(out.docs["Y"]["n"], 2);
    }

    #[test]
    fn history_keeps_local_id_for_same_video() {
        let previous = df(&[json!({"_id":"L","videoId":"v1"})]);
        let mut e = Entries::new();
        e.insert(
            key(Collection::History, None, "v1"),
            json!({"_id":"R","videoId":"v1","watchProgress":42}),
        );
        let out = rebuild(FileKind::History, &e, &previous);
        assert_eq!(out.docs.len(), 1);
        assert_eq!(
            out.docs["L"],
            json!({"_id":"L","videoId":"v1","watchProgress":42})
        );
    }

    #[test]
    fn playlist_keeps_previous_order_then_new_by_time_added_and_drops_orphans() {
        // previous order (by hand) differs from timeAdded order and must be kept.
        let previous = df(&[json!({"_id":"p","videos":[
            {"playlistItemId":"late","timeAdded":9},
            {"playlistItemId":"early","timeAdded":1}]})]);
        let mut e = Entries::new();
        e.insert(
            key(Collection::Playlists, None, "p"),
            json!({"_id":"p","playlistName":"x"}),
        );
        for (id, t) in [
            ("early", Some(1)),
            ("b", Some(5)),
            ("a", Some(5)),
            ("z", None),
            ("late", Some(9)),
            ("c", Some(2)),
        ] {
            let mut v = json!({"playlistItemId": id});
            if let Some(t) = t {
                v["timeAdded"] = json!(t);
            }
            e.insert(key(Collection::PlaylistItems, Some("p"), id), v);
        }
        e.insert(
            key(Collection::PlaylistItems, Some("gone"), "o"),
            json!({"playlistItemId":"o"}),
        );
        let out = rebuild(FileKind::Playlists, &e, &previous);
        assert_eq!(out.docs.len(), 1);
        assert_eq!(
            item_ids(&out.docs["p"], "videos", "playlistItemId"),
            ["late", "early", "z", "c", "a", "b"]
        );
    }

    fn item_ids<'a>(doc: &'a Value, field: &str, id: &str) -> Vec<&'a str> {
        doc[field]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v[id].as_str().unwrap())
            .collect()
    }

    fn assert_stable(kind: FileKind, d: &Datafile, expected_entries: usize) {
        let e = extract(kind, d);
        assert_eq!(e.len(), expected_entries);
        assert_eq!(extract(kind, &rebuild(kind, &e, d)), e);
        assert_eq!(rebuild(kind, &e, d).docs, d.docs);
    }

    #[test]
    fn duplicate_history_video_ids_are_all_kept() {
        let d = df(&[
            json!({"_id":"a","videoId":"v","watchProgress":1}),
            json!({"_id":"b","videoId":"v","watchProgress":2}),
        ]);
        let e = extract(FileKind::History, &d);
        assert!(e.keys().any(|k| k.id == "v"));
        assert!(e.keys().any(|k| k.id == "_id:b"));
        assert_stable(FileKind::History, &d, 2);
    }

    #[test]
    fn duplicate_playlist_videos_are_all_kept() {
        let d = df(&[json!({"_id":"p","videos":[
            {"videoId":"v","n":1},{"videoId":"v","n":2},{"videoId":"v","n":3},
            {"playlistItemId":"i","n":4},{"playlistItemId":"i","n":5}]})]);
        assert_stable(FileKind::Playlists, &d, 6);
    }

    #[test]
    fn duplicate_and_keyless_subscriptions_are_all_kept() {
        let d = df(&[json!({"_id":"P","subscriptions":[
            {"id":"c","name":"A"},{"id":"c","name":"B"},{"name":"no id"},{"name":"no id"}]})]);
        let e = extract(FileKind::Profiles, &d);
        assert!(e.keys().any(|k| k.id.starts_with("json:")));
        assert_stable(FileKind::Profiles, &d, 5);
    }

    #[test]
    fn non_array_children_stay_in_the_parent_doc() {
        for (kind, field) in [
            (FileKind::Playlists, "videos"),
            (FileKind::Profiles, "subscriptions"),
        ] {
            let d = df(&[json!({"_id":"x", field: "oops"})]);
            assert_stable(kind, &d, 1);
        }
    }

    #[test]
    fn rebuild_ignores_local_only_settings_from_entries() {
        let mut e = Entries::new();
        e.insert(
            key(Collection::Settings, None, "proxyPassword"),
            json!({"_id":"proxyPassword","value":"remote"}),
        );
        e.insert(
            key(Collection::Settings, None, "currentLocale"),
            json!({"_id":"currentLocale","value":"fr"}),
        );
        let out = rebuild(FileKind::Settings, &e, &Datafile::default());
        assert!(!out.docs.contains_key("proxyPassword"));
        assert!(out.docs.contains_key("currentLocale"));

        let previous = df(&[json!({"_id":"proxyPassword","value":"mine"})]);
        let out = rebuild(FileKind::Settings, &e, &previous);
        assert_eq!(out.docs["proxyPassword"]["value"], "mine");
    }

    #[test]
    fn settings_and_search_history_are_keyed_by_entry_id() {
        for (kind, col) in [
            (FileKind::Settings, Collection::Settings),
            (FileKind::SearchHistory, Collection::SearchHistory),
        ] {
            let mut e = Entries::new();
            e.insert(key(col, None, "k"), json!({"value":1}));
            let out = rebuild(kind, &e, &Datafile::default());
            assert_eq!(out.docs["k"], json!({"_id":"k","value":1}));
        }
    }

    #[test]
    fn new_subscriptions_appended_after_existing_order() {
        let previous = df(&[json!({"_id":"P","subscriptions":[{"id":"c2"},{"id":"c1"}]})]);
        let mut e = Entries::new();
        e.insert(key(Collection::Profiles, None, "P"), json!({"_id":"P"}));
        for (id, name) in [
            ("c1", "A"),
            ("n2", "Beta"),
            ("c2", "B"),
            ("n1", "Beta"),
            ("orphan", "Q"),
        ] {
            let parent = if id == "orphan" { "nope" } else { "P" };
            e.insert(
                key(Collection::Subscriptions, Some(parent), id),
                json!({"id": id, "name": name}),
            );
        }
        let out = rebuild(FileKind::Profiles, &e, &previous);
        assert_eq!(out.docs.len(), 1);
        let ids: Vec<_> = out.docs["P"]["subscriptions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["c2", "c1", "n1", "n2"]);
    }

    #[test]
    fn local_only_settings_are_never_extracted_but_survive_rebuild() {
        let previous = fixture(FileKind::Settings);
        let e = extract(FileKind::Settings, &previous);
        assert_eq!(e.len(), 1);
        assert!(e.keys().all(|k| k.id == "currentLocale"));
        let out = rebuild(FileKind::Settings, &Entries::new(), &previous);
        assert_eq!(out.docs.len(), 2);
        assert_eq!(out.docs["proxyPort"], previous.docs["proxyPort"]);
        assert_eq!(out.docs["bounds"], previous.docs["bounds"]);
        assert!(!out.docs.contains_key("currentLocale"));
    }

    #[test]
    fn doc_without_video_id_is_kept() {
        let d = df(&[json!({"_id":"x","title":"no id"})]);
        let e = extract(FileKind::History, &d);
        assert_eq!(e.keys().next().unwrap().id, "_id:x");
        assert_eq!(rebuild(FileKind::History, &e, &d), d);
    }

    fn edge_files() -> Vec<(FileKind, Datafile)> {
        let long = "q".repeat(300);
        vec![
            (
                FileKind::SearchHistory,
                df(&[json!({"_id": long, "lastUpdatedAt": 1})]),
            ),
            (
                FileKind::History,
                df(&[json!({"_id":"h","videoId":"","title":"t"})]),
            ),
            (
                FileKind::Playlists,
                df(&[json!({"_id":"p","videos":[
                    "just a string", null, {"videoId":"","playlistItemId":"","title":"x"},
                    {"title": "t".repeat(3000)}]})]),
            ),
            (
                FileKind::Profiles,
                df(&[json!({"_id":"P","subscriptions":[
                    {"id":"","name":"n".repeat(3000)}, 7, null]})]),
            ),
        ]
    }

    #[test]
    fn every_entry_extracted_from_edge_data_is_a_valid_change() {
        for (kind, d) in edge_files() {
            let e = extract(kind, &d);
            for c in crate::merge::first_sync_changes(&e, uuid::Uuid::from_u128(2)) {
                assert!(c.is_valid(), "{kind:?} {:?}", c.key);
            }
            assert_eq!(extract(kind, &rebuild(kind, &e, &d)), e, "{kind:?}");
        }
    }

    #[test]
    fn empty_ids_count_as_missing_and_fallback_keys_are_hashes() {
        let ids: Vec<_> = edge_files()
            .into_iter()
            .flat_map(|(kind, d)| extract(kind, &d).into_keys())
            .map(|k| k.id)
            .collect();
        assert!(ids.contains(&"_id:h".to_owned()), "{ids:?}");
        let hashes: Vec<_> = ids.iter().filter(|id| id.starts_with("json:")).collect();
        // 3 playlist items and 2 subscriptions: the nulls are dropped
        assert_eq!(hashes.len(), 5, "{ids:?}");
        assert_eq!(ids.len(), 1 + 1 + 1 + 3 + 1 + 2, "{ids:?}");
        for h in hashes {
            let hex = &h["json:".len()..];
            assert_eq!(hex.len(), 64, "{h}");
            assert!(
                hex.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')),
                "{h}"
            );
        }
        // same item, same key on every device
        assert_eq!(
            json_key(&json!({"a": 1})),
            "json:015abd7f5cc57a2dd94b7590f04ad8084273905ee33ec5cebeae62276a97f862"
        );
    }

    #[test]
    fn a_foreign_id_never_overwrites_another_doc() {
        for (kind, col, other) in [
            (
                FileKind::SearchHistory,
                Collection::SearchHistory,
                json!({}),
            ),
            (FileKind::Settings, Collection::Settings, json!({})),
            (
                FileKind::Playlists,
                Collection::Playlists,
                json!({"videos":[]}),
            ),
            (
                FileKind::Profiles,
                Collection::Profiles,
                json!({"subscriptions":[]}),
            ),
        ] {
            let mut e = Entries::new();
            let mut liar = other.clone();
            liar["_id"] = json!("b");
            e.insert(key(col, None, "a"), liar);
            let mut b = other.clone();
            b["_id"] = json!("b");
            e.insert(key(col, None, "b"), b);
            let out = rebuild(kind, &e, &Datafile::default());
            assert_eq!(out.docs["a"]["_id"], "a", "{kind:?}");
            assert_eq!(out.docs["b"]["_id"], "b", "{kind:?}");
            let lines = crate::nedb::serialize(&out);
            assert_eq!(parse(&lines).unwrap().docs.len(), 2, "{kind:?}");
        }
    }

    #[test]
    fn history_doc_without_id_is_named_from_its_key() {
        let mut e = Entries::new();
        e.insert(
            key(Collection::History, None, "v1"),
            json!({"videoId":"v1"}),
        );
        e.insert(key(Collection::History, None, "_id:X"), json!({"t":1}));
        e.insert(
            key(Collection::History, None, "_id:Y"),
            json!({"_id":"","t":2}),
        );
        let out = rebuild(FileKind::History, &e, &Datafile::default());
        let ids: Vec<_> = out
            .docs
            .iter()
            .map(|(k, d)| (k.as_str(), d["_id"].clone()))
            .collect();
        assert_eq!(
            ids,
            [("X", json!("X")), ("Y", json!("Y")), ("v1", json!("v1"))]
        );
    }

    #[test]
    fn non_object_top_level_docs_are_not_written() {
        for (kind, col) in [
            (FileKind::History, Collection::History),
            (FileKind::SearchHistory, Collection::SearchHistory),
            (FileKind::Settings, Collection::Settings),
        ] {
            let mut e = Entries::new();
            e.insert(key(col, None, "s"), json!("a string"));
            e.insert(key(col, None, "o"), json!({"_id":"o"}));
            let out = rebuild(kind, &e, &Datafile::default());
            assert_eq!(out.docs.keys().collect::<Vec<_>>(), ["o"], "{kind:?}");
        }
    }

    #[test]
    fn keyless_children_are_kept_and_indexes_copied() {
        let text = "{\"_id\":\"p\",\"videos\":[{\"videoId\":\"v\"},{\"t\":1}]}\n{\"$$indexCreated\":{\"fieldName\":\"x\"}}\n";
        let d = parse(text).unwrap();
        let e = extract(FileKind::Playlists, &d);
        assert_eq!(e.len(), 3);
        let out = rebuild(FileKind::Playlists, &e, &d);
        assert_eq!(out.docs["p"]["videos"].as_array().unwrap().len(), 2);
        assert_eq!(out.indexes, d.indexes);
    }
}
