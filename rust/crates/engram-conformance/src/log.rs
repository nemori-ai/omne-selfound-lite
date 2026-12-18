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

use engram_contract::{ItemId, OperationId, Position, TenantId, Version};
use engram_data::ports::{Lease, LogError, LogStore};
use engram_data::record::LogRecord;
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
