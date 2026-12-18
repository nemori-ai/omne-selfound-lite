//! Records the earlier releases wrote keep reading, and their requests keep
//! their fingerprints.
//!
//! Property guarded: P-12. A line of format 1 is read as it was written: its
//! own checksum, taken over the written bytes, still holds; changing a byte
//! is seen; and the line a backend would store for it is the line itself.
//! The fingerprint of the request it records is unchanged, so an operation
//! id written then replays now. The fixtures are logs that `b47f85c` and the
//! fifth release wrote; the expected values are in those files, not anything
//! this code computes. Spelling an absent claim as `null`, or reordering a
//! field of the canonical request, turns the fingerprint case red on every
//! line.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use engram_data::record::{CanonicalEnvelope, LogRecord, RecordedTarget, fingerprint};
use engram_data::seal::{Checked, SealError, SealedRecord};
use engram_kernel::{Attribution, Envelope, Target};

const LOGS: [&str; 3] = [
    include_str!("fixtures/third-slice-log.jsonl"),
    include_str!("fixtures/fifth-slice-log-a.jsonl"),
    include_str!("fixtures/fifth-slice-log-b.jsonl"),
];

fn lines() -> Vec<&'static str> {
    let lines: Vec<&str> = LOGS.iter().flat_map(|log| log.lines()).collect();
    assert_eq!(lines.len(), 31, "the fixtures hold thirty-one records");
    lines
}

fn sealed(line: &str) -> SealedRecord {
    SealedRecord::from_line(line.as_bytes().to_vec()).unwrap()
}

/// The request a recorded envelope came from, asked again by someone else.
fn envelope(recorded: &CanonicalEnvelope) -> Envelope {
    let RecordedTarget::Path { item_id, path } = recorded.target.clone() else {
        panic!("the earlier releases addressed items by path only");
    };
    Envelope {
        kind: recorded.kind.clone(),
        target: Target::Path { path, item_id },
        payload: recorded.payload.clone(),
        based_on: recorded.based_on.clone(),
        attribution: Attribution {
            initiated_by: "someone else".to_owned(),
            intent: "replay".to_owned(),
            occurred_at: "unix:2".to_owned(),
            parent_tx: None,
        },
    }
}

/// A record of an old format, read with the checks that take no key. A
/// record of format 5 is not one, and is the failure `Corrupt` names.
fn plain(sealed: &SealedRecord) -> Result<LogRecord, SealError> {
    match sealed.check()? {
        Checked::Opened(record) => Ok(record),
        Checked::Sealed(_) => Err(SealError::Corrupt(
            "an old line keeps its content in the clear".to_owned(),
        )),
    }
}

#[test]
fn an_old_line_is_stored_as_its_own_bytes() {
    for line in lines() {
        let record = sealed(line);
        assert_eq!(record.format(), 1);
        assert_eq!(record.line(), line.as_bytes(), "the line changed its bytes");
    }
}

#[test]
fn an_old_line_keeps_a_valid_checksum_and_a_changed_byte_is_seen() {
    for line in lines() {
        let record = plain(&sealed(line)).unwrap();
        assert_eq!(record.domain, "default");
        assert_eq!(record.schema_version, 0);

        // The same line with one character of a recorded string changed.
        let changed = line.replacen("\"intent\":\"", "\"intent\":\"x", 1);
        assert_ne!(changed, line, "every record carries an intent");
        match plain(&sealed(&changed)) {
            Err(SealError::Corrupt(message)) => {
                assert!(message.contains("checksum"), "{message}");
            }
            other => panic!("a changed line must fail its checksum, got {other:?}"),
        }
    }
}

#[test]
fn an_old_request_keeps_its_fingerprint() {
    for line in lines() {
        let record = plain(&sealed(line)).unwrap();
        let request: Vec<Envelope> = record.batch.iter().map(envelope).collect();
        assert_eq!(
            Some(fingerprint(&request).unwrap()),
            record.fingerprint,
            "record {} would no longer replay",
            record.position
        );
    }
}
