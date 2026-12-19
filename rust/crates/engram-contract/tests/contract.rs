//! Contract tests for the generated wire types and the inlined tool schemas.
//!
//! Each test names the check whose removal turns it red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use engram_contract::{
    ChangesRequest, DescribeRequest, DescribeResult, ErrorCode, ItemDeleteRequest,
    ItemHistoryRequest, ItemHistoryResult, ItemLineageRequest, ItemListRequest, ItemListResult,
    ItemLocateRequest, ItemMoveRequest, MediaPutRequest, MediaRangeRequest, MediaRangeResult,
    MediaStatRequest, MediaStatResult, SearchRequest, SearchResult, SubmitResult, TOOL_SCHEMAS,
    TextAppendRequest, TextEditRequest, TextPutRequest, TextReadRequest, TextReadResult,
};
use serde_json::{Value, json};

const ERROR_CODES: [&str; 52] = [
    "invalid_request",
    "no_grant",
    "not_found",
    "wrong_kind",
    "path_occupied",
    "version_conflict",
    "body_too_large",
    "media_too_large",
    "range_invalid",
    "range_too_large",
    "limit_too_large",
    "query_too_large",
    "degraded",
    "content_missing",
    "content_corrupt",
    "not_caught_up",
    "unsupported",
    "extraction_undeclared",
    "maintenance",
    "internal",
    "source_not_found",
    "too_many_sources",
    "not_writer",
    "writer_busy",
    "upload_not_found",
    "upload_incomplete",
    "type_not_found",
    "type_conflict",
    "evolution_not_relaxing",
    "field_undeclared",
    "field_type",
    "field_missing",
    "endpoint_not_found",
    "endpoint_type",
    "has_edges",
    "edit_conflict",
    "base_too_old",
    "text_not_found",
    "text_ambiguous",
    "domain_not_found",
    "stale",
    "changeset_closed",
    "constraint_violated",
    "immutable_value",
    "policy_conflict",
    "lineage_needs_history",
    "as_of_exceeds_retention",
    "erasure_unsupported",
    "erased",
    "history_expired",
    "under_legal_hold",
    "erasure_not_declared",
];

const COMMON_SCHEMA: &str = include_str!("../../../../contracts/engram/v1/common.schema.json");

const DIGEST: &str = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

#[test]
fn submit_result_round_trips_its_variants() {
    let cases = [
        json!({
            "outcome": "applied",
            "receipt": {"position": 3, "item_id": "i1", "version": 1, "warnings": []}
        }),
        json!({
            "outcome": "replayed",
            "receipt": {"position": 3, "operation_id": "op-1", "item_id": "i1", "version": 1, "warnings": [{"code": "snapshot_stale", "message": "state not saved"}]}
        }),
        json!({"outcome": "unchanged", "item_id": "i1", "version": 2, "position": 7}),
        json!({
            "outcome": "rejected",
            "violations": [{"code": "version_conflict", "message": "stale base", "path": "notes/a.md"}]
        }),
        json!({
            "outcome": "conflict",
            "code": "version_conflict",
            "message": "operation id already names another request",
            "details": {"position": "3"}
        }),
        json!({
            "outcome": "not_servable",
            "code": "maintenance",
            "message": "log needs repair"
        }),
    ];
    for case in cases {
        let parsed: SubmitResult = serde_json::from_value(case.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), case);
    }
    // "Already in the target state" names the item and where the log stood;
    // dropping any of the three from the schema's required list turns this red.
    for missing in ["item_id", "version", "position"] {
        let mut broken =
            json!({"outcome": "unchanged", "item_id": "i1", "version": 2, "position": 7});
        broken.as_object_mut().unwrap().remove(missing);
        assert!(
            serde_json::from_value::<SubmitResult>(broken).is_err(),
            "unchanged without {missing} must be refused"
        );
    }
}

