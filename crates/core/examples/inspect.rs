//! Read-only check of real FreeTube files: `inspect <dir>`. Prints counts, field names,
//! JSON types and booleans only, never document content. Exit code 1 if a check fails.
use std::collections::{BTreeMap, HashSet};
use std::time::Instant;

use ftsync_core::nedb::{parse, serialize};
use ftsync_core::{Collection, FileKind, extract, rebuild};
use serde_json::Value;

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// field name -> (count, set of JSON types)
fn shape<'a>(
    docs: impl Iterator<Item = &'a Value>,
) -> BTreeMap<String, (usize, Vec<&'static str>)> {
    let mut m: BTreeMap<String, (usize, Vec<&'static str>)> = BTreeMap::new();
    for d in docs {
        for (k, v) in d.as_object().into_iter().flatten() {
            let e = m.entry(k.clone()).or_default();
            e.0 += 1;
            if !e.1.contains(&type_name(v)) {
                e.1.push(type_name(v));
            }
        }
    }
    m
}

fn dups<'a>(ids: impl Iterator<Item = Option<&'a str>>) -> (usize, usize) {
    let (mut missing, mut dup) = (0, 0);
    let mut seen = HashSet::new();
    for id in ids {
        match id {
            None => missing += 1,
            Some(i) if !seen.insert(i) => dup += 1,
            Some(_) => {}
        }
    }
    (missing, dup)
}

fn s<'a>(v: &'a Value, f: &str) -> Option<&'a str> {
    v.get(f).and_then(Value::as_str)
}

fn main() {
    let dir = std::env::args().nth(1).expect("usage: inspect <dir>");
    let mut ok = true;
    for kind in FileKind::ALL {
        let name = kind.file_name();
        let Ok(text) = std::fs::read_to_string(format!("{dir}/{name}")) else {
            println!("{name}: absent");
            continue;
        };
        let d = match parse(&text) {
            Ok(d) => d,
            Err(e) => {
                println!("{name}: PARSE FAILED ({e})");
                ok = false;
                continue;
            }
        };
        println!(
            "== {name}: {} docs, {} indexes",
            d.docs.len(),
            d.indexes.len()
        );
        for (f, idx) in &d.indexes {
            let keys: Vec<_> = idx
                .as_object()
                .into_iter()
                .flatten()
                .map(|(k, _)| k.as_str())
                .collect();
            println!("  index fieldName={f} keys={keys:?}");
        }
        for (f, (n, t)) in shape(d.docs.values()) {
            println!("  doc field {f}: {n} x {t:?}");
        }
        let t = Instant::now();
        let e = extract(kind, &d);
        let t_extract = t.elapsed();
        for c in kind.collections() {
            println!(
                "  entries {c:?}: {}",
                e.keys().filter(|k| k.collection == *c).count()
            );
        }
        let t = Instant::now();
        let rebuilt = rebuild(kind, &e, &d);
        let t_rebuild = t.elapsed();
        println!("  time extract={t_extract:?} rebuild={t_rebuild:?}");

        match kind {
            FileKind::History => {
                let (missing, dup) = dups(d.docs.values().map(|v| s(v, "videoId")));
                println!("  history: without videoId={missing} duplicate videoId={dup}");
            }
            FileKind::Playlists => {
                let vids: Vec<&Value> = d
                    .docs
                    .values()
                    .filter_map(|p| p["videos"].as_array())
                    .flatten()
                    .collect();
                let with = |f: &str| vids.iter().filter(|v| v.get(f).is_some()).count();
                println!(
                    "  playlist videos={} timeAdded with/without={}/{} playlistItemId with/without={}/{}",
                    vids.len(),
                    with("timeAdded"),
                    vids.len() - with("timeAdded"),
                    with("playlistItemId"),
                    vids.len() - with("playlistItemId")
                );
                for (f, (n, t)) in shape(vids.into_iter()) {
                    println!("  video field {f}: {n} x {t:?}");
                }
            }
            FileKind::Profiles => {
                for (id, p) in &d.docs {
                    // "allChannels" is FreeTube's constant main profile id, not personal.
                    let shown = if id == "allChannels" {
                        "allChannels (FreeTube main-profile constant)".to_owned()
                    } else {
                        format!(
                            "len={} alnum={}",
                            id.len(),
                            id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                        )
                    };
                    let subs = p["subscriptions"].as_array().map_or(&[][..], Vec::as_slice);
                    let (missing, dup) = dups(subs.iter().map(|v| s(v, "id")));
                    println!(
                        "  profile _id {shown}: subscriptions={} without id={missing} duplicate id={dup}",
                        subs.len()
                    );
                    for (f, (n, t)) in shape(subs.iter()) {
                        println!("    subscription field {f}: {n} x {t:?}");
                    }
                }
            }
            _ => {}
        }
        if kind == FileKind::Playlists {
            let n = e
                .keys()
                .filter(|k| k.collection == Collection::PlaylistItems)
                .count();
            println!("  playlist item keys total={n}");
        }

        let parse_ok = parse(&serialize(&d)).as_ref() == Ok(&d);
        let rebuild_ok = extract(kind, &rebuilt) == e;
        println!(
            "  roundtrip parse(serialize(d))==d: {parse_ok}; extract(rebuild(extract(d),d))==extract(d): {rebuild_ok}"
        );
        ok &= parse_ok && rebuild_ok;
    }
    std::process::exit(i32::from(!ok));
}
