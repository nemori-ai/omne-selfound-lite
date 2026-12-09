//! The state port's conformance cases: what any backend that holds current
//! state must do, whatever it is built on.
//!
//! Property guarded: the writes of a range and its watermark take effect
//! together or not at all, in every cell of the application table; a view is
//! the state at one watermark; a scan is in byte order, from its start up to
//! but not its end, either way round. Current state answers the same on every
//! backend only because each of them passes these cases.
//!
//! A backend's test file includes this file as `state_suite` and makes one
//! test per case:
//!
//! ```ignore
//! #[path = "<...>/conformance/state.rs"]
//! #[macro_use]
//! mod state_suite;
//! each_state_case!(state_port_tests!(MyBackend::new()));
//! ```
//!
//! Each case gets a backend of its own, empty, at watermark 0.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]
#![expect(
    clippy::missing_assert_message,
    reason = "each case is one test: its name and the two values shown say what failed"
)]

use std::future::{Future, poll_fn};
use std::pin::pin;
use std::task::Poll;

use engram_contract::{Position, TenantId};
use engram_data::ports::{Applied, Direction, KeyRange, StateError, StateStore, StateView, Write};

/// Run a case to its end on this thread, on a runtime of its own.
pub(crate) fn wait<F: Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("a current-thread runtime builds")
        .block_on(future)
}

fn tenant() -> TenantId {
    TenantId::try_from("tenant-a").unwrap()
}

fn put(key: &[u8], value: &[u8]) -> Write {
    Write::Put(key.to_vec(), value.to_vec())
}

fn delete(key: &[u8]) -> Write {
    Write::Delete(key.to_vec())
}

async fn apply(
    states: &dyn StateStore,
    from: u64,
    through: u64,
    writes: &[Write],
) -> Result<Applied, StateError> {
    states
        .apply(
            &tenant(),
            Position::from(from),
            Position::from(through),
            writes,
        )
        .await
}

async fn view(states: &dyn StateStore) -> Box<dyn StateView> {
    states.view(&tenant()).await.unwrap()
}

fn range(start: &[u8], end: &[u8]) -> KeyRange {
    KeyRange {
        start: start.to_vec(),
        end: end.to_vec(),
    }
}

/// The keys a scan answers, in the order it answers them.
async fn keys(
    view: &dyn StateView,
    start: &[u8],
    end: &[u8],
    direction: Direction,
    limit: usize,
) -> Vec<Vec<u8>> {
    view.scan(&range(start, end), direction, limit)
        .await
        .unwrap()
        .into_iter()
        .map(|(key, _)| key)
        .collect()
}

/// Everything the state holds and the watermark it stands at.
async fn whole(states: &dyn StateStore) -> (u64, Vec<(Vec<u8>, Vec<u8>)>) {
    let view = view(states).await;
    let entries = view
        .scan(&range(&[], &[u8::MAX; 4]), Direction::Ascending, 1024)
        .await
        .unwrap();
    (view.watermark().0, entries)
}

fn entry(key: &[u8], value: &[u8]) -> (Vec<u8>, Vec<u8>) {
    (key.to_vec(), value.to_vec())
}

// --- the application table ---------------------------------------------------

/// A range that starts just after the watermark takes effect: its writes and
/// its end as the new watermark. A range may cover several positions.
pub(crate) async fn the_next_range_takes_effect_with_its_watermark(states: &dyn StateStore) {
    assert_eq!(whole(states).await, (0, Vec::new()));
    let first = apply(states, 1, 1, &[put(b"a", b"1")]).await;
    assert!(matches!(first, Ok(Applied::Now)), "{first:?}");
    assert_eq!(whole(states).await, (1, vec![entry(b"a", b"1")]));

    let group = apply(states, 2, 4, &[put(b"b", b"2"), put(b"c", b"3")]).await;
    assert!(matches!(group, Ok(Applied::Now)), "{group:?}");
    let view = view(states).await;
    assert_eq!(view.watermark().0, 4);
    assert_eq!(view.get(b"b").await.unwrap().as_deref(), Some(&b"2"[..]));
    assert_eq!(view.get(b"missing").await.unwrap(), None);
}