#[test]
fn text_read_result_has_five_named_outcomes() {
    let cases = [
        json!({"outcome": "served", "item": {"item_id": "i1", "path": "a", "version": 2, "body": "hi"}, "range": {"start": 0, "end": 1}, "size": 2, "origin": "original", "sources_total": 0, "position": 5}),
        json!({"outcome": "served", "item": {"item_id": "i1", "path": "a", "version": 2, "body": "hi"}, "origin": "original", "sources_total": 0, "position": 5}),
        json!({"outcome": "not_caught_up", "watermark": 4, "requested": 5}),
        json!({"outcome": "not_found", "path": "a"}),
        json!({"outcome": "wrong_kind", "actual": "media"}),
        // Addressed by item id: the reply says how far the item has moved on.
        json!({"outcome": "served", "item": {"item_id": "i1", "path": "old/a", "version": 1, "body": "hi"}, "latest_version": 3, "deleted": true, "origin": "derived", "sources_total": 2, "position": 5}),
        json!({"outcome": "not_found", "item_id": "i1", "version": 9}),
        json!({"outcome": "deleted", "item_id": "i1", "version": 3, "path": "a", "position": 5}),
    ];
    for case in cases {
        let parsed: TextReadResult = serde_json::from_value(case.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), case);
    }
    // A fifth outcome is not a member of the closed set.
    assert!(serde_json::from_value::<TextReadResult>(json!({"outcome": "empty"})).is_err());
}

#[test]
fn unknown_fields_and_zero_versions_are_refused() {
    // Removing `additionalProperties: false` or `minimum: 1` in the schema
    // turns this red.
    let extra = json!({
        "outcome": "served",
        "item": {"item_id": "i1", "path": "a", "version": 1, "body": "hi", "extra": true},
        "origin": "original",
        "sources_total": 0,
        "position": 1
    });
    assert!(serde_json::from_value::<TextReadResult>(extra).is_err());

    let zero = json!({
        "outcome": "applied",
        "receipt": {"position": 1, "item_id": "i1", "version": 0, "warnings": []}
    });
    assert!(serde_json::from_value::<SubmitResult>(zero).is_err());
}

#[test]
fn error_codes_are_exactly_the_catalog() {
    for code in ERROR_CODES {
        let parsed: ErrorCode = serde_json::from_value(json!(code)).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), json!(code));
    }
    for unknown in ["nope", "NotFound", ""] {
        assert!(serde_json::from_value::<ErrorCode>(json!(unknown)).is_err());
    }
    let common: Value = serde_json::from_str(COMMON_SCHEMA).unwrap();
    assert_eq!(
        common["$defs"]["ErrorCode"]["enum"],
        json!(ERROR_CODES.as_slice()),
        "the catalog in the contract and the one this test names differ"
    );
}

#[test]
fn list_result_cannot_drop_total_or_partial() {
    let base = json!({
        "outcome": "served",
        "items": [],
        "total": 0,
        "partial": false,
        "position": 1
    });
    assert!(serde_json::from_value::<ItemListResult>(base.clone()).is_ok());

    for missing in ["total", "partial", "position"] {
        let mut broken = base.clone();
        broken.as_object_mut().unwrap().remove(missing);
        assert!(
            serde_json::from_value::<ItemListResult>(broken).is_err(),
            "dropping {missing} must be refused"
        );
    }
}

fn tool_entries() -> Vec<(String, Value)> {
    let document: Value = serde_json::from_str(TOOL_SCHEMAS).unwrap();
    document["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| {
            (
                tool["name"].as_str().unwrap().to_owned(),
                tool["input_schema"].clone(),
            )
        })
        .collect()
}

#[test]
fn every_tool_carries_a_fully_inlined_schema() {
    let tools = tool_entries();
    let names: Vec<&str> = tools.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        names,
        [
            "text_write",
            "text_append",
            "text_read",
            "item_list",
            "media_write",
            "media_stat",
            "media_read",
            "search",
            "item_move",
            "item_delete",
            "item_erase",
            "item_history",
            "item_lineage",
            "type_define",
            "type_list",
            "graph_write",
            "node_read",
            "node_list",
            "graph_walk",
            "text_edit",
            "changes",
            "item_locate",
            "describe",
            "access_grant",
            "access_list",
            "domain_create",
            "model_read",
            "model_change"
        ]
    );
    for (name, schema) in &tools {
        assert_eq!(schema["type"], "object", "{name} must be an object schema");
        assert_eq!(
            schema["additionalProperties"], false,
            "{name} must refuse unknown fields"
        );
        assert!(
            !contains_ref(schema),
            "{name} must have every $ref inlined; a raw $ref would break MCP clients"
        );
    }
}

