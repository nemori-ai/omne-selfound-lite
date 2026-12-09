//! The reference state backend passes the state port's conformance cases,
//! and the cases notice a backend that breaks the contract.
//!
//! Property guarded: the conformance cases can turn red. Each of six
//! defects, put into the reference backend one at a time, fails the case
//! written for it. A case that stays green on a broken backend guards
//! nothing on a real one.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

mod common;

#[path = "conformance/state.rs"]
#[macro_use]
mod state_suite;

use common::mem::{MemStates, StateFault};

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