/// A range at or below the watermark was applied before: it is answered so
/// and changes nothing, whatever writes it carries. A redo meets this.
pub(crate) async fn a_range_at_or_below_the_watermark_is_answered_as_applied_before(
    states: &dyn StateStore,
) {
    apply(states, 1, 2, &[put(b"a", b"1")]).await.unwrap();
    for (from, through) in [(1, 2), (1, 1), (2, 2)] {
        let again = apply(
            states,
            from,
            through,
            &[put(b"a", b"other"), put(b"z", b"9")],
        )
        .await;
        assert!(matches!(again, Ok(Applied::Before)), "{again:?}");
        assert_eq!(whole(states).await, (2, vec![entry(b"a", b"1")]));
    }
}

/// A range that starts past the position after the watermark would leave a
/// hole: it is refused by name with the watermark, and nothing is applied.
pub(crate) async fn a_range_past_the_next_position_is_refused_as_a_gap(states: &dyn StateStore) {
    apply(states, 1, 1, &[put(b"a", b"1")]).await.unwrap();
    let gap = apply(states, 3, 3, &[put(b"b", b"2")]).await;
    assert!(
        matches!(&gap, Err(StateError::Gap { watermark }) if watermark.0 == 1),
        "{gap:?}"
    );
    assert_eq!(whole(states).await, (1, vec![entry(b"a", b"1")]));
}

/// A range that starts at or below the watermark and ends above it is
/// refused by name with the watermark, and nothing is applied: half of it
/// was applied before, and the backend cannot tell which half.
pub(crate) async fn a_range_straddling_the_watermark_is_refused(states: &dyn StateStore) {
    apply(states, 1, 2, &[put(b"a", b"1")]).await.unwrap();
    for from in [1, 2] {
        let straddling = apply(states, from, 3, &[put(b"a", b"other")]).await;
        assert!(
            matches!(&straddling, Err(StateError::Straddles { watermark }) if watermark.0 == 2),
            "{straddling:?}"
        );
        assert_eq!(whole(states).await, (2, vec![entry(b"a", b"1")]));
    }
}

// --- views -------------------------------------------------------------------

/// A view is the state at the watermark it was opened at: an apply started
/// after it does not show through it, whether the backend lets that apply
/// finish at once or makes it wait for the view.
pub(crate) async fn a_view_does_not_see_an_apply_started_after_it_was_opened(
    states: &dyn StateStore,
) {
    apply(states, 1, 1, &[put(b"a", b"old")]).await.unwrap();
    let before = view(states).await;
    let later = [put(b"a", b"new"), put(b"b", b"2")];
    let mut applying = pin!(apply(states, 2, 2, &later));
    let early = poll_fn(|context| Poll::Ready(applying.as_mut().poll(context))).await;

    assert_eq!(before.watermark().0, 1);
    assert_eq!(
        before.get(b"a").await.unwrap().as_deref(),
        Some(&b"old"[..])
    );
    assert_eq!(before.get(b"b").await.unwrap(), None);
    assert_eq!(
        keys(before.as_ref(), b"a", b"z", Direction::Ascending, 10).await,
        vec![b"a".to_vec()]
    );
    drop(before);

    let applied = match early {
        Poll::Ready(applied) => applied,
        Poll::Pending => applying.await,
    };
    assert!(matches!(applied, Ok(Applied::Now)), "{applied:?}");
    assert_eq!(
        whole(states).await,
        (2, vec![entry(b"a", b"new"), entry(b"b", b"2")])
    );
}

// --- scans -------------------------------------------------------------------

