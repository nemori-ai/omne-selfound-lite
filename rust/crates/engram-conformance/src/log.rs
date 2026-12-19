//! The log port's conformance cases: what any backend that holds the log
//! must do with records, whatever it is built on.
//!
//! Property guarded: the log is an append-only sequence of sealed records at
//! positions 1, 2, 3 with no gap. A record reads back as it was stored, down
//! to its bytes and checksum. An append names the head it expects and lands
//! all of its records or none. The log knows where each operation id was
//! appended. The lease has cases of its own in [`crate::lease`].
//!
//! Each case is a function over the port and gets a log of its own, empty.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]
#![expect(
    clippy::missing_assert_message,
    reason = "each case is one test: its name and the two values shown say what failed"
)]

use std::time::Duration;

use engram_contract::{Digest, ItemId, OperationId, Position, TenantId, Version};
use engram_data::ports::{Baseline, BaselineInfo, Lease, LogError, LogStore};
use engram_data::record::{LogRecord, sha256_hex};
use engram_data::seal::SealedRecord;

use crate::master::sealed;

fn tenant() -> TenantId {
    TenantId::try_from("tenant-a").unwrap()
}

fn operation(name: &str) -> OperationId {
    OperationId::try_from(name).unwrap()
}

/// A record at `position`, valid as the log sees one, carrying `operation`
/// and `padding` bytes that make records differ in length.
fn record(position: u64, operation_id: Option<&str>, padding: usize) -> SealedRecord {
    let record = LogRecord {
        position,
        operation_id: operation_id.map(operation),
        fingerprint: operation_id.map(|_| "x".repeat(padding)),
        domain: "default".to_owned(),
        schema_version: 0,
        batch: Vec::new(),
        attribution: Vec::new(),
        effects: Vec::new(),
        receipt: engram_data::record::RecordedReceipt::item(
            Position::from(position),
            None,
            ItemId::try_from("item").unwrap(),
            Version::from(std::num::NonZeroU64::new(1).unwrap()),
        ),
        reclaim: None,
    };
    sealed(&record, &tenant())
}

/// The records at `positions`, each under the operation id `op-<position>`.
fn records(positions: std::ops::RangeInclusive<u64>) -> Vec<SealedRecord> {
    positions
        .map(|position| {
            let padding = usize::try_from(position % 7).unwrap() * 13;
            record(position, Some(&format!("op-{position}")), padding)
        })
        .collect()
}

async fn lease(log: &dyn LogStore) -> Lease {
    log.acquire(&tenant(), "a-writer", Duration::from_secs(600))
        .await
        .unwrap()
}

async fn head(log: &dyn LogStore) -> u64 {
    log.head(&tenant()).await.unwrap().0
}

/// Append `group` after `expected` under the tenant's lease.
async fn append(
    log: &dyn LogStore,
    expected: u64,
    group: &[SealedRecord],
) -> Result<Position, LogError> {
    let lease = lease(log).await;
    log.append(&tenant(), &lease, Position::from(expected), group)
        .await
}

async fn read(log: &dyn LogStore, from: u64, limit: usize) -> Vec<SealedRecord> {
    log.read(&tenant(), Position::from(from), limit)
        .await
        .unwrap()
}

async fn positions(log: &dyn LogStore, from: u64, limit: usize) -> Vec<u64> {
    read(log, from, limit)
        .await
        .iter()
        .map(|record| record.position().0)
        .collect()
}

/// An append that must not land: refused, not as a lease matter, and the
/// log is what it was.
async fn is_refused(log: &dyn LogStore, expected: u64, group: &[SealedRecord]) {
    let before = read(log, 1, 1024).await;
    let refused = append(log, expected, group).await;
    assert!(
        matches!(&refused, Err(error) if !matches!(error, LogError::NotWriter)),
        "expected {expected}: {refused:?}"
    );
    let after = read(log, 1, 1024).await;
    assert_eq!(after.len(), before.len(), "nothing landed");
    for (after, before) in after.iter().zip(&before) {
        assert_eq!(after.bytes(), before.bytes());
    }
}

/// An empty log has head 0, reads nothing and knows no operation id.
pub async fn an_empty_log_has_head_zero(log: &dyn LogStore) {
    assert_eq!(head(log).await, 0);
    assert!(read(log, 0, 10).await.is_empty());
    assert!(read(log, 1, 10).await.is_empty());
    let known = log.position_of(&tenant(), &operation("op-1")).await;
    assert!(matches!(known, Ok(None)), "{known:?}");
}

