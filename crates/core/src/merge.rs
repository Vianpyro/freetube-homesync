use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::api::{MAX_DOC_BYTES, MAX_KEY_CHARS};
use crate::model::{Collection, Entries, EntryKey};

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(deny_unknown_fields)]
pub struct Change {
    pub id: Uuid,
    pub key: EntryKey,
    /// Required, `null` for a deletion: a misspelled field must not read as one.
    #[serde(deserialize_with = "present")]
    pub doc: Option<Value>,
    pub changed_at: i64,
    pub device_id: Uuid,
}

/// `deserialize_with` makes serde require the field even though it is an `Option`.
fn present<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    Option::deserialize(d)
}

#[derive(Clone, PartialEq, Debug)]
pub struct Versioned {
    pub doc: Option<Value>,
    pub changed_at: i64,
    pub device_id: Uuid,
}

fn valid_key_part(s: &str) -> bool {
    (1..=MAX_KEY_CHARS).contains(&s.chars().count())
}

fn takes_parent(c: Collection) -> bool {
    matches!(c, Collection::PlaylistItems | Collection::Subscriptions)
}

fn valid_key(key: &EntryKey) -> bool {
    let parent_ok = match &key.parent {
        Some(p) => takes_parent(key.collection) && valid_key_part(p),
        None => !takes_parent(key.collection),
    };
    parent_ok && valid_key_part(&key.id)
}

/// `None` is a deletion; a `Some(null)` doc would serialize as one, so it is refused.
/// A top-level doc becomes a NeDB line, which must be an object; child items may be anything.
fn valid_doc(collection: Collection, doc: Option<&Value>) -> bool {
    match doc {
        None => true,
        Some(d) if !d.is_object() && !takes_parent(collection) => false,
        Some(Value::Null) => false,
        Some(d) => serde_json::to_vec(d).is_ok_and(|v| v.len() <= MAX_DOC_BYTES),
    }
}

impl Change {
    /// Last-write-wins: later `changed_at` wins, `device_id` breaks ties.
    pub fn beats(&self, current: &Versioned) -> bool {
        (self.changed_at, self.device_id) > (current.changed_at, current.device_id)
    }

    /// What the server accepts: key `id` (and `parent`, present exactly for child collections)
    /// of 1..=`MAX_KEY_CHARS` chars, and a doc that is `None` or, of at most `MAX_DOC_BYTES`
    /// serialized, an object (top-level collections) or any non-null JSON value (child items).
    pub fn is_valid(&self) -> bool {
        valid_key(&self.key) && valid_doc(self.key.collection, self.doc.as_ref())
    }
}