async fn lettered(states: &dyn StateStore) {
    let writes: Vec<Write> = [b"a", b"b", b"c", b"d", b"e"]
        .iter()
        .map(|key| put(&key[..], &key[..]))
        .collect();
    apply(states, 1, 1, &writes).await.unwrap();
}

/// A scan answers the keys from its start up to but not its end, smallest
/// first, with their values, and stops at its limit.
pub(crate) async fn a_scan_runs_from_its_start_up_to_but_not_its_end(states: &dyn StateStore) {
    lettered(states).await;
    let view = view(states).await;
    let view = view.as_ref();
    assert_eq!(
        view.scan(&range(b"b", b"d"), Direction::Ascending, 10)
            .await
            .unwrap(),
        vec![entry(b"b", b"b"), entry(b"c", b"c")]
    );
    assert_eq!(
        keys(view, b"b", b"e", Direction::Ascending, 2).await,
        vec![b"b".to_vec(), b"c".to_vec()]
    );
    // Bounds that are not keys themselves.
    assert_eq!(
        keys(view, b"aa", b"cc", Direction::Ascending, 10).await,
        vec![b"b".to_vec(), b"c".to_vec()]
    );
    assert_eq!(
        keys(view, b"a", b"z", Direction::Ascending, 10).await.len(),
        5
    );
}

/// A descending scan answers the same keys greatest first, and its limit
/// keeps the greatest ones.
pub(crate) async fn a_descending_scan_answers_the_greatest_keys_first(states: &dyn StateStore) {
    lettered(states).await;
    let view = view(states).await;
    let view = view.as_ref();
    assert_eq!(
        keys(view, b"b", b"e", Direction::Descending, 10).await,
        vec![b"d".to_vec(), b"c".to_vec(), b"b".to_vec()]
    );
    assert_eq!(
        keys(view, b"a", b"e", Direction::Descending, 2).await,
        vec![b"d".to_vec(), b"c".to_vec()]
    );
}

/// A range with nothing in it, an empty range and a range whose end is
/// below its start all scan to nothing, either way round.
pub(crate) async fn an_empty_range_scans_to_nothing(states: &dyn StateStore) {
    lettered(states).await;
    let view = view(states).await;
    let view = view.as_ref();
    for direction in [Direction::Ascending, Direction::Descending] {
        for (start, end) in [
            (&b"b"[..], &b"b"[..]),
            (b"d", b"b"),
            (b"bb", b"bc"),
            (b"f", b"z"),
        ] {
            assert_eq!(
                keys(view, start, end, direction, 10).await,
                Vec::<Vec<u8>>::new(),
                "{start:?}..{end:?} {direction:?}"
            );
        }
    }
}

/// Keys are ordered by their bytes: a key sorts before any key it is a
/// prefix of, a zero byte sorts first and 0xff last. A value may be empty,
/// and an empty value is not an absent key.
pub(crate) async fn keys_are_ordered_by_their_bytes(states: &dyn StateStore) {
    let ordered: [&[u8]; 6] = [b"a", b"a\x00", b"a\x00\x01", b"a\x01", b"a\xff", b"b"];
    // Written in another order than the one they sort in.
    let writes: Vec<Write> = ordered.iter().rev().map(|key| put(key, b"")).collect();
    apply(states, 1, 1, &writes).await.unwrap();
    let view = view(states).await;
    let view = view.as_ref();
    let expected: Vec<Vec<u8>> = ordered.iter().map(|key| key.to_vec()).collect();
    assert_eq!(
        keys(view, b"", b"c", Direction::Ascending, 10).await,
        expected
    );
    assert_eq!(
        keys(view, b"a\x00", b"a\x01", Direction::Ascending, 10).await,
        vec![b"a\x00".to_vec(), b"a\x00\x01".to_vec()]
    );
    assert_eq!(view.get(b"a\x00").await.unwrap(), Some(Vec::new()));
    assert_eq!(view.get(b"a\x02").await.unwrap(), None);
}