/// A record reads back as it was stored: its format, position, operation
/// id, bytes and checksum, and it still opens.
pub async fn a_record_reads_back_as_it_was_stored(log: &dyn LogStore) {
    let stored = [
        record(1, Some("op-1"), 40),
        record(2, None, 0),
        record(3, Some("op-3"), 900),
    ];
    assert_eq!(append(log, 0, &stored).await.unwrap().0, 3);
    assert_eq!(head(log).await, 3);
    let back = read(log, 1, 10).await;
    assert_eq!(back.len(), 3);
    for (back, stored) in back.iter().zip(&stored) {
        assert_eq!(back.format(), stored.format());
        assert_eq!(back.position().0, stored.position().0);
        assert_eq!(back.operation(), stored.operation());
        assert_eq!(back.bytes(), stored.bytes());
        assert_eq!(back.checksum(), stored.checksum());
        assert!(back.intact(), "position {}", back.position().0);
        assert!(
            matches!(back.check(), Ok(engram_data::seal::Checked::Sealed(skeleton))
                if skeleton.position == stored.position().0),
            "position {}",
            back.position().0
        );
    }
}

/// An append lands only after the head it names: a position already taken
/// is not written a second time, and a position past the next one leaves no
/// hole.
pub async fn an_append_lands_only_after_the_head_it_names(log: &dyn LogStore) {
    assert_eq!(append(log, 0, &records(1..=2)).await.unwrap().0, 2);
    // The same position again, under the head as it was and as it is.
    is_refused(log, 1, &[record(2, None, 5)]).await;
    is_refused(log, 2, &[record(2, None, 5)]).await;
    // A head that is not the log's.
    is_refused(log, 1, &records(3..=3)).await;
    is_refused(log, 3, &records(4..=4)).await;
    // A hole.
    is_refused(log, 2, &records(4..=4)).await;
    assert_eq!(append(log, 2, &records(3..=3)).await.unwrap().0, 3);
    assert_eq!(positions(log, 1, 10).await, [1, 2, 3]);
}

/// A group lands whole or not at all: one record of it out of place and
/// none of it is in the log.
pub async fn a_group_lands_whole_or_not_at_all(log: &dyn LogStore) {
    assert_eq!(append(log, 0, &records(1..=3)).await.unwrap().0, 3);
    for out_of_place in [[4u64, 6], [5, 6], [4, 4]] {
        let group: Vec<SealedRecord> = out_of_place
            .iter()
            .map(|position| record(*position, None, 5))
            .collect();
        is_refused(log, 3, &group).await;
    }
    assert_eq!(head(log).await, 3);
    assert_eq!(append(log, 3, &records(4..=5)).await.unwrap().0, 5);
    assert_eq!(positions(log, 1, 10).await, [1, 2, 3, 4, 5]);
}

/// A read is a window by position: the records from `from` on, in order,
/// at most `limit`. Position 0 is before the first record.
pub async fn a_read_is_a_window_by_position(log: &dyn LogStore) {
    // Appended in three goes, so a window crosses what one append landed.
    // The records are sealed once: sealing the same content again gives
    // other bytes, since every piece takes a fresh nonce.
    let first = records(1..=4);
    let fifth = records(5..=5);
    append(log, 0, &first).await.unwrap();
    append(log, 4, &fifth).await.unwrap();
    append(log, 5, &records(6..=9)).await.unwrap();
    for from in 0..=10u64 {
        for limit in [0usize, 1, 3, 9, 100] {
            let expected: Vec<u64> = (from.max(1)..=9).take(limit).collect();
            assert_eq!(
                positions(log, from, limit).await,
                expected,
                "from {from} limit {limit}"
            );
        }
    }
    assert_eq!(read(log, 5, 1).await[0].bytes(), fifth[0].bytes());
}

/// The log knows the position each operation id was appended at, for
/// records of any append, and knows nothing of an id that never was.
pub async fn an_operation_id_is_found_at_its_position(log: &dyn LogStore) {
    append(log, 0, &records(1..=3)).await.unwrap();
    append(log, 3, &[record(4, None, 0)]).await.unwrap();
    append(log, 4, &records(5..=6)).await.unwrap();
    for position in [1u64, 3, 5, 6] {
        let found = log
            .position_of(&tenant(), &operation(&format!("op-{position}")))
            .await
            .unwrap();
        assert_eq!(found.map(|position| position.0), Some(position));
    }
    for unknown in ["op-4", "op-7", "op"] {
        let found = log.position_of(&tenant(), &operation(unknown)).await;
        assert!(matches!(found, Ok(None)), "{unknown}: {found:?}");
    }
}

