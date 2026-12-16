//! Contract tests for range edits, the change feed and range location.
//!
//! Each case is a wire value that must parse into its generated type and
//! serialize back to the same value. A shape the generator cannot render, a
//! schema that drops a required field, or one that lets two ways of naming a
//! place be read as one another turns the matching case red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use engram_contract::{
    Change, ChangesRequest, ChangesResult, ErrorCode, ItemLocateRequest, ItemLocateResult, Place,
    TextEdit, TextEditRequest, TextEditResult,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

/// Parse each case as `T` and expect the same value back.
fn round_trips<T: DeserializeOwned + Serialize>(cases: &[Value]) {
    for case in cases {
        let parsed: T = serde_json::from_value(case.clone())
            .unwrap_or_else(|error| panic!("{case} does not parse: {error}"));
        assert_eq!(
            &serde_json::to_value(parsed).unwrap(),
            case,
            "the value does not come back as it was sent"
        );
    }
}

fn refused<T: DeserializeOwned>(case: &Value) -> bool {
    serde_json::from_value::<T>(case.clone()).is_err()
}

fn receipt() -> Value {
    json!({
        "position": 7,
        "item_id": "t1",
        "version": 4,
        "placed": [{"start": 0, "end": 2}, {"before": 9}],
        "warnings": []
    })
}

#[test]
fn an_edit_is_named_in_one_of_three_ways() {
    let by_text = json!({"old_text": "draft", "new_text": "final"});
    let by_range = json!({"range": {"start": 3, "end": 7}, "new_text": ""});
    let at_point = json!({"before": 0, "new_text": "# "});
    round_trips::<TextEdit>(&[by_text.clone(), by_range.clone(), at_point.clone()]);
    assert!(matches!(
        serde_json::from_value(by_text).unwrap(),
        TextEdit::ByText(_)
    ));
    assert!(matches!(
        serde_json::from_value(by_range).unwrap(),
        TextEdit::ByRange(_)
    ));
    assert!(matches!(
        serde_json::from_value(at_point).unwrap(),
        TextEdit::AtPoint(_)
    ));
    for mixed in [
        // Two ways of naming the place at once.
        json!({"old_text": "a", "range": {"start": 0, "end": 0}, "new_text": "b"}),
        json!({"before": 1, "range": {"start": 0, "end": 0}, "new_text": "b"}),
        // No place, no text, and text that names nothing.
        json!({"new_text": "b"}),
        json!({"old_text": "a"}),
        json!({"old_text": "", "new_text": "b"}),
        // An insert of nothing.
        json!({"before": 1, "new_text": ""}),
        // A range with one end.
        json!({"range": {"start": 0}, "new_text": "b"}),
    ] {
        assert!(refused::<TextEdit>(&mixed), "{mixed} is accepted");
    }
}

#[test]
fn an_edit_request_names_the_item_and_the_version_it_read() {
    let whole = json!({
        "item_id": "t1",
        "based_on": 3,
        "edits": [
            {"old_text": "draft", "new_text": "final"},
            {"before": 40, "new_text": "\n"}
        ],
        "operation_id": "op-1",
        "derived_from": {
            "kind": "summary",
            "processor": "agent-a",
            "sources": [{"item_id": "s1", "version": 2, "at": {"start": 0, "end": 4}}]
        }
    });
    let least = json!({
        "item_id": "t1",
        "based_on": 1,
        "edits": [{"range": {"start": 0, "end": 0}, "new_text": "A"}]
    });
    round_trips::<TextEditRequest>(&[whole, least.clone()]);
    for (what, change) in [
        ("no item", json!({"item_id": null})),
        ("no base", json!({"based_on": null})),
        ("a base of zero", json!({"based_on": 0})),
        ("a path in place of the item", json!({"path": "notes/a.md"})),
    ] {
        let mut case = least.clone();
        for (key, value) in change.as_object().unwrap() {
            if value.is_null() {
                case.as_object_mut().unwrap().remove(key);
            } else {
                case[key] = value.clone();
            }
        }
        assert!(refused::<TextEditRequest>(&case), "{what} is accepted");
    }
    let mut none = least;
    none.as_object_mut().unwrap().remove("edits");
    assert!(
        refused::<TextEditRequest>(&none),
        "a request with no edits field is accepted"
    );
}

