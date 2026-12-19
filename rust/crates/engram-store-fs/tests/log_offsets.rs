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

use engram_contract::{Digest, Position, TenantId};
use engram_data::ports::{Baseline, Lease, LogStore};
use engram_data::record::{LogRecord, sha256_hex};
use engram_data::seal::{Checked, SealedRecord};
use engram_store_fs::FileLog;

/// Run a future to its end on this thread. The tests stay synchronous; only
/// the ports are awaited.
fn wait<F: Future>(future: F) -> F::Output {
    thread_local! {
        static RUNTIME: tokio::runtime::Runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a current-thread runtime builds");
    }
    RUNTIME.with(|runtime| runtime.block_on(future))
}

/// A record sealed as a writer seals it.
fn sealed(record: &LogRecord) -> engram_data::seal::SealedRecord {
    engram_conformance::master::sealed(record, &tenant())
}

fn tenant() -> TenantId {
    TenantId::try_from("tenant-a").unwrap()
}

/// The tenant's lease through this handle: taken when the handle does not
/// hold it yet, the same one back when it does.
fn lease(log: &FileLog) -> Lease {
    wait(log.acquire(&tenant(), "a-writer", std::time::Duration::from_secs(60))).unwrap()
}

/// Give the lease up, so another handle can write the way the next process
/// would.
fn hand_over(log: &FileLog) {
    wait(log.release(&tenant(), &lease(log))).unwrap();
}

/// A valid record at `position` whose operation id names it, so a test can
/// tell records apart without decoding effects.
fn record(position: u64, padding: usize) -> LogRecord {
    LogRecord {
        position,
        operation_id: Some(
            engram_contract::OperationId::try_from(format!("op-{position}")).unwrap(),
        ),
        fingerprint: Some("x".repeat(padding)),
        domain: "default".to_owned(),
        schema_version: 0,
        batch: Vec::new(),
        attribution: Vec::new(),
        effects: Vec::new(),
        receipt: engram_data::record::RecordedReceipt::item(
            Position::from(position),
            None,
            engram_contract::ItemId::try_from("item").unwrap(),
            engram_contract::Version::from(std::num::NonZeroU64::new(1).unwrap()),
        ),
        reclaim: None,
    }
}

fn append(log: &FileLog, count: u64) {
    for _ in 0..count {
        let head = wait(log.head(&tenant())).unwrap();
        let position = head.0 + 1;
        wait(log.append(
            &tenant(),
            &lease(log),
            head,
            &[sealed(&record(
                position,
                usize::try_from(position % 7).unwrap() * 13,
            ))],
        ))
        .unwrap();
    }
}

