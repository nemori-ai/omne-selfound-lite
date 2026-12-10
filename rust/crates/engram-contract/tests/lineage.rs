//! Contract tests for the lineage wire types.
//!
//! Property guarded: a citation on the wire names an item, one exact version
//! and, when it narrows, a unit with both ends; a lineage page says which
//! direction it answers and carries that direction's list even when the list
//! is empty; a read, a list row and a search hit say where their value came
//! from. Each test names the schema line whose removal turns it red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use engram_contract::{
    CitationState, ItemLineageRequest, ItemLineageResult, ItemListResult, Origin, SearchRequest,
    SearchResult, TextAppendRequest, TextPutRequest, TextReadResult,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

/// Parse `case` as `T` and check that it serializes back to the same JSON.
fn round_trip<T: DeserializeOwned + Serialize>(case: &Value) {
    let parsed: T = serde_json::from_value(case.clone())
        .unwrap_or_else(|error| panic!("{case} must parse: {error}"));
    assert_eq!(
        &serde_json::to_value(parsed).unwrap(),
        case,
        "the value must serialize back to what it was parsed from"
    );
}

fn refused<T: DeserializeOwned>(case: Value) -> bool {
    serde_json::from_value::<T>(case).is_err()
}

fn provenance() -> Value {
    json!({
        "kind": "transcript",
        "processor": "whisper-large",
        "sources": [
            {"item_id": "i1", "version": 2, "range": {"unit": "ms", "start": 0, "end": 4999}, "at": {"start": 0, "end": 11}},
            {"item_id": "i2", "version": 1, "range": {"unit": "bytes", "start": 3, "end": 9}},
            {"item_id": "i3", "version": 7, "range": {"unit": "pages", "start": 1, "end": 1}},
            {"item_id": "i4", "version": 1}
        ]
    })
}

#[test]
fn a_write_and_an_append_round_trip_their_provenance() {
    // Removing `derived_from` from either request turns this red.
    round_trip::<TextPutRequest>(&json!({
        "path": "notes/call.md",
        "body": "hello there",
        "derived_from": provenance()
    }));
    round_trip::<TextAppendRequest>(&json!({
        "path": "notes/call.md",
        "addition": "hello there",
        "derived_from": provenance()
    }));
    // A request without provenance is the same request it was before.
    round_trip::<TextPutRequest>(&json!({"path": "notes/a.md", "body": "plain"}));
    round_trip::<TextAppendRequest>(&json!({"path": "notes/a.md", "addition": "plain"}));
}

#[test]
fn provenance_is_refused_unless_every_citation_is_fully_named() {
    let with = |edit: &dyn Fn(&mut Value)| {
        let mut derived_from = provenance();
        edit(&mut derived_from);
        json!({"path": "a", "body": "hello there", "derived_from": derived_from})
    };
    let cases: [(&str, Value); 10] = [
        // `required: [item_id, version]` on CitationClaim.
        (
            "a citation without a version",
            with(&|d| {
                d["sources"][3].as_object_mut().unwrap().remove("version");
            }),
        ),
        (
            "a citation without an item",
            with(&|d| {
                d["sources"][3].as_object_mut().unwrap().remove("item_id");
            }),
        ),
        // Version's `minimum: 1`.
        (
            "version zero",
            with(&|d| d["sources"][3]["version"] = json!(0)),
        ),
        // SourceRange's `enum` and `required`.
        (
            "an unknown unit",
            with(&|d| d["sources"][0]["range"]["unit"] = json!("seconds")),
        ),
        (
            "a range without its end",
            with(&|d| {
                d["sources"][0]["range"]
                    .as_object_mut()
                    .unwrap()
                    .remove("end");
            }),
        ),
        (
            "a range without its unit",
            with(&|d| {
                d["sources"][0]["range"]
                    .as_object_mut()
                    .unwrap()
                    .remove("unit");
            }),
        ),
        // `additionalProperties: false` on CitationClaim.
        (
            "an unknown citation field",
            with(&|d| d["sources"][0]["state"] = json!("current")),
        ),
        // `minLength: 1` and `maxLength: 128` on kind and processor.
        ("an empty kind", with(&|d| d["kind"] = json!(""))),
        (
            "a processor over 128 bytes",
            with(&|d| d["processor"] = json!("p".repeat(129))),
        ),
        // `required: [kind, processor, sources]` on DerivedFrom.
        (
            "provenance without sources",
            with(&|d| {
                d.as_object_mut().unwrap().remove("sources");
            }),
        ),
    ];
    for (what, case) in cases {
        assert!(refused::<TextPutRequest>(case), "{what} must be refused");
    }
}

