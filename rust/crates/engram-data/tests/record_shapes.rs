//! The record schema against records that exist.
//!
//! The format 1 shapes describe lines that are already on disk, so the test
//! data is real: every line the third and fifth releases left in their logs
//! must parse into the generated type and come back as the same JSON value.
//! A field missing from the schema, or one given the wrong type, turns the
//! line that carries it red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use std::path::PathBuf;

use engram_data::record::{LogRecord, RecordV1, RecordedEffect, RecordedValue};
use serde_json::{Value, json};

const LOGS: [&str; 3] = [
    "third-slice-log.jsonl",
    "fifth-slice-log-a.jsonl",
    "fifth-slice-log-b.jsonl",
];

fn lines(name: &str) -> Vec<Value> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn every_line_the_earlier_releases_wrote_is_a_format_one_record() {
    let mut seen = 0usize;
    for log in LOGS {
        for (index, line) in lines(log).into_iter().enumerate() {
            let record: RecordV1 = serde_json::from_value(line.clone())
                .unwrap_or_else(|error| panic!("{log} line {}: {error}", index + 1));
            assert_eq!(
                serde_json::to_value(&record).unwrap(),
                line,
                "{log} line {} does not come back as it was",
                index + 1
            );
            seen += 1;
        }
    }
    assert!(
        seen >= 30,
        "the fixtures hold the earlier releases' logs: {seen} lines"
    );
}

/// The fixtures must exercise every form, operation and value the schema
/// names: a variant no line carries would be a shape nothing has checked.
#[test]
fn the_earlier_logs_carry_every_variant_of_the_schema() {
    let mut forms = std::collections::BTreeSet::new();
    let mut effects = std::collections::BTreeSet::new();
    let mut derived = false;
    for log in LOGS {
        for line in lines(log) {
            let record: RecordV1 = serde_json::from_value(line).unwrap();
            for envelope in &record.batch {
                let form = envelope.payload["form"].as_str().unwrap().to_owned();
                derived |= envelope.payload.get("derivation").is_some();
                forms.insert(form);
            }
            for effect in &record.effects {
                effects.insert(match effect {
                    RecordedEffect::PutNode { value, .. } => match value {
                        RecordedValue::Text { .. } => "put text",
                        RecordedValue::TextPatch { .. } => "put patch",
                        RecordedValue::Media { .. } => "put media",
                    },
                    RecordedEffect::DeleteNode { .. } => "delete",
                    RecordedEffect::PutType { .. }
                    | RecordedEffect::PutKeyedNode { .. }
                    | RecordedEffect::PutEdge { .. }
                    | RecordedEffect::DeleteStructure { .. } => "structure",
                    RecordedEffect::Erase { .. } => "erase",
                });
            }
        }
    }
    assert_eq!(
        forms.into_iter().collect::<Vec<_>>(),
        ["delete", "media", "move", "text", "text_append"]
    );
    assert_eq!(
        effects.into_iter().collect::<Vec<_>>(),
        ["delete", "put media", "put text"]
    );
    assert!(derived, "a line carries a derivation claim");
}

/// What a format 1 line may leave out and what it may not. Marking an
/// always-written field optional, or a sometimes-absent one required, turns
/// this red.
#[test]
fn a_format_one_record_omits_only_what_its_writer_omitted() {
    let record = json!({
        "position": 1,
        "operation_id": null,
        "fingerprint": "f",
        "batch": [{
            "kind": "text_put",
            "item_id": "i1",
            "path": "a.md",
            "payload": {"form": "text", "body": "hi"},
            "based_on": null
        }],
        "attribution": [{
            "initiated_by": "tester",
            "intent": "write",
            "occurred_at": "unix:1",
            "parent_tx": null
        }],
        "effects": [{
            "op": "put_node",
            "item_id": "i1",
            "path": "a.md",
            "version": 1,
            "value": {"kind": "text", "body": "hi"}
        }],
        "receipt": {"position": 1, "item_id": "i1", "version": 1, "warnings": []},
        "checksum": "c"
    });
    let parsed: RecordV1 = serde_json::from_value(record.clone()).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), record);

    for missing in [
        "position",
        "fingerprint",
        "batch",
        "effects",
        "receipt",
        "checksum",
    ] {
        let mut broken = record.clone();
        broken.as_object_mut().unwrap().remove(missing);
        assert!(
            serde_json::from_value::<RecordV1>(broken).is_err(),
            "a record without {missing} must be refused"
        );
    }
    let mut unknown_op = record;
    unknown_op["effects"][0]["op"] = json!("put_edge");
    assert!(serde_json::from_value::<RecordV1>(unknown_op).is_err());
}

