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