#[test]
fn a_lineage_request_names_its_direction() {
    round_trip::<ItemLineageRequest>(&json!({"path": "notes/a.md", "direction": "sources"}));
    round_trip::<ItemLineageRequest>(&json!({
        "item_id": "i1",
        "version": 3,
        "direction": "derived",
        "cursor": "i9:0",
        "limit": 20,
        "at_least": 12
    }));
    // `required: [direction]` and its `enum`.
    assert!(refused::<ItemLineageRequest>(json!({"path": "notes/a.md"})));
    assert!(refused::<ItemLineageRequest>(
        json!({"path": "notes/a.md", "direction": "both"})
    ));
    // `additionalProperties: false`.
    assert!(refused::<ItemLineageRequest>(
        json!({"path": "notes/a.md", "direction": "sources", "depth": 2})
    ));
}

#[test]
fn a_lineage_page_round_trips_every_outcome() {
    let cases = [
        json!({
            "outcome": "served",
            "item_id": "i9",
            "version": 2,
            "origin": "derived",
            "direction": "sources",
            "sources": [
                {
                    "kind": "transcript", "processor": "whisper-large", "span": {"start": 0, "end": 40},
                    "item_id": "i1", "version": 2, "range": {"unit": "ms", "start": 0, "end": 4999},
                    "at": {"start": 0, "end": 11}, "state": "stale",
                    "source_kind": "media", "source_path": "calls/a.wav", "latest_version": 3
                },
                // A deleted source has no path any more.
                {
                    "kind": "summary", "processor": "agent", "item_id": "i2", "version": 1,
                    "state": "source_deleted", "source_kind": "text", "latest_version": 2
                }
            ],
            "total": 5,
            "partial": true,
            "next": "1:1",
            "position": 14
        }),
        json!({
            "outcome": "served",
            "item_id": "i1",
            "version": 3,
            "origin": "original",
            "direction": "derived",
            "derived": [
                {
                    "item_id": "i9", "path": "notes/call.md", "version": 2,
                    "kind": "transcript", "processor": "whisper-large",
                    "cites": [
                        {"version": 2, "range": {"unit": "ms", "start": 0, "end": 4999}},
                        {"version": 2}
                    ],
                    "cites_total": 2, "state": "stale"
                }
            ],
            "total": 1,
            "partial": false,
            "position": 14
        }),
        json!({"outcome": "not_caught_up", "watermark": 4, "requested": 5}),
        json!({"outcome": "not_found", "path": "notes/a.md"}),
        json!({"outcome": "not_found", "item_id": "i1", "version": 9}),
        json!({"outcome": "deleted", "item_id": "i1", "version": 3, "path": "notes/a.md", "position": 5}),
        // A node and an edge cite and are cited like a text. A citing node
        // is named by its type and key, a citing edge by its type; neither
        // has a path, as a source or as a tombstone.
        json!({
            "outcome": "served",
            "item_id": "i1",
            "version": 3,
            "origin": "original",
            "direction": "derived",
            "derived": [
                {
                    "item_id": "n1", "type": "person", "key": "ada", "version": 2,
                    "kind": "extraction", "processor": "agent",
                    "cites": [{"version": 3}], "cites_total": 1, "state": "current"
                },
                {
                    "item_id": "e1", "type": "owns", "version": 1,
                    "kind": "extraction", "processor": "agent",
                    "cites": [{"version": 3}], "cites_total": 1, "state": "current"
                }
            ],
            "total": 2,
            "partial": false,
            "position": 14
        }),
        json!({
            "outcome": "served",
            "item_id": "n2",
            "version": 1,
            "origin": "derived",
            "direction": "sources",
            "sources": [
                {
                    "kind": "summary", "processor": "agent", "item_id": "n1", "version": 1,
                    "state": "stale", "source_kind": "node", "latest_version": 2
                },
                {
                    "kind": "summary", "processor": "agent", "item_id": "e1", "version": 1,
                    "state": "current", "source_kind": "edge", "latest_version": 1
                }
            ],
            "total": 2,
            "partial": false,
            "position": 14
        }),
        json!({"outcome": "deleted", "item_id": "n1", "version": 3, "position": 5}),
    ];
    for case in &cases {
        round_trip::<ItemLineageResult>(case);
    }
}