fn positions(log: &FileLog, from: u64, limit: usize) -> Vec<u64> {
    wait(log.read(&tenant(), Position::from(from), limit))
        .unwrap()
        .into_iter()
        .map(|record| record.position().0)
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

fn baseline_file(dir: &FsPath) -> std::path::PathBuf {
    dir.join("tenant-a").join("log.baseline")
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

    // Another handle on the same directory appends, once it has the lease;
    // this one still sees it.
    let other = FileLog::new(dir.path());
    hand_over(&log);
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
    assert_eq!(
        wait(log.head(&tenant())).unwrap().0,
        6,
        "the head is the file's"
    );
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

    // A longer file whose lines sit elsewhere: four records where six were.
    let fewer: String = (1..=4)
        .map(|position| {
            let mut line = serde_json::to_string(&record(position, 400)).unwrap();
            line.push('\n');
            line
        })
        .collect();
    assert!(fewer.len() > std::fs::read(log_file(dir.path())).unwrap().len());
    std::fs::write(log_file(dir.path()), fewer).unwrap();
    assert_eq!(
        wait(log.head(&tenant())).unwrap().0,
        4,
        "the head is the file's"
    );
    let found = wait(log.position_of(
        &tenant(),
        &engram_contract::OperationId::try_from("op-6").unwrap(),
    ));
    assert!(
        found.unwrap().is_none(),
        "record 6 is not in the file any more"
    );
    assert_every_window(&log, 4);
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
        .map(|line| {
            engram_data::seal::SealedRecord::from_line(line.as_bytes().to_vec())
                .unwrap()
                .position()
                .0
        })
        .filter(|position| *position >= from)
        .take(limit)
        .collect()
}

#[test]
fn lines_reordered_in_a_file_of_the_same_length_are_not_read_by_old_offsets() {
    let dir = tempfile::tempdir().unwrap();
    let log = FileLog::new(dir.path());
    for position in 1..=6 {
        wait(log.append(
            &tenant(),
            &lease(&log),
            Position::from(position - 1),
            &[sealed(&record(position, 10))],
        ))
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
        wait(fresh.read(&tenant(), Position::from(1), 10)).is_err(),
        "the damaged line itself is not served"
    );
}

/// An append never lands behind a torn line: the two would fuse into one
/// corrupt record. The lease holder is the only writer, so bytes after the
/// last whole record are an append of its own that never landed, and it
/// drops them before it writes. Writing after them turns this red.
#[test]
fn an_append_drops_a_torn_line_before_it_lands() {
    let dir = tempfile::tempdir().unwrap();
    let log = FileLog::new(dir.path());
    append(&log, 2);
    let whole = std::fs::read(log_file(dir.path())).unwrap();
    let mut file = OpenOptions::new()
        .append(true)
        .open(log_file(dir.path()))
        .unwrap();
    std::io::Write::write_all(&mut file, b"{\"position\":3,\"oper").unwrap();
    let head = wait(log.head(&tenant())).unwrap();
    assert_eq!(head.0, 2, "the torn line is not counted");

    let third = sealed(&record(3, 0));
    wait(log.append(&tenant(), &lease(&log), head, std::slice::from_ref(&third))).unwrap();
    let mut expected = whole;
    expected.extend_from_slice(&third.line());
    expected.push(b'\n');
    assert_eq!(std::fs::read(log_file(dir.path())).unwrap(), expected);
    assert_eq!(positions(&FileLog::new(dir.path()), 1, 10), [1, 2, 3]);
}

/// The log role answers where an operation id was appended, from any handle
/// and for records another handle appended later. Answering only for what
/// this handle wrote, or from a table that never follows the file, turns
/// this red.
#[test]
fn an_operation_id_is_found_at_its_position_by_any_handle() {
    let dir = tempfile::tempdir().unwrap();
    let log = FileLog::new(dir.path());
    append(&log, 5);
    let at = |log: &FileLog, name: &str| {
        let operation = engram_contract::OperationId::try_from(name).unwrap();
        wait(log.position_of(&tenant(), &operation))
            .unwrap()
            .map(|position| position.0)
    };
    assert_eq!(at(&log, "op-3"), Some(3));
    assert_eq!(at(&log, "op-9"), None);

    let other = FileLog::new(dir.path());
    assert_eq!(at(&other, "op-5"), Some(5), "a fresh handle scans the file");
    hand_over(&log);
    append(&other, 2);
    assert_eq!(
        at(&log, "op-7"),
        Some(7),
        "the first handle follows the file"
    );
    assert_eq!(at(&log, "op-1"), Some(1));
}

/// A group of records lands whole or not at all, and its positions follow
/// the head without a gap. Writing the records before checking them all
/// turns this red.
#[test]
fn a_group_lands_whole_or_not_at_all() {
    let dir = tempfile::tempdir().unwrap();
    let log = FileLog::new(dir.path());
    let group = |positions: &[u64]| -> Vec<_> {
        positions
            .iter()
            .map(|position| sealed(&record(*position, 5)))
            .collect()
    };
    let head = wait(log.append(
        &tenant(),
        &lease(&log),
        Position::from(0),
        &group(&[1, 2, 3]),
    ))
    .unwrap();
    assert_eq!(head.0, 3);
    assert_eq!(positions(&log, 1, 10), [1, 2, 3]);
    let before = std::fs::read(log_file(dir.path())).unwrap();

    for (expected, refused) in [(3u64, vec![4u64, 6]), (3, vec![5, 6]), (2, vec![3, 4])] {
        assert!(
            wait(log.append(
                &tenant(),
                &lease(&log),
                Position::from(expected),
                &group(&refused)
            ))
            .is_err(),
            "expected {expected}, positions {refused:?}"
        );
        assert_eq!(
            std::fs::read(log_file(dir.path())).unwrap(),
            before,
            "nothing of the group is written"
        );
    }
    assert_eq!(wait(log.head(&tenant())).unwrap().0, 3);

    let head =
        wait(log.append(&tenant(), &lease(&log), Position::from(3), &group(&[4, 5]))).unwrap();
    assert_eq!(head.0, 5);
    assert_eq!(positions(&FileLog::new(dir.path()), 1, 10), [1, 2, 3, 4, 5]);
}

/// The file log keeps one record to a line, and says so: a record whose
/// bytes hold a line break is refused, whatever its format, and leaves the
/// log as it was. Writing whatever bytes it is handed turns this red.
#[test]
fn a_record_that_does_not_fit_on_one_line_is_refused() {
    use engram_data::ports::LogError;
    use engram_data::seal::SealedRecord;
    let dir = tempfile::tempdir().unwrap();
    let log = FileLog::new(dir.path());
    append(&log, 2);
    let good = sealed(&record(3, 0));
    for format in [1, good.format()] {
        let mut broken = good.bytes().to_vec();
        broken.insert(5, b'\n');
        let two_lines = SealedRecord::restore(
            format,
            good.position().clone(),
            good.operation().cloned(),
            broken,
            good.checksum(),
        );
        let answer = wait(log.append(&tenant(), &lease(&log), Position::from(2), &[two_lines]));
        assert!(matches!(answer, Err(LogError::Corrupt(_))), "{answer:?}");
    }
    assert_every_window(&log, 2);
    append(&log, 1);
    assert_every_window(&log, 3);
}

/// A log the earlier releases wrote goes on under this program: the lines
/// that were there stay as they are, byte for byte, the new record lands
/// after them as a line with a header, and a read gives back both kinds,
/// each passing the check its own format has. Rewriting the old lines, or
/// reading a new line as an old one, turns this red.
#[test]
fn old_lines_followed_by_new_ones_read_back_each_by_its_own_check() {
    const OLD: &str = include_str!("../../engram-data/tests/fixtures/third-slice-log.jsonl");
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(log_file(dir.path()).parent().unwrap()).unwrap();
    std::fs::write(log_file(dir.path()), OLD).unwrap();

    let log = FileLog::new(dir.path());
    let lease = lease(&log);
    let head = wait(log.head(&tenant())).unwrap();
    assert_eq!(head.0, 8, "the earlier release left eight records");
    wait(log.append(&tenant(), &lease, head, &[sealed(&record(9, 0))])).unwrap();

    let written = std::fs::read_to_string(log_file(dir.path())).unwrap();
    assert!(written.starts_with(OLD), "the old lines were rewritten");
    let added = &written[OLD.len()..];
    assert!(
        added.starts_with("{\"format\":5,\"position\":9,"),
        "{added}"
    );
    assert_eq!(added.matches('\n').count(), 1, "one record, one line");

    let back = wait(FileLog::new(dir.path()).read(&tenant(), Position::from(1), 20)).unwrap();
    let formats: Vec<u32> = back.iter().map(engram_data::SealedRecord::format).collect();
    assert_eq!(formats, [1, 1, 1, 1, 1, 1, 1, 1, 5]);
    for (stored, position) in back.iter().zip(1u64..) {
        let (at, domain) = match stored.check().unwrap() {
            Checked::Opened(record) => (record.position, record.domain),
            Checked::Sealed(skeleton) => (skeleton.position, skeleton.domain),
        };
        assert_eq!(at, position);
        assert_eq!(domain, "default");
    }
}

/// A log file that is there and cannot be read is an error, not an empty
/// log: answering head 0 for it would let a writer start a second history.
#[test]
fn a_log_that_cannot_be_read_is_an_error_not_an_empty_log() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let log = FileLog::new(dir.path());
    append(&log, 3);
    hand_over(&log);
    let file = log_file(dir.path());
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
    let another = FileLog::new(dir.path());
    let head = wait(another.head(&tenant()));
    let read = wait(another.read(&tenant(), Position::from(1), 10));
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(head.is_err(), "{head:?}");
    assert!(read.is_err(), "{read:?}");
    assert_eq!(wait(another.head(&tenant())).unwrap().0, 3);
}

