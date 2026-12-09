//! The file backend's writer lease: the port's lease cases, and what the
//! lock file adds to them.
//!
//! Property guarded: a tenant directory has one writer. Through one handle
//! the lease behaves as the lease table says. Across handles, which is
//! across processes, the lock on `log.lock` keeps a second writer out for as
//! long as the first one lives, whatever the lease's expiry says, and the
//! epoch in `log.lease` only grows, across handles and restarts.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use std::time::Duration;

use async_trait::async_trait;
use engram_contract::{OperationId, Position, TenantId};
use engram_data::ports::{AcquireError, Lease, LogError, LogStore};
use engram_data::seal::SealedRecord;
use engram_store_fs::FileLog;
use tempfile::TempDir;

#[path = "../../engram-data/tests/conformance/lease.rs"]
#[macro_use]
mod lease_suite;

use lease_suite::wait;

/// A file log in a directory of its own, removed when the test ends.
struct Fresh {
    dir: TempDir,
    log: FileLog,
}

impl Fresh {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let log = FileLog::new(dir.path());
        Self { dir, log }
    }

    /// The same directory through a new handle, as another process.
    fn another_handle(&self) -> FileLog {
        FileLog::new(self.dir.path())
    }
}

#[async_trait]
impl LogStore for Fresh {
    async fn head(&self, tenant: &TenantId) -> Result<Position, LogError> {
        self.log.head(tenant).await
    }
    async fn acquire(
        &self,
        tenant: &TenantId,
        holder: &str,
        ttl: Duration,
    ) -> Result<Lease, AcquireError> {
        self.log.acquire(tenant, holder, ttl).await
    }
    async fn renew(
        &self,
        tenant: &TenantId,
        lease: &Lease,
        ttl: Duration,
    ) -> Result<Lease, LogError> {
        self.log.renew(tenant, lease, ttl).await
    }
    async fn release(&self, tenant: &TenantId, lease: &Lease) -> Result<(), LogError> {
        self.log.release(tenant, lease).await
    }
    async fn append(
        &self,
        tenant: &TenantId,
        lease: &Lease,
        expected: Position,
        records: &[SealedRecord],
    ) -> Result<Position, LogError> {
        self.log.append(tenant, lease, expected, records).await
    }
    async fn read(
        &self,
        tenant: &TenantId,
        from: Position,
        limit: usize,
    ) -> Result<Vec<SealedRecord>, LogError> {
        self.log.read(tenant, from, limit).await
    }
    async fn position_of(
        &self,
        tenant: &TenantId,
        operation: &OperationId,
    ) -> Result<Option<Position>, LogError> {
        self.log.position_of(tenant, operation).await
    }
}

each_lease_case!(lease_tests!(Fresh::new()));

const LONG: Duration = Duration::from_secs(600);

fn tenant() -> TenantId {
    TenantId::try_from("tenant-a").unwrap()
}

fn take(log: &FileLog, holder: &str, ttl: Duration) -> Result<Lease, AcquireError> {
    wait(log.acquire(&tenant(), holder, ttl))
}

/// While one handle holds the lease no other handle gets it, not even after
/// it has run out: the holder is alive, and this backend cannot tell a slow
/// writer from a dead one except by the lock. Granting on expiry alone
/// turns this red.
#[test]
fn a_second_handle_is_kept_out_while_the_first_lives() {
    let fresh = Fresh::new();
    let first = take(&fresh.log, "first", Duration::ZERO).unwrap();
    let second = fresh.another_handle();
    for holder in ["second", "first"] {
        let refused = take(&second, holder, LONG);
        assert!(
            matches!(refused, Err(AcquireError::Held { .. })),
            "{holder}: {refused:?}"
        );
    }
    // The second handle holds nothing, so it is not the writer.
    let appended = wait(second.append(&tenant(), &first, Position::from(0u64), &[]));
    assert!(matches!(appended, Err(LogError::NotWriter)), "{appended:?}");
    // The first is untouched by the attempts.
    assert_eq!(take(&fresh.log, "first", LONG).unwrap().epoch(), 2);
}

/// A released lease, and the lease of a handle that is gone, are free to
/// the next handle, in a higher epoch each time: the epoch is on disk.
/// Starting every handle at epoch 1 turns this red.
#[test]
fn the_epoch_grows_across_handles() {
    let fresh = Fresh::new();
    let first = take(&fresh.log, "first", LONG).unwrap();
    assert_eq!(first.epoch(), 1);
    wait(fresh.log.release(&tenant(), &first)).unwrap();

    let second = fresh.another_handle();
    assert_eq!(take(&second, "second", LONG).unwrap().epoch(), 2);
    // A process that dies takes its lock with it, released or not.
    drop(second);
    let third = fresh.another_handle();
    assert_eq!(take(&third, "third", LONG).unwrap().epoch(), 3);
    // And the handle that released long ago is not the writer.
    let stale = wait(fresh.log.renew(&tenant(), &first, LONG));
    assert!(matches!(stale, Err(LogError::NotWriter)), "{stale:?}");
}

/// A lease file that does not parse is no record of a lease: the next grant
/// still goes through. The lock, not the file, keeps writers apart.
#[test]
fn a_lease_file_that_does_not_parse_does_not_block_a_grant() {
    let fresh = Fresh::new();
    let first = take(&fresh.log, "first", LONG).unwrap();
    wait(fresh.log.release(&tenant(), &first)).unwrap();
    std::fs::write(
        fresh.dir.path().join("tenant-a").join("log.lease"),
        b"{ not",
    )
    .unwrap();
    let next = take(&fresh.another_handle(), "next", LONG).unwrap();
    assert_eq!(next.holder(), "next");
}
