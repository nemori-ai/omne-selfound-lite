//! Contract tests for the structural tools: type declarations, graph writes
//! and the three structural reads.
//!
//! Each case is a wire value that must parse into its generated type and
//! serialize back to the same value. A shape the generator cannot render, or
//! a schema that drops a required field, turns the matching case red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use engram_contract::{
    Field, GraphWalkRequest, GraphWalkResult, GraphWriteRequest, GraphWriteResult, NodeListRequest,
    NodeListResult, NodeReadRequest, NodeReadResult, NodeRef, TypeDefineRequest, TypeDefineResult,
    TypeListRequest, TypeListResult, Violation,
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

fn person() -> Value {
    json!({
        "kind": "node",
        "name": "person",
        "fields": [
            {"name": "display", "value": "text", "required": true},
            {"name": "joined", "value": "time"}
        ],
        "count": 2,
        "builtin": false
    })
}

fn owns() -> Value {
    json!({
        "kind": "edge",
        "name": "owns",
        "fields": [],
        "from": ["person"],
        "to": ["component", "text"],
        "count": 0,
        "builtin": false
    })
}

#[test]
fn type_declarations_round_trip() {
    round_trips::<TypeDefineRequest>(&[
        json!({"kind": "node", "name": "person"}),
        json!({
            "kind": "node",
            "name": "person",
            "fields": [
                {"name": "display", "value": "text", "required": true},
                {"name": "age", "value": "integer"},
                {"name": "score", "value": "number", "required": false},
                {"name": "active", "value": "boolean"},
                {"name": "joined", "value": "time"}
            ],
            "operation_id": "op-1"
        }),
        json!({"kind": "edge", "name": "owns", "from": ["person"], "to": ["component", "text"]}),
    ]);
    round_trips::<TypeDefineResult>(&[
        json!({
            "outcome": "applied",
            "receipt": {"position": 4, "schema_version": 2, "type": person(), "warnings": []}
        }),
        json!({
            "outcome": "replayed",
            "receipt": {
                "position": 4,
                "operation_id": "op-1",
                "schema_version": 2,
                "type": owns(),
                "warnings": [{"code": "state_behind", "message": "not folded yet"}]
            }
        }),
        json!({"outcome": "unchanged", "schema_version": 2, "type": person(), "position": 9}),
        json!({
            "outcome": "rejected",
            "violations": [{
                "code": "evolution_not_relaxing",
                "message": "`display` is optional and cannot become required",
                "details": {"field": "display"}
            }]
        }),
        json!({"outcome": "conflict", "code": "version_conflict", "message": "another request"}),
        json!({"outcome": "not_servable", "code": "not_writer", "message": "read only here"}),
    ]);
    round_trips::<TypeListRequest>(&[json!({}), json!({"at_least": 7})]);
    round_trips::<TypeListResult>(&[
        json!({
            "outcome": "served",
            "types": [
                {"kind": "node", "name": "text", "fields": [], "count": 12, "builtin": true},
                person(),
                owns()
            ],
            "schema_version": 3,
            "position": 9
        }),
        json!({"outcome": "not_caught_up", "watermark": 4, "requested": 7}),
    ]);
}

/// A field declares one of five value types. Widening the enum, or letting a
/// declaration go without its value type, turns this red.
#[test]
fn a_declared_field_has_one_of_five_value_types() {
    let declare = |field: Value| json!({"kind": "node", "name": "n", "fields": [field]});
    for value in ["text", "integer", "number", "boolean", "time"] {
        assert!(!refused::<TypeDefineRequest>(&declare(
            json!({"name": "f", "value": value})
        )));
    }
    assert!(refused::<TypeDefineRequest>(&declare(
        json!({"name": "f", "value": "blob"})
    )));
    assert!(refused::<TypeDefineRequest>(&declare(json!({"name": "f"}))));
    assert!(refused::<TypeDefineRequest>(
        &json!({"kind": "table", "name": "n"})
    ));
}