/// A last line that is whole and is not the record it should be never
/// landed: the next writer drops it and goes on from the record before.
/// The same damage before the last line is not a tail and is refused, with
/// the log left as it is. Dropping whatever does not parse, wherever it is,
/// turns this red; so does refusing a damaged tail.
#[test]
fn a_damaged_last_line_is_dropped_and_a_damaged_earlier_one_is_refused() {
    use engram_data::ports::{AcquireError, LogError};
    let damage = |dir: &FsPath, line: usize| {
        let text = std::fs::read_to_string(log_file(dir)).unwrap();
        let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
        // A member that stays in the clear, so the line still parses and
        // only its checksum tells.
        lines[line] = lines[line].replacen("\"domain\":\"default\"", "\"domain\":\"defaulX\"", 1);
        let mut text = lines.join("\n");
        text.push('\n');
        std::fs::write(log_file(dir), text).unwrap();
    };

    let dir = tempfile::tempdir().unwrap();
    let log = FileLog::new(dir.path());
    append(&log, 4);
    hand_over(&log);
    damage(dir.path(), 3);
    let next = FileLog::new(dir.path());
    assert_eq!(
        wait(next.head(&tenant())).unwrap().0,
        4,
        "not yet looked at"
    );
    // Taking the lease is when the tail is mended.
    lease(&next);
    assert_eq!(
        wait(next.head(&tenant())).unwrap().0,
        3,
        "the damaged tail is gone"
    );
    append(&next, 1);
    assert_every_window(&next, 4);
    assert_eq!(
        std::fs::read_to_string(log_file(dir.path()))
            .unwrap()
            .lines()
            .count(),
        4
    );

    let dir = tempfile::tempdir().unwrap();
    let log = FileLog::new(dir.path());
    append(&log, 4);
    hand_over(&log);
    damage(dir.path(), 1);
    let before = std::fs::read(log_file(dir.path())).unwrap();
    let next = FileLog::new(dir.path());
    let taken = wait(next.acquire(&tenant(), "a-writer", std::time::Duration::from_secs(60)));
    assert!(
        matches!(taken, Err(AcquireError::Log(LogError::Maintenance(_)))),
        "{taken:?}"
    );
    assert_eq!(std::fs::read(log_file(dir.path())).unwrap(), before);
}