fn contains_ref(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.contains_key("$ref") || map.values().any(contains_ref),
        Value::Array(items) => items.iter().any(contains_ref),
        _ => false,
    }
}

/// The schema's required list is enough to build the matching request type.
///
/// Removing a required field from either side, or changing a bound the type
/// validates, turns this red.
#[test]
fn tool_schemas_agree_with_their_request_types() {
    let samples = [
        ("text_write", json!({"path": "a", "body": ""})),
        ("text_append", json!({"path": "a", "addition": ""})),
        ("text_read", json!({"path": "a"})),
        ("item_list", json!({})),
        (
            "media_write",
            json!({"path": "a", "media_type": "image/png", "size": 0, "digest": DIGEST}),
        ),
        ("media_stat", json!({"path": "a"})),
        ("media_read", json!({"path": "a", "start": 0, "end": 0})),
        ("search", json!({"query": "memory"})),
        ("item_move", json!({"from": "a", "to": "b"})),
        ("item_delete", json!({"path": "a"})),
        (
            "item_history",
            json!({"item_id": "i1", "cursor": 3, "limit": 2}),
        ),
        (
            "item_lineage",
            json!({"item_id": "i1", "version": 2, "direction": "derived"}),
        ),
        ("describe", json!({})),
        (
            "access_grant",
            json!({"action": "grant", "scope": {"kind": "tenant"}}),
        ),
        ("access_list", json!({})),
        ("domain_create", json!({"name": "research"})),
        (
            "model_read",
            json!({"domain": "research", "changeset": "c1"}),
        ),
        (
            "model_change",
            json!({
                "domain": "research",
                "types": [{"kind": "node", "name": "task", "fields": [{"name": "title", "value": "text"}]}],
                "constraints": [{"kind": "guard", "name": "titled", "on_type": "task", "program": "has(self.title)", "severity": "warning"}],
                "apply": "if_relaxing",
                "lifetime_seconds": 60
            }),
        ),
        (
            "text_edit",
            json!({"item_id": "i1", "based_on": 1, "edits": [{"before": 0, "new_text": "x"}]}),
        ),
        ("changes", json!({})),
        (
            "item_locate",
            json!({"item_id": "i1", "version": 1, "range": {"start": 0, "end": 0}}),
        ),
    ];
    for (name, sample) in samples {
        let (_, schema) = tool_entries()
            .into_iter()
            .find(|(candidate, _)| candidate == name)
            .unwrap_or_else(|| panic!("{name} is missing"));
        let required: Vec<&str> = schema["required"]
            .as_array()
            .map_or_default(|items| items.iter().map(|item| item.as_str().unwrap()).collect());
        for field in &required {
            assert!(
                sample.get(*field).is_some(),
                "{name}: the sample must fill required field {field}"
            );
        }
        parses_as_its_request(name, sample);
    }
}

/// A tool's sample reads as the request type the face parses it into.
fn parses_as_its_request(name: &str, sample: Value) {
    match name {
        "text_write" => {
            serde_json::from_value::<TextPutRequest>(sample).unwrap();
        }
        "text_append" => {
            serde_json::from_value::<TextAppendRequest>(sample).unwrap();
        }
        "text_read" => {
            serde_json::from_value::<TextReadRequest>(sample).unwrap();
        }
        "item_list" => {
            serde_json::from_value::<ItemListRequest>(sample).unwrap();
        }
        "media_write" => {
            serde_json::from_value::<MediaPutRequest>(sample).unwrap();
        }
        "media_stat" => {
            serde_json::from_value::<MediaStatRequest>(sample).unwrap();
        }
        "media_read" => {
            serde_json::from_value::<MediaRangeRequest>(sample).unwrap();
        }
        "search" => {
            serde_json::from_value::<SearchRequest>(sample).unwrap();
        }
        "item_move" => {
            serde_json::from_value::<ItemMoveRequest>(sample).unwrap();
        }
        "item_delete" => {
            serde_json::from_value::<ItemDeleteRequest>(sample).unwrap();
        }
        "item_history" => {
            serde_json::from_value::<ItemHistoryRequest>(sample).unwrap();
        }
        "item_lineage" => {
            serde_json::from_value::<ItemLineageRequest>(sample).unwrap();
        }
        "describe" => {
            serde_json::from_value::<DescribeRequest>(sample).unwrap();
        }
        "text_edit" => {
            serde_json::from_value::<TextEditRequest>(sample).unwrap();
        }
        "changes" => {
            serde_json::from_value::<ChangesRequest>(sample).unwrap();
        }
        "item_locate" => {
            serde_json::from_value::<ItemLocateRequest>(sample).unwrap();
        }
        "access_grant" => {
            serde_json::from_value::<engram_contract::AccessGrantRequest>(sample).unwrap();
        }
        "access_list" => {
            serde_json::from_value::<engram_contract::AccessListRequest>(sample).unwrap();
        }
        "domain_create" => {
            serde_json::from_value::<engram_contract::DomainCreateRequest>(sample).unwrap();
        }
        "model_read" => {
            serde_json::from_value::<engram_contract::ModelReadRequest>(sample).unwrap();
        }
        "model_change" => {
            serde_json::from_value::<engram_contract::ModelChangeRequest>(sample).unwrap();
        }
        other => panic!("unexpected tool {other}"),
    }
}

