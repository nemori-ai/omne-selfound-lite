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

#[path = "conformance/state.rs"]
#[macro_use]
mod state_suite;

#[path = "conformance/lease.rs"]
#[macro_use]
mod lease_suite;

use common::mem::{LogFault, MemLog, MemStates, StateFault};

each_state_case!(state_port_tests!(MemStates::default()));

/// The names of the cases a backend made by `$new` fails.
macro_rules! state_port_failures {
    ($new:expr; $($case:ident),*) => {{
        let mut failed: Vec<&'static str> = Vec::new();
        $(
            let states = $new;
            let run = std::panic::AssertUnwindSafe(|| {
                state_suite::wait(state_suite::$case(&states));
            });
            if std::panic::catch_unwind(run).is_err() {
                failed.push(stringify!($case));
            }
        )*
        failed
    }};
}

/// Each defect and the case that must notice it.
const BROKEN: [(StateFault, &str); 6] = [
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
        let failed = each_state_case!(state_port_failures!(MemStates::faulty(fault)));
        assert!(
            failed.contains(&expected),
            "{fault:?} must fail {expected}; it failed {failed:?}"
        );
    }
}

mod lease {
    use super::{MemLog, lease_suite};

    each_lease_case!(lease_tests!(MemLog::default()));
}

/// The names of the lease cases a log made by `$new` fails.
macro_rules! lease_failures {
    ($new:expr; $($case:ident),*) => {{
        let mut failed: Vec<&'static str> = Vec::new();
        $(
            let log = $new;
            let run = std::panic::AssertUnwindSafe(|| {
                lease_suite::wait(lease_suite::$case(&log));
            });
            if std::panic::catch_unwind(run).is_err() {
                failed.push(stringify!($case));
            }
        )*
        failed
    }};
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
        let failed = each_lease_case!(lease_failures!(MemLog::faulty(fault)));
        assert!(
            failed.contains(&expected),
            "{fault:?} must fail {expected}; it failed {failed:?}"
        );
    }
}
