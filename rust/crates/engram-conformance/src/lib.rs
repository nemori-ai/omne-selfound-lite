//! Conformance suites for the storage ports.
//!
//! A port is a promise every backend makes the same way. Each suite here is
//! the promise of one role written as cases over the port alone, so the
//! case that passes on one backend means the same thing on another. An
//! adapter runs the suite of every role it takes, from its own tests:
//!
//! ```ignore
//! engram_conformance::state_port!(tests; MyState::in_a_fresh_directory());
//! engram_conformance::log_port!(tests; MyLog::in_a_fresh_directory());
//! ```
//!
//! `tests` makes one test per case. The expression is evaluated once per
//! case and must give a backend that holds nothing. `failures` instead
//! evaluates to the names of the cases the backend fails, for a test that
//! breaks a backend on purpose to see the suite notice.

pub mod lease;
pub mod state;

/// Run a case to its end on this thread, on a runtime of its own.
pub fn wait<F: Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("a current-thread runtime builds")
        .block_on(future)
}

/// The cases of one suite module, as tests or as the list of those that
/// fail. The role macros below hold the case names; nothing else does, so
/// a backend cannot leave a case out.
#[doc(hidden)]
#[macro_export]
macro_rules! __cases {
    (tests; $module:ident; $new:expr; $($case:ident),* $(,)?) => {
        $(
            #[test]
            fn $case() {
                let subject = $new;
                $crate::wait($crate::$module::$case(&subject));
            }
        )*
    };
    (failures; $module:ident; $new:expr; $($case:ident),* $(,)?) => {{
        let mut failed: ::std::vec::Vec<&'static str> = ::std::vec::Vec::new();
        $(
            let subject = $new;
            let run = ::std::panic::AssertUnwindSafe(|| {
                $crate::wait($crate::$module::$case(&subject));
            });
            if ::std::panic::catch_unwind(run).is_err() {
                failed.push(stringify!($case));
            }
        )*
        failed
    }};
}

/// The suite of the current-state role: [`state`].
#[macro_export]
macro_rules! state_port {
    ($mode:ident; $new:expr) => {
        $crate::__cases! {
            $mode; state; $new;
            the_next_range_takes_effect_with_its_watermark,
            a_range_at_or_below_the_watermark_is_answered_as_applied_before,
            a_range_past_the_next_position_is_refused_as_a_gap,
            a_range_straddling_the_watermark_is_refused,
            a_view_does_not_see_an_apply_started_after_it_was_opened,
            a_scan_runs_from_its_start_up_to_but_not_its_end,
            a_descending_scan_answers_the_greatest_keys_first,
            an_empty_range_scans_to_nothing,
            keys_are_ordered_by_their_bytes,
            the_writes_of_one_apply_take_effect_in_order,
            a_put_replaces_and_a_delete_removes,
            a_reset_leaves_nothing_at_watermark_zero,
            tenants_hold_separate_states
        }
    };
}

/// The suite of the log role's writer lease: [`lease`].
#[macro_export]
macro_rules! log_lease {
    ($mode:ident; $new:expr) => {
        $crate::__cases! {
            $mode; lease; $new;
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
