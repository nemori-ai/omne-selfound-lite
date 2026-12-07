//! Text read range properties.
//!
//! A range is byte-closed and both ends lie on character boundaries. These
//! tests pin the four refusals and the slice a hit address relies on.

use engram_contract::{ErrorCode, ItemId, Path, TextReadResult, Version};
use engram_data::current::{CurrentState, ItemKind, ItemRef, StoredItem};
use engram_data::read::read_text_range;

fn state(body: &str) -> CurrentState {
    let mut state = CurrentState::default();
    let path = Path::try_from("a.md").unwrap();
    let item_id = ItemId::try_from("i1").unwrap();
    let version = Version::from(std::num::NonZeroU64::new(1).unwrap());
    state.items_by_path.insert(
        path.clone(),
        ItemRef {
            item_id: item_id.clone(),
            version: version.clone(),
            kind: ItemKind::Text,
        },
    );
    state.items.insert(
        item_id.clone(),
        StoredItem {
            item_id,
            path,
            kind: ItemKind::Text,
            version,
            body: Some(body.to_owned()),
            media: None,
        },
    );
    state
}

fn path() -> Path {
    Path::try_from("a.md").unwrap()
}

#[test]
fn a_range_returns_its_slice_and_the_full_size() {
    let state = state("héllo wörld");
    let TextReadResult::Served {
        item, range, size, ..
    } = read_text_range(&state, &path(), Some(1), Some(5), None).unwrap()
    else {
        panic!("a range read must serve");
    };
    assert_eq!(item.body, "éllo");
    let range = range.expect("a range read carries its range");
    assert_eq!(range.start, 1);
    assert_eq!(range.end, 5);
    assert_eq!(size, Some("héllo wörld".len() as u64));
}

#[test]
fn a_full_read_carries_no_range() {
    let state = state("abc");
    let TextReadResult::Served { item, range, .. } =
        read_text_range(&state, &path(), None, None, None).unwrap()
    else {
        panic!("a full read must serve");
    };
    assert_eq!(item.body, "abc");
    assert!(range.is_none());
}

#[test]
fn invalid_ranges_are_refused_by_name() {
    let state = state("héllo");
    for (start, end) in [(3, 2), (0, 6)] {
        let error = read_text_range(&state, &path(), Some(start), Some(end), None).unwrap_err();
        assert_eq!(error.code, ErrorCode::RangeInvalid);
    }
    // `é` occupies bytes 1 and 2; ending inside it is not a boundary.
    let error = read_text_range(&state, &path(), Some(0), Some(1), None).unwrap_err();
    assert_eq!(error.code, ErrorCode::RangeInvalid);
    let error = read_text_range(&state, &path(), Some(1), None, None).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
}
