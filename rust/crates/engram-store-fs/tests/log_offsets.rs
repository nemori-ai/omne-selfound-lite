//! Reading the file log by position through its table of line offsets.
//!
//! Property guarded: `LogStore::read(from, limit)` answers exactly what a
//! scan of the whole file answers (the records at positions `from` onward,
//! at most `limit` of them), whatever happened to the file since the table
//! was built: appends by this handle or another one, a truncated tail, a
//! rewrite that moves the lines. Answering from a stale table turns the
//! cases after the first red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use std::fs::OpenOptions;
use std::path::Path as FsPath;

use engram_contract::{Position, Receipt, TenantId};
use engram_data::ports::LogStore;
use engram_data::record::LogRecord;
use engram_store_fs::FileLog;

fn tenant() -> TenantId {
    TenantId::try_from("tenant-a").unwrap()
}

/// A valid record at `position` whose operation id names it, so a test can
/// tell records apart without decoding effects.
fn record(position: u64, padding: usize) -> LogRecord {
    let mut record = LogRecord {
        position,
        operation_id: Some(
            engram_contract::OperationId::try_from(format!("op-{position}")).unwrap(),
        ),
        fingerprint: "x".repeat(padding),
        batch: Vec::new(),
        attribution: Vec::new(),
        effects: Vec::new(),
        receipt: Receipt {
            position: Position::from(position),
            operation_id: None,
            item_id: engram_contract::ItemId::try_from("item").unwrap(),
            version: engram_contract::Version::from(std::num::NonZeroU64::new(1).unwrap()),
            warnings: Vec::new(),
        },
        checksum: String::new(),
    };
    record.checksum = record.computed_checksum();
    record
}

fn append(log: &FileLog, count: u64) {
    for _ in 0..count {
        let head = log.head(&tenant()).unwrap();
        let position = head.0 + 1;
        log.append(
            &tenant(),
            head,
            &record(position, usize::try_from(position % 7).unwrap() * 13),
        )
        .unwrap();
    }
}

fn positions(log: &FileLog, from: u64, limit: usize) -> Vec<u64> {
    log.read(&tenant(), Position::from(from), limit)
        .unwrap()
        .into_iter()
        .map(|record| record.position)
        .collect()
}

/// What a whole-file scan answers: positions `from..` capped at `limit`.
fn expected(head: u64, from: u64, limit: usize) -> Vec<u64> {
    (from.max(1)..=head).take(limit).collect()
}

fn assert_every_window(log: &FileLog, head: u64) {
    for from in 0..=head + 2 {
        for limit in [0, 1, 2, 5, 1000] {
            assert_eq!(
                positions(log, from, limit),
                expected(head, from, limit),
                "from {from} limit {limit}"
            );
        }
    }
}

fn log_file(dir: &FsPath) -> std::path::PathBuf {
    dir.join("tenant-a").join("log.jsonl")
}

#[test]
fn every_window_reads_what_a_scan_reads() {
    let dir = tempfile::tempdir().unwrap();
    let log = FileLog::new(dir.path());
    assert_eq!(positions(&log, 1, 10), Vec::<u64>::new(), "no file yet");
    append(&log, 20);
    assert_every_window(&log, 20);
}

#[test]
fn records_appended_after_a_read_are_seen() {
    let dir = tempfile::tempdir().unwrap();
    let log = FileLog::new(dir.path());
    append(&log, 5);
    assert_every_window(&log, 5);
    append(&log, 4);
    assert_every_window(&log, 9);

    // Another handle on the same directory appends; this one still sees it.
    let other = FileLog::new(dir.path());
    append(&other, 3);
    assert_every_window(&log, 12);
}

#[test]
fn a_truncated_tail_is_not_read_from_the_old_table() {
    let dir = tempfile::tempdir().unwrap();
    let log = FileLog::new(dir.path());
    append(&log, 8);
    assert_every_window(&log, 8);

    // Cut the last two lines, as a tail repair or an operator would.
    let bytes = std::fs::read(log_file(dir.path())).unwrap();
    let mut cut = bytes.len() - 1;
    for _ in 0..2 {
        cut = bytes[..cut]
            .iter()
            .rposition(|byte| *byte == b'\n')
            .unwrap();
    }
    OpenOptions::new()
        .write(true)
        .open(log_file(dir.path()))
        .unwrap()
        .set_len(u64::try_from(cut + 1).unwrap())
        .unwrap();
    assert_every_window(&log, 6);

    append(&log, 3);
    assert_every_window(&log, 9);
}