/// A served page carries the address of every hit and the coverage it
/// reflects; dropping any of them turns this red.
#[test]
fn search_results_round_trip_and_keep_the_address() {
    let served = json!({
        "outcome": "served",
        "mode": "keyword",
        "hits": [{
            "item_id": "i1",
            "path": "notes/a.md",
            "version": 3,
            "range": {"start": 10, "end": 42},
            "snippet": {"text": "hello", "range": {"start": 10, "end": 15}},
            "match_ranges": [{"start": 10, "end": 15}],
            "score": 1.5
        }],
        "total": 1,
        "partial": false,
        "position": 7,
        "coverage": {"head": 7, "readiness": "ready"}
    });
    let parsed: SearchResult = serde_json::from_value(served.clone()).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), served);

    let behind = json!({"outcome": "not_caught_up", "watermark": 6, "requested": 7});
    let parsed: SearchResult = serde_json::from_value(behind.clone()).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), behind);

    let mut missing_range = served.clone();
    missing_range["hits"][0]
        .as_object_mut()
        .unwrap()
        .remove("range");
    assert!(serde_json::from_value::<SearchResult>(missing_range).is_err());

    let mut bad_readiness = served;
    bad_readiness["coverage"]["readiness"] = json!("unsupported");
    assert!(serde_json::from_value::<SearchResult>(bad_readiness).is_err());
}

/// The three reads take an address: a path, or an item id with an optional
/// version. The wire types accept either spelling and still refuse unknown
/// fields; restoring `required: ["path"]` or dropping
/// `additionalProperties: false` turns this red.
#[test]
fn reads_accept_an_item_address_and_refuse_unknown_fields() {
    let by_id = json!({"item_id": "i1", "version": 2});
    serde_json::from_value::<TextReadRequest>(by_id.clone()).unwrap();
    serde_json::from_value::<MediaStatRequest>(by_id).unwrap();
    serde_json::from_value::<MediaRangeRequest>(
        json!({"item_id": "i1", "version": 2, "start": 0, "end": 3}),
    )
    .unwrap();
    serde_json::from_value::<TextReadRequest>(json!({"path": "a"})).unwrap();

    assert!(
        serde_json::from_value::<TextReadRequest>(json!({"item_id": "i1", "extra": 1})).is_err()
    );
    assert!(
        serde_json::from_value::<MediaStatRequest>(json!({"item_id": "i1", "extra": 1})).is_err()
    );
    assert!(
        serde_json::from_value::<ItemHistoryRequest>(json!({"item_id": "i1", "extra": 1})).is_err()
    );
    assert!(
        serde_json::from_value::<ItemMoveRequest>(json!({"from": "a", "to": "b", "extra": 1}))
            .is_err()
    );
    assert!(serde_json::from_value::<ItemDeleteRequest>(json!({"path": "a", "extra": 1})).is_err());
    // A version is at least 1 wherever it appears.
    assert!(
        serde_json::from_value::<TextReadRequest>(json!({"item_id": "i1", "version": 0})).is_err()
    );
}