#[test]
fn an_edit_result_has_the_six_outcomes_of_a_write() {
    round_trips::<TextEditResult>(&[
        json!({"outcome": "applied", "receipt": receipt()}),
        json!({"outcome": "replayed", "receipt": receipt()}),
        json!({"outcome": "unchanged", "item_id": "t1", "version": 4, "position": 7}),
        json!({"outcome": "rejected", "violations": [{
            "code": "edit_conflict",
            "message": "version 5 changed the range edit 1 names",
            "details": {"edit": "1", "by_version": "5"}
        }]}),
        json!({"outcome": "conflict", "code": "writer_busy", "message": "another writer holds the log"}),
        json!({"outcome": "not_servable", "code": "maintenance", "message": "the store is being repaired"}),
    ]);
    // The places come with the call that applied the edit: a receipt
    // replayed for a retried call reads back without them.
    let mut unplaced = receipt();
    unplaced.as_object_mut().unwrap().remove("placed");
    round_trips::<TextEditResult>(&[json!({"outcome": "replayed", "receipt": unplaced.clone()})]);
    unplaced.as_object_mut().unwrap().remove("version");
    assert!(
        refused::<TextEditResult>(&json!({"outcome": "replayed", "receipt": unplaced})),
        "a receipt without the version is accepted"
    );
    assert!(
        refused::<TextEditResult>(&json!({"outcome": "merged", "receipt": receipt()})),
        "an outcome outside the six is accepted"
    );
}

#[test]
fn a_place_is_a_range_or_a_point_and_never_both() {
    round_trips::<Place>(&[json!({"start": 4, "end": 4}), json!({"before": 0})]);
    assert!(matches!(
        serde_json::from_value(json!({"start": 4, "end": 9})).unwrap(),
        Place::Range(_)
    ));
    assert!(matches!(
        serde_json::from_value(json!({"before": 4})).unwrap(),
        Place::Point(_)
    ));
    for wrong in [
        json!({"start": 4, "end": 9, "before": 4}),
        json!({"start": 4}),
        json!({}),
        json!({"before": -1}),
    ] {
        assert!(refused::<Place>(&wrong), "{wrong} is accepted");
    }
}

#[test]
fn a_changes_request_is_all_optional_and_closed() {
    round_trips::<ChangesRequest>(&[
        json!({}),
        json!({"since": 0}),
        json!({"since": 41, "prefix": "notes/", "limit": 100, "wait_ms": 30000}),
    ]);
    for wrong in [
        json!({"limit": 0}),
        json!({"wait_ms": -1}),
        json!({"after": 3}),
    ] {
        assert!(refused::<ChangesRequest>(&wrong), "{wrong} is accepted");
    }
}