/// A baseline over `records` reaching `through`, with the digest the log
/// checks when it is installed.
fn baseline(id: &str, through: u64, records: Vec<SealedRecord>) -> Baseline {
    let mut bytes = Vec::new();
    for record in &records {
        bytes.extend_from_slice(&record.line());
        bytes.push(b'\n');
    }
    let digest = Digest::try_from(format!("sha256:{}", sha256_hex(&bytes))).unwrap();
    Baseline {
        id: id.to_owned(),
        through: Position::from(through),
        digest,
        records,
    }
}

/// Deleting a prefix when the log file is gone is not an error: the
/// baseline still answers and the head stays where it was. Treating a
/// missing file as a failure turns this red.
#[test]
fn a_prefix_deleted_when_the_log_file_is_gone_answers_from_the_baseline() {
    let dir = tempfile::tempdir().unwrap();
    let log = FileLog::new(dir.path());
    append(&log, 3);
    let kept = vec![sealed(&record(1, 13)), sealed(&record(3, 0))];
    wait(log.install_baseline(&tenant(), &baseline("base-1", 3, kept))).unwrap();
    std::fs::remove_file(log_file(dir.path())).unwrap();
    wait(log.delete_prefix(&tenant(), Position::from(3))).unwrap();
    assert_eq!(positions(&log, 1, 10), vec![1, 3]);
    assert_eq!(wait(log.head(&tenant())).unwrap().0, 3);
}

/// A log that cannot be read is an error, not an empty log: deleting a
/// prefix swallows only a missing file. Treating every read failure as
/// nothing to delete turns this red.
#[test]
fn a_prefix_deleted_when_the_log_cannot_be_read_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let log = FileLog::new(dir.path());
    append(&log, 3);
    let kept = vec![sealed(&record(1, 13)), sealed(&record(3, 0))];
    wait(log.install_baseline(&tenant(), &baseline("base-1", 3, kept))).unwrap();
    let file = log_file(dir.path());
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    let refused = wait(log.delete_prefix(&tenant(), Position::from(3)));
    assert!(
        refused.is_err(),
        "a log that cannot be read is an error: {refused:?}"
    );
}

/// A log file shortened to nothing still reaches the baseline that covers
/// its prefix: the head is the baseline's reach and an append continues
/// after it. Dropping the baseline's reach when the table is rebuilt turns
/// this red.
#[test]
fn a_log_shortened_to_nothing_still_reaches_its_baseline() {
    let dir = tempfile::tempdir().unwrap();
    let log = FileLog::new(dir.path());
    append(&log, 5);
    let kept = vec![sealed(&record(1, 13)), sealed(&record(3, 0))];
    wait(log.install_baseline(&tenant(), &baseline("base-1", 3, kept))).unwrap();
    assert_eq!(positions(&log, 1, 10), vec![1, 3, 4, 5]);
    std::fs::write(log_file(dir.path()), b"").unwrap();
    assert_eq!(wait(log.head(&tenant())).unwrap().0, 3);
    assert_eq!(positions(&log, 1, 10), vec![1, 3]);
    let next = sealed(&record(4, 52));
    let landed = wait(log.append(&tenant(), &lease(&log), Position::from(3), &[next])).unwrap();
    assert_eq!(landed.0, 4);
    let operation = engram_contract::OperationId::try_from("op-4").unwrap();
    assert_eq!(
        wait(log.position_of(&tenant(), &operation))
            .unwrap()
            .map(|at| at.0),
        Some(4),
        "the record appended after the baseline is found at its position"
    );
}

/// Records of one length, so a file rewritten by another handle puts a
/// whole record where the table remembers a line starting.
fn append_even(log: &FileLog, count: u64) {
    for _ in 0..count {
        let head = wait(log.head(&tenant())).unwrap();
        let next = sealed(&record(head.0 + 1, 13));
        wait(log.append(&tenant(), &lease(log), head, &[next])).unwrap();
    }
}