#[test]
fn a_graph_write_round_trips_with_every_value_type_and_both_ways_to_name_an_end() {
    let request = json!({
        "nodes": [
            {
                "type": "person",
                "key": "ada",
                "fields": [
                    {"name": "display", "type": "text", "value": "Ada"},
                    {"name": "age", "type": "integer", "value": 36},
                    {"name": "score", "type": "number", "value": 0.5},
                    {"name": "active", "type": "boolean", "value": true},
                    {"name": "joined", "type": "time", "value": "2026-01-02T03:04:05Z"}
                ],
                "derived_from": {
                    "kind": "extraction",
                    "processor": "agent",
                    "sources": [{
                        "item_id": "i1",
                        "version": 2,
                        "range": {"unit": "bytes", "start": 0, "end": 9}
                    }]
                }
            },
            {"type": "component", "key": "billing"}
        ],
        "edges": [
            {
                "type": "owns",
                "from": {"type": "person", "key": "ada"},
                "to": {"id": "i7"},
                "fields": [{"name": "since", "type": "time", "value": "2026-01-02T03:04:05Z"}]
            }
        ],
        "operation_id": "op-2"
    });
    round_trips::<GraphWriteRequest>(&[
        request,
        json!({}),
        json!({"nodes": [{"type": "t", "key": "k"}]}),
    ]);
    let written = json!({
        "position": 5,
        "nodes": [{"item_id": "n1", "version": 1}, {"item_id": "n2", "version": 3}],
        "edges": [{"item_id": "e1", "version": 1}],
        "warnings": []
    });
    round_trips::<GraphWriteResult>(&[
        json!({"outcome": "applied", "receipt": written}),
        json!({
            "outcome": "replayed",
            "receipt": {"position": 5, "operation_id": "op-2", "nodes": [], "edges": [], "warnings": []}
        }),
        json!({
            "outcome": "unchanged",
            "nodes": [{"item_id": "n1", "version": 1}],
            "edges": [],
            "position": 6
        }),
        json!({
            "outcome": "rejected",
            "violations": [
                {
                    "code": "type_not_found",
                    "message": "no node type `persn`",
                    "element": {"list": "nodes", "index": 0},
                    "details": {"declared": "component, person"}
                },
                {
                    "code": "endpoint_not_found",
                    "message": "the `to` end names no current item",
                    "element": {"list": "edges", "index": 2},
                    "details": {"end": "to"}
                }
            ]
        }),
        json!({"outcome": "conflict", "code": "version_conflict", "message": "another request"}),
        json!({"outcome": "not_servable", "code": "writer_busy", "message": "try again"}),
    ]);
}

/// A field value must be of the type it names; an end is an identifier or a
/// type with a key, never a mixture. Loosening either shape turns this red.
#[test]
fn a_value_matches_its_named_type_and_an_end_is_one_of_two_shapes() {
    for field in [
        json!({"name": "f", "type": "text", "value": 1}),
        json!({"name": "f", "type": "integer", "value": "1"}),
        json!({"name": "f", "type": "integer", "value": 1.5}),
        json!({"name": "f", "type": "boolean", "value": "true"}),
        json!({"name": "f", "type": "blob", "value": "x"}),
        json!({"name": "f", "value": "x"}),
        json!({"type": "text", "value": "x"}),
    ] {
        assert!(refused::<Field>(&field), "{field} must be refused");
    }
    round_trips::<NodeRef>(&[json!({"id": "i1"}), json!({"type": "person", "key": "ada"})]);
    for end in [
        json!({}),
        json!({"type": "person"}),
        json!({"key": "ada"}),
        json!({"id": "i1", "type": "person", "key": "ada"}),
        json!("i1"),
    ] {
        assert!(refused::<NodeRef>(&end), "{end} must be refused");
    }
}