/// Entries added, changed (`Some`) or removed (`None`) between `base` and `current`, in key order.
pub fn diff(base: &Entries, current: &Entries) -> Vec<(EntryKey, Option<Value>)> {
    let mut out: Vec<_> = current
        .iter()
        .filter(|(k, v)| base.get(*k) != Some(*v))
        .map(|(k, v)| (k.clone(), Some(v.clone())))
        .chain(
            base.keys()
                .filter(|k| !current.contains_key(*k))
                .map(|k| (k.clone(), None)),
        )
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// First sync: one change per local entry, all with `changed_at = 0` so the server's version
/// wins every conflict; the client then applies the returned `superseded` to its files.
pub fn first_sync_changes(local: &Entries, device_id: Uuid) -> Vec<Change> {
    local
        .iter()
        .map(|(k, v)| new_change(k.clone(), Some(v.clone()), device_id, 0))
        .collect()
}

/// Normal cycle: the output of [`diff`] as changes stamped `changed_at` (ms since the epoch,
/// the time of the local edit) by `device_id`; `None` docs are deletions.
pub fn changes_from_diff(
    diff: Vec<(EntryKey, Option<Value>)>,
    device_id: Uuid,
    changed_at: i64,
) -> Vec<Change> {
    diff.into_iter()
        .map(|(key, doc)| new_change(key, doc, device_id, changed_at))
        .collect()
}

fn new_change(key: EntryKey, doc: Option<Value>, device_id: Uuid, changed_at: i64) -> Change {
    Change {
        id: Uuid::new_v4(),
        key,
        doc,
        changed_at,
        device_id,
    }
}

pub fn apply_pulled(entries: &mut Entries, changes: &[Change]) {
    for c in changes {
        match &c.doc {
            Some(doc) => entries.insert(c.key.clone(), doc.clone()),
            None => entries.remove(&c.key),
        };
    }
}

/// Entries every FreeTube install recreates (the protected playlists, the `allChannels`
/// profile): a reinstall keeps them, so they say nothing about mass deletions.
fn recreated(key: &EntryKey, doc: &Value) -> bool {
    match key.collection {
        Collection::Playlists => doc["protected"] == true,
        Collection::Profiles => key.id == "allChannels",
        _ => false,
    }
}

/// Collections whose every `base` entry is deleted, or with at least `min_entries` in `base`
/// whose deletions exceed `max_ratio` of them. Entries a reinstall recreates are not counted.
pub fn mass_deletions(
    base: &Entries,
    diff: &[(EntryKey, Option<Value>)],
    min_entries: usize,
    max_ratio: f64,
) -> Vec<Collection> {
    let count = |it: &mut dyn Iterator<Item = &EntryKey>| {
        it.filter(|k| !base.get(*k).is_some_and(|doc| recreated(k, doc)))
            .fold(BTreeMap::new(), |mut m, k| {
                *m.entry(k.collection).or_insert(0usize) += 1;
                m
            })
    };
    let totals = count(&mut base.keys());
    let deleted = count(&mut diff.iter().filter(|(_, d)| d.is_none()).map(|(k, _)| k));
    totals
        .into_iter()
        .filter(|(c, n)| {
            let d = deleted.get(c).copied().unwrap_or(0);
            // emptied: small collections (a few playlists) need the guard most
            d == *n || (*n >= min_entries && d as f64 / *n as f64 > max_ratio)
        })
        .map(|(c, _)| c)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Collection, Entries, EntryKey};
    use serde_json::{Value, json};
    use uuid::Uuid;

    fn key(c: Collection, id: &str) -> EntryKey {
        EntryKey {
            collection: c,
            parent: None,
            id: id.into(),
        }
    }

    fn change(doc: Option<Value>, at: i64, dev: u128) -> Change {
        Change {
            id: Uuid::from_u128(1),
            key: key(Collection::History, "a"),
            doc,
            changed_at: at,
            device_id: Uuid::from_u128(dev),
        }
    }

    fn versioned(at: i64, dev: u128) -> Versioned {
        Versioned {
            doc: None,
            changed_at: at,
            device_id: Uuid::from_u128(dev),
        }
    }

    #[test]
    fn later_change_beats_and_device_id_breaks_ties() {
        let c = change(None, 10, 5);
        assert!(c.beats(&versioned(9, 9)));
        assert!(!c.beats(&versioned(11, 1)));
        assert!(c.beats(&versioned(10, 4)));
        assert!(!c.beats(&versioned(10, 6)));
        assert!(!c.beats(&versioned(10, 5)));
    }

    #[test]
    fn diff_reports_added_changed_deleted_only() {
        let (a, b, c, d) = (
            key(Collection::History, "a"),
            key(Collection::History, "b"),
            key(Collection::History, "c"),
            key(Collection::History, "d"),
        );
        let base: Entries = [
            (a.clone(), json!(1)),
            (b.clone(), json!(2)),
            (c.clone(), json!(3)),
        ]
        .into();
        let current: Entries =
            [(a, json!(1)), (b.clone(), json!(20)), (d.clone(), json!(4))].into();
        assert_eq!(
            diff(&base, &current),
            vec![(b, Some(json!(20))), (c, None), (d, Some(json!(4)))]
        );
    }

    #[test]
    fn apply_pulled_then_diff_against_server_view_is_empty() {
        let a = key(Collection::History, "a");
        let b = key(Collection::History, "b");
        let mut entries: Entries = [(a.clone(), json!(1)), (b.clone(), json!(2))].into();
        let changes = [
            Change {
                key: a.clone(),
                ..change(Some(json!(10)), 1, 1)
            },
            Change {
                key: b.clone(),
                ..change(None, 1, 1)
            },
            Change {
                key: key(Collection::History, "z"),
                ..change(Some(json!(9)), 1, 1)
            },
        ];
        apply_pulled(&mut entries, &changes);
        let server: Entries = [(a, json!(10)), (key(Collection::History, "z"), json!(9))].into();
        assert!(diff(&server, &entries).is_empty());
    }

    #[test]
    fn change_json_shape_is_stable() {
        let c = Change {
            id: Uuid::from_u128(1),
            key: EntryKey {
                collection: Collection::PlaylistItems,
                parent: Some("p1".into()),
                id: "i1".into(),
            },
            doc: None,
            changed_at: 1_764_300_000_000,
            device_id: Uuid::from_u128(2),
        };
        assert_eq!(
            serde_json::to_string(&c).unwrap(),
            r#"{"id":"00000000-0000-0000-0000-000000000001","key":{"collection":"playlist_items","parent":"p1","id":"i1"},"doc":null,"changed_at":1764300000000,"device_id":"00000000-0000-0000-0000-000000000002"}"#
        );
    }

    fn keyed(c: Collection, parent: Option<&str>, id: &str, doc: Option<Value>) -> Change {
        Change {
            key: EntryKey {
                collection: c,
                parent: parent.map(str::to_owned),
                id: id.into(),
            },
            ..change(doc, 1, 1)
        }
    }

    #[test]
    fn is_valid_checks_key_parts_parent_and_doc() {
        let max = "x".repeat(MAX_KEY_CHARS);
        let over = "x".repeat(MAX_KEY_CHARS + 1);
        // docs of exactly MAX_DOC_BYTES once serialized: quotes and `{"k":}` count
        let fits = json!("x".repeat(MAX_DOC_BYTES - 2));
        let too_big = json!("x".repeat(MAX_DOC_BYTES - 1));
        let obj_fits = json!({"k": "x".repeat(MAX_DOC_BYTES - 8)});
        let obj_too_big = json!({"k": "x".repeat(MAX_DOC_BYTES - 7)});
        let (h, st) = (Collection::History, Collection::Settings);
        let (pi, subs) = (Collection::PlaylistItems, Collection::Subscriptions);
        for ok in [
            keyed(h, None, &max, Some(json!({}))),
            keyed(h, None, "é", None),
            keyed(h, None, "i", Some(obj_fits)),
            keyed(pi, Some("p"), "i", Some(json!([1]))),
            keyed(pi, Some("p"), "i", Some(json!("s"))),
            keyed(subs, Some("p"), "i", Some(json!(3))),
            keyed(subs, Some("p"), "i", Some(json!(false))),
            keyed(pi, Some("p"), "i", Some(fits)),
            keyed(pi, Some("p"), "i", None),
            keyed(subs, Some(&max), "i", None),
        ] {
            assert!(ok.is_valid(), "{ok:?}");
        }
        for bad in [
            keyed(h, None, "", None),
            keyed(h, None, &over, None),
            keyed(h, Some("p"), "i", None),
            keyed(pi, None, "i", None),
            keyed(subs, None, "i", None),
            keyed(pi, Some(""), "i", None),
            keyed(pi, Some(&over), "i", None),
            keyed(h, None, "i", Some(Value::Null)),
            keyed(pi, Some("p"), "i", Some(Value::Null)),
            keyed(h, None, "i", Some(obj_too_big)),
            keyed(pi, Some("p"), "i", Some(too_big)),
            keyed(h, None, "i", Some(json!("s"))),
            keyed(st, None, "i", Some(json!("s"))),
            keyed(h, None, "i", Some(json!([1]))),
        ] {
            assert!(!bad.is_valid(), "{:?}", bad.key);
        }
    }

    #[test]
    fn change_json_must_name_doc_and_nothing_unknown() {
        let good = r#"{"id":"00000000-0000-0000-0000-000000000001","key":{"collection":"history","id":"a"},"doc":null,"changed_at":1,"device_id":"00000000-0000-0000-0000-000000000002"}"#;
        let c: Change = serde_json::from_str(good).unwrap();
        assert_eq!((c.key.parent, c.doc), (None, None));
        let with_doc = good.replace(r#""doc":null"#, r#""doc":{"x":1}"#);
        let c: Change = serde_json::from_str(&with_doc).unwrap();
        assert_eq!(c.doc, Some(json!({"x":1})));
        for bad in [
            good.replace(r#""doc":null"#, r#""dco":null"#),
            good.replace(r#""doc":null,"#, ""),
            good.replace(r#""changed_at""#, r#""extra":1,"changed_at""#),
            good.replace(r#""id":"a""#, r#""id":"a","parnet":"p""#),
        ] {
            assert!(serde_json::from_str::<Change>(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn mass_deletion_flags_only_large_collections_over_ratio() {
        let mut base = Entries::new();
        for i in 0..40 {
            base.insert(key(Collection::History, &i.to_string()), json!(i));
        }
        for i in 0..6 {
            base.insert(key(Collection::SearchHistory, &i.to_string()), json!(i));
        }
        let mut d: Vec<_> = (0..30)
            .map(|i| (key(Collection::History, &i.to_string()), None))
            .collect();
        d.extend((0..5).map(|i| (key(Collection::SearchHistory, &i.to_string()), None)));
        d.push((key(Collection::Settings, "x"), Some(json!(1))));
        assert_eq!(
            mass_deletions(&base, &d, 20, 0.5),
            vec![Collection::History]
        );
        // exactly at the ratio is not flagged
        assert!(mass_deletions(&base, &d[..20], 20, 0.5).is_empty());
    }

    fn base_of(c: Collection, n: usize) -> Entries {
        (0..n).map(|i| (key(c, &i.to_string()), json!(i))).collect()
    }

    fn deleting(c: Collection, n: usize) -> Vec<(EntryKey, Option<Value>)> {
        (0..n).map(|i| (key(c, &i.to_string()), None)).collect()
    }

    #[test]
    fn first_sync_sends_every_entry_with_the_oldest_timestamp() {
        let (a, b) = (key(Collection::History, "a"), key(Collection::History, "b"));
        let local: Entries = [(a.clone(), json!(1)), (b.clone(), json!(2))].into();
        let dev = Uuid::from_u128(7);
        let out = first_sync_changes(&local, dev);
        let shape: Vec<_> = out
            .iter()
            .map(|c| (c.key.clone(), c.doc.clone(), c.changed_at, c.device_id))
            .collect();
        assert_eq!(
            shape,
            vec![(a, Some(json!(1)), 0, dev), (b, Some(json!(2)), 0, dev)]
        );
        assert_ne!(out[0].id, out[1].id);
    }

    #[test]
    fn changes_from_diff_keeps_keys_docs_and_deletions() {
        let (a, b) = (key(Collection::History, "a"), key(Collection::History, "b"));
        let dev = Uuid::from_u128(7);
        let out = changes_from_diff(
            vec![(a.clone(), Some(json!(1))), (b.clone(), None)],
            dev,
            42,
        );
        let shape: Vec<_> = out
            .iter()
            .map(|c| (c.key.clone(), c.doc.clone(), c.changed_at, c.device_id))
            .collect();
        assert_eq!(
            shape,
            vec![(a, Some(json!(1)), 42, dev), (b, None, 42, dev)]
        );
        assert_ne!(out[0].id, out[1].id);
    }

    #[test]
    fn emptying_a_small_collection_is_flagged() {
        let base = base_of(Collection::Playlists, 2);
        let pl = vec![Collection::Playlists];
        assert_eq!(
            mass_deletions(&base, &deleting(Collection::Playlists, 2), 20, 0.5),
            pl
        );
        assert!(mass_deletions(&base, &deleting(Collection::Playlists, 1), 20, 0.5).is_empty());
        assert!(mass_deletions(&Entries::new(), &[], 20, 0.5).is_empty());
    }

    #[test]
    fn entries_a_reinstall_recreates_do_not_count() {
        let mut base = base_of(Collection::Playlists, 2);
        let fav = key(Collection::Playlists, "favorites");
        base.insert(fav.clone(), json!({"protected": true}));
        base.insert(
            key(Collection::Playlists, "mine"),
            json!({"protected": false}),
        );
        base.insert(key(Collection::Profiles, "allChannels"), json!({}));
        base.insert(key(Collection::Profiles, "kids"), json!({}));
        let mut d = deleting(Collection::Playlists, 2);
        d.push((key(Collection::Playlists, "mine"), None));
        d.push((key(Collection::Profiles, "kids"), None));
        assert_eq!(
            mass_deletions(&base, &d, 20, 0.5),
            [Collection::Playlists, Collection::Profiles]
        );
        // deleting a recreated entry alone empties nothing
        let d = [
            (key(Collection::Profiles, "allChannels"), None),
            (fav, None),
        ];
        assert!(mass_deletions(&base, &d, 20, 0.5).is_empty());
        // `allChannels` is special only as a profile
        let other: Entries = [(key(Collection::History, "allChannels"), json!({}))].into();
        let d = [(key(Collection::History, "allChannels"), None)];
        assert_eq!(mass_deletions(&other, &d, 20, 0.5), [Collection::History]);
    }

    #[test]
    fn a_collection_of_exactly_min_entries_is_guarded() {
        let base = base_of(Collection::History, 20);
        let h = vec![Collection::History];
        assert_eq!(
            mass_deletions(&base, &deleting(Collection::History, 11), 20, 0.5),
            h
        );
        assert!(mass_deletions(&base, &deleting(Collection::History, 10), 20, 0.5).is_empty());
        // one below min_entries: only emptying it is flagged
        let small = base_of(Collection::History, 19);
        assert!(mass_deletions(&small, &deleting(Collection::History, 18), 20, 0.5).is_empty());
    }
}
