//! Conformance suites for the storage ports.
//!
//! A port is a promise every backend makes the same way. Each suite here is
//! the promise of one role written as cases over the port alone, so the
//! case that passes on one backend means the same thing on another. An
//! adapter runs the suite of every role it takes, from its own tests:
//!
//! ```ignore
//! fn fresh() -> (MyState, TempDir) { .. }
//!
//! engram_conformance::state_port!(tests; fresh());
//! engram_conformance::log_port!(tests; (MyLog::in_memory(), ()));
//! ```
//!
//! `tests` makes one test per case. The expression is evaluated once per
//! case and gives a pair: a backend that holds nothing, and whatever must
//! outlive it, such as the temporary directory it lives in, or `()`.
//! `failures` instead evaluates to the names of the cases the backend
//! fails, for a test that breaks a backend on purpose to see the suite
//! notice.

pub mod blob;
pub mod content;
pub mod keys;
pub mod keyword;
pub mod lease;
pub mod log;
pub mod master;
pub mod state;
pub mod writes;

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
                let (subject, _kept) = $new;
                $crate::wait($crate::$module::$case(&subject));
            }
        )*
    };
    (failures; $module:ident; $new:expr; $($case:ident),* $(,)?) => {{
        let mut failed: ::std::vec::Vec<&'static str> = ::std::vec::Vec::new();
        $(
            let (subject, _kept) = $new;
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

/// The suite of the log role: [`log`] for its records and [`lease`] for the
/// writer's lease, as two modules of tests, or as the cases of both that
/// fail.
#[macro_export]
macro_rules! log_port {
    (tests; $new:expr) => {
        mod records {
            #[allow(
                unused_imports,
                reason = "whatever the expression that makes the backend names"
            )]
            use super::*;

            $crate::__log_records! { tests; $new }
        }
        mod lease {
            #[allow(
                unused_imports,
                reason = "whatever the expression that makes the backend names"
            )]
            use super::*;

            $crate::__log_lease! { tests; $new }
        }
    };
    (failures; $new:expr) => {{
        let mut failed = $crate::__log_records! { failures; $new };
        failed.extend($crate::__log_lease! { failures; $new });
        failed
    }};
}

