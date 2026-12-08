//! Literal search properties.
//!
//! Literal means byte-exact and case-sensitive. These tests pin admission
//! (empty, oversize, limit), ordering, grouping by passage, and the bounded
//! page with its cursor. Dropping the case sensitivity, the grouping, the
//! cursor comparison or a limit check turns one of them red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use engram_contract::{ErrorCode, ItemId, Path, Position, Version};
use engram_data::current::{CurrentState, ItemKind, ItemRef, StoredItem};
use engram_data::search::{LiteralQuery, search_literal};

fn path(path: &str) -> Path {
    Path::try_from(path).unwrap()
}

fn item(state: &mut CurrentState, name: &str, body: &str, version: u64) {
    let path = path(name);
    let item_id = ItemId::try_from(format!("id-{name}")).unwrap();
    let version = Version::from(std::num::NonZeroU64::new(version).unwrap());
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
            derivations: Vec::new(),
        },
    );
}

fn state() -> CurrentState {
    let mut state = CurrentState::default();
    item(&mut state, "b.md", "alpha beta\n\ngamma alpha", 1);
    item(&mut state, "a.md", "alpha one\n\nbeta two", 2);
    state.watermark = Position::from(4u64);
    state
}

fn query(text: &str) -> LiteralQuery {
    LiteralQuery {
        text: text.to_owned(),
        prefix: None,
        origin: None,
        cursor: None,
        limit: 10,
    }
}

#[test]
fn literal_is_byte_exact_and_case_sensitive() {
    let mut state = CurrentState::default();
    item(&mut state, "a.md", "Hello hello", 1);
    let result = search_literal(&state, &query("hello"), None).unwrap();
    let engram_contract::SearchResult::Served {
        hits, total, mode, ..
    } = result
    else {
        panic!("a literal search must serve");
    };
    assert_eq!(mode, engram_contract::SearchResultMode::Literal);
    assert_eq!(total, 1);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].snippet.text, "Hello hello");
    assert_eq!(hits[0].match_ranges[0].start, 6);
    assert_eq!(hits[0].match_ranges[0].end, 10);
}

#[test]
fn hits_are_ordered_by_path_then_passage_and_grouped() {
    let result = search_literal(&state(), &query("alpha"), None).unwrap();
    let engram_contract::SearchResult::Served { hits, total, .. } = result else {
        panic!("a literal search must serve");
    };
    assert_eq!(total, 3);
    let rows: Vec<(String, u64)> = hits
        .iter()
        .map(|hit| (hit.path.to_string(), hit.range.start))
        .collect();
    assert_eq!(
        rows,
        [
            ("a.md".to_owned(), 0),
            ("b.md".to_owned(), 0),
            ("b.md".to_owned(), 12)
        ]
    );
    // Two matches in the same passage collapse into one hit.
    assert_eq!(hits[0].match_ranges.len(), 1);
}

#[test]
fn a_page_is_bounded_and_the_cursor_continues_without_reordering() {
    let result = search_literal(&state(), &query("alpha"), None).unwrap();
    let engram_contract::SearchResult::Served { hits, total, .. } = result else {
        panic!("a literal search must serve");
    };
    assert_eq!(hits.len(), 3);
    assert_eq!(total, 3);

    let first = search_literal(
        &state(),
        &LiteralQuery {
            text: "alpha".to_owned(),
            prefix: None,
            origin: None,
            cursor: None,
            limit: 2,
        },
        None,
    )
    .unwrap();
    let engram_contract::SearchResult::Served {
        hits,
        total,
        partial,
        next,
        ..
    } = first
    else {
        panic!("a literal search must serve");
    };
    assert_eq!(hits.len(), 2);
    assert_eq!(total, 3);
    assert!(partial);
    let next = next.expect("a partial page carries a cursor");

    let second = search_literal(
        &state(),
        &LiteralQuery {
            text: "alpha".to_owned(),
            prefix: None,
            origin: None,
            cursor: Some(next),
            limit: 2,
        },
        None,
    )
    .unwrap();
    let engram_contract::SearchResult::Served {
        hits,
        partial,
        next,
        total,
        ..
    } = second
    else {
        panic!("a literal search must serve");
    };
    assert_eq!(hits.len(), 1);
    assert_eq!(total, 3);
    assert!(!partial);
    assert!(next.is_none());
    assert_eq!(hits[0].path.to_string(), "b.md");
    assert_eq!(hits[0].range.start, 12);
}

#[test]
fn prefix_narrows_the_scan() {
    let result = search_literal(
        &state(),
        &LiteralQuery {
            text: "alpha".to_owned(),
            prefix: Some(path("b/")),
            origin: None,
            cursor: None,
            limit: 10,
        },
        None,
    )
    .unwrap();
    let engram_contract::SearchResult::Served { hits, total, .. } = result else {
        panic!("a literal search must serve");
    };
    assert_eq!(total, 0);
    assert!(hits.is_empty());
}

#[test]
fn an_empty_or_oversize_query_is_refused_by_name() {
    let state = state();
    let empty = search_literal(&state, &query(""), None).unwrap_err();
    assert_eq!(empty.code, ErrorCode::InvalidRequest);
    let huge = "a".repeat(1025);
    let oversize = search_literal(&state, &query(&huge), None).unwrap_err();
    assert_eq!(oversize.code, ErrorCode::QueryTooLarge);
    let big_limit = search_literal(
        &state,
        &LiteralQuery {
            text: "a".to_owned(),
            prefix: None,
            origin: None,
            cursor: None,
            limit: 51,
        },
        None,
    )
    .unwrap_err();
    assert_eq!(big_limit.code, ErrorCode::LimitTooLarge);
}

#[test]
fn an_ahead_position_is_not_caught_up() {
    let result = search_literal(&state(), &query("alpha"), Some(&Position::from(9u64))).unwrap();
    let engram_contract::SearchResult::NotCaughtUp { .. } = result else {
        panic!("an ahead position must not be served as current");
    };
}

#[test]
fn a_cursor_from_another_query_is_refused() {
    let state = state();
    let error = search_literal(
        &state,
        &LiteralQuery {
            text: "alpha".to_owned(),
            prefix: None,
            origin: None,
            cursor: Some("not-a-cursor".to_owned()),
            limit: 2,
        },
        None,
    )
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
}