/// A handle whose table was built before another handle deleted the prefix
/// and appended past the old length reads the file as it is now: the line
/// the table remembers last is another record there, so the table is built
/// again, and its head and operations are the file's. Trusting a line that
/// is not the record at its position turns this red.
#[test]
fn a_file_rewritten_and_grown_by_another_handle_is_read_as_it_is_now() {
    let dir = tempfile::tempdir().unwrap();
    let first = FileLog::new(dir.path());
    append_even(&first, 5);
    assert_eq!(positions(&first, 1, 10), vec![1, 2, 3, 4, 5]);
    hand_over(&first);
    let other = FileLog::new(dir.path());
    let kept = vec![sealed(&record(1, 13)), sealed(&record(3, 13))];
    wait(other.install_baseline(&tenant(), &baseline("base-1", 3, kept))).unwrap();
    wait(other.delete_prefix(&tenant(), Position::from(3))).unwrap();
    append_even(&other, 4);
    // The file now holds positions 4 to 9; its fifth line starts where
    // position 5 started before, and holds position 8. What the table alone
    // answers comes first, before a read could notice the file and rebuild
    // it: the head and where an operation landed.
    assert_eq!(wait(first.head(&tenant())).unwrap().0, 9);
    let operation = engram_contract::OperationId::try_from("op-9").unwrap();
    assert_eq!(
        wait(first.position_of(&tenant(), &operation))
            .unwrap()
            .map(|at| at.0),
        Some(9)
    );
    assert_eq!(positions(&first, 1, 20), vec![1, 3, 4, 5, 6, 7, 8, 9]);
    assert_eq!(positions(&first, 6, 2), vec![6, 7]);
}

/// A handle that takes the lease writes after the log as it is, even when
/// another handle rewrote it to the length this handle last saw: the new
/// holder starts from the file, not from the table it kept. Granting the
/// lease over the old table turns this red.
#[test]
fn a_holder_after_a_rewrite_of_the_same_length_appends_after_the_log_as_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let first = FileLog::new(dir.path());
    append_even(&first, 5);
    let length = std::fs::metadata(log_file(dir.path())).unwrap().len();
    hand_over(&first);
    let other = FileLog::new(dir.path());
    let kept = vec![sealed(&record(1, 13)), sealed(&record(3, 13))];
    wait(other.install_baseline(&tenant(), &baseline("base-1", 3, kept))).unwrap();
    wait(other.delete_prefix(&tenant(), Position::from(3))).unwrap();
    append_even(&other, 3);
    hand_over(&other);
    assert_eq!(
        std::fs::metadata(log_file(dir.path())).unwrap().len(),
        length,
        "positions 4 to 8 take the bytes 1 to 5 took"
    );
    let writer = lease(&first);
    let head = wait(first.head(&tenant())).unwrap();
    assert_eq!(head.0, 8);
    let next = sealed(&record(9, 13));
    wait(first.append(&tenant(), &writer, head, &[next])).unwrap();
    assert_eq!(positions(&first, 1, 20), vec![1, 3, 4, 5, 6, 7, 8, 9]);
}

/// A handle whose table describes a file reads the one that took its place
/// even when the new one has its identity and its length, as a file given a
/// freed inode number again can: a changed time is enough to look again.
/// The new file is written in place here, which keeps the identity. Trusting
/// a table whose file has the same identity and length turns this red.
#[test]
fn a_file_of_the_same_identity_and_length_but_another_time_is_read_as_it_is_now() {
    let dir = tempfile::tempdir().unwrap();
    let first = FileLog::new(dir.path());
    append_even(&first, 5);
    assert_eq!(wait(first.head(&tenant())).unwrap().0, 5);
    hand_over(&first);
    // The same log after a reclaim through 3 and three appends, made in a
    // second directory and written over the first file in place.
    let elsewhere = tempfile::tempdir().unwrap();
    let other = FileLog::new(elsewhere.path());
    append_even(&other, 5);
    let kept = vec![sealed(&record(1, 13)), sealed(&record(3, 13))];
    wait(other.install_baseline(&tenant(), &baseline("base-1", 3, kept))).unwrap();
    wait(other.delete_prefix(&tenant(), Position::from(3))).unwrap();
    append_even(&other, 3);
    let file = log_file(dir.path());
    let then = std::fs::metadata(&file).unwrap().modified().unwrap();
    std::fs::write(&file, std::fs::read(log_file(elsewhere.path())).unwrap()).unwrap();
    std::fs::write(
        baseline_file(dir.path()),
        std::fs::read(baseline_file(elsewhere.path())).unwrap(),
    )
    .unwrap();
    OpenOptions::new()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(then + std::time::Duration::from_secs(1))
        .unwrap();
    assert_eq!(wait(first.head(&tenant())).unwrap().0, 8);
    assert_eq!(positions(&first, 1, 20), vec![1, 3, 4, 5, 6, 7, 8]);
}