/// Media reads by address answer with the same closed set as text reads.
#[test]
fn media_results_round_trip_the_address_outcomes() {
    let stat_cases = [
        json!({"outcome": "served", "item": {"item_id": "i1", "path": "a", "version": 1, "media_type": "image/png", "size": 4, "digest": DIGEST}, "latest_version": 2, "deleted": false, "position": 5}),
        json!({"outcome": "not_found", "item_id": "i1"}),
        json!({"outcome": "deleted", "item_id": "i1", "version": 2, "path": "a", "position": 5}),
    ];
    for case in stat_cases {
        let parsed: MediaStatResult = serde_json::from_value(case.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), case);
    }
    let range_cases = [
        json!({"outcome": "served", "url": "http://127.0.0.1:1/content/x", "start": 0, "end": 3, "size": 4, "digest": DIGEST, "media_type": "image/png", "latest_version": 2, "deleted": true, "position": 5}),
        json!({"outcome": "not_found", "item_id": "i1", "version": 7}),
        json!({"outcome": "deleted", "item_id": "i1", "version": 2, "path": "a", "position": 5}),
    ];
    for case in range_cases {
        let parsed: MediaRangeResult = serde_json::from_value(case.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), case);
    }
}

/// A history page is bounded like every other list and every entry carries
/// the whole provenance row; dropping any required field turns this red.
#[test]
fn history_round_trips_and_cannot_drop_its_bounds() {
    let entry = json!({
        "version": 2,
        "position": 9,
        "change": "moved",
        "path": "notes/b.md",
        "initiated_by": "agent-a",
        "intent": "tool:item_move",
        "occurred_at": "unix:1"
    });
    let served = json!({
        "outcome": "served",
        "item_id": "i1",
        "kind": "text",
        "entries": [entry],
        "total": 2,
        "partial": true,
        "next": 2,
        "latest_version": 2,
        "deleted": false,
        "position": 9
    });
    let parsed: ItemHistoryResult = serde_json::from_value(served.clone()).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), served);
    for other in [
        json!({"outcome": "not_caught_up", "watermark": 4, "requested": 5}),
        json!({"outcome": "not_found", "item_id": "i1"}),
        json!({"outcome": "not_found", "path": "a"}),
    ] {
        let parsed: ItemHistoryResult = serde_json::from_value(other.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), other);
    }

    for missing in ["total", "partial", "latest_version", "deleted", "position"] {
        let mut broken = served.clone();
        broken.as_object_mut().unwrap().remove(missing);
        assert!(
            serde_json::from_value::<ItemHistoryResult>(broken).is_err(),
            "dropping {missing} must be refused"
        );
    }
    for missing in [
        "position",
        "change",
        "initiated_by",
        "intent",
        "occurred_at",
    ] {
        let mut broken = served.clone();
        broken["entries"][0]
            .as_object_mut()
            .unwrap()
            .remove(missing);
        assert!(
            serde_json::from_value::<ItemHistoryResult>(broken).is_err(),
            "an entry without {missing} must be refused"
        );
    }

    // A node or an edge has no path: its entries leave the field out, and
    // the result says which kind of item the versions belong to.
    for kind in ["node", "edge"] {
        let mut structure = served.clone();
        structure["kind"] = json!(kind);
        structure["entries"][0]["change"] = json!("written");
        structure["entries"][0]
            .as_object_mut()
            .unwrap()
            .remove("path");
        let parsed: ItemHistoryResult = serde_json::from_value(structure.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), structure);
    }
    let mut unknown_kind = served.clone();
    unknown_kind["kind"] = json!("folder");
    assert!(serde_json::from_value::<ItemHistoryResult>(unknown_kind).is_err());
    let mut unknown_change = served;
    unknown_change["entries"][0]["change"] = json!("appended");
    assert!(serde_json::from_value::<ItemHistoryResult>(unknown_change).is_err());
}

