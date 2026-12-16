//! Sealing: a record becomes bytes in one place, and bytes a record.
//!
//! Property guarded: I-52 and S-9. A sealed record's checksum covers the
//! bytes that were written; a line an earlier program wrote opens as it was
//! written and seals back to the very same bytes; a byte changed anywhere is
//! a named corruption, never content. The expected bytes are the log files
//! the third and the fifth run's programs wrote, not anything this code
//! computes.
//!
//! What turns these red: sealing through any other serialization (the old
//! lines stop being byte-identical); opening without the outer checksum, or
//! without the record's own (a changed byte is served); trusting the
//! envelope's position over the record's (a moved record is served).

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

mod common;

use std::sync::Arc;

use common::mem::{MemLog, tenant, wait};
use engram_contract::{OperationId, Position};
use engram_data::keyring::{Keyring, Keys};
use engram_data::ports::{LogError, LogStore};
use engram_data::record::LogRecord;
use engram_data::seal::{
    Checked, SealError, SealedRecord, WRITTEN_FORMAT, owners, read_opened, seal,
};

/// The fifth run's two tenant logs. Copies of the files under
/// `tests/e2e/fixtures/fifth-slice-data/data/`, kept inside the crate because
/// the mutation runs build it from a copy of this workspace alone.
const FIFTH_RUN_A: &str = include_str!("fixtures/fifth-slice-log-a.jsonl");
const FIFTH_RUN_B: &str = include_str!("fixtures/fifth-slice-log-b.jsonl");
const THIRD_RUN: &str = include_str!("fixtures/third-slice-log.jsonl");

/// Every line of the logs earlier programs wrote.
fn old_lines() -> Vec<&'static str> {
    [THIRD_RUN, FIFTH_RUN_A, FIFTH_RUN_B]
        .into_iter()
        .flat_map(str::lines)
        .collect()
}

/// A keyring the tests seal and open with: the tests' one master key over
/// a key role of their own.
fn keyring() -> Arc<Keyring> {
    engram_conformance::master::keyring(Arc::new(common::keys::MemKeys::default()))
}

/// `record` sealed as a writer seals it, with keys from `keys`.
fn sealed(record: &LogRecord, keys: &Keys) -> SealedRecord {
    seal(record, &tenant(), keys).unwrap()
}

