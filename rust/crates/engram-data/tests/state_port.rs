//! The reference backends pass the conformance cases of the state port and
//! of the log's lease, and the cases notice a backend that breaks the
//! contract.
//!
//! Property guarded: the conformance cases can turn red. Each defect, put
//! into a reference backend one at a time, fails the case written for it. A
//! case that stays green on a broken backend guards nothing on a real one.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

mod common;

use common::mem::{LogFault, MemLog, MemStates, StateFault};
use engram_data::ports::LogStore;

engram_conformance::state_port!(tests; (MemStates::default(), ()));

mod log {
    use super::MemLog;

    engram_conformance::log_port!(tests; (MemLog::default(), ()));
}

mod service {
    use super::MemLog;
    use engram_data::ports::LogStore;

    engram_conformance::log_service_port!(tests; (MemLog::default(), ());
    |log: &MemLog, (): &()| {
        let log: Box<dyn LogStore> = Box::new(log.another_handle());
        log
    });
}

/// Each defect and the case that must notice it.
const BROKEN: [(StateFault, &str); 7] = [
    (
        StateFault::ViewReadsLive,
        "a_view_does_not_see_an_apply_started_after_it_was_opened",
    ),
    (
        StateFault::DeleteSkipped,
        "a_put_replaces_and_a_delete_removes",
    ),
    (
        StateFault::ScanDropsLast,
        "a_scan_runs_from_its_start_up_to_but_not_its_end",
    ),
    (
        StateFault::ScanIgnoresDirection,
        "a_descending_scan_answers_the_greatest_keys_first",
    ),
    (
        StateFault::ScanIncludesEnd,
        "a_scan_runs_from_its_start_up_to_but_not_its_end",
    ),
    (
        StateFault::PutKeepsOld,
        "a_put_replaces_and_a_delete_removes",
    ),
    (
        StateFault::WatermarkNotWritten,
        "the_next_range_takes_effect_with_its_watermark",
    ),
];

#[test]
fn each_broken_backend_fails_the_case_written_for_it() {
    for (fault, expected) in BROKEN {
        let failed = engram_conformance::state_port!(failures; (MemStates::faulty(fault), ()));
        assert!(
            failed.contains(&expected),
            "{fault:?} must fail {expected}; it failed {failed:?}"
        );
    }
}

/// Each defect of the lease and the case that must notice it.
const BROKEN_LEASES: [(LogFault, &str); 4] = [
    (
        LogFault::AppendIgnoresLease,
        "with_no_lease_only_taking_it_works",
    ),
    (
        LogFault::AcquireIgnoresHolder,
        "a_live_lease_keeps_everyone_else_out",
    ),
    (
        LogFault::EpochStandsStill,
        "an_expired_lease_is_taken_over_in_a_new_epoch",
    ),
    (
        LogFault::ReleaseKeepsLease,
        "a_released_lease_is_nobodys_until_it_is_taken",
    ),
];

#[test]
fn each_broken_log_fails_the_lease_case_written_for_it() {
    for (fault, expected) in BROKEN_LEASES {
        let failed = engram_conformance::log_port!(failures; (MemLog::faulty(fault), ()));
        assert!(
            failed.contains(&expected),
            "{fault:?} must fail {expected}; it failed {failed:?}"
        );
    }
}

/// Each defect of the log's service state and baseline, and the case that
/// must notice it.
const BROKEN_SERVICE: [(LogFault, &str); 4] = [
    (
        LogFault::MaintenanceSticks,
        "a_maintenance_mark_stands_and_is_taken_away",
    ),
    (
        LogFault::HoldNeverExpires,
        "a_backup_hold_stands_until_its_time_runs_out",
    ),
    (
        LogFault::BaselineNotKept,
        "a_baseline_replaces_the_prefix_and_the_tail_follows",
    ),
    (
        LogFault::PrefixDeleteRewritesTail,
        "a_prefix_deleted_leaves_the_tail_as_it_was",
    ),
];

#[test]
fn each_broken_log_fails_the_service_case_written_for_it() {
    for (fault, expected) in BROKEN_SERVICE {
        let failed = engram_conformance::log_service_port!(failures; (MemLog::faulty(fault), ());
        |log: &MemLog, (): &()| {
            let log: Box<dyn LogStore> = Box::new(log.another_handle());
            log
        });
        assert!(
            failed.contains(&expected),
            "{fault:?} must fail {expected}; it failed {failed:?}"
        );
    }
}