/// A log written over in place, longer now, whose line at the last offset
/// the table knows holds a later record than the table has there: the table
/// is built again, so the head is the file's. Keeping the table, which then
/// takes the new last line for the record after its own, turns this red.
#[test]
fn a_log_written_over_in_place_with_another_record_at_a_known_line_is_read_as_it_is_now() {
    let dir = tempfile::tempdir().unwrap();
    let first = FileLog::new(dir.path());
    append_even(&first, 5);
    let kept = vec![sealed(&record(1, 13)), sealed(&record(3, 13))];
    wait(first.install_baseline(&tenant(), &baseline("base-1", 3, kept))).unwrap();
    wait(first.delete_prefix(&tenant(), Position::from(3))).unwrap();
    assert_eq!(wait(first.head(&tenant())).unwrap().0, 5);
    hand_over(&first);
    // The same log after a reclaim through 4 and two appends, made in a
    // second directory: its lines 5, 6 and 7 sit where 4 and 5 sat.
    let elsewhere = tempfile::tempdir().unwrap();
    let other = FileLog::new(elsewhere.path());
    append_even(&other, 5);
    let kept = vec![sealed(&record(1, 13)), sealed(&record(4, 13))];
    wait(other.install_baseline(&tenant(), &baseline("base-2", 4, kept))).unwrap();
    wait(other.delete_prefix(&tenant(), Position::from(4))).unwrap();
    append_even(&other, 2);
    std::fs::write(
        log_file(dir.path()),
        std::fs::read(log_file(elsewhere.path())).unwrap(),
    )
    .unwrap();
    std::fs::write(
        baseline_file(dir.path()),
        std::fs::read(baseline_file(elsewhere.path())).unwrap(),
    )
    .unwrap();
    assert_eq!(wait(first.head(&tenant())).unwrap().0, 7);
    assert_eq!(positions(&first, 1, 20), vec![1, 4, 5, 6, 7]);
}

/// A log cut short and given back its earlier time is read as it is now:
/// a changed length is enough to look again. Looking only when the time
/// changed turns this red.
#[test]
fn a_log_cut_short_at_its_earlier_time_is_read_as_it_is_now() {
    let dir = tempfile::tempdir().unwrap();
    let log = FileLog::new(dir.path());
    append_even(&log, 8);
    assert_eq!(wait(log.head(&tenant())).unwrap().0, 8);
    let file = log_file(dir.path());
    let then = std::fs::metadata(&file).unwrap().modified().unwrap();
    let bytes = std::fs::read(&file).unwrap();
    let mut cut = bytes.len() - 1;
    for _ in 0..2 {
        cut = bytes[..cut]
            .iter()
            .rposition(|byte| *byte == b'\n')
            .unwrap();
    }
    let handle = OpenOptions::new().write(true).open(&file).unwrap();
    handle.set_len(u64::try_from(cut + 1).unwrap()).unwrap();
    handle.set_modified(then).unwrap();
    drop(handle);
    assert_eq!(wait(log.head(&tenant())).unwrap().0, 6);
    assert_every_window(&log, 6);
}

/// A handle reads the log another handle put in place by a rename, even
/// when the new file has the length and the time of the one it replaced:
/// it is another file. Trusting a table whose file has the same length and
/// time turns this red.
#[test]
fn a_log_replaced_at_the_same_length_and_time_is_read_as_it_is_now() {
    let dir = tempfile::tempdir().unwrap();
    let first = FileLog::new(dir.path());
    append_even(&first, 5);
    assert_eq!(wait(first.head(&tenant())).unwrap().0, 5);
    hand_over(&first);
    let elsewhere = tempfile::tempdir().unwrap();
    let other = FileLog::new(elsewhere.path());
    append_even(&other, 5);
    let kept = vec![sealed(&record(1, 13)), sealed(&record(3, 13))];
    wait(other.install_baseline(&tenant(), &baseline("base-1", 3, kept))).unwrap();
    wait(other.delete_prefix(&tenant(), Position::from(3))).unwrap();
    append_even(&other, 3);
    let file = log_file(dir.path());
    let before = std::fs::metadata(&file).unwrap();
    let next = dir.path().join("tenant-a").join("log.next");
    std::fs::copy(log_file(elsewhere.path()), &next).unwrap();
    assert_eq!(std::fs::metadata(&next).unwrap().len(), before.len());
    OpenOptions::new()
        .write(true)
        .open(&next)
        .unwrap()
        .set_modified(before.modified().unwrap())
        .unwrap();
    std::fs::rename(&next, &file).unwrap();
    std::fs::copy(baseline_file(elsewhere.path()), baseline_file(dir.path())).unwrap();
    assert_eq!(wait(first.head(&tenant())).unwrap().0, 8);
    assert_eq!(positions(&first, 1, 20), vec![1, 3, 4, 5, 6, 7, 8]);
}

