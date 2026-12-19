//! The current state names one run per digest: the first record to cite the
//! bytes fixes it, and a later record citing another run leaves it as it
//! stands.
//!
//! Property guarded: C6, two media items in two domains citing the same
//! bytes keep one run, and the run the first one named is the one that
//! counts. Letting a later record replace the first, or writing a run per
//! record, turns this red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

mod common;

use common::mem::{Rig, item_id, path, version};
use engram_contract::Position;
use engram_data::keys;
use engram_data::record::{LogRecord, RecordedReceipt};
use engram_data::{RecordedEffect, RecordedValue};

fn media_record(
    position: u64,
    domain: &str,
    item: &str,
    at: &str,
    digest: &str,
    blob: &str,
) -> LogRecord {
    let id = item_id(item);
    let version = version(1);
    LogRecord {
        position,
        operation_id: None,
        fingerprint: None,
        domain: domain.to_owned(),
        schema_version: 0,
        batch: Vec::new(),
        attribution: Vec::new(),
        effects: vec![RecordedEffect::PutNode {
            item_id: id.clone(),
            path: path(at),
            version: version.clone(),
            value: RecordedValue::Media {
                media_type: "application/octet-stream".to_owned(),
                size: 10,
                digest: digest.to_owned(),
                title: None,
                blob: Some(blob.to_owned()),
            },
            reclaimed: None,
        }],
        receipt: RecordedReceipt::item(Position::from(position), None, id, version),
        reclaim: None,
    }
}

/// Two domains, two items, one digest: one run is named in current state,
/// and it is the first record's.
#[test]
fn the_first_record_to_cite_a_digest_names_its_run_for_good() {
    let rig = Rig::new();
    let digest = format!("sha256:{}", "ab".repeat(32));
    for (position, domain, item, at, blob) in [
        (1, "default", "item-a", "one.bin", "bfirst"),
        (2, "research", "item-b", "two.bin", "bsecond"),
    ] {
        let record = media_record(position, domain, item, at, &digest, blob);
        rig.log.push(&record);
    }
    let state = rig.refold();
    assert_eq!(state.items.len(), 2, "both items are current");
    let held: Vec<_> = state
        .raw
        .iter()
        .filter(|(key, _)| key == &keys::raw(&digest))
        .collect();
    assert_eq!(held.len(), 1, "one run per digest in current state");
    let text = String::from_utf8(held[0].1.clone()).unwrap();
    assert!(text.contains("\"bfirst\""), "{text}");
    assert!(!text.contains("bsecond"), "{text}");
}