/// The keys a record's parts take, from `keyring`.
fn keys_for(keyring: &Keyring, record: &LogRecord) -> Keys {
    wait(keyring.keys(&tenant(), &owners(std::slice::from_ref(record)).unwrap())).unwrap()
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

fn first_line() -> SealedRecord {
    SealedRecord::headerless(old_lines()[0].as_bytes().to_vec()).unwrap()
}

/// The same record with one of its five parts replaced.
fn with(
    sealed: &SealedRecord,
    format: u32,
    position: u64,
    operation: Option<OperationId>,
    bytes: Vec<u8>,
) -> SealedRecord {
    SealedRecord::restore(
        format,
        Position::from(position),
        operation,
        bytes,
        sealed.checksum(),
    )
}

#[test]
fn every_old_line_opens_and_a_sealed_record_survives_its_line() {
    let lines = old_lines();
    assert!(lines.len() >= 30, "the fixtures hold {} lines", lines.len());
    let mut with_operation = 0;
    for line in lines {
        let framed = SealedRecord::headerless(line.as_bytes().to_vec()).unwrap();
        assert_eq!(framed.format(), 1);
        let record = plain(&framed).unwrap();
        assert_eq!(framed.position().0, record.position);
        assert_eq!(framed.operation(), record.operation_id.as_ref());
        with_operation += usize::from(record.operation_id.is_some());

        assert_eq!(framed.line(), line.as_bytes(), "the stored line changed");

        // Sealed again it is a record of the written format: the same
        // position, operation id and content, under a checksum of its new
        // bytes, and the line a backend keeps for it gives it back opened.
        let keyring = keyring();
        let sealed = sealed(&record, &keys_for(&keyring, &record));
        assert_eq!(sealed.format(), WRITTEN_FORMAT);
        assert_eq!(sealed.position().0, framed.position().0);
        assert_eq!(sealed.operation(), framed.operation());
        let back = SealedRecord::from_line(sealed.line()).unwrap();
        assert_eq!(
            (back.format(), back.bytes(), back.checksum()),
            (sealed.format(), sealed.bytes(), sealed.checksum())
        );
        assert_eq!(
            serde_json::to_value(wait(back.open(&tenant(), &keyring)).unwrap()).unwrap(),
            serde_json::to_value(&record).unwrap()
        );
    }
    assert!(with_operation > 0, "some lines carry an operation id");
}

/// From format 3 on, the line of a record that has no operation does not
/// name one. A format 2 line says `null` for it, as the program that wrote
/// that format did, so the lines it left stay the bytes they were.
#[test]
fn a_line_leaves_out_an_absent_operation_only_from_format_three() {
    let first = first_line();
    let line = |format: u32, operation: Option<&str>| {
        let operation = operation.map(|name| OperationId::try_from(name).unwrap());
        let sealed = with(&first, format, 7, operation, b"{}".to_vec());
        String::from_utf8(sealed.line()).unwrap()
    };
    assert!(!line(3, None).contains("operation_id"));
    assert!(line(3, Some("op-1")).contains("\"operation_id\":\"op-1\""));
    assert!(line(2, None).contains("\"operation_id\":null"));
    assert!(line(2, Some("op-1")).contains("\"operation_id\":\"op-1\""));
}

#[test]
fn one_changed_byte_is_a_named_corruption_wherever_it_is() {
    let sealed = first_line();
    let position = sealed.position().0;
    let bytes = sealed.bytes();
    // Flip a byte inside a string value so the line still parses as JSON:
    // the damage must be caught by a checksum, not by the parser.
    let inside = bytes
        .windows(8)
        .position(|window| window == b"\"body\":\"")
        .unwrap()
        + 8;
    for at in [inside, bytes.len() / 2, bytes.len() - 3] {
        let mut changed = bytes.to_vec();
        changed[at] = if changed[at] == b'x' { b'y' } else { b'x' };

        // Stored bytes changed under a stored checksum.
        let stored = with(
            &sealed,
            1,
            position,
            sealed.operation().cloned(),
            changed.clone(),
        );
        assert!(
            matches!(stored.check(), Err(SealError::Corrupt(_))),
            "byte {at} under the stored checksum"
        );
        assert!(!stored.intact());

        // A line changed in a file that keeps no checksum beside it: only
        // the record's own checksum can tell.
        if let Ok(framed) = SealedRecord::headerless(changed) {
            assert!(
                matches!(framed.check(), Err(SealError::Corrupt(_))),
                "byte {at} in a headerless line"
            );
        }
    }
}

#[test]
fn a_record_that_disagrees_with_its_envelope_is_refused() {
    let sealed = first_line();
    let position = sealed.position().0;
    let bytes = sealed.bytes().to_vec();
    assert!(sealed.intact(), "the record itself is sound");

    let moved = with(
        &sealed,
        1,
        position + 1,
        sealed.operation().cloned(),
        bytes.clone(),
    );
    assert!(matches!(moved.check(), Err(SealError::Corrupt(_))));

    let renamed = with(
        &sealed,
        1,
        position,
        Some(OperationId::try_from("another-operation").unwrap()),
        bytes,
    );
    assert!(matches!(renamed.check(), Err(SealError::Corrupt(_))));
}

#[test]
fn a_format_this_program_does_not_know_is_named_not_guessed() {
    let sealed = first_line();
    let newer = with(
        &sealed,
        WRITTEN_FORMAT + 1,
        sealed.position().0,
        sealed.operation().cloned(),
        sealed.bytes().to_vec(),
    );
    assert_eq!(
        newer.format(),
        WRITTEN_FORMAT + 1,
        "a stored format is given back"
    );
    assert_eq!(
        newer.check().unwrap_err(),
        SealError::UnknownFormat(WRITTEN_FORMAT + 1)
    );
    assert!(
        SealError::UnknownFormat(9).to_string().contains("format 9"),
        "the message says which format"
    );
}

#[test]
fn a_line_that_is_not_a_record_does_not_frame() {
    for line in [&b"not json"[..], b"{\"position\":\"one\"}", b"[]", b""] {
        assert!(
            matches!(
                SealedRecord::headerless(line.to_vec()),
                Err(SealError::Corrupt(_))
            ),
            "{:?}",
            String::from_utf8_lossy(line)
        );
    }
}

/// A log holding the fifth run's first tenant, line by line.
fn old_log() -> (MemLog, usize) {
    let log = MemLog::default();
    let lines: Vec<&str> = FIFTH_RUN_A.lines().collect();
    for line in &lines {
        log.sealed
            .lock()
            .unwrap()
            .push(SealedRecord::headerless(line.as_bytes().to_vec()).unwrap());
    }
    (log, lines.len())
}

#[test]
fn reading_opened_records_answers_the_positions_asked_for() {
    let (log, count) = old_log();
    let keyring = keyring();
    for (from, limit, expected) in [
        (0u64, 3usize, vec![1u64, 2, 3]),
        (1, 3, vec![1, 2, 3]),
        (5, 2, vec![5, 6]),
        (20, 100, vec![20, 21]),
        (22, 5, vec![]),
    ] {
        let positions: Vec<u64> = wait(read_opened(
            &log,
            &tenant(),
            Position::from(from),
            limit,
            &keyring,
        ))
        .unwrap()
        .iter()
        .map(|record| record.position)
        .collect();
        assert_eq!(positions, expected, "from {from} limit {limit}");
    }
    assert_eq!(count, 21);
}

#[test]
fn a_damaged_or_misplaced_record_fails_the_whole_read_by_name() {
    let keyring = keyring();
    let (log, _) = old_log();
    log.damage(3);
    assert!(matches!(
        wait(read_opened(
            &log,
            &tenant(),
            Position::from(2u64),
            5,
            &keyring
        )),
        Err(LogError::Corrupt(_))
    ));
    assert_eq!(
        wait(read_opened(
            &log,
            &tenant(),
            Position::from(1u64),
            3,
            &keyring
        ))
        .unwrap()
        .len(),
        3,
        "records before the damage still read"
    );

    // A log that answers with the wrong record: position 6 where 5 was asked.
    let (log, _) = old_log();
    log.sealed.lock().unwrap().remove(4);
    assert!(matches!(
        wait(read_opened(
            &log,
            &tenant(),
            Position::from(4u64),
            3,
            &keyring
        )),
        Err(LogError::Maintenance(_))
    ));
    assert!(wait(log.head(&tenant())).is_ok());
}

/// A digest taken a piece at a time is the digest of the pieces put
/// together, however they are cut. A backend hashes an object it cannot
/// hold at once this way, so a difference here is a stored object that
/// fails its own check.
#[test]
fn a_digest_taken_in_pieces_is_the_digest_of_the_whole() {
    use engram_data::record::{Sha256Hex, sha256_hex};
    let bytes: Vec<u8> = (0..=250_u8).cycle().take(10_000).collect();
    for piece in [1, 7, 4096, 10_000, 20_000] {
        let mut hasher = Sha256Hex::default();
        for chunk in bytes.chunks(piece) {
            hasher.update(chunk);
        }
        assert_eq!(hasher.finish(), sha256_hex(&bytes), "pieces of {piece}");
    }
    assert_eq!(Sha256Hex::default().finish(), sha256_hex(b""));
    assert_ne!(sha256_hex(b"a"), sha256_hex(b""));
}

/// A format 1 line vouches for itself only in the place its writer put the
/// checksum: the last member, named `checksum`. A sum that is right for the
/// bytes before it but sits under another name vouches for nothing.
#[test]
fn a_sum_under_another_name_does_not_vouch_for_a_line() {
    use engram_data::record::sha256_hex;
    const KEY: &str = ",\"checksum\":\"";
    let line = old_lines()[0];
    assert!(
        SealedRecord::headerless(line.as_bytes().to_vec())
            .unwrap()
            .intact(),
        "the line as it was written vouches for itself"
    );

    let at = line.rfind(KEY).unwrap();
    assert_eq!(
        at + KEY.len() + 64 + 2,
        line.len(),
        "the sum is the last member"
    );
    let head = format!("{},\"checksun\":\"", &line[..at]);
    let renamed = format!("{head}{}\"}}", sha256_hex(format!("{head}\"}}").as_bytes()));
    assert_eq!(renamed.len(), line.len());
    let framed = SealedRecord::headerless(renamed.into_bytes()).unwrap();
    assert!(!framed.intact(), "a sum under another name was taken");
    assert!(matches!(framed.check(), Err(SealError::Corrupt(_))));
}