/// Each tenant has a log of its own: its positions, its records, its
/// operation ids.
pub async fn tenants_hold_separate_logs(log: &dyn LogStore) {
    let other = TenantId::try_from("tenant-b").unwrap();
    append(log, 0, &records(1..=2)).await.unwrap();
    assert_eq!(log.head(&other).await.unwrap().0, 0);
    let theirs = log
        .acquire(&other, "their-writer", Duration::from_secs(600))
        .await
        .unwrap();
    let landed = log
        .append(&other, &theirs, Position::from(0u64), &records(1..=1))
        .await
        .unwrap();
    assert_eq!(landed.0, 1);
    assert_eq!(head(log).await, 2);
    assert_eq!(
        log.read(&other, Position::from(1u64), 10)
            .await
            .unwrap()
            .len(),
        1
    );
    let found = log.position_of(&other, &operation("op-2")).await;
    assert!(matches!(found, Ok(None)), "{found:?}");
}

// --- the service state: the maintenance mark and the backup hold ---------------

fn other_tenant() -> TenantId {
    TenantId::try_from("tenant-b").unwrap()
}

/// A maintenance mark stands with its reason until it is taken away; a new
/// one replaces the reason; another tenant is not marked; taking away a mark
/// that is not there changes nothing.
pub async fn a_maintenance_mark_stands_and_is_taken_away(
    log: &dyn LogStore,
    _again: &dyn LogStore,
) {
    assert_eq!(log.maintenance(&tenant()).await.unwrap(), None);
    log.mark_maintenance(&tenant(), "reclaim committed")
        .await
        .unwrap();
    assert_eq!(
        log.maintenance(&tenant()).await.unwrap(),
        Some("reclaim committed".to_owned())
    );
    log.mark_maintenance(&tenant(), "restore under way")
        .await
        .unwrap();
    assert_eq!(
        log.maintenance(&tenant()).await.unwrap(),
        Some("restore under way".to_owned())
    );
    assert_eq!(
        log.maintenance(&other_tenant()).await.unwrap(),
        None,
        "another tenant is not marked"
    );
    log.clear_maintenance(&tenant()).await.unwrap();
    assert_eq!(log.maintenance(&tenant()).await.unwrap(), None);
    log.clear_maintenance(&tenant()).await.unwrap();
    assert_eq!(
        log.maintenance(&tenant()).await.unwrap(),
        None,
        "taking away what is not there changes nothing"
    );
}

/// A maintenance mark is durable: a handle opened afresh over the same log
/// reads it, and takes it away for both.
pub async fn a_maintenance_mark_survives_a_log_opened_afresh(
    log: &dyn LogStore,
    again: &dyn LogStore,
) {
    log.mark_maintenance(&tenant(), "reclaim committed")
        .await
        .unwrap();
    assert_eq!(
        again.maintenance(&tenant()).await.unwrap(),
        Some("reclaim committed".to_owned())
    );
    again.clear_maintenance(&tenant()).await.unwrap();
    assert_eq!(log.maintenance(&tenant()).await.unwrap(), None);
}

/// A backup hold stands while its time has not run out, runs out when it
/// has, and belongs to one tenant.
pub async fn a_backup_hold_stands_until_its_time_runs_out(
    log: &dyn LogStore,
    _again: &dyn LogStore,
) {
    assert!(!log.backup_held(&tenant()).await.unwrap());
    log.hold_backup(&tenant(), "backup-1", Duration::from_secs(600))
        .await
        .unwrap();
    assert!(log.backup_held(&tenant()).await.unwrap());
    assert!(
        !log.backup_held(&other_tenant()).await.unwrap(),
        "another tenant's log is not held"
    );
    log.hold_backup(&tenant(), "backup-2", Duration::from_millis(30))
        .await
        .unwrap();
    std::thread::sleep(Duration::from_millis(80));
    assert!(
        !log.backup_held(&tenant()).await.unwrap(),
        "a hold runs out when its time has passed"
    );
}

