//! The file backend's log: the log port's conformance suite, and what the
//! lock file adds to the lease.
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

use engram_contract::{Position, TenantId};
use engram_data::ports::{AcquireError, Lease, LogError, LogStore};
use engram_store_fs::FileLog;
use tempfile::TempDir;

use engram_conformance::wait;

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

/// A file log in a directory of its own, for one conformance case.
fn fresh() -> (FileLog, TempDir) {
    let fresh = Fresh::new();
    (fresh.log, fresh.dir)
}

engram_conformance::log_port!(tests; fresh());

engram_conformance::log_service_port!(tests; fresh(); |_: &FileLog, dir: &TempDir| {
    let log: Box<dyn LogStore> = Box::new(FileLog::new(dir.path()));
    log
});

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

/// A handle kept out is told when the holder's lease runs out, as the
/// holder's own lease says it: a caller that waits needs the real time.
/// Answering with the present moment turns this red.
#[test]
fn a_handle_kept_out_learns_when_the_lease_runs_out() {
    let fresh = Fresh::new();
    let held = take(&fresh.log, "first", LONG).unwrap();
    let refused = take(&fresh.another_handle(), "second", LONG);
    let Err(AcquireError::Held { expires }) = refused else {
        panic!("the second handle got in: {refused:?}");
    };
    let apart = expires
        .duration_since(held.expires())
        .or_else(|_| held.expires().duration_since(expires))
        .unwrap();
    assert!(apart < Duration::from_millis(5), "{apart:?} apart");
    assert!(expires > std::time::SystemTime::now() + LONG / 2);
}

/// A tenant id is used as a directory name only when it is safe as one:
/// an id that would leave the data root, or name a directory inside
/// another tenant's, is refused by the log before anything is touched.
/// Joining the id to the root as it comes turns this red.
#[test]
fn a_tenant_id_that_is_not_a_safe_directory_name_is_refused() {
    let fresh = Fresh::new();
    for unsafe_id in ["..", "a/b", "a.b", "tenant a", "../escape", "a_b/../c"] {
        let Ok(tenant) = TenantId::try_from(unsafe_id) else {
            continue;
        };
        let head = wait(fresh.log.head(&tenant));
        assert!(head.is_err(), "{unsafe_id:?}: {head:?}");
        let taken = wait(fresh.log.acquire(&tenant, "first", LONG));
        assert!(taken.is_err(), "{unsafe_id:?}: {taken:?}");
    }
    for safe_id in ["tenant-a", "Tenant_9"] {
        let tenant = TenantId::try_from(safe_id).unwrap();
        assert_eq!(wait(fresh.log.head(&tenant)).unwrap().0, 0, "{safe_id}");
    }
}
