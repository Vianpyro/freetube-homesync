use std::collections::BTreeMap;

use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Datafile {
    pub docs: BTreeMap<String, Value>,
    pub indexes: BTreeMap<String, Value>,
}

#[derive(thiserror::Error, Debug, PartialEq)]
pub enum NedbError {
    #[error("corrupt line {line}")]
    Corrupt { line: usize },
}

pub fn parse(text: &str) -> Result<Datafile, NedbError> {
    let mut d = Datafile::default();
    let lines: Vec<&str> = text.split('\n').collect();
    // Without a final newline the last line may be a write in progress.
    let torn_last = !text.ends_with('\n');
    for (i, raw) in lines.iter().enumerate() {
        let line = i + 1;
        if raw.trim().is_empty() {
            continue;
        }
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(raw) else {
            if torn_last && i == lines.len() - 1 {
                continue;
            }
            return Err(NedbError::Corrupt { line });
        };
        if let Some(Value::Object(idx)) = obj.get("$$indexCreated") {
            let Some(Value::String(name)) = idx.get("fieldName") else {
                return Err(NedbError::Corrupt { line });
            };
            d.indexes
                .insert(name.clone(), obj["$$indexCreated"].clone());
        } else if let Some(Value::String(name)) = obj.get("$$indexRemoved") {
            d.indexes.remove(name);
        } else {
            let Some(Value::String(id)) = obj.get("_id").cloned() else {
                return Err(NedbError::Corrupt { line });
            };
            if obj.contains_key("$$deleted") {
                d.docs.remove(&id);
            } else {
                d.docs.insert(id, Value::Object(obj));
            }
        }
    }
    Ok(d)
}

pub fn serialize(d: &Datafile) -> String {
    let mut out = String::new();
    for idx in d.indexes.values() {
        out.push_str(&serde_json::json!({ "$$indexCreated": idx }).to_string());
        out.push('\n');
    }
    for doc in d.docs.values() {
        out.push_str(&doc.to_string());
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_line_wins_and_deleted_removes() {
        let d = parse("{\"_id\":\"a\",\"v\":1}\n{\"_id\":\"a\",\"v\":2}\n{\"_id\":\"b\"}\n{\"$$deleted\":true,\"_id\":\"b\"}\n").unwrap();
        assert_eq!(d.docs.len(), 1);
        assert_eq!(d.docs["a"]["v"], 2);
    }
    #[test]
    fn index_lines_survive_roundtrip() {
        let text =
            "{\"$$indexCreated\":{\"fieldName\":\"videoId\",\"unique\":true}}\n{\"_id\":\"a\"}\n";
        assert_eq!(
            parse(&serialize(&parse(text).unwrap())).unwrap(),
            parse(text).unwrap()
        );
        assert!(serialize(&parse(text).unwrap()).starts_with("{\"$$indexCreated\""));
    }
    #[test]
    fn index_removed_drops_index() {
        let d = parse("{\"$$indexCreated\":{\"fieldName\":\"f\"}}\n{\"$$indexRemoved\":\"f\"}\n")
            .unwrap();
        assert!(d.indexes.is_empty());
    }
    #[test]
    fn truncated_last_line_is_ignored() {
        assert_eq!(
            parse("{\"_id\":\"a\"}\n{\"_id\":\"b\",\"ti")
                .unwrap()
                .docs
                .len(),
            1
        );
    }
    #[test]
    fn corrupt_middle_line_is_an_error() {
        assert_eq!(
            parse("{\"_id\":\"a\"}\nnot json\n{\"_id\":\"b\"}\n"),
            Err(NedbError::Corrupt { line: 2 })
        );
    }
    #[test]
    fn corrupt_last_line_with_newline_is_an_error() {
        assert_eq!(
            parse("{\"_id\":\"a\"}\nnot json\n"),
            Err(NedbError::Corrupt { line: 2 })
        );
    }
    #[test]
    fn doc_without_string_id_is_an_error() {
        assert_eq!(parse("{\"v\":1}\n"), Err(NedbError::Corrupt { line: 1 }));
    }
    #[test]
    fn unknown_fields_are_kept() {
        let d = parse("{\"_id\":\"a\",\"futureField\":{\"x\":[1,2]}}\n").unwrap();
        assert_eq!(d.docs["a"]["futureField"]["x"][1], 2);
    }
}