/// A hold is released by its holder; a release by someone else leaves it.
pub async fn a_backup_hold_released_leaves_none(log: &dyn LogStore, _again: &dyn LogStore) {
    log.hold_backup(&tenant(), "backup-1", Duration::from_secs(600))
        .await
        .unwrap();
    log.release_backup(&tenant(), "not-the-holder")
        .await
        .unwrap();
    assert!(
        log.backup_held(&tenant()).await.unwrap(),
        "a release by someone else leaves the hold standing"
    );
    log.release_backup(&tenant(), "backup-1").await.unwrap();
    assert!(!log.backup_held(&tenant()).await.unwrap());
    log.release_backup(&tenant(), "backup-1").await.unwrap();
    assert!(!log.backup_held(&tenant()).await.unwrap());
}

// --- the baseline ---------------------------------------------------------------

/// Two runs of records are the same when each stands at the same position
/// with the same bytes.
fn assert_records(found: &[SealedRecord], wanted: &[SealedRecord]) {
    assert_eq!(found.len(), wanted.len(), "the number of records");
    for (found, wanted) in found.iter().zip(wanted) {
        assert_eq!(found.position().0, wanted.position().0);
        assert_eq!(found.bytes(), wanted.bytes());
    }
}

/// A baseline whose records are `records`, reaching through `through`: the
/// checksum is taken over their stored lines, one after another.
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

/// A baseline replaces the prefix through its position: a read by position
/// answers its records first, then those after it; the head does not move
/// and an append continues after it.
pub async fn a_baseline_replaces_the_prefix_and_the_tail_follows(
    log: &dyn LogStore,
    _again: &dyn LogStore,
) {
    let stored = records(1..=5);
    assert_eq!(append(log, 0, &stored).await.unwrap().0, 5);
    assert!(log.baseline(&tenant()).await.unwrap().is_none());
    let kept = vec![stored[0].clone(), stored[2].clone()];
    let installed = baseline("base-1", 3, kept.clone());
    log.install_baseline(&tenant(), &installed).await.unwrap();
    let info: BaselineInfo = log.baseline(&tenant()).await.unwrap().unwrap();
    assert_eq!(info.id, "base-1");
    assert_eq!(info.through.0, 3);
    assert_eq!(info.digest, installed.digest);
    let back = log
        .baseline_records(&tenant(), "base-1")
        .await
        .unwrap()
        .unwrap();
    assert_records(&back, &kept);
    assert!(
        log.baseline_records(&tenant(), "base-other")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        log.baseline(&other_tenant()).await.unwrap().is_none(),
        "another tenant has no baseline"
    );
    assert_eq!(positions(log, 1, 10).await, vec![1, 3, 4, 5]);
    assert_eq!(positions(log, 2, 10).await, vec![3, 4, 5]);
    assert_eq!(positions(log, 4, 10).await, vec![4, 5]);
    assert_eq!(positions(log, 1, 2).await, vec![1, 3]);
    // A window that starts in the baseline and ends in the tail takes no
    // more than its limit from the two together.
    assert_eq!(positions(log, 1, 3).await, vec![1, 3, 4]);
    assert_eq!(positions(log, 3, 2).await, vec![3, 4]);
    assert_eq!(head(log).await, 5);
    let back = read(log, 1, 10).await;
    assert_eq!(back[0].bytes(), stored[0].bytes());
    assert_eq!(back[1].bytes(), stored[2].bytes());
    assert_eq!(back[2].bytes(), stored[3].bytes());
    let more = vec![record(6, None, 0)];
    assert_eq!(append(log, 5, &more).await.unwrap().0, 6);
    assert_eq!(positions(log, 1, 10).await, vec![1, 3, 4, 5, 6]);
}