#[test]
fn a_rewritten_file_of_another_shape_is_read_as_it_is_now() {
    let dir = tempfile::tempdir().unwrap();
    let log = FileLog::new(dir.path());
    append(&log, 6);
    assert_every_window(&log, 6);

    // Same records, different line lengths: every old offset is wrong.
    let rewritten: String = (1..=6)
        .map(|position| {
            let mut line = serde_json::to_string(&record(position, 40)).unwrap();
            line.push('\n');
            line
        })
        .collect();
    std::fs::write(log_file(dir.path()), rewritten).unwrap();
    assert_every_window(&log, 6);
}

#[test]
fn a_torn_line_at_the_end_is_not_a_record() {
    let dir = tempfile::tempdir().unwrap();
    let log = FileLog::new(dir.path());
    append(&log, 3);
    assert_every_window(&log, 3);
    let mut file = OpenOptions::new()
        .append(true)
        .open(log_file(dir.path()))
        .unwrap();
    std::io::Write::write_all(&mut file, b"{\"position\":4,\"oper").unwrap();
    assert_eq!(positions(&log, 4, 10), Vec::<u64>::new());
    assert_eq!(positions(&log, 1, 10), [1, 2, 3]);
}

/// What a scan of the file as it is answers: records in file order whose
/// position is at least `from`, at most `limit` of them.
fn scanned(dir: &FsPath, from: u64, limit: usize) -> Vec<u64> {
    std::fs::read_to_string(log_file(dir))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<LogRecord>(line).unwrap().position)
        .filter(|position| *position >= from)
        .take(limit)
        .collect()
}

#[test]
fn lines_reordered_in_a_file_of_the_same_length_are_not_read_by_old_offsets() {
    let dir = tempfile::tempdir().unwrap();
    let log = FileLog::new(dir.path());
    for position in 1..=6 {
        log.append(
            &tenant(),
            Position::from(position - 1),
            &record(position, 10),
        )
        .unwrap();
    }
    assert_every_window(&log, 6);

    // Every line has the same length, so the file keeps its length and the
    // table its offsets, while each offset now holds another record.
    let text = std::fs::read_to_string(log_file(dir.path())).unwrap();
    let mut reversed: Vec<&str> = text.lines().collect();
    reversed.reverse();
    let mut rewritten = reversed.join("\n");
    rewritten.push('\n');
    std::fs::write(log_file(dir.path()), rewritten).unwrap();
    assert_eq!(
        std::fs::read_to_string(log_file(dir.path())).unwrap().len(),
        text.len()
    );

    for from in 1..=6 {
        for limit in [1, 2, 10] {
            assert_eq!(
                positions(&log, from, limit),
                scanned(dir.path(), from, limit),
                "from {from} limit {limit}"
            );
        }
    }
}

/// A later record reads by its offset even when an earlier line no longer
/// parses: the table locates lines without parsing them, and only the lines
/// asked for are parsed. A scan of the whole file refuses here, so answering
/// every read by scanning turns this red.
#[test]
fn a_record_reads_by_its_offset_past_a_damaged_earlier_line() {
    let dir = tempfile::tempdir().unwrap();
    append(&FileLog::new(dir.path()), 6);

    // Line 1 becomes garbage of the same length; the file keeps its shape.
    let text = std::fs::read_to_string(log_file(dir.path())).unwrap();
    let first = text.find('\n').unwrap();
    let mut damaged = "x".repeat(first);
    damaged.push_str(&text[first..]);
    std::fs::write(log_file(dir.path()), damaged).unwrap();

    let fresh = FileLog::new(dir.path());
    assert_eq!(positions(&fresh, 5, 10), [5, 6]);
    assert_eq!(positions(&fresh, 2, 2), [2, 3]);
    assert!(
        fresh.read(&tenant(), Position::from(1), 10).is_err(),
        "the damaged line itself is not served"
    );
}

/// An append never lands behind a torn line: the two would fuse into one
/// corrupt record. The writer repairs the tail first; an append that finds
/// one anyway is refused. Letting the append through turns this red.
#[test]
fn an_append_behind_a_torn_line_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let log = FileLog::new(dir.path());
    append(&log, 2);
    let mut file = OpenOptions::new()
        .append(true)
        .open(log_file(dir.path()))
        .unwrap();
    std::io::Write::write_all(&mut file, b"{\"position\":3,\"oper").unwrap();
    let before = std::fs::read(log_file(dir.path())).unwrap();
    let head = log.head(&tenant()).unwrap();
    assert!(log.append(&tenant(), head, &record(3, 0)).is_err());
    assert_eq!(
        std::fs::read(log_file(dir.path())).unwrap(),
        before,
        "nothing is written"
    );
}