#[test]
fn an_empty_lineage_list_is_still_on_the_wire() {
    // An item with no sources answers `"sources": []`, not a page with no list
    // at all. Rendering the list as skip-when-empty turns this red.
    for (direction, list) in [("sources", "sources"), ("derived", "derived")] {
        let mut case = json!({
            "outcome": "served",
            "item_id": "i1",
            "version": 1,
            "origin": "original",
            "direction": direction,
            "total": 0,
            "partial": false,
            "position": 3
        });
        case[list] = json!([]);
        round_trip::<ItemLineageResult>(&case);
    }
}

#[test]
fn a_lineage_page_cannot_drop_its_bounds_or_its_subject() {
    let base = json!({
        "outcome": "served",
        "item_id": "i1",
        "version": 1,
        "origin": "original",
        "direction": "sources",
        "sources": [],
        "total": 0,
        "partial": false,
        "position": 3
    });
    assert!(!refused::<ItemLineageResult>(base.clone()));
    for missing in [
        "item_id",
        "version",
        "origin",
        "direction",
        "total",
        "partial",
        "position",
    ] {
        let mut broken = base.clone();
        broken.as_object_mut().unwrap().remove(missing);
        assert!(
            refused::<ItemLineageResult>(broken),
            "dropping {missing} must be refused"
        );
    }
}

#[test]
fn citation_state_and_origin_are_closed_sets() {
    for state in ["current", "stale", "source_deleted"] {
        round_trip::<CitationState>(&json!(state));
    }
    for origin in ["original", "derived"] {
        round_trip::<Origin>(&json!(origin));
    }
    // "Ungrounded" needs purging, which this contract does not have.
    assert!(refused::<CitationState>(json!("ungrounded")));
    assert!(refused::<Origin>(json!("extracted")));
}

#[test]
fn a_read_and_a_list_row_say_where_the_value_came_from() {
    let read = json!({
        "outcome": "served",
        "item": {"item_id": "i9", "path": "notes/call.md", "version": 2, "body": "hello there"},
        "origin": "derived",
        "sources_total": 4,
        "position": 14
    });
    round_trip::<TextReadResult>(&read);
    // `origin` and `sources_total` in the served variant's `required`.
    for missing in ["origin", "sources_total"] {
        let mut broken = read.clone();
        broken.as_object_mut().unwrap().remove(missing);
        assert!(
            refused::<TextReadResult>(broken),
            "a served read without {missing} must be refused"
        );
    }

    let list = json!({
        "outcome": "served",
        "items": [
            {"item_id": "i9", "path": "notes/call.md", "kind": "text", "version": 2, "origin": "derived"},
            {"item_id": "i1", "path": "calls/a.wav", "kind": "media", "version": 3, "origin": "original"}
        ],
        "total": 2,
        "partial": false,
        "position": 14
    });
    round_trip::<ItemListResult>(&list);
    // `origin` in ItemSummary's `required`.
    let mut broken = list;
    broken["items"][0].as_object_mut().unwrap().remove("origin");
    assert!(refused::<ItemListResult>(broken));
}

#[test]
fn a_search_filters_by_origin_and_a_hit_carries_its_sources() {
    round_trip::<SearchRequest>(&json!({"query": "budget", "origin": "derived"}));
    // Origin's `enum`.
    assert!(refused::<SearchRequest>(
        json!({"query": "budget", "origin": "any"})
    ));

    let hit = |derived_from: Option<Value>| {
        let mut hit = json!({
            "item_id": "i9", "path": "notes/call.md", "version": 2,
            "range": {"start": 12, "end": 40},
            "snippet": {"text": "the budget", "range": {"start": 12, "end": 21}},
            "match_ranges": [{"start": 16, "end": 21}]
        });
        if let Some(derived_from) = derived_from {
            hit["derived_from"] = derived_from;
        }
        json!({
            "outcome": "served", "mode": "literal", "hits": [hit],
            "total": 1, "partial": false, "position": 14,
            "coverage": {"head": 14, "readiness": "ready"}
        })
    };
    // A hit in original text has no such field; a hit in derived text carries
    // the citations that cover its passage, which may be none.
    round_trip::<SearchResult>(&hit(None));
    round_trip::<SearchResult>(&hit(Some(json!({"total": 0, "sources": []}))));
    round_trip::<SearchResult>(&hit(Some(json!({
        "total": 7,
        "sources": [
            {"item_id": "i1", "version": 2, "range": {"unit": "ms", "start": 5000, "end": 9999}, "state": "current"},
            {"item_id": "i2", "version": 1, "state": "source_deleted"}
        ]
    }))));
    // `required: [total, sources]` on the hit's sources.
    assert!(refused::<SearchResult>(hit(Some(json!({"sources": []})))));
}