/// Deleting the prefix takes the original records away, in steps and again;
/// the records after keep their bytes and positions, the baseline still
/// answers before them, and the head stays where it was.
pub async fn a_prefix_deleted_leaves_the_tail_as_it_was(log: &dyn LogStore, _again: &dyn LogStore) {
    let stored = records(1..=5);
    append(log, 0, &stored).await.unwrap();
    assert!(
        log.delete_prefix(&tenant(), Position::from(2))
            .await
            .is_err(),
        "without a baseline reaching there nothing is deleted"
    );
    let kept = vec![stored[0].clone(), stored[2].clone()];
    log.install_baseline(&tenant(), &baseline("base-1", 3, kept.clone()))
        .await
        .unwrap();
    assert!(
        log.delete_prefix(&tenant(), Position::from(4))
            .await
            .is_err(),
        "a delete past the baseline is refused"
    );
    log.delete_prefix(&tenant(), Position::from(2))
        .await
        .unwrap();
    log.delete_prefix(&tenant(), Position::from(3))
        .await
        .unwrap();
    log.delete_prefix(&tenant(), Position::from(3))
        .await
        .unwrap();
    assert_eq!(positions(log, 1, 10).await, vec![1, 3, 4, 5]);
    assert_eq!(head(log).await, 5);
    let tail = read(log, 4, 10).await;
    assert_eq!(tail.len(), 2);
    assert_eq!(tail[0].position().0, 4);
    assert_eq!(tail[0].bytes(), stored[3].bytes());
    assert_eq!(tail[1].position().0, 5);
    assert_eq!(tail[1].bytes(), stored[4].bytes());
    let more = vec![record(6, None, 0)];
    assert_eq!(append(log, 5, &more).await.unwrap().0, 6);
    assert_eq!(positions(log, 1, 10).await, vec![1, 3, 4, 5, 6]);
    // A baseline reaching the whole log, with the prefix deleted after
    // it, leaves the baseline answering and the head where it was.
    let third = vec![stored[0].clone(), stored[2].clone(), record(6, None, 0)];
    log.install_baseline(&tenant(), &baseline("base-2", 6, third))
        .await
        .unwrap();
    log.delete_prefix(&tenant(), Position::from(6))
        .await
        .unwrap();
    assert_eq!(positions(log, 1, 10).await, vec![1, 3, 6]);
    assert_eq!(head(log).await, 6);
}

/// A record standing at the position the prefix is deleted through is gone
/// with the rest of the prefix: its operation id is found nowhere unless
/// the baseline holds it. Keeping the record at the edge turns this red.
pub async fn a_prefix_deleted_drops_the_record_at_its_reach(
    log: &dyn LogStore,
    _again: &dyn LogStore,
) {
    let stored = records(1..=5);
    append(log, 0, &stored).await.unwrap();
    // The baseline reaches position 3 and holds only the record at 1.
    log.install_baseline(&tenant(), &baseline("base-1", 3, vec![stored[0].clone()]))
        .await
        .unwrap();
    log.delete_prefix(&tenant(), Position::from(3))
        .await
        .unwrap();
    assert_eq!(positions(log, 1, 10).await, vec![1, 4, 5]);
    assert_eq!(
        log.position_of(&tenant(), &operation("op-2"))
            .await
            .unwrap()
            .map(|at| at.0),
        None
    );
    assert_eq!(
        log.position_of(&tenant(), &operation("op-3"))
            .await
            .unwrap()
            .map(|at| at.0),
        None
    );
    assert_eq!(
        log.position_of(&tenant(), &operation("op-1"))
            .await
            .unwrap()
            .map(|at| at.0),
        Some(1)
    );
    let tail = read(log, 4, 10).await;
    assert_eq!(tail.len(), 2);
    assert_eq!(tail[0].bytes(), stored[3].bytes());
    assert_eq!(tail[1].bytes(), stored[4].bytes());
    let more = vec![record(6, None, 0)];
    assert_eq!(append(log, 5, &more).await.unwrap().0, 6);
    assert_eq!(positions(log, 1, 10).await, vec![1, 4, 5, 6]);
}