/// A handle that read one baseline reads the one another handle installed
/// after it, even one of the same length and time: the file was replaced,
/// so it is another file. Keeping the first baseline turns this red.
#[test]
fn a_baseline_installed_by_another_handle_is_read_even_at_the_same_length_and_time() {
    let dir = tempfile::tempdir().unwrap();
    let first = FileLog::new(dir.path());
    append_even(&first, 5);
    let one = vec![sealed(&record(1, 13)), sealed(&record(3, 13))];
    wait(first.install_baseline(&tenant(), &baseline("base-1", 3, one))).unwrap();
    assert_eq!(positions(&first, 1, 3), vec![1, 3, 4]);
    let file = baseline_file(dir.path());
    let then = std::fs::metadata(&file).unwrap().modified().unwrap();
    let other = FileLog::new(dir.path());
    let two = vec![sealed(&record(2, 13)), sealed(&record(3, 13))];
    wait(other.install_baseline(&tenant(), &baseline("base-2", 3, two))).unwrap();
    OpenOptions::new()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(then)
        .unwrap();
    let held = wait(first.baseline(&tenant())).unwrap().unwrap();
    assert_eq!(held.id, "base-2");
    assert_eq!(positions(&first, 1, 3), vec![2, 3, 4]);
}

/// A handle that installs a baseline reads that one afterwards, even when
/// the file it replaced had the same length and time: installing forgets
/// what was read before. Keeping the earlier read turns this red.
#[test]
fn a_baseline_installed_by_the_same_handle_is_read_even_at_the_same_length_and_time() {
    let dir = tempfile::tempdir().unwrap();
    let log = FileLog::new(dir.path());
    append_even(&log, 5);
    let one = vec![sealed(&record(1, 13)), sealed(&record(3, 13))];
    wait(log.install_baseline(&tenant(), &baseline("base-1", 3, one))).unwrap();
    assert_eq!(positions(&log, 1, 3), vec![1, 3, 4]);
    let file = baseline_file(dir.path());
    let then = std::fs::metadata(&file).unwrap().modified().unwrap();
    let two = vec![sealed(&record(2, 13)), sealed(&record(3, 13))];
    wait(log.install_baseline(&tenant(), &baseline("base-2", 3, two))).unwrap();
    OpenOptions::new()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(then)
        .unwrap();
    assert_eq!(wait(log.baseline(&tenant())).unwrap().unwrap().id, "base-2");
    assert_eq!(positions(&log, 1, 3), vec![2, 3, 4]);
}

/// A baseline file written over in place, as a file given a freed inode
/// number again can look, is read again when its length or its time
/// changed: either one is enough. Requiring both, or trusting the identity
/// alone, turns this red.
#[test]
fn a_baseline_written_over_in_place_is_read_again_when_its_length_or_time_changed() {
    let dir = tempfile::tempdir().unwrap();
    let log = FileLog::new(dir.path());
    append_even(&log, 5);
    let one = vec![sealed(&record(1, 13)), sealed(&record(3, 13))];
    wait(log.install_baseline(&tenant(), &baseline("base-1", 3, one))).unwrap();
    assert_eq!(positions(&log, 1, 3), vec![1, 3, 4]);
    let file = baseline_file(dir.path());
    let then = std::fs::metadata(&file).unwrap().modified().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let other = FileLog::new(elsewhere.path());
    append_even(&other, 5);
    let in_place = |records: Vec<SealedRecord>, id: &str, at: std::time::SystemTime| {
        wait(other.install_baseline(&tenant(), &baseline(id, 3, records))).unwrap();
        std::fs::write(
            &file,
            std::fs::read(baseline_file(elsewhere.path())).unwrap(),
        )
        .unwrap();
        OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(at)
            .unwrap();
    };
    // Another length at the same time.
    in_place(vec![sealed(&record(2, 13))], "base-2", then);
    assert_eq!(positions(&log, 1, 3), vec![2, 4, 5]);
    // The same length at another time.
    let later = then + std::time::Duration::from_secs(1);
    in_place(vec![sealed(&record(3, 13))], "base-3", later);
    assert_eq!(wait(log.baseline(&tenant())).unwrap().unwrap().id, "base-3");
    assert_eq!(positions(&log, 1, 3), vec![3, 4, 5]);
}

/// A baseline file that is there but cannot be read is an error, not the
/// absence of a baseline: reading the tail alone would answer as if the
/// prefix held nothing. Only a missing file is no baseline; treating every
/// failure to read it as one turns this red.
#[test]
fn a_baseline_that_cannot_be_read_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let log = FileLog::new(dir.path());
    append(&log, 3);
    let file = baseline_file(dir.path());
    std::fs::create_dir(&file).unwrap();
    let read = wait(log.baseline(&tenant()));
    assert!(read.is_err(), "a baseline that is a directory: {read:?}");
    let read = wait(log.read(&tenant(), Position::from(1), 10));
    assert!(read.is_err(), "a read over it: {read:?}");
}

