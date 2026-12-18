//! The reference key role passes the key role's conformance cases, and the
//! cases notice a key role that breaks the contract.
//!
//! Property guarded: the key role's cases can turn red. Each defect, put
//! into the reference backend one at a time, fails the case written for it.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

mod common;

use common::keys::{KeyFault, MemKeys};

engram_conformance::keys_port!(tests; (MemKeys::default(), ()));

/// Each defect and the case that must notice it.
const BROKEN: [(KeyFault, &str); 4] = [
    (
        KeyFault::MakeOverwrites,
        "making_a_live_key_answers_the_one_there",
    ),
    (
        KeyFault::DestroyedRemade,
        "making_a_destroyed_key_is_refused",
    ),
    (
        KeyFault::DestroyForgets,
        "destroying_a_live_key_leaves_a_mark_in_its_place",
    ),
    (
        KeyFault::RewrapIgnoresMaster,
        "rewrapping_a_key_already_under_the_new_master_does_nothing",
    ),
];

#[test]
fn each_broken_key_role_fails_the_case_written_for_it() {
    for (fault, expected) in BROKEN {
        let failed = engram_conformance::keys_port!(failures; (MemKeys::faulty(fault), ()));
        assert!(
            failed.contains(&expected),
            "{fault:?} must fail {expected}; it failed {failed:?}"
        );
    }
}
