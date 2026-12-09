//! The log port's lease: what any backend that holds the log must do with
//! the writer's lease, whatever it is built on.
//!
//! Property guarded: a tenant has at most one writer. A record lands only
//! under the lease the tenant stands under, the check and the landing are
//! one step, and the epoch only grows. Every cell of the lease table is a
//! case here: for each state of the lease, what taking it, renewing it,
//! appending under it and releasing it answer.
//!
//! A backend's test file includes this file as `lease_suite` and makes one
//! test per case:
//!
//! ```ignore
//! #[path = "<...>/conformance/lease.rs"]
//! #[macro_use]
//! mod lease_suite;
//! each_lease_case!(lease_tests!(MyLog::new()));
//! ```
//!
//! Each case gets a log of its own, empty, with no lease ever granted. "I"
//! and "another" are two holders asking through the same log.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]
#![expect(
    clippy::missing_assert_message,
    reason = "each case is one test: its name and the two values shown say what failed"
)]

use std::time::{Duration, SystemTime};

use engram_contract::{ItemId, Position, Receipt, TenantId, Version};
use engram_data::ports::{AcquireError, Lease, LogError, LogStore};
use engram_data::record::LogRecord;
use engram_data::seal::{SealedRecord, seal};

/// Run a case to its end on this thread, on a runtime of its own.
pub(crate) fn wait<F: Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("a current-thread runtime builds")
        .block_on(future)
}

const ME: &str = "writer-me";
const ANOTHER: &str = "writer-another";
/// Long enough that a lease does not run out during a case.
const LONG: Duration = Duration::from_secs(600);
/// A lease that has run out as soon as it is granted.
const GONE: Duration = Duration::ZERO;

fn tenant() -> TenantId {
    TenantId::try_from("tenant-a").unwrap()
}

/// A record at `position`, valid as the log sees one.
fn record(position: u64) -> SealedRecord {
    let mut record = LogRecord {
        position,
        operation_id: None,
        fingerprint: String::new(),
        batch: Vec::new(),
        attribution: Vec::new(),
        effects: Vec::new(),
        receipt: Receipt {
            position: Position::from(position),
            operation_id: None,
            item_id: ItemId::try_from("item").unwrap(),
            version: Version::from(std::num::NonZeroU64::new(1).unwrap()),
            warnings: Vec::new(),
        },
        checksum: String::new(),
    };
    record.checksum = record.computed_checksum();
    seal(&record)
}

async fn take(log: &dyn LogStore, holder: &str, ttl: Duration) -> Result<Lease, AcquireError> {
    log.acquire(&tenant(), holder, ttl).await
}

async fn head(log: &dyn LogStore) -> u64 {
    log.head(&tenant()).await.unwrap().0
}

/// Append the next record under `lease`.
async fn append(log: &dyn LogStore, lease: &Lease) -> Result<Position, LogError> {
    let at = head(log).await;
    log.append(&tenant(), lease, Position::from(at), &[record(at + 1)])
        .await
}

/// A lease nobody was granted.
fn never_granted(holder: &str, epoch: u64) -> Lease {
    Lease::granted(holder, epoch, SystemTime::now() + LONG)
}

/// Everything but taking the lease is refused to `lease`, and nothing lands.
async fn is_not_the_writer(log: &dyn LogStore, lease: &Lease) {
    let before = head(log).await;
    let renewed = log.renew(&tenant(), lease, LONG).await;
    assert!(matches!(renewed, Err(LogError::NotWriter)), "{renewed:?}");
    let appended = append(log, lease).await;
    assert!(matches!(appended, Err(LogError::NotWriter)), "{appended:?}");
    assert_eq!(head(log).await, before, "nothing landed");
}

/// No lease was ever granted: taking it starts epoch 1; renewing and
/// appending are refused to anyone; there is nothing to release.
pub(crate) async fn with_no_lease_only_taking_it_works(log: &dyn LogStore) {
    let ghost = never_granted(ME, 1);
    is_not_the_writer(log, &ghost).await;
    assert!(log.release(&tenant(), &ghost).await.is_ok());

    let mine = take(log, ME, LONG).await.unwrap();
    assert_eq!((mine.holder(), mine.epoch()), (ME, 1));
    assert!(mine.expires() > SystemTime::now());
}

/// I hold it and it has not run out: taking it again gives the same lease,
/// renewing moves its expiry and keeps its epoch, an append lands.
pub(crate) async fn the_holder_of_a_live_lease_renews_and_appends(log: &dyn LogStore) {
    let mine = take(log, ME, LONG).await.unwrap();
    let again = take(log, ME, LONG).await.unwrap();
    assert_eq!(again, mine, "the same lease, not a new epoch");

    assert_eq!(append(log, &mine).await.unwrap().0, 1);
    let renewed = log.renew(&tenant(), &mine, LONG * 2).await.unwrap();
    assert!(renewed.same_grant(&mine));
    assert!(renewed.expires() > mine.expires());
    // The lease from before the renewal is the same grant.
    assert_eq!(append(log, &mine).await.unwrap().0, 2);
    assert_eq!(append(log, &renewed).await.unwrap().0, 3);
}