// --- writes ------------------------------------------------------------------

/// The writes of one apply take effect in the order they are given: the last
/// write of a key decides.
pub(crate) async fn the_writes_of_one_apply_take_effect_in_order(states: &dyn StateStore) {
    apply(states, 1, 1, &[put(b"kept", b"old"), put(b"gone", b"old")])
        .await
        .unwrap();
    let writes = [
        delete(b"kept"),
        put(b"kept", b"new"),
        put(b"gone", b"new"),
        delete(b"gone"),
        put(b"twice", b"first"),
        put(b"twice", b"second"),
    ];
    apply(states, 2, 2, &writes).await.unwrap();
    assert_eq!(
        whole(states).await,
        (2, vec![entry(b"kept", b"new"), entry(b"twice", b"second")])
    );
}

/// A put replaces the value its key had; a delete removes its key; deleting
/// a key that is not there changes nothing.
pub(crate) async fn a_put_replaces_and_a_delete_removes(states: &dyn StateStore) {
    apply(states, 1, 1, &[put(b"a", b"1"), put(b"b", b"2")])
        .await
        .unwrap();
    apply(states, 2, 2, &[put(b"a", b"changed")]).await.unwrap();
    assert_eq!(
        whole(states).await,
        (2, vec![entry(b"a", b"changed"), entry(b"b", b"2")])
    );
    apply(states, 3, 3, &[delete(b"b"), delete(b"never")])
        .await
        .unwrap();
    assert_eq!(whole(states).await, (3, vec![entry(b"a", b"changed")]));
}

// --- reset and tenants -------------------------------------------------------

/// A reset leaves nothing and watermark 0, and the state is applied to again
/// from position 1.
pub(crate) async fn a_reset_leaves_nothing_at_watermark_zero(states: &dyn StateStore) {
    apply(states, 1, 3, &[put(b"a", b"1"), put(b"b", b"2")])
        .await
        .unwrap();
    states.reset(&tenant()).await.unwrap();
    assert_eq!(whole(states).await, (0, Vec::new()));
    let again = apply(states, 1, 1, &[put(b"c", b"3")]).await;
    assert!(matches!(again, Ok(Applied::Now)), "{again:?}");
    assert_eq!(whole(states).await, (1, vec![entry(b"c", b"3")]));
}

/// Each tenant has a state of its own: its keys, its watermark, its reset.
pub(crate) async fn tenants_hold_separate_states(states: &dyn StateStore) {
    let other = TenantId::try_from("tenant-b").unwrap();
    apply(states, 1, 2, &[put(b"a", b"mine")]).await.unwrap();
    {
        let theirs = states.view(&other).await.unwrap();
        assert_eq!(theirs.watermark().0, 0);
        assert_eq!(theirs.get(b"a").await.unwrap(), None);
    }
    states
        .apply(
            &other,
            Position::from(1u64),
            Position::from(1u64),
            &[put(b"a", b"theirs")],
        )
        .await
        .unwrap();
    assert_eq!(whole(states).await, (2, vec![entry(b"a", b"mine")]));
    states.reset(&tenant()).await.unwrap();
    let theirs = states.view(&other).await.unwrap();
    assert_eq!(theirs.watermark().0, 1);
    assert_eq!(
        theirs.get(b"a").await.unwrap().as_deref(),
        Some(&b"theirs"[..])
    );
}

/// Hand every case, by name, to `$then!`, after the arguments given to it.
/// The list is here and nowhere else, so a backend cannot leave a case out.
macro_rules! each_state_case {
    ($then:ident!($($arguments:tt)*)) => {
        $then! {
            $($arguments)*;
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

/// One test per case, each on a backend made by `$new`.
macro_rules! state_port_tests {
    ($new:expr; $($case:ident),*) => {
        $(
            #[test]
            fn $case() {
                let states = $new;
                state_suite::wait(state_suite::$case(&states));
            }
        )*
    };
}