#[test]
fn structural_reads_round_trip() {
    round_trips::<NodeReadRequest>(&[
        json!({"node": {"id": "n1"}}),
        json!({"node": {"id": "n1"}, "version": 2, "at_least": 5}),
        json!({"node": {"type": "person", "key": "ada"}}),
    ]);
    round_trips::<NodeReadResult>(&[
        json!({
            "outcome": "served",
            "item": {
                "item_id": "n1",
                "kind": "node",
                "type": "person",
                "key": "ada",
                "version": 2,
                "schema_version": 3,
                "fields": [{"name": "display", "type": "text", "value": "Ada"}]
            },
            "latest_version": 3,
            "deleted": false,
            "sources_total": 0,
            "sources": [],
            "position": 9
        }),
        json!({
            "outcome": "served",
            "item": {
                "item_id": "e1",
                "kind": "edge",
                "type": "owns",
                "from": "n1",
                "to": "i7",
                "version": 1,
                "schema_version": 3,
                "fields": []
            },
            "sources_total": 0,
            "sources": [],
            "position": 9
        }),
        json!({"outcome": "not_found", "node": {"type": "person", "key": "nobody"}}),
        json!({"outcome": "not_caught_up", "watermark": 4, "requested": 7}),
        json!({"outcome": "deleted", "item_id": "n1", "kind": "node", "version": 3, "position": 9}),
        json!({"outcome": "deleted", "item_id": "e1", "kind": "edge", "version": 2, "position": 9}),
    ]);
    // A tombstone says what it was and which version the deletion left.
    for missing in ["item_id", "kind", "version", "position"] {
        let mut broken = json!({"outcome": "deleted", "item_id": "n1", "kind": "node", "version": 3, "position": 9});
        broken.as_object_mut().unwrap().remove(missing);
        assert!(
            refused::<NodeReadResult>(&broken),
            "a deleted answer without {missing} must be refused"
        );
    }
    round_trips::<NodeListRequest>(&[
        json!({"type": "person"}),
        json!({"type": "person", "key_prefix": "a", "limit": 2, "cursor": "ada", "at_least": 3}),
    ]);
    round_trips::<NodeListResult>(&[
        json!({
            "outcome": "served",
            "nodes": [{"item_id": "n1", "key": "ada", "version": 2}],
            "total": 5,
            "partial": true,
            "next": "ada",
            "position": 9
        }),
        json!({"outcome": "not_caught_up", "watermark": 4, "requested": 7}),
    ]);
    round_trips::<GraphWalkRequest>(&[
        json!({"from": {"id": "n1"}}),
        json!({
            "from": {"type": "person", "key": "ada"},
            "edge_types": ["owns"],
            "direction": "both",
            "depth": 2,
            "limit": 10,
            "at_least": 3
        }),
    ]);
    round_trips::<GraphWalkResult>(&[
        json!({
            "outcome": "served",
            "start": "n1",
            "edges": [{"item_id": "e1", "type": "owns", "from": "n1", "to": "i7", "depth": 1}],
            "items": [
                {"item_id": "i7", "type": "text", "path": "notes/billing.md", "version": 4, "depth": 1},
                {"item_id": "n2", "type": "component", "key": "billing", "version": 1, "depth": 2}
            ],
            "partial": true,
            "stopped_at": 2,
            "position": 9
        }),
        json!({"outcome": "not_found", "from": {"id": "gone"}}),
        json!({"outcome": "not_caught_up", "watermark": 4, "requested": 7}),
    ]);
    // A walk direction outside the three, and a list without its total.
    assert!(refused::<GraphWalkRequest>(
        &json!({"from": {"id": "n1"}, "direction": "up"})
    ));
    assert!(refused::<NodeListResult>(&json!({
        "outcome": "served", "nodes": [], "partial": false, "position": 1
    })));
}

/// A violation of one element of a batch says which element. The text
/// and media tools never set it, so their violations serialize as before.
#[test]
fn a_violation_may_name_the_element_it_is_about() {
    round_trips::<Violation>(&[
        json!({"code": "version_conflict", "message": "stale base", "path": "notes/a.md"}),
        json!({
            "code": "has_edges",
            "message": "2 edges still end at this item",
            "details": {"edges": "2"}
        }),
        json!({
            "code": "field_missing",
            "message": "`display` is required",
            "element": {"list": "nodes", "index": 3}
        }),
    ]);
    assert!(refused::<Violation>(&json!({
        "code": "field_missing", "message": "m", "element": {"list": "types", "index": 0}
    })));
}
