//! Log records keep their bytes across the provenance change.
//!
//! Property guarded: P-12 for requests without provenance. A record written
//! by the third run reads back and serializes to the very same bytes, its
//! checksum still holds, and the fingerprint of the request it records is
//! unchanged, so an operation id written then replays now. The fixture is
//! the log a `b47f85c` build wrote; the expected bytes are that file, not
//! anything this code computes. Serializing an empty provenance list or an
//! absent claim turns every case here red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use engram_contract::Digest;
use engram_data::record::{CanonicalEnvelope, CanonicalPayload, LogRecord, fingerprint};
use engram_kernel::{Attribution, Envelope, MutationKind, Payload};

const THIRD_RUN_LOG: &str = include_str!("fixtures/third-slice-log.jsonl");

fn records() -> Vec<(&'static str, LogRecord)> {
    let lines: Vec<&str> = THIRD_RUN_LOG.lines().collect();
    assert_eq!(lines.len(), 8, "the fixture holds eight records");
    lines
        .into_iter()
        .map(|line| (line, serde_json::from_str(line).unwrap()))
        .collect()
}

/// The request a recorded envelope came from, as the kernel saw it.
fn envelope(recorded: &CanonicalEnvelope) -> Envelope {
    let (kind, payload) = match &recorded.payload {
        CanonicalPayload::Text { body, .. } => (
            MutationKind::TextPut,
            Payload::Text {
                body: body.clone(),
                derivation: None,
            },
        ),
        CanonicalPayload::TextAppend { addition, .. } => (
            MutationKind::TextAppend,
            Payload::TextAppend {
                addition: addition.clone(),
                derivation: None,
            },
        ),
        CanonicalPayload::Media {
            media_type,
            size,
            digest,
            title,
        } => (
            MutationKind::MediaPut,
            Payload::Media {
                media_type: media_type.clone(),
                size: *size,
                digest: Digest::try_from(digest.as_str()).unwrap(),
                title: title.clone(),
            },
        ),
        CanonicalPayload::Move { to } => (MutationKind::ItemMove, Payload::Move { to: to.clone() }),
        CanonicalPayload::Delete => (MutationKind::ItemDelete, Payload::Delete),
    };
    Envelope {
        kind,
        item_id: recorded.item_id.clone(),
        path: recorded.path.clone(),
        payload,
        based_on: recorded.based_on.clone(),
        attribution: Attribution {
            initiated_by: "someone else".to_owned(),
            intent: "replay".to_owned(),
            occurred_at: "unix:2".to_owned(),
            parent_tx: None,
        },
    }
}

#[test]
fn a_third_run_record_serializes_to_its_own_bytes() {
    for (line, record) in records() {
        let again = serde_json::to_string(&record).unwrap();
        assert_eq!(again, line, "record {} changed its bytes", record.position);
    }
}

#[test]
fn a_third_run_record_keeps_a_valid_checksum() {
    for (_, record) in records() {
        assert!(
            record.checksum_matches(),
            "record {} no longer matches its checksum",
            record.position
        );
    }
}

#[test]
fn a_third_run_request_keeps_its_fingerprint() {
    for (_, record) in records() {
        let request: Vec<Envelope> = record.batch.iter().map(envelope).collect();
        assert_eq!(
            fingerprint(&request),
            record.fingerprint,
            "record {} would no longer replay",
            record.position
        );
    }
}