/// Mine ran out and nobody took over: I can still finish an append and
/// renew in the same epoch; taking it again starts a new one.
pub(crate) async fn an_expired_lease_nobody_took_over_still_serves_its_holder(log: &dyn LogStore) {
    let mine = take(log, ME, GONE).await.unwrap();
    assert_eq!(append(log, &mine).await.unwrap().0, 1);
    let renewed = log.renew(&tenant(), &mine, GONE).await.unwrap();
    assert_eq!(renewed.epoch(), 1);
    assert_eq!(append(log, &renewed).await.unwrap().0, 2);

    let next = take(log, ME, LONG).await.unwrap();
    assert_eq!(next.epoch(), 2);
    // The grant of the epoch before is over.
    is_not_the_writer(log, &mine).await;
    assert_eq!(append(log, &next).await.unwrap().0, 3);
}

/// Another holds it and it has not run out: I am refused with its expiry,
/// and whatever lease I show, I am not the writer.
pub(crate) async fn a_live_lease_keeps_everyone_else_out(log: &dyn LogStore) {
    let theirs = take(log, ANOTHER, LONG).await.unwrap();
    let refused = take(log, ME, LONG).await;
    assert!(
        matches!(&refused, Err(AcquireError::Held { expires }) if *expires > SystemTime::now()),
        "{refused:?}"
    );
    is_not_the_writer(log, &never_granted(ME, theirs.epoch())).await;
    is_not_the_writer(log, &never_granted(ME, theirs.epoch() + 1)).await;
    let released = log
        .release(&tenant(), &never_granted(ME, theirs.epoch()))
        .await;
    assert!(matches!(released, Err(LogError::NotWriter)), "{released:?}");
    // And it did not cost the holder anything.
    assert_eq!(append(log, &theirs).await.unwrap().0, 1);
}

/// Another's ran out: I take over in the next epoch, and from then on the
/// old holder is not the writer, whatever it does with its old lease.
pub(crate) async fn an_expired_lease_is_taken_over_in_a_new_epoch(log: &dyn LogStore) {
    let theirs = take(log, ANOTHER, GONE).await.unwrap();
    assert_eq!(append(log, &theirs).await.unwrap().0, 1);

    let mine = take(log, ME, LONG).await.unwrap();
    assert_eq!((mine.holder(), mine.epoch()), (ME, theirs.epoch() + 1));
    is_not_the_writer(log, &theirs).await;
    let released = log.release(&tenant(), &theirs).await;
    assert!(matches!(released, Err(LogError::NotWriter)), "{released:?}");
    assert_eq!(append(log, &mine).await.unwrap().0, 2);
    let back = take(log, ANOTHER, LONG).await;
    assert!(matches!(back, Err(AcquireError::Held { .. })), "{back:?}");
}

/// Released: the epoch stays until someone takes the lease, which starts
/// the next one; the released lease is nobody's, and releasing it again
/// changes nothing.
pub(crate) async fn a_released_lease_is_nobodys_until_it_is_taken(log: &dyn LogStore) {
    let mine = take(log, ME, LONG).await.unwrap();
    assert_eq!(append(log, &mine).await.unwrap().0, 1);
    log.release(&tenant(), &mine).await.unwrap();
    is_not_the_writer(log, &mine).await;
    assert!(log.release(&tenant(), &mine).await.is_ok());

    let theirs = take(log, ANOTHER, LONG).await.unwrap();
    assert_eq!(theirs.epoch(), mine.epoch() + 1);
    assert_eq!(append(log, &theirs).await.unwrap().0, 2);
}

/// The epoch only grows: every grant that is not the holder's own live
/// lease is a higher one, through takeovers and releases alike.
pub(crate) async fn the_epoch_only_grows(log: &dyn LogStore) {
    let mut last = 0;
    for round in 0..4 {
        let holder = if round % 2 == 0 { ME } else { ANOTHER };
        let lease = take(log, holder, GONE).await.unwrap();
        assert_eq!(lease.epoch(), last + 1);
        last = lease.epoch();
        if round == 1 {
            log.release(&tenant(), &lease).await.unwrap();
        }
    }
}

/// Each tenant has a lease of its own.
pub(crate) async fn tenants_hold_separate_leases(log: &dyn LogStore) {
    let other = TenantId::try_from("tenant-b").unwrap();
    let mine = take(log, ME, LONG).await.unwrap();
    let theirs = log.acquire(&other, ANOTHER, LONG).await.unwrap();
    assert_eq!(theirs.epoch(), 1);
    assert_eq!(append(log, &mine).await.unwrap().0, 1);
    // A lease on one tenant is no lease on another.
    let crossed = log
        .append(&other, &mine, Position::from(0u64), &[record(1)])
        .await;
    assert!(matches!(crossed, Err(LogError::NotWriter)), "{crossed:?}");
    assert_eq!(log.head(&other).await.unwrap().0, 0);
}

/// Hand every case, by name, to `$then!`, after the arguments given to it.
/// The list is here and nowhere else, so a backend cannot leave a case out.
macro_rules! each_lease_case {
    ($then:ident!($($arguments:tt)*)) => {
        $then! {
            $($arguments)*;
            with_no_lease_only_taking_it_works,
            the_holder_of_a_live_lease_renews_and_appends,
            an_expired_lease_nobody_took_over_still_serves_its_holder,
            a_live_lease_keeps_everyone_else_out,
            an_expired_lease_is_taken_over_in_a_new_epoch,
            a_released_lease_is_nobodys_until_it_is_taken,
            the_epoch_only_grows,
            tenants_hold_separate_leases
        }
    };
}

/// One test per case, each on a log made by `$new`.
macro_rules! lease_tests {
    ($new:expr; $($case:ident),*) => {
        $(
            #[test]
            fn $case() {
                let log = $new;
                lease_suite::wait(lease_suite::$case(&log));
            }
        )*
    };
}
