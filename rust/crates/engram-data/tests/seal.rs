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

use common::graph::{
    accepted, declaration, display, drop_item, edge, keyed, node, settle, settle_under,
};
use common::mem::{MemLog, MemStates, Rig, applied, tenant, wait};
use common::picture::{Picture, picture};
use engram_contract::{Digest, OperationId, Position};
use engram_data::keyring::{Keyring, Keys};
use engram_data::ports::{KeyStore, KeySubject, LogError, LogStore, StateStore};
use engram_data::record::{LogRecord, recorded_fingerprint, sha256_hex};
use engram_data::seal::{
    Checked, SealError, SealedRecord, WRITTEN_FORMAT, owners, read_opened, read_opened_for_index,
    seal,
};
use engram_data::{Answer, WriterLimits, catch_up};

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
        // A record asked under no operation id keeps no fingerprint.
        let keyring = keyring();
        let sealed = sealed(&record, &keys_for(&keyring, &record));
        let written = record.fingerprint.clone().unwrap();
        let mut record = record;
        if record.operation_id.is_none() {
            record.fingerprint = None;
        }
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
        // What `engramd records` prints of it has the fingerprint the
        // earlier program took, given again from the request when the
        // record keeps none.
        let printed = wait(back.opened_line(&tenant(), &keyring)).unwrap();
        assert_eq!(printed["record"]["fingerprint"], written.as_str());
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
        .map(|opened| opened.record.position)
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

