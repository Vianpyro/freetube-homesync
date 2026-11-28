//! Splits changes into push batches that fit the server's count and byte limits.

use ftsync_core::api::MAX_CHANGES_PER_PUSH;
use ftsync_core::merge::Change;

/// Room for `{"client_version":"…","changes":[…]}` around the changes.
const ENVELOPE_BYTES: usize = 1024;
const DEFAULT_MAX_BYTES: usize = 8 * 1024 * 1024;

/// Serialized size plus the comma; never undercounts. A change that cannot be
/// serialized counts as infinite so it ends up alone rather than panicking.
fn size_of(change: &Change) -> usize {
    serde_json::to_vec(change).map_or(usize::MAX, |v| v.len().saturating_add(1))
}

/// Order is kept. A limit of 0 (older server, field absent) means the default.
/// A change too big for `max_bytes` gets a batch of its own; the server rejects it.
pub fn split(changes: Vec<Change>, max_count: usize, max_bytes: usize) -> Vec<Vec<Change>> {
    let max_count = if max_count == 0 {
        MAX_CHANGES_PER_PUSH
    } else {
        max_count
    };
    let max_bytes = if max_bytes == 0 {
        DEFAULT_MAX_BYTES
    } else {
        max_bytes
    };
    let mut batches = Vec::new();
    let mut current: Vec<Change> = Vec::new();
    let mut bytes = ENVELOPE_BYTES;
    for change in changes {
        let size = size_of(&change);
        if !current.is_empty()
            && (current.len() >= max_count || bytes.saturating_add(size) > max_bytes)
        {
            batches.push(std::mem::take(&mut current));
            bytes = ENVELOPE_BYTES;
        }
        bytes = bytes.saturating_add(size);
        current.push(change);
    }
    if !current.is_empty() {
        batches.push(current);
    }
    batches
}

#[cfg(test)]
mod tests {
    use super::*;
    use ftsync_core::api::PushRequest;
    use ftsync_core::model::{Collection, EntryKey};
    use serde_json::json;
    use uuid::Uuid;

    fn change(n: usize, pad: usize) -> Change {
        Change {
            id: Uuid::new_v4(),
            key: EntryKey {
                collection: Collection::History,
                parent: None,
                id: format!("k{n:05}"),
            },
            doc: Some(json!({ "p": "x".repeat(pad) })),
            changed_at: 1,
            device_id: Uuid::nil(),
        }
    }

    fn ids(batches: &[Vec<Change>]) -> Vec<String> {
        batches.iter().flatten().map(|c| c.key.id.clone()).collect()
    }

    #[test]
    fn respects_count() {
        let b = split((0..5).map(|n| change(n, 0)).collect(), 2, 0);
        assert_eq!(b.iter().map(Vec::len).collect::<Vec<_>>(), [2, 2, 1]);
    }

    #[test]
    fn respects_bytes() {
        let cs: Vec<_> = (0..4).map(|n| change(n, 100)).collect();
        let s = size_of(&cs[0]);
        let exact = split(cs.clone(), 0, ENVELOPE_BYTES + 2 * s);
        assert_eq!(exact.iter().map(Vec::len).collect::<Vec<_>>(), [2, 2]);
        let tight = split(cs, 0, ENVELOPE_BYTES + 2 * s - 1);
        assert_eq!(tight.iter().map(Vec::len).collect::<Vec<_>>(), [1, 1, 1, 1]);
    }

    #[test]
    fn oversized_change_is_alone() {
        let cs = vec![change(0, 0), change(1, 5000), change(2, 0)];
        let b = split(cs, 0, ENVELOPE_BYTES + 500);
        assert_eq!(b.iter().map(Vec::len).collect::<Vec<_>>(), [1, 1, 1]);
        assert_eq!(ids(&b), ["k00000", "k00001", "k00002"]);
    }

    #[test]
    fn zero_limits_use_defaults() {
        let b = split(
            (0..=MAX_CHANGES_PER_PUSH).map(|n| change(n, 0)).collect(),
            0,
            0,
        );
        assert_eq!(
            b.iter().map(Vec::len).collect::<Vec<_>>(),
            [MAX_CHANGES_PER_PUSH, 1]
        );
        let big = 3 * 1024 * 1024;
        let b = split((0..3).map(|n| change(n, big)).collect(), 0, 0);
        assert_eq!(b.iter().map(Vec::len).collect::<Vec<_>>(), [2, 1]);
    }

    #[test]
    fn order_is_kept() {
        let cs: Vec<_> = (0..7).map(|n| change(n, n * 10)).collect();
        let want = ids(std::slice::from_ref(&cs));
        assert_eq!(ids(&split(cs, 3, 0)), want);
    }

    #[test]
    fn empty_gives_no_batch() {
        assert!(split(vec![], 10, 10_000).is_empty());
    }

    #[test]
    fn estimate_never_undercounts_real_request() {
        let cs: Vec<_> = (0..50).map(|n| change(n, 300)).collect();
        let estimate = ENVELOPE_BYTES + cs.iter().map(size_of).sum::<usize>();
        let req = PushRequest {
            client_version: "0.1.0-test".into(),
            changes: cs,
        };
        assert!(serde_json::to_vec(&req).unwrap().len() <= estimate);
    }
}