/// A baseline may carry the record after the head: installing it puts that
/// record in the log with it, the head moves to it, and an append goes on
/// after it once the prefix is deleted. A baseline that reaches further is
/// refused.
pub async fn a_baseline_may_carry_the_next_record(log: &dyn LogStore, _again: &dyn LogStore) {
    let stored = records(1..=3);
    append(log, 0, &stored).await.unwrap();
    let far = baseline("base-far", 5, vec![stored[0].clone(), record(5, None, 0)]);
    assert!(
        log.install_baseline(&tenant(), &far).await.is_err(),
        "a baseline past the record after the head is refused"
    );
    // Reaching the next position is not enough: the baseline must hold the
    // record there, and a record there does not carry a reach past it.
    let without = baseline("base-without", 4, vec![stored[0].clone()]);
    assert!(
        log.install_baseline(&tenant(), &without).await.is_err(),
        "a baseline reaching the next position without its record is refused"
    );
    let past = baseline("base-past", 5, vec![stored[0].clone(), record(4, None, 0)]);
    assert!(
        log.install_baseline(&tenant(), &past).await.is_err(),
        "a baseline whose last record is the next one but whose reach is past it is refused"
    );
    assert!(log.baseline(&tenant()).await.unwrap().is_none());
    let next = record(4, Some("op-4"), 0);
    log.install_baseline(
        &tenant(),
        &baseline("base-1", 4, vec![stored[0].clone(), next.clone()]),
    )
    .await
    .unwrap();
    assert_eq!(head(log).await, 4);
    assert_eq!(positions(log, 1, 10).await, vec![1, 4]);
    assert_eq!(read(log, 4, 1).await[0].bytes(), next.bytes());
    assert_eq!(
        log.position_of(&tenant(), &operation("op-4"))
            .await
            .unwrap()
            .map(|at| at.0),
        Some(4)
    );
    log.delete_prefix(&tenant(), Position::from(3))
        .await
        .unwrap();
    assert_eq!(positions(log, 1, 10).await, vec![1, 4]);
    assert_eq!(head(log).await, 4);
    assert_eq!(append(log, 4, &[record(5, None, 0)]).await.unwrap().0, 5);
    assert_eq!(positions(log, 1, 10).await, vec![1, 4, 5]);
}

/// An empty log takes a baseline of any reach, as a restore installs one:
/// the head moves to its reach, its records read back and an append goes on
/// after it. A log that holds a record does not.
pub async fn an_empty_log_takes_a_baseline_of_any_reach(log: &dyn LogStore, again: &dyn LogStore) {
    let kept = vec![record(2, Some("op-2"), 0), record(5, None, 0)];
    let installed = baseline("base-restored", 7, kept.clone());
    log.install_baseline(&tenant(), &installed).await.unwrap();
    assert_eq!(head(log).await, 7);
    assert_eq!(head(again).await, 7);
    assert_eq!(positions(log, 1, 10).await, vec![2, 5]);
    assert_eq!(
        log.position_of(&tenant(), &operation("op-2"))
            .await
            .unwrap()
            .map(|at| at.0),
        Some(2)
    );
    let info = log.baseline(&tenant()).await.unwrap().unwrap();
    assert_eq!((info.id.as_str(), info.through.0), ("base-restored", 7));
    assert_eq!(append(log, 7, &[record(8, None, 0)]).await.unwrap().0, 8);
    assert_eq!(positions(log, 1, 10).await, vec![2, 5, 8]);
    let far = baseline("base-far", 20, vec![kept[0].clone()]);
    assert!(
        log.install_baseline(&tenant(), &far).await.is_err(),
        "a log that holds records takes no baseline past its head"
    );
}

/// A second baseline replaces the one before: the older one is no longer
/// held, the new one answers, and the tail after it follows.
pub async fn a_baseline_replaces_the_one_before(log: &dyn LogStore, _again: &dyn LogStore) {
    let stored = records(1..=5);
    append(log, 0, &stored).await.unwrap();
    log.install_baseline(
        &tenant(),
        &baseline("base-1", 3, vec![stored[0].clone(), stored[2].clone()]),
    )
    .await
    .unwrap();
    log.delete_prefix(&tenant(), Position::from(3))
        .await
        .unwrap();
    let second = vec![stored[1].clone(), stored[4].clone()];
    let installed = baseline("base-2", 5, second.clone());
    log.install_baseline(&tenant(), &installed).await.unwrap();
    let info: BaselineInfo = log.baseline(&tenant()).await.unwrap().unwrap();
    assert_eq!(info.id, "base-2");
    assert_eq!(info.through.0, 5);
    assert_eq!(info.digest, installed.digest);
    assert!(
        log.baseline_records(&tenant(), "base-1")
            .await
            .unwrap()
            .is_none()
    );
    let back = log
        .baseline_records(&tenant(), "base-2")
        .await
        .unwrap()
        .unwrap();
    assert_records(&back, &second);
    assert_eq!(positions(log, 1, 10).await, vec![2, 5]);
    log.delete_prefix(&tenant(), Position::from(5))
        .await
        .unwrap();
    assert_eq!(positions(log, 1, 10).await, vec![2, 5]);
    assert_eq!(head(log).await, 5);
    let more = vec![record(6, None, 0)];
    assert_eq!(append(log, 5, &more).await.unwrap().0, 6);
    assert_eq!(positions(log, 1, 10).await, vec![2, 5, 6]);
}