/// A format 2 record names its domain and schema version, addresses by a
/// target and keeps no checksum of its own. It wrote the members that hold
/// nothing; read back and written again, only those are gone.
#[test]
fn a_format_two_record_reads_as_it_was_and_cannot_drop_its_coordinates() {
    let record = json!({
        "position": 7,
        "operation_id": "op-1",
        "fingerprint": "f",
        "domain": "default",
        "schema_version": 0,
        "batch": [{
            "kind": "text_put",
            "target": {"by": "path", "path": "a.md", "item_id": "i1"},
            "payload": {"form": "text", "body": "hi"},
            "based_on": 3
        }],
        "attribution": [{
            "initiated_by": "tester",
            "intent": "write",
            "occurred_at": "unix:1",
            "parent_tx": null
        }],
        "effects": [{
            "op": "delete_node",
            "item_id": "i1",
            "path": "a.md",
            "version": 4
        }],
        "receipt": {
            "position": 7,
            "operation_id": "op-1",
            "settled": [{"as": "item", "item_id": "i1", "version": 4}],
            "warnings": []
        }
    });
    let parsed: LogRecord = serde_json::from_value(record.clone()).unwrap();
    let mut written = record.clone();
    written["receipt"]
        .as_object_mut()
        .unwrap()
        .remove("warnings");
    assert_eq!(serde_json::to_value(parsed).unwrap(), written);
    for missing in ["domain", "schema_version", "batch"] {
        let mut broken = record.clone();
        broken.as_object_mut().unwrap().remove(missing);
        assert!(
            serde_json::from_value::<LogRecord>(broken).is_err(),
            "a record without {missing} must be refused"
        );
    }
    let mut elsewhere = record;
    elsewhere["batch"][0]["target"] = json!({"by": "nowhere"});
    assert!(serde_json::from_value::<LogRecord>(elsewhere).is_err());
}

/// A format 3 record keeps a text version whole, with what it changed, or
/// as a patch on the record that holds the version before; and it leaves
/// out the members that hold nothing. A patch that does not say what it is
/// laid on, or what it replaces, is no patch.
#[test]
fn a_format_three_record_keeps_patches_and_leaves_out_what_holds_nothing() {
    let record = json!({
        "position": 9,
        "fingerprint": "f",
        "domain": "default",
        "schema_version": 0,
        "batch": [{
            "kind": "text_append",
            "target": {"by": "path", "path": "a.md", "item_id": "i2"},
            "payload": {"form": "text_append", "addition": "!"}
        }],
        "attribution": [{
            "initiated_by": "tester",
            "intent": "write",
            "occurred_at": "unix:1",
            "parent_tx": null
        }],
        "effects": [
            {
                "op": "put_node",
                "item_id": "i1",
                "path": "a.md",
                "version": 4,
                "value": {
                    "kind": "text_patch",
                    "base": 7,
                    "edits": [{"start": 2, "old_len": 0, "text": "!"}]
                }
            },
            {
                "op": "put_node",
                "item_id": "i1",
                "path": "a.md",
                "version": 5,
                "value": {
                    "kind": "text",
                    "body": "hi!?",
                    "changed": [{"start": 3, "old_len": 0, "new_len": 1}]
                }
            }
        ],
        "receipt": {
            "position": 9,
            "settled": [{"as": "item", "item_id": "i1", "version": 5}]
        }
    });
    let parsed: LogRecord = serde_json::from_value(record.clone()).unwrap();
    assert_eq!(
        (&parsed.operation_id, &parsed.batch[0].based_on),
        (&None, &None),
        "an absent member reads as none"
    );
    assert!(parsed.receipt.warnings.is_empty());
    assert_eq!(serde_json::to_value(parsed).unwrap(), record);

    for missing in ["base", "edits"] {
        let mut broken = record.clone();
        broken["effects"][0]["value"]
            .as_object_mut()
            .unwrap()
            .remove(missing);
        assert!(
            serde_json::from_value::<LogRecord>(broken).is_err(),
            "a patch without {missing} must be refused"
        );
    }
    let mut nowhere = record;
    nowhere["effects"][0]["value"]["base"] = json!(0);
    assert!(
        serde_json::from_value::<LogRecord>(nowhere).is_err(),
        "a patch on position 0 must be refused: no record is there"
    );
}
