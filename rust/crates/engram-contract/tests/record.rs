//! Contract tests for the log record shapes.
//!
//! The record schema describes lines that are already on disk, so the test
//! data is real: every line the third and fifth releases left in their logs
//! must parse into the generated type and come back as the same JSON value.
//! A field missing from the schema, or one given the wrong type, turns the
//! line that carries it red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use std::path::PathBuf;

use engram_contract::{RecordV1, RecordV1Effect, RecordV1Payload, RecordV1Value};
use serde_json::{Value, json};

const LOGS: [&str; 3] = [
    "third-slice-log.jsonl",
    "fifth-slice-log-a.jsonl",
    "fifth-slice-log-b.jsonl",
];

fn lines(name: &str) -> Vec<Value> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../engram-data/tests/fixtures")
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
                forms.insert(match &envelope.payload {
                    RecordV1Payload::Text { derivation, .. } => {
                        derived |= derivation.is_some();
                        "text"
                    }
                    RecordV1Payload::TextAppend { .. } => "text_append",
                    RecordV1Payload::Media { .. } => "media",
                    RecordV1Payload::Move { .. } => "move",
                    RecordV1Payload::Delete => "delete",
                });
            }
            for effect in &record.effects {
                effects.insert(match effect {
                    RecordV1Effect::PutNode { value, .. } => match value {
                        RecordV1Value::Text { .. } => "put text",
                        RecordV1Value::Media { .. } => "put media",
                    },
                    RecordV1Effect::DeleteNode { .. } => "delete",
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
    let mut unknown_form = record;
    unknown_form["batch"][0]["payload"] = json!({"form": "node", "body": "hi"});
    assert!(serde_json::from_value::<RecordV1>(unknown_form).is_err());
}