/// A baseline file whose metadata cannot be read is an error too, for the
/// same reason. Treating every metadata failure as no baseline turns this
/// red.
#[cfg(unix)]
#[test]
fn a_baseline_whose_metadata_cannot_be_read_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let log = FileLog::new(dir.path());
    append(&log, 3);
    let file = baseline_file(dir.path());
    std::os::unix::fs::symlink(&file, &file).unwrap();
    let read = wait(log.baseline(&tenant()));
    assert!(
        read.is_err(),
        "a baseline that is a loop of links: {read:?}"
    );
}

/// A maintenance mark or a backup hold whose file is there and cannot be
/// read is an error, not the absence of one: answering "no mark" would let
/// writes in over a half-done reclaim, and "no hold" would let a reclaim
/// delete what a backup is copying. A loop of links stands for a file that
/// fails to open. Treating every failure to read as "none" turns this red.
#[cfg(unix)]
#[test]
fn a_mark_or_a_hold_that_cannot_be_read_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let log = FileLog::new(dir.path());
    append(&log, 1);
    let tenant_dir = dir.path().join("tenant-a");
    let mark = tenant_dir.join("log.maintenance");
    std::os::unix::fs::symlink(&mark, &mark).unwrap();
    let read = wait(log.maintenance(&tenant()));
    assert!(read.is_err(), "a mark that is a loop of links: {read:?}");
    let hold_file = tenant_dir.join("log.backup");
    std::os::unix::fs::symlink(&hold_file, &hold_file).unwrap();
    let held = wait(log.backup_held(&tenant()));
    assert!(held.is_err(), "a hold that is a loop of links: {held:?}");
    let released = wait(log.release_backup(&tenant(), "backup-1"));
    assert!(
        released.is_err(),
        "releasing a hold that is a loop of links: {released:?}"
    );
}

/// Releasing a hold that is read and cannot be removed is an error, not a
/// hold released: the hold still stands and holds up a reclaim. A tenant
/// directory that does not let its entries go stands for the failure.
/// Treating every failure to remove as "already gone" turns this red.
#[cfg(unix)]
#[test]
fn a_hold_that_cannot_be_removed_is_an_error() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let log = FileLog::new(dir.path());
    append(&log, 1);
    wait(log.hold_backup(&tenant(), "backup-1", std::time::Duration::from_secs(600))).unwrap();
    let tenant_dir = dir.path().join("tenant-a");
    let before = std::fs::metadata(&tenant_dir).unwrap().permissions();
    std::fs::set_permissions(&tenant_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    let released = wait(log.release_backup(&tenant(), "backup-1"));
    std::fs::set_permissions(&tenant_dir, before).unwrap();
    assert!(released.is_err(), "a hold that stays: {released:?}");
    assert!(wait(log.backup_held(&tenant())).unwrap());
}

/// Clearing a mark that is a directory is an error, not a mark taken away:
/// the mark is still there. Treating every failure to remove as "no mark"
/// turns this red.
#[test]
fn a_mark_that_cannot_be_removed_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let log = FileLog::new(dir.path());
    append(&log, 1);
    let mark = dir.path().join("tenant-a").join("log.maintenance");
    std::fs::create_dir(&mark).unwrap();
    std::fs::write(mark.join("inside"), b"x").unwrap();
    let cleared = wait(log.clear_maintenance(&tenant()));
    assert!(cleared.is_err(), "a mark that is a directory: {cleared:?}");
    assert!(mark.exists());
}

/// A torn write at the end of the log is left out of the rewrite that
/// deletes a prefix, as it is left out of every read. Taking every byte
/// after a newline into the rewrite turns this red.
#[test]
fn a_prefix_deleted_leaves_a_torn_tail_out_of_the_rewrite() {
    let dir = tempfile::tempdir().unwrap();
    let log = FileLog::new(dir.path());
    append(&log, 5);
    let kept = vec![sealed(&record(1, 13)), sealed(&record(3, 0))];
    wait(log.install_baseline(&tenant(), &baseline("base-1", 3, kept))).unwrap();
    let mut bytes = std::fs::read(log_file(dir.path())).unwrap();
    bytes.extend_from_slice(b"{\"position\":6,\"torn");
    std::fs::write(log_file(dir.path()), bytes).unwrap();
    let reopened = FileLog::new(dir.path());
    wait(reopened.delete_prefix(&tenant(), Position::from(3))).unwrap();
    assert_eq!(wait(reopened.head(&tenant())).unwrap().0, 5);
    assert_eq!(positions(&reopened, 4, 10), vec![4, 5]);
    let written = std::fs::read(log_file(dir.path())).unwrap();
    assert!(
        !written.windows(4).any(|window| window == b"torn"),
        "the torn write is not kept"
    );
}
