use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::model::{Collection, Entries, EntryKey, FileKind, LOCAL_ONLY_SETTINGS};
use crate::nedb::Datafile;

fn str_field<'a>(doc: &'a Value, field: &str) -> Option<&'a str> {
    doc.get(field).and_then(Value::as_str)
}

fn doc_id(doc: &Value) -> &str {
    str_field(doc, "_id").unwrap_or_default()
}

/// Key of a history doc; docs without `videoId` fall back to their `_id`.
fn history_id(doc: &Value) -> String {
    str_field(doc, "videoId").map_or_else(|| format!("_id:{}", doc_id(doc)), str::to_owned)
}

fn playlist_item_id(item: &Value) -> String {
    str_field(item, "playlistItemId")
        .map(str::to_owned)
        .or_else(|| str_field(item, "videoId").map(|v| format!("video:{v}")))
        .unwrap_or_else(|| format!("json:{item}"))
}

fn subscription_id(sub: &Value) -> String {
    str_field(sub, "id").map_or_else(|| format!("json:{sub}"), str::to_owned)
}

fn key(collection: Collection, parent: Option<&str>, id: String) -> EntryKey {
    EntryKey {
        collection,
        parent: parent.map(str::to_owned),
        id,
    }
}

/// Splits a parent doc into (doc without `children`, child items).
fn split_children(doc: &Value, children: &str) -> (Value, Vec<Value>) {
    let mut meta = doc.clone();
    let items = match meta.as_object_mut().and_then(|m| m.remove(children)) {
        Some(Value::Array(a)) => a,
        _ => Vec::new(),
    };
    (meta, items)
}

pub fn extract(kind: FileKind, d: &Datafile) -> Entries {
    let mut out = Entries::new();
    for (id, doc) in &d.docs {
        match kind {
            FileKind::History => {
                out.insert(key(Collection::History, None, history_id(doc)), doc.clone());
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
    let (meta, items) = split_children(doc, children);
    out.insert(key(parent_col, None, id.to_owned()), meta);
    for item in items {
        out.insert(key(child_col, Some(id), child_id(&item)), item);
    }
}

type Children = Vec<(String, Value)>;
/// Child ids of each parent in `previous`, in file order.
type PreviousOrder = BTreeMap<String, Vec<String>>;

pub fn rebuild(kind: FileKind, entries: &Entries, previous: &Datafile) -> Datafile {
    let mine = kind.collections();
    let own = || entries.iter().filter(|(k, _)| mine.contains(&k.collection));
    let mut docs: BTreeMap<String, Value> = BTreeMap::new();
    match kind {
        FileKind::History => {
            for (_, doc) in own() {
                let mut doc = doc.clone();
                let local = str_field(&doc, "videoId").and_then(|v| {
                    previous
                        .docs
                        .values()
                        .find(|p| str_field(p, "videoId") == Some(v))
                });
                if let (Some(p), Some(obj)) = (local, doc.as_object_mut()) {
                    obj.insert("_id".into(), p["_id"].clone());
                }
                docs.insert(doc_id(&doc).to_owned(), doc);
            }
        }
        FileKind::Playlists => rebuild_parents(
            &mut docs,
            own(),
            Collection::Playlists,
            "videos",
            playlist_order,
            &PreviousOrder::new(),
        ),
        FileKind::Profiles => {
            let prev: PreviousOrder = previous
                .docs
                .iter()
                .map(|(id, d)| {
                    let (_, subs) = split_children(d, "subscriptions");
                    (id.clone(), subs.iter().map(subscription_id).collect())
                })
                .collect();
            rebuild_parents(
                &mut docs,
                own(),
                Collection::Profiles,
                "subscriptions",
                sub_order,
                &prev,
            );
        }
        FileKind::Settings | FileKind::SearchHistory => {
            for (_, doc) in own() {
                docs.insert(doc_id(doc).to_owned(), doc.clone());
            }
            if kind == FileKind::Settings {
                for id in LOCAL_ONLY_SETTINGS {
                    if let Some(p) = previous.docs.get(*id) {
                        docs.insert((*id).to_owned(), p.clone());
                    }
                }
            }
        }
    }
    Datafile {
        docs,
        indexes: previous.indexes.clone(),
    }
}

/// Playlist videos: numeric `timeAdded` (absent = 0), then item id.
fn playlist_order(_parent: &str, children: &mut Children, _prev: &PreviousOrder) {
    let time = |v: &Value| v.get("timeAdded").and_then(Value::as_f64).unwrap_or(0.0);
    children.sort_by(|(ia, a), (ib, b)| time(a).total_cmp(&time(b)).then_with(|| ia.cmp(ib)));
}

/// Known subscriptions keep `previous` order; new ones follow, sorted by name then id.
fn sub_order(parent: &str, children: &mut Children, prev: &PreviousOrder) {
    let known = prev.get(parent);
    children.sort_by_key(
        |(id, v)| match known.and_then(|k| k.iter().position(|x| x == id)) {
            Some(p) => (p, String::new(), String::new()),
            None => (
                usize::MAX,
                str_field(v, "name").unwrap_or_default().to_owned(),
                id.clone(),
            ),
        },
    );
}

fn rebuild_parents<'a>(
    docs: &mut BTreeMap<String, Value>,
    own: impl Iterator<Item = (&'a EntryKey, &'a Value)>,
    parent_col: Collection,
    children_field: &str,
    order: fn(&str, &mut Children, &PreviousOrder),
    prev: &PreviousOrder,
) {
    let mut kids: BTreeMap<&str, Children> = BTreeMap::new();
    let mut parents: Vec<(&str, &Value)> = Vec::new();
    for (k, v) in own {
        if k.collection == parent_col {
            parents.push((&k.id, v));
        } else if let Some(p) = &k.parent {
            kids.entry(p).or_default().push((k.id.clone(), v.clone()));
        }
    }
    for (id, meta) in parents {
        let mut children = kids.remove(id).unwrap_or_default();
        order(id, &mut children, prev);
        let mut doc: Map<String, Value> = meta.as_object().cloned().unwrap_or_default();
        doc.insert(
            children_field.to_owned(),
            Value::Array(children.into_iter().map(|(_, v)| v).collect()),
        );
        docs.insert(id.to_owned(), Value::Object(doc));
    }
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
    fn playlist_items_sorted_by_time_added_and_orphans_dropped() {
        let mut e = Entries::new();
        e.insert(
            key(Collection::Playlists, None, "p"),
            json!({"_id":"p","playlistName":"x"}),
        );
        for (id, t) in [("b", Some(5)), ("a", Some(5)), ("z", None), ("c", Some(1))] {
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
        let out = rebuild(FileKind::Playlists, &e, &Datafile::default());
        assert_eq!(out.docs.len(), 1);
        let ids: Vec<_> = out.docs["p"]["videos"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["playlistItemId"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["z", "c", "a", "b"]);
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