/// The suite of the log role's service state and baseline: [`log`]'s
/// maintenance mark, backup hold and baseline cases. `$again` makes a
/// second handle on the same log from the first handle and what must
/// outlive it, as a process opened afresh would have.
#[macro_export]
macro_rules! log_service_port {
    ($mode:ident; $new:expr; $again:expr) => {
        $crate::__service_cases! {
            $mode; $new; $again;
            a_maintenance_mark_stands_and_is_taken_away,
            a_maintenance_mark_survives_a_log_opened_afresh,
            a_backup_hold_stands_until_its_time_runs_out,
            a_backup_hold_released_leaves_none,
            a_baseline_replaces_the_prefix_and_the_tail_follows,
            a_prefix_deleted_leaves_the_tail_as_it_was,
            a_prefix_deleted_drops_the_record_at_its_reach,
            a_baseline_may_carry_the_next_record,
            an_empty_log_takes_a_baseline_of_any_reach,
            a_baseline_replaces_the_one_before
        }
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __service_cases {
    (tests; $new:expr; $again:expr; $($case:ident),* $(,)?) => {
        $(
            #[test]
            fn $case() {
                let (subject, kept) = $new;
                let reopened = $again(&subject, &kept);
                $crate::wait($crate::log::$case(&subject, reopened.as_ref()));
            }
        )*
    };
    (failures; $new:expr; $again:expr; $($case:ident),* $(,)?) => {{
        let mut failed: ::std::vec::Vec<&'static str> = ::std::vec::Vec::new();
        $(
            let (subject, kept) = $new;
            let reopened = $again(&subject, &kept);
            let run = ::std::panic::AssertUnwindSafe(|| {
                $crate::wait($crate::log::$case(&subject, reopened.as_ref()));
            });
            if ::std::panic::catch_unwind(run).is_err() {
                failed.push(stringify!($case));
            }
        )*
        failed
    }};
}

#[doc(hidden)]
#[macro_export]
macro_rules! __log_records {
    ($mode:ident; $new:expr) => {
        $crate::__cases! {
            $mode; log; $new;
            an_empty_log_has_head_zero,
            a_record_reads_back_as_it_was_stored,
            an_append_lands_only_after_the_head_it_names,
            a_group_lands_whole_or_not_at_all,
            a_read_is_a_window_by_position,
            an_operation_id_is_found_at_its_position,
            tenants_hold_separate_logs
        }
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __log_lease {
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

/// The suite of the content role: [`content`].
#[macro_export]
macro_rules! content_port {
    ($mode:ident; $new:expr) => {
        $crate::__cases! {
            $mode; content; $new;
            put_stores_bytes_under_their_own_digest,
            has_is_true_only_for_bytes_of_that_size,
            size_is_the_stored_byte_count,
            verify_passes_stored_bytes_and_names_missing_ones,
            read_range_gives_the_bytes_between_both_ends,
            tenants_hold_separate_content,
            begin_starts_an_upload_or_says_the_bytes_exist,
            without_an_upload_there_is_nothing_to_send_to,
            beginning_again_goes_on_with_the_parts_received,
            a_part_is_received_once_and_only_as_declared,
            an_upload_with_parts_missing_stays_in_progress,
            a_completed_upload_is_stored_under_its_digest,
            bytes_that_do_not_hash_to_the_digest_end_the_upload,
            an_abandoned_upload_leaves_nothing,
            an_upload_nobody_touches_runs_out,
            a_completed_upload_stays_as_it_is,
            an_upload_over_the_bound_is_refused_at_the_start,
            an_empty_object_completes_with_no_parts
        }
    };
}

/// The suite of the content backend port: [`blob`].
#[macro_export]
macro_rules! blob_port {
    ($mode:ident; $new:expr) => {
        $crate::__cases! {
            $mode; blob; $new;
            a_run_reads_back_and_a_missing_one_is_absent,
            listing_runs_names_each_finished_run_until_removed,
            a_slot_keeps_its_note_and_drops_its_parts_and_whole_self,
            a_slot_is_stale_only_before_it_was_touched
        }
    };
}

/// The suite of the key role: [`keys`].
#[macro_export]
macro_rules! keys_port {
    ($mode:ident; $new:expr) => {
        $crate::__cases! {
            $mode; keys; $new;
            making_an_absent_key_stores_it_durably,
            making_a_live_key_answers_the_one_there,
            making_a_destroyed_key_is_refused,
            getting_an_absent_key_answers_absent,
            getting_a_live_key_answers_its_bytes_and_master,
            getting_a_destroyed_key_answers_its_position,
            destroying_an_absent_key_leaves_a_mark,
            destroying_a_live_key_leaves_a_mark_in_its_place,
            destroying_a_destroyed_key_is_idempotent,
            keeping_a_mark_names_its_master,
            rewrapping_an_absent_key_does_nothing,
            rewrapping_a_key_under_the_old_master_replaces_it,
            rewrapping_a_key_already_under_the_new_master_does_nothing,
            rewrapping_a_destroyed_key_does_nothing,
            a_group_is_made_together,
            a_scan_runs_in_subject_order_and_is_bounded,
            tenants_hold_separate_keys
        }
    };
}

/// The suite of the keyword side-band role: [`keyword`].
#[macro_export]
macro_rules! keyword_port {
    ($mode:ident; $new:expr) => {
        $crate::__cases! {
            $mode; keyword; $new;
            two_tenants_do_not_see_each_other,
            replacing_an_item_drops_its_old_terms,
            reset_leaves_an_empty_index_at_zero,
            a_query_without_terms_is_refused,
            an_empty_passage_list_only_drops_the_item,
            only_what_the_reader_sees_is_matched_and_counted,
            a_filter_does_not_make_the_terms_optional,
            a_search_matches_only_in_its_domain,
            equal_scores_are_answered_in_written_order
        }
    };
}