/// A served description keeps every part, and an access path's optional
/// fields appear only when set; an unknown status or path name is refused.
#[test]
fn describe_results_round_trip() {
    let served = json!({
        "outcome": "served",
        "service": {"name": "engram", "version": "0.1.0", "contract": "engram/v1"},
        "caller": {"tenant": "t1", "subject": "agent", "verbs": ["read"]},
        "position": 4,
        "tools": [{"name": "describe", "summary": "Start here."}],
        "tools_note": "Every tool listed here is served now.",
        "limits": {
            "text_body_bytes": 1, "media_bytes": 2, "range_bytes": 3,
            "sources_per_item": 4, "list_limit": 5, "search_limit": 6,
            "group_batches": 7, "media_put_bytes": 8, "part_bytes": 9,
            "upload_seconds": 10, "graph_elements": 11, "node_key_bytes": 12,
            "type_fields": 13, "walk_depth": 14, "walk_edges": 15,
            "version_records": 16, "edit_window": 17, "edits_per_call": 18,
            "changes_limit": 19, "changes_wait_ms": 20, "locate_versions": 21
        },
        "access_paths": [
            {"name": "by_path", "status": "ready", "provider": "main"},
            {
                "name": "keyword_search", "status": "stale", "provider": "words",
                "watermark": 2, "head": 4
            },
            {"name": "semantic_search", "status": "unsupported", "note": "none installed"}
        ],
        "composition": {
            "log": {"name": "main", "kind": "sqlite"},
            "state": {"name": "main", "kind": "sqlite"},
            "content": {"name": "files", "kind": "file"},
            "sidebands": [{"name": "words", "kind": "tantivy"}],
            "keys": {"name": "main", "kind": "sqlite"}
        },
        "writer": true,
        "erasure": {
            "last": 4,
            "copies": [
                {"role": "state", "name": "main", "watermark": 4, "done": true},
                {"role": "sideband", "name": "words", "watermark": 2, "done": false},
                {"role": "content", "name": "files", "watermark": 4, "done": true}
            ]
        },
        "keys": {
            "master": "mk-a", "rotated_unix": 1_700_000_000_u64, "period_days": 30,
            "rotation_due": false, "not_permanent_erasures": 1
        },
        "earliest": 3
    });
    let parsed: DescribeResult = serde_json::from_value(served.clone()).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), served);

    let behind = json!({"outcome": "not_caught_up", "watermark": 3, "requested": 9});
    let parsed: DescribeResult = serde_json::from_value(behind.clone()).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), behind);

    // A deployment without a content role says so by leaving it out.
    let mut without_content = served.clone();
    without_content["composition"]
        .as_object_mut()
        .unwrap()
        .remove("content");
    let parsed: DescribeResult = serde_json::from_value(without_content.clone()).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), without_content);

    // The thirteen names an access path may have, and no other.
    for name in [
        "by_path",
        "by_version",
        "history",
        "by_prefix",
        "literal_search",
        "keyword_search",
        "semantic_search",
        "lineage",
        "media_range",
        "by_key",
        "by_type",
        "adjacency",
        "types",
    ] {
        let mut named = served.clone();
        named["access_paths"][0]["name"] = json!(name);
        let parsed: DescribeResult = serde_json::from_value(named.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), named, "{name}");
    }
    let mut unnamed = served.clone();
    unnamed["access_paths"][0]["name"] = json!("by_guess");
    assert!(serde_json::from_value::<DescribeResult>(unnamed).is_err());

    let mut unknown = served;
    unknown["access_paths"][0]["status"] = json!("half");
    assert!(serde_json::from_value::<DescribeResult>(unknown).is_err());
}

/// A versioned write may name the item its writer read at the path. The
/// member is optional on all three, and a deletion may carry a path and an
/// item together: the item at the path, if it is that one.
#[test]
fn a_versioned_write_may_name_its_item() {
    let write = json!({"path": "a", "body": "", "based_on": 2, "item_id": "i1"});
    let parsed: TextPutRequest = serde_json::from_value(write.clone()).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), write);
    let moved = json!({"from": "a", "to": "b", "based_on": 2, "item_id": "i1"});
    let parsed: ItemMoveRequest = serde_json::from_value(moved.clone()).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), moved);
    let deleted = json!({"path": "a", "based_on": 2, "item_id": "i1"});
    let parsed: ItemDeleteRequest = serde_json::from_value(deleted.clone()).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), deleted);
    for (tool, member) in [("text_write", "item_id"), ("item_move", "item_id")] {
        let (_, schema) = tool_entries()
            .into_iter()
            .find(|(candidate, _)| candidate == tool)
            .unwrap();
        assert!(
            schema["properties"].get(member).is_some(),
            "{tool} does not take {member}"
        );
        let required = schema["required"].as_array().unwrap();
        assert!(
            !required.iter().any(|field| field == member),
            "{tool} must not require {member}"
        );
    }
}