#[test]
fn a_change_carries_its_address_and_no_body() {
    let edited = json!({
        "position": 12,
        "domain": "default",
        "kind": "text",
        "change": "edited",
        "item_id": "t1",
        "version": 4,
        "path": "notes/a.md",
        "by": {"subject": "agent-a"},
        "intent": "tighten the summary",
        "occurred_at": "2026-01-01T00:00:00Z",
        "ranges": [{"start": 0, "end": 2}, {"before": 9}],
        "ranges_total": 2
    });
    let edge = json!({
        "position": 13,
        "domain": "default",
        "kind": "edge",
        "change": "deleted",
        "item_id": "e1",
        "version": 2,
        "type": "owns",
        "from": "n1",
        "to": "n2",
        "by": {"subject": "agent-b"},
        "intent": "",
        "occurred_at": "2026-01-01T00:00:01Z",
        "ranges": [],
        "ranges_total": 0
    });
    let declared = json!({
        "position": 14,
        "domain": "default",
        "kind": "type",
        "change": "declared",
        "type": "person",
        "by": {"subject": "agent-b"},
        "intent": "",
        "occurred_at": "2026-01-01T00:00:02Z",
        "ranges": [],
        "ranges_total": 0
    });
    round_trips::<Change>(&[edited.clone(), edge, declared]);
    round_trips::<ChangesResult>(&[
        json!({"outcome": "served", "head": 14, "next": 14, "partial": false, "changes": []}),
        json!({"outcome": "served", "head": 40, "next": 12, "partial": true, "changes": [edited]}),
    ]);

    let mut with_body = edited.clone();
    with_body["body"] = json!("the text");
    assert!(
        refused::<Change>(&with_body),
        "a change with a body is accepted"
    );
    for dropped in [
        "position",
        "domain",
        "kind",
        "change",
        "by",
        "ranges",
        "ranges_total",
    ] {
        let mut case = edited.clone();
        case.as_object_mut().unwrap().remove(dropped);
        assert!(
            refused::<Change>(&case),
            "a change without {dropped} is accepted"
        );
    }
    for (field, value) in [("kind", "folder"), ("change", "merged")] {
        let mut case = edited.clone();
        case[field] = json!(value);
        assert!(refused::<Change>(&case), "{field} {value} is accepted");
    }
    for dropped in ["head", "next", "partial", "changes"] {
        let mut page =
            json!({"outcome": "served", "head": 14, "next": 14, "partial": false, "changes": []});
        page.as_object_mut().unwrap().remove(dropped);
        assert!(
            refused::<ChangesResult>(&page),
            "a page without {dropped} is accepted"
        );
    }
}

#[test]
fn locating_a_range_says_what_became_of_it() {
    round_trips::<ItemLocateRequest>(&[
        json!({"item_id": "t1", "version": 2, "range": {"start": 0, "end": 4}}),
        json!({
            "item_id": "t1",
            "version": 2,
            "range": {"start": 0, "end": 4},
            "to_version": 9,
            "at_least": 30
        }),
    ]);
    for dropped in ["item_id", "version", "range"] {
        let mut case = json!({"item_id": "t1", "version": 2, "range": {"start": 0, "end": 4}});
        case.as_object_mut().unwrap().remove(dropped);
        assert!(
            refused::<ItemLocateRequest>(&case),
            "a request without {dropped} is accepted"
        );
    }
    round_trips::<ItemLocateResult>(&[
        json!({
            "outcome": "served",
            "state": "at",
            "version": 9,
            "range": {"start": 12, "end": 16},
            "position": 30
        }),
        json!({"outcome": "served", "state": "changed", "by_version": 5, "position": 30}),
        json!({
            "outcome": "served",
            "state": "unchecked",
            "through_version": 66,
            "range": {"start": 12, "end": 16},
            "position": 30
        }),
        json!({"outcome": "served", "state": "deleted", "position": 30}),
        json!({"outcome": "not_found", "item_id": "t1"}),
        json!({"outcome": "not_found", "item_id": "t1", "version": 2}),
        json!({"outcome": "not_caught_up", "watermark": 3, "requested": 30}),
    ]);
    for wrong in [
        json!({"outcome": "served", "state": "moved", "position": 30}),
        json!({"outcome": "served", "state": "at"}),
        json!({"outcome": "served", "position": 30}),
    ] {
        assert!(refused::<ItemLocateResult>(&wrong), "{wrong} is accepted");
    }
}

#[test]
fn range_edits_have_their_own_four_reasons() {
    for code in [
        "edit_conflict",
        "base_too_old",
        "text_not_found",
        "text_ambiguous",
    ] {
        let parsed: ErrorCode = serde_json::from_value(json!(code)).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), json!(code));
    }
}
