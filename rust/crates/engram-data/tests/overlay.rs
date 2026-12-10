//! An overlay reads as the state would after its staged writes were applied.
//!
//! Property guarded: a reader cannot tell an overlay from a view. For any
//! state, any staged writes and any read, the overlay over the state answers
//! what a view answers once those writes are applied: point reads, and scans
//! of any range, either way round, at any limit. The commit path decides a
//! record's later effects against an overlay, so a difference here is a
//! record decided against a state that never existed.
//!
//! What turns it red: staged writes that do not hide the entries under
//! them, a staged deletion that still shows, a staged put brought into a
//! page from beyond the entries the page could see, or a limit taken before
//! the merge.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

mod common;

use common::Lcg;
use common::mem::{MemStates, tenant, wait};
use engram_contract::Position;
use engram_data::Overlay;
use engram_data::ports::{Direction, KeyRange, StateStore, StateView, Write};

/// A short key over a small alphabet, so keys collide, nest and neighbour.
fn key(rng: &mut Lcg) -> Vec<u8> {
    let length = 1 + rng.index(2);
    (0..length).map(|_| b"abcd"[rng.index(4)]).collect()
}

fn writes(rng: &mut Lcg, count: usize, value: &[u8]) -> Vec<Write> {
    (0..count)
        .map(|_| {
            let key = key(rng);
            if rng.below(3) == 0 {
                Write::Delete(key)
            } else {
                Write::Put(key, value.to_vec())
            }
        })
        .collect()
}

fn apply(states: &MemStates, position: u64, writes: &[Write]) {
    wait(states.apply(
        &tenant(),
        Position::from(position),
        Position::from(position),
        writes,
    ))
    .unwrap();
}

#[test]
fn an_overlay_reads_as_the_state_after_its_writes() {
    for seed in 0..400 {
        let mut rng = Lcg::new(seed);
        let (stored_count, staged_count) = (rng.index(12), rng.index(8));
        let stored = writes(&mut rng, stored_count, b"stored");
        let staged = writes(&mut rng, staged_count, b"staged");

        let under = MemStates::default();
        apply(&under, 1, &stored);
        let applied = MemStates::default();
        apply(&applied, 1, &stored);
        apply(&applied, 2, &staged);

        let base = wait(under.view(&tenant())).unwrap();
        let mut overlay = Overlay::new(base.as_ref());
        overlay.stage(&staged);
        let expected = wait(applied.view(&tenant())).unwrap();
        assert_eq!(overlay.watermark().0, 1, "staged writes are not applied");

        for _ in 0..24 {
            let probe = key(&mut rng);
            assert_eq!(
                wait(overlay.get(&probe)).unwrap(),
                wait(expected.get(&probe)).unwrap(),
                "seed {seed}: get {probe:?}"
            );
            let range = KeyRange {
                start: key(&mut rng),
                end: key(&mut rng),
            };
            let limit = rng.index(6);
            for direction in [Direction::Ascending, Direction::Descending] {
                assert_eq!(
                    wait(overlay.scan(&range, direction, limit)).unwrap(),
                    wait(expected.scan(&range, direction, limit)).unwrap(),
                    "seed {seed}: scan {range:?} {direction:?} limit {limit}; \
                     stored {stored:?}; staged {staged:?}"
                );
            }
        }
    }
}

/// Staging twice is staging the two lists one after the other: the later
/// write of a key decides, as it does inside one list.
#[test]
fn staging_again_lays_the_later_writes_over_the_earlier() {
    let under = MemStates::default();
    apply(&under, 1, &[Write::Put(b"a".to_vec(), b"stored".to_vec())]);
    let base = wait(under.view(&tenant())).unwrap();
    let mut overlay = Overlay::new(base.as_ref());
    overlay.stage(&[
        Write::Delete(b"a".to_vec()),
        Write::Put(b"b".to_vec(), b"first".to_vec()),
    ]);
    overlay.stage(&[
        Write::Put(b"a".to_vec(), b"back".to_vec()),
        Write::Delete(b"b".to_vec()),
    ]);
    assert_eq!(wait(overlay.get(b"a")).unwrap(), Some(b"back".to_vec()));
    assert_eq!(wait(overlay.get(b"b")).unwrap(), None);
}

/// A whole family is read page by page and nothing is lost at a page's
/// edge: exactly one page, exactly two, and a few entries past them all
/// come back whole and in key order. Stopping when a page comes back full
/// turns this red.
#[test]
fn a_whole_family_is_read_across_full_pages() {
    for count in [511_u32, 512, 513, 1024, 1027] {
        let states = MemStates::default();
        let puts: Vec<Write> = (0..count)
            .map(|index| Write::Put(format!("k{index:05}").into_bytes(), vec![1]))
            .collect();
        apply(&states, 1, &puts);
        let view = wait(states.view(&tenant())).unwrap();
        let everything = KeyRange {
            start: b"k".to_vec(),
            end: b"l".to_vec(),
        };
        let read = wait(engram_data::state::scan_all(view.as_ref(), everything)).unwrap();
        let keys: Vec<String> = read
            .iter()
            .map(|(key, _)| String::from_utf8(key.clone()).unwrap())
            .collect();
        let expected: Vec<String> = (0..count).map(|index| format!("k{index:05}")).collect();
        assert_eq!(keys, expected, "{count} entries");
    }
}