/// A log with a baseline reads with gaps inside the baseline's reach and
/// none after it: positions the baseline left out are skipped, and a record
/// missing after the reach fails the read by name, for the reader that
/// opens every record and for the one the keyword index reads through.
#[test]
fn a_read_over_a_baseline_skips_its_gaps_and_no_others() {
    let keyring = keyring();
    let (log, _) = old_log();
    let baseline_records: Vec<SealedRecord> = {
        let stored = log.sealed.lock().unwrap();
        vec![stored[0].clone(), stored[3].clone()]
    };
    let mut bytes = Vec::new();
    for record in &baseline_records {
        bytes.extend_from_slice(&record.line());
        bytes.push(b'\n');
    }
    let baseline = engram_data::ports::Baseline {
        id: "reclaim-6".to_owned(),
        through: Position::from(6u64),
        digest: Digest::try_from(format!("sha256:{}", sha256_hex(&bytes))).unwrap(),
        records: baseline_records,
    };
    wait(log.install_baseline(&tenant(), &baseline)).unwrap();
    wait(log.delete_prefix(&tenant(), Position::from(6u64))).unwrap();
    let opened = |from: u64, limit: usize| {
        wait(read_opened(
            &log,
            &tenant(),
            Position::from(from),
            limit,
            &keyring,
        ))
        .map(|records| {
            records
                .iter()
                .map(|opened| opened.record.position)
                .collect::<Vec<u64>>()
        })
    };
    assert_eq!(opened(1, 4).unwrap(), vec![1, 4, 7, 8]);
    assert_eq!(opened(2, 2).unwrap(), vec![4, 7]);
    assert_eq!(opened(7, 2).unwrap(), vec![7, 8]);
    let indexed = |from: u64, limit: usize| {
        wait(read_opened_for_index(
            &log,
            &tenant(),
            Position::from(from),
            limit,
            &keyring,
        ))
        .map(|(_, last)| last)
    };
    assert_eq!(
        indexed(0, 4).unwrap(),
        8,
        "the index reads on to the last record read"
    );
    assert_eq!(indexed(6, 3).unwrap(), 9);
    assert_eq!(
        indexed(21, 5).unwrap(),
        21,
        "nothing read leaves the index where it was"
    );

    // A record standing again after itself is out of order, though it is
    // within one of the baseline's reach.
    let at = {
        let stored = log.sealed.lock().unwrap();
        stored
            .iter()
            .position(|record| record.position().0 == 7)
            .unwrap()
    };
    let again = log.sealed.lock().unwrap()[at].clone();
    log.sealed.lock().unwrap().insert(at + 1, again);
    assert!(matches!(opened(7, 3), Err(LogError::Maintenance(_))));
    assert!(matches!(indexed(6, 3), Err(LogError::Maintenance(_))));
    log.sealed.lock().unwrap().remove(at + 1);

    // A record missing after the reach is a gap the baseline does not own.
    log.sealed
        .lock()
        .unwrap()
        .retain(|record| record.position().0 != 8);
    for (from, limit) in [(1, 10), (7, 3)] {
        assert!(
            matches!(opened(from, limit), Err(LogError::Maintenance(_))),
            "from {from}"
        );
        assert!(
            matches!(indexed(from, limit), Err(LogError::Maintenance(_))),
            "from {from}"
        );
    }
    assert_eq!(opened(1, 3).unwrap(), vec![1, 4, 7]);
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

/// The state a fresh process folds from `log` alone.
fn folded(log: &MemLog) -> Picture {
    let states = MemStates::default();
    wait(catch_up(&tenant(), log, &states, &log.keyring())).unwrap();
    let view = wait(states.view(&tenant())).unwrap();
    wait(picture(view.as_ref()))
}

/// A log an earlier program wrote goes on under this one. The records it
/// kept in the clear stay as they were and the new ones are sealed; the
/// state folded from the mixed log is the state the program kept as it
/// went, and the state folded from the same records all kept in the clear,
/// as format 4 kept them.
#[test]
fn a_log_of_old_and_sealed_records_folds_as_the_same_records_in_the_clear() {
    let (log, count) = old_log();
    let rig = Rig::over(
        Arc::new(log),
        Arc::new(MemStates::default()),
        1024,
        WriterLimits::default(),
    );
    applied(rig.append("notes/alpha.md", " A line under the new format."));
    let gamma = applied(rig.write("notes/gamma.md", "Gamma keeps the east gate.", None));
    applied(rig.edit(
        &gamma.item_id,
        1,
        serde_json::json!([{"old_text": "east", "new_text": "west"}]),
    ));
    applied(rig.move_item("notes/gamma.md", "archive/gamma.md", None));
    for (name, payload) in [
        (
            "keeper",
            serde_json::json!({"form": "type", "kind": "node", "fields": [
                {"name": "display", "value": "text"}
            ]}),
        ),
        (
            "guards",
            serde_json::json!({"form": "type", "kind": "edge", "from": ["keeper"], "to": ["keeper"]}),
        ),
    ] {
        assert!(matches!(
            settle(&rig, vec![declaration(name, payload)]),
            Answer::Applied { .. }
        ));
    }
    accepted(
        &rig,
        vec![
            node("keeper", "wren", display("Wren of the gate"), "n-wren"),
            node("keeper", "ash", display("Ash"), "n-ash"),
            edge(
                "guards",
                keyed("keeper", "wren"),
                keyed("keeper", "ash"),
                "e-wren-ash",
            ),
        ],
    );

    let formats: Vec<u32> = {
        let sealed = rig.log.sealed.lock().unwrap();
        sealed.iter().map(SealedRecord::format).collect()
    };
    assert_eq!(formats.len(), count + 7);
    assert!(formats[..count].iter().all(|format| *format == 1));
    assert!(
        formats[count..]
            .iter()
            .all(|format| *format == WRITTEN_FORMAT)
    );

    let mixed = folded(&rig.log);
    assert!(
        mixed.raw == rig.snapshot().raw,
        "the fold from the first record differs from the state kept as it went"
    );

    // The same records, every one kept in the clear as format 4 kept it.
    let clear = MemLog::default();
    for record in rig.log.records() {
        let bytes = serde_json::to_vec(&record).unwrap();
        let checksum = Digest::try_from(format!("sha256:{}", sha256_hex(&bytes))).unwrap();
        let kept = SealedRecord::restore(
            4,
            Position::from(record.position),
            record.operation_id,
            bytes,
            checksum,
        );
        assert!(matches!(kept.check(), Ok(Checked::Opened(_))));
        clear.sealed.lock().unwrap().push(kept);
    }
    assert!(
        folded(&clear).raw == mixed.raw,
        "a log of old and sealed records folds to another state than the same records in the clear"
    );
}

/// The fingerprint a record of format 5 keeps only under an operation id
/// is the one its request gives again: `engramd records` prints that one
/// for a record that keeps none. Each way an envelope names what it is
/// about -- a path, a type, a node's key, an edge's ends by key and by
/// identifier, an item -- is asked under an operation id, and the
/// fingerprint the writer took is the one the record's batch gives.
#[test]
fn a_request_gives_again_the_fingerprint_the_writer_took() {
    let rig = Rig::new();
    let answers = [
        settle_under(
            &rig,
            "op-type",
            vec![declaration(
                "keeper",
                serde_json::json!({"form": "type", "kind": "node", "fields": [
                    {"name": "display", "value": "text"}
                ]}),
            )],
        ),
        settle_under(
            &rig,
            "op-edge-type",
            vec![declaration(
                "guards",
                serde_json::json!({"form": "type", "kind": "edge", "from": ["keeper"], "to": ["keeper", "text"]}),
            )],
        ),
        settle_under(
            &rig,
            "op-nodes",
            vec![
                node("keeper", "wren", display("Wren"), "n-wren"),
                node("keeper", "ash", display("Ash"), "n-ash"),
                edge(
                    "guards",
                    keyed("keeper", "wren"),
                    keyed("keeper", "ash"),
                    "e-1",
                ),
            ],
        ),
    ];
    for answer in &answers {
        assert!(matches!(answer, Answer::Applied { .. }), "{answer:?}");
    }
    let text = applied(rig.write("notes/gate.md", "The gate.", None)).item_id;
    let guard = rig.log.records()[2].receipt.settled[2].clone();
    let engram_data::record::RecordedSettled::Item { item_id: guard, .. } = guard else {
        panic!("an edge settles on an item");
    };
    for answer in [
        settle_under(
            &rig,
            "op-by-id",
            vec![edge(
                "guards",
                keyed("keeper", "wren"),
                engram_kernel::Ref::Item(text),
                "e-2",
            )],
        ),
        settle_under(&rig, "op-drop", vec![drop_item(&guard)]),
    ] {
        assert!(matches!(answer, Answer::Applied { .. }), "{answer:?}");
    }

    let records = rig.log.records();
    let kept: Vec<&LogRecord> = records
        .iter()
        .filter(|record| record.operation_id.is_some())
        .collect();
    assert_eq!(kept.len(), 5);
    for record in kept {
        assert_eq!(
            Some(recorded_fingerprint(&record.batch).unwrap()),
            record.fingerprint,
            "record {}",
            record.position
        );
    }
    let unkept = records
        .iter()
        .find(|record| record.operation_id.is_none())
        .unwrap();
    assert_eq!(
        unkept.fingerprint, None,
        "a write under no operation id keeps none"
    );
}

/// The key of an edge's end named by key is the key of the node at that
/// end, so it is sealed under that node's key, even in a record that does
/// not write the node. Destroying the node's key leaves the edges' record
/// unreadable at the ends that name it and nowhere else, whichever edge of
/// the batch it is.
#[test]
fn the_key_of_an_edges_end_is_sealed_under_that_nodes_key() {
    let rig = Rig::new();
    for (name, payload) in [
        (
            "keeper",
            serde_json::json!({"form": "type", "kind": "node", "fields": [
                {"name": "display", "value": "text"}
            ]}),
        ),
        (
            "guards",
            serde_json::json!({"form": "type", "kind": "edge", "from": ["keeper"], "to": ["keeper"]}),
        ),
    ] {
        assert!(matches!(
            settle(&rig, vec![declaration(name, payload)]),
            Answer::Applied { .. }
        ));
    }
    let nodes = accepted(
        &rig,
        vec![
            node("keeper", "wren", display("Wren"), "n-wren"),
            node("keeper", "ash", display("Ash"), "n-ash"),
        ],
    );
    let (wren, ash) = (nodes[0].0.clone(), nodes[1].0.clone());
    let edges = accepted(
        &rig,
        vec![
            edge(
                "guards",
                keyed("keeper", "wren"),
                keyed("keeper", "ash"),
                "e-1",
            ),
            edge(
                "guards",
                keyed("keeper", "ash"),
                keyed("keeper", "wren"),
                "e-2",
            ),
        ],
    );
    let record = rig.log.records().pop().unwrap();

    let taken = owners(std::slice::from_ref(&record)).unwrap();
    for owner in [&wren, &ash, &edges[0].0, &edges[1].0] {
        assert!(
            taken.contains(&KeySubject::Item(owner.clone())),
            "{owner:?}"
        );
    }

    let keys = Arc::new(common::keys::MemKeys::default());
    let writer = engram_conformance::master::keyring(Arc::<common::keys::MemKeys>::clone(&keys));
    let sealed = sealed(&record, &keys_for(&writer, &record));
    let at = 99_u64;
    wait(keys.destroy(&tenant(), &[KeySubject::Item(wren)], Position::from(at))).unwrap();
    let reader = engram_conformance::master::keyring(keys);
    let printed = wait(sealed.opened_line(&tenant(), &reader)).unwrap();
    let erased = serde_json::json!({"erased": at});
    let batch = &printed["record"]["batch"];
    assert_eq!(batch[0]["target"]["from"]["key"], erased);
    assert_eq!(batch[0]["target"]["to"]["key"], "ash");
    assert_eq!(batch[1]["target"]["from"]["key"], "ash");
    assert_eq!(batch[1]["target"]["to"]["key"], erased);
    assert_eq!(batch[0]["payload"]["form"], "edge");
    let refused = wait(sealed.open(&tenant(), &reader)).unwrap_err();
    assert!(
        matches!(
            refused,
            engram_data::seal::OpenError::Seal(SealError::Erased { .. })
        ),
        "{refused:?}"
    );
    assert!(
        refused
            .to_string()
            .contains("destroyed by the erasure at position 99"),
        "{refused}"
    );
}

/// One way to change a record's bytes.
type Damage = Box<dyn Fn(&mut serde_json::Value)>;

/// A piece of a record of format 5 that is not what was sealed is a named
/// corruption when it is opened, even under a checksum taken again over
/// the changed bytes: a piece that is not base64, one shorter than its
/// nonce, one with a byte of its ciphertext changed, a piece too few, and
/// the skeleton changed so that the members it says it holds are others,
/// fewer or as many.
#[test]
fn a_piece_that_is_not_what_was_sealed_does_not_open() {
    let rig = Rig::new();
    applied(rig.write("notes/gate.md", "The gate opens at dusk.", None));
    let keyring = rig.log.keyring();
    let written = rig.log.sealed.lock().unwrap()[0].clone();
    let mut record: serde_json::Value = serde_json::from_slice(written.bytes()).unwrap();
    let piece = record["sealed"][0].as_str().unwrap().to_owned();
    let mut flipped = piece.clone().into_bytes();
    let last = flipped.len() - 2;
    flipped[last] = if flipped[last] == b'A' { b'B' } else { b'A' };

    let damage: Vec<(&str, Damage)> = vec![
        (
            "is not base64",
            Box::new(|record| record["sealed"][0] = "@@".into()),
        ),
        (
            "is shorter than its nonce",
            Box::new(|record| record["sealed"][0] = "AAAA".into()),
        ),
        (
            "does not open under its key",
            Box::new(move |record| {
                record["sealed"][0] = String::from_utf8(flipped.clone()).unwrap().into();
            }),
        ),
        (
            "pieces where its owners take",
            Box::new(|record| {
                record["sealed"].as_array_mut().unwrap().pop();
            }),
        ),
        (
            "does not open under its key",
            Box::new(|record| record["batch"][0]["target"]["by"] = "item".into()),
        ),
        (
            "does not open under its key",
            Box::new(|record| record["effects"][0]["op"] = "put_edge".into()),
        ),
    ];
    for (why, change) in damage {
        let mut changed = record.clone();
        change(&mut changed);
        let bytes = serde_json::to_vec(&changed).unwrap();
        let checksum = Digest::try_from(format!("sha256:{}", sha256_hex(&bytes))).unwrap();
        let resummed = SealedRecord::restore(
            written.format(),
            written.position().clone(),
            written.operation().cloned(),
            bytes,
            checksum,
        );
        assert!(resummed.intact(), "{why}: the checks without a key pass");
        match wait(resummed.open(&tenant(), &keyring)) {
            Err(engram_data::seal::OpenError::Seal(SealError::Corrupt(message))) => {
                assert!(message.contains(why), "{why}: {message}");
            }
            other => panic!("{why}: {other:?}"),
        }
    }
    record["sealed"][0] = piece.into();
    let bytes = serde_json::to_vec(&record).unwrap();
    let checksum = Digest::try_from(format!("sha256:{}", sha256_hex(&bytes))).unwrap();
    let same = SealedRecord::restore(5, written.position().clone(), None, bytes, checksum);
    assert!(
        wait(same.open(&tenant(), &keyring)).is_ok(),
        "the record as it was opens"
    );
}

/// A record a format 5 envelope disagrees with is refused by the checks
/// that take no key: the record names another position, or another
/// operation id, than the envelope it came in.
#[test]
fn a_sealed_record_that_disagrees_with_its_envelope_is_refused() {
    let rig = Rig::new();
    applied(rig.write("notes/gate.md", "The gate.", None));
    let sealed = rig.log.sealed.lock().unwrap()[0].clone();
    assert!(sealed.intact());
    let position = sealed.position().0;
    let moved = with(
        &sealed,
        WRITTEN_FORMAT,
        position + 1,
        None,
        sealed.bytes().to_vec(),
    );
    assert!(matches!(moved.check(), Err(SealError::Corrupt(_))));
    let renamed = with(
        &sealed,
        WRITTEN_FORMAT,
        position,
        Some(OperationId::try_from("another-operation").unwrap()),
        sealed.bytes().to_vec(),
    );
    assert!(matches!(renamed.check(), Err(SealError::Corrupt(_))));
}

/// Every kind of record a writer writes seals and opens back to itself:
/// texts written, appended to, edited, moved and deleted; types declared;
/// nodes by key, one drawn from a text; two edges in one batch, by key and
/// by identifier; and a write asked under an operation id.
#[test]
fn every_kind_of_record_seals_and_opens_to_itself() {
    let rig = Rig::new();
    let text = applied(rig.write("notes/gate.md", "The gate opens at dusk.", None)).item_id;
    applied(rig.append("notes/gate.md", " Bring a lamp."));
    applied(rig.edit(
        &text,
        2,
        serde_json::json!([{"old_text": "dusk", "new_text": "dawn"}]),
    ));
    for (name, payload) in [
        (
            "keeper",
            serde_json::json!({"form": "type", "kind": "node", "fields": [
                {"name": "display", "value": "text"}
            ]}),
        ),
        (
            "guards",
            serde_json::json!({"form": "type", "kind": "edge", "from": ["keeper"], "to": ["keeper", "text"]}),
        ),
    ] {
        assert!(matches!(
            settle(&rig, vec![declaration(name, payload)]),
            Answer::Applied { .. }
        ));
    }
    let answer = settle_under(
        &rig,
        "op-graph",
        vec![
            common::graph::drawn_from(node("keeper", "wren", display("Wren"), "n-wren"), &text, 3),
            node("keeper", "ash", display("Ash"), "n-ash"),
            edge(
                "guards",
                keyed("keeper", "wren"),
                keyed("keeper", "ash"),
                "e-1",
            ),
            edge(
                "guards",
                keyed("keeper", "ash"),
                engram_kernel::Ref::Item(text),
                "e-2",
            ),
        ],
    );
    assert!(matches!(answer, Answer::Applied { .. }), "{answer:?}");
    applied(rig.move_item("notes/gate.md", "notes/moved.md", None));
    applied(rig.write("notes/scratch.md", "Gone soon.", None));
    applied(rig.delete("notes/scratch.md", None));

    let keyring = keyring();
    let records = rig.log.records();
    assert!(records.iter().any(|record| matches!(
        record.effects.first(),
        Some(engram_data::record::RecordedEffect::PutKeyedNode { derivations, .. }) if !derivations.is_empty()
    )));
    for record in records {
        let sealed = sealed(&record, &keys_for(&keyring, &record));
        assert_eq!(
            serde_json::to_value(wait(sealed.open(&tenant(), &keyring)).unwrap()).unwrap(),
            serde_json::to_value(&record).unwrap(),
            "record {}",
            record.position
        );
    }
}

/// A record asked under an operation id keeps the fingerprint a repeat of
/// that id is compared with; one that has none is refused, not sealed as
/// though it had.
#[test]
fn a_record_asked_under_an_operation_id_without_a_fingerprint_is_not_sealed() {
    let rig = Rig::new();
    applied(rig.write("notes/gate.md", "The gate.", None));
    let mut record = rig.log.records().pop().unwrap();
    record.operation_id = Some(OperationId::try_from("op-1").unwrap());
    record.receipt.operation_id = record.operation_id.clone();
    let keys = keys_for(&keyring(), &record);
    match seal(&record, &tenant(), &keys) {
        Err(SealError::Corrupt(message)) => assert!(message.contains("/fingerprint"), "{message}"),
        other => panic!("{other:?}"),
    }
}
