//! Reads of structure: one node or edge, the nodes of a type, and a walk
//! along edges.
//!
//! Property guarded: each read answers every case of its totalization table
//! with one answer, and each is bounded. A list read pages through the
//! nodes of a type without a repeat or a gap; a walk stops at its depth, at
//! its edge bound, and at an item it has already reached. Letting a walk
//! reach an item twice turns the ring cases red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

mod common;

use common::mem::everything;

use common::graph::{
    accepted, declaration, display, drawn_from, drop_item, edge, keyed, node, seeded, settle,
    text_id,
};
use common::mem::{Rig, item_id, version, wait};
use engram_contract::{
    CitationState, ErrorCode, GraphItemKind, GraphWalkResult, ItemId, ItemRef, KeyRef, NodeKey,
    NodeListResult, NodeReadResult, NodeRef, Position, SubmitResult, TypeName, WalkDirection,
    WalkedEdge, WalkedItem,
};
use engram_data::Answer;
use engram_data::graph::{SOURCES_PER_NODE, list_nodes, read_node};
use engram_data::read::ReadError;
use engram_data::walk::{Walk, walk};
use engram_kernel::Ref;
use serde_json::{Value, json};

fn by_key(node_type: &str, key: &str) -> NodeRef {
    NodeRef::KeyRef(KeyRef {
        type_: TypeName::try_from(node_type).unwrap(),
        key: NodeKey::try_from(key).unwrap(),
    })
}

fn by_id(item: &str) -> NodeRef {
    NodeRef::ItemRef(ItemRef { id: item_id(item) })
}

fn read(rig: &Rig, node: &NodeRef, at: Option<u64>) -> Result<NodeReadResult, ReadError> {
    let reader = rig.reader();
    let at = at.map(version);
    wait(read_node(&reader.source(), node, at.as_ref(), None))
}

/// The served item of a read, as JSON, with where the item stands now.
fn served(rig: &Rig, node: &NodeRef, at: Option<u64>) -> (Value, Option<u64>, Option<bool>) {
    match read(rig, node, at).unwrap() {
        NodeReadResult::Served {
            item,
            latest_version,
            deleted,
            ..
        } => (
            serde_json::to_value(&item).unwrap(),
            latest_version.map(|latest| latest.get()),
            deleted,
        ),
        other => panic!("{other:?}"),
    }
}

fn list(
    rig: &Rig,
    node_type: &str,
    prefix: Option<&str>,
    cursor: Option<&str>,
    limit: Option<u64>,
) -> Result<NodeListResult, ReadError> {
    wait(list_nodes(
        rig.view().as_ref(),
        everything(),
        node_type,
        prefix,
        cursor,
        limit,
        None,
    ))
}

/// One page of keys, the total beside it, and the cursor for the next.
fn page(
    rig: &Rig,
    node_type: &str,
    prefix: Option<&str>,
    cursor: Option<&str>,
    limit: Option<u64>,
) -> (Vec<String>, u64, Option<String>) {
    match list(rig, node_type, prefix, cursor, limit).unwrap() {
        NodeListResult::Served {
            nodes,
            total,
            partial,
            next,
            ..
        } => {
            assert_eq!(partial, next.is_some(), "next accompanies partial");
            (
                nodes.iter().map(|node| node.key.to_string()).collect(),
                total,
                next.map(|next| next.to_string()),
            )
        }
        NodeListResult::NotCaughtUp { .. } => panic!("the view is caught up"),
    }
}

struct Asked<'a> {
    from: NodeRef,
    edge_types: &'a [&'a str],
    direction: Option<WalkDirection>,
    depth: Option<u64>,
    limit: Option<u64>,
}

impl Asked<'_> {
    fn from(from: NodeRef) -> Self {
        Self {
            from,
            edge_types: &[],
            direction: None,
            depth: None,
            limit: None,
        }
    }
}

fn walked(rig: &Rig, asked: &Asked<'_>) -> Result<GraphWalkResult, ReadError> {
    let edge_types: Vec<TypeName> = asked
        .edge_types
        .iter()
        .map(|name| TypeName::try_from(*name).unwrap())
        .collect();
    wait(walk(
        rig.view().as_ref(),
        everything(),
        Walk {
            from: &asked.from,
            edge_types: &edge_types,
            direction: asked.direction,
            depth: asked.depth,
            limit: asked.limit,
        },
        None,
    ))
}

/// What a served walk followed and reached: `(edge, step)` and
/// `(item, step)`, in the order given, and the step it stopped in.
type Steps = (Vec<(String, u64)>, Vec<(String, u64)>, Option<u64>);

fn steps(rig: &Rig, asked: &Asked<'_>) -> Steps {
    match walked(rig, asked).unwrap() {
        GraphWalkResult::Served {
            edges,
            items,
            partial,
            stopped_at,
            ..
        } => {
            assert_eq!(partial, stopped_at.is_some(), "a stopped walk says where");
            (
                edges
                    .iter()
                    .map(|edge| (edge.item_id.to_string(), edge.depth.get()))
                    .collect(),
                items
                    .iter()
                    .map(|item| (item.item_id.to_string(), item.depth.get()))
                    .collect(),
                stopped_at.map(std::num::NonZero::get),
            )
        }
        other => panic!("{other:?}"),
    }
}

fn named(pairs: &[(&str, u64)]) -> Vec<(String, u64)> {
    pairs
        .iter()
        .map(|(name, step)| ((*name).to_owned(), *step))
        .collect()
}

fn person(key: &str, minted: &str) -> engram_kernel::Envelope {
    node("person", key, display(key), minted)
}

fn knows(from: &str, to: &str, minted: &str) -> engram_kernel::Envelope {
    edge("knows", keyed("person", from), keyed("person", to), minted)
}

/// Ada owns billing, drawn from a note; ada knows bob knows cy knows ada,
/// and cy knows the note. Identifiers are `n-<key>` and `e-<from>-<to>`.
fn ring() -> (Rig, ItemId) {
    let rig = seeded();
    let note = text_id(&rig, "notes/a.md", "Ada owns billing.");
    accepted(
        &rig,
        vec![
            drawn_from(person("ada", "n-ada"), &note, 1),
            person("bob", "n-bob"),
            person("cy", "n-cy"),
            node("component", "billing", json!([]), "n-billing"),
            drawn_from(
                edge(
                    "owns",
                    keyed("person", "ada"),
                    keyed("component", "billing"),
                    "e-ada-billing",
                ),
                &note,
                1,
            ),
            knows("ada", "bob", "e-ada-bob"),
            knows("bob", "cy", "e-bob-cy"),
            knows("cy", "ada", "e-cy-ada"),
            edge(
                "knows",
                keyed("person", "cy"),
                Ref::Item(note.clone()),
                "e-cy-note",
            ),
        ],
    );
    (rig, note)
}

fn refusal<T: std::fmt::Debug>(result: Result<T, ReadError>) -> (ErrorCode, String) {
    let error = result.unwrap_err();
    (error.code, error.message)
}

// --- one node or edge ---------------------------------------------------------

#[test]
fn a_node_reads_by_key_and_by_identifier_and_an_edge_by_identifier() {
    let (rig, note) = ring();
    let (ada, latest, deleted) = served(&rig, &by_key("person", "ada"), None);
    assert_eq!(
        ada,
        json!({
            "item_id": "n-ada",
            "kind": "node",
            "type": "person",
            "key": "ada",
            "version": 1,
            "schema_version": 4,
            "fields": [{"name": "display", "type": "text", "value": "ada"}]
        })
    );
    assert_eq!(
        (latest, deleted),
        (None, None),
        "a read by key lands on the current node"
    );
    let (same, latest, deleted) = served(&rig, &by_id("n-ada"), None);
    assert_eq!(same, ada);
    assert_eq!((latest, deleted), (Some(1), Some(false)));

    let (owns, ..) = served(&rig, &by_id("e-ada-billing"), None);
    assert_eq!(
        owns,
        json!({
            "item_id": "e-ada-billing",
            "kind": "edge",
            "type": "owns",
            "from": "n-ada",
            "to": "n-billing",
            "version": 1,
            "schema_version": 4,
            "fields": []
        })
    );

    // What it was drawn from rides along, with its state.
    let NodeReadResult::Served {
        sources_total,
        sources,
        position,
        ..
    } = read(&rig, &by_id("n-ada"), None).unwrap()
    else {
        panic!("the node is served");
    };
    assert_eq!((sources_total, sources.len(), position.0), (1, 1, 6));
    assert_eq!(
        (&sources[0].item_id, sources[0].state),
        (&note, CitationState::Current)
    );
    let NodeReadResult::Served { sources_total, .. } = read(&rig, &by_id("n-bob"), None).unwrap()
    else {
        panic!("the node is served");
    };
    assert_eq!(sources_total, 0);
}

/// Every value type comes back under the name its type declares, as given.
#[test]
fn fields_of_every_type_read_back_under_their_names() {
    let rig = seeded();
    assert!(matches!(
        settle(
            &rig,
            vec![declaration(
                "reading",
                json!({"form": "type", "kind": "node", "fields": [
                    {"name": "label", "value": "text"},
                    {"name": "count", "value": "integer"},
                    {"name": "ratio", "value": "number"},
                    {"name": "valid", "value": "boolean"},
                    {"name": "taken", "value": "time"}
                ]}),
            )]
        ),
        Answer::Applied { .. }
    ));
    // Given out of declaration order; kept and read in it.
    let fields = json!([
        {"name": "taken", "type": "time", "value": "2026-01-02T03:04:05Z"},
        {"name": "valid", "type": "boolean", "value": false},
        {"name": "ratio", "type": "number", "value": 0.25},
        {"name": "count", "type": "integer", "value": -7},
        {"name": "label", "type": "text", "value": "first"}
    ]);
    accepted(&rig, vec![node("reading", "r1", fields, "n-r1")]);
    let (item, ..) = served(&rig, &by_key("reading", "r1"), None);
    assert_eq!(
        item["fields"],
        json!([
            {"name": "label", "type": "text", "value": "first"},
            {"name": "count", "type": "integer", "value": -7},
            {"name": "ratio", "type": "number", "value": 0.25},
            {"name": "valid", "type": "boolean", "value": false},
            {"name": "taken", "type": "time", "value": "2026-01-02T03:04:05Z"}
        ])
    );
}

/// An earlier version reads by identifier, from the log, with where the
/// item stands now beside it.
#[test]
fn an_earlier_version_reads_by_identifier() {
    let (rig, _) = ring();
    accepted(&rig, vec![node("person", "ada", display("Ada L."), "n-x")]);

    let (first, latest, deleted) = served(&rig, &by_id("n-ada"), Some(1));
    assert_eq!(
        (
            first["version"].clone(),
            first["fields"][0]["value"].clone()
        ),
        (json!(1), json!("ada"))
    );
    assert_eq!((latest, deleted), (Some(2), Some(false)));
    let NodeReadResult::Served { sources_total, .. } =
        read(&rig, &by_id("n-ada"), Some(1)).unwrap()
    else {
        panic!("the first version is served");
    };
    assert_eq!(
        sources_total, 1,
        "the first version was drawn from the note"
    );

    let (second, ..) = served(&rig, &by_id("n-ada"), Some(2));
    assert_eq!(second["fields"][0]["value"], json!("Ada L."));
    let NodeReadResult::Served { sources_total, .. } = read(&rig, &by_id("n-ada"), None).unwrap()
    else {
        panic!("the current version is served");
    };
    assert_eq!(sources_total, 0, "the second version cites nothing");

    // A version it never had is not found; a version is not read by key.
    assert!(matches!(
        read(&rig, &by_id("n-ada"), Some(3)).unwrap(),
        NodeReadResult::NotFound { .. }
    ));
    let (code, message) = refusal(read(&rig, &by_key("person", "ada"), Some(1)));
    assert_eq!(code, ErrorCode::InvalidRequest);
    assert!(message.contains("{id}"), "{message}");
}

#[test]
fn a_read_names_what_it_cannot_find() {
    let (rig, note) = ring();
    // A type that is not a declared node type: refused, with the ones that are.
    for missing in ["persn", "owns", "text"] {
        let (code, message) = refusal(read(&rig, &by_key(missing, "ada"), None));
        assert_eq!(code, ErrorCode::TypeNotFound, "{missing}");
        assert!(message.contains("component, person"), "{message}");
    }
    // A declared type with no node at the key, an identifier nobody has,
    // and a text's identifier: nothing current answers as a node.
    for absent in [
        by_key("person", "zed"),
        by_id("n-zed"),
        NodeRef::ItemRef(ItemRef { id: note }),
    ] {
        match read(&rig, &absent, None).unwrap() {
            NodeReadResult::NotFound { node } => {
                assert_eq!(
                    serde_json::to_value(&node).unwrap(),
                    serde_json::to_value(&absent).unwrap()
                );
            }
            other => panic!("{other:?}"),
        }
    }
}

/// A deleted node or edge says so by identifier, with the version the
/// deletion left; its key leads nowhere, and its earlier versions read.
#[test]
fn a_deleted_item_says_it_is_deleted_and_its_past_still_reads() {
    let (rig, _) = ring();
    accepted(&rig, vec![drop_item(&item_id("e-ada-billing"))]);
    accepted(&rig, vec![drop_item(&item_id("n-billing"))]);

    for (item, kind) in [
        ("e-ada-billing", GraphItemKind::Edge),
        ("n-billing", GraphItemKind::Node),
    ] {
        match read(&rig, &by_id(item), None).unwrap() {
            NodeReadResult::Deleted {
                item_id: gone,
                kind: was,
                version: at,
                position,
            } => {
                assert_eq!((gone, was, at.get()), (item_id(item), kind, 2));
                assert_eq!(position.0, 8);
            }
            other => panic!("{other:?}"),
        }
        // Asking for the deletion's own version lands on the tombstone too.
        assert!(matches!(
            read(&rig, &by_id(item), Some(2)).unwrap(),
            NodeReadResult::Deleted { .. }
        ));
        let (past, latest, deleted) = served(&rig, &by_id(item), Some(1));
        assert_eq!(past["version"], json!(1));
        assert_eq!((latest, deleted), (Some(2), Some(true)));
    }
    assert!(matches!(
        read(&rig, &by_key("component", "billing"), None).unwrap(),
        NodeReadResult::NotFound { .. }
    ));
}

/// A node that cites more than a read shows: the count is whole, the list
/// is its first few in the order they were given.
#[test]
fn a_read_shows_the_first_sources_and_counts_them_all() {
    let rig = seeded();
    let notes: Vec<ItemId> = (0..SOURCES_PER_NODE + 2)
        .map(|index| text_id(&rig, &format!("notes/{index}.md"), "x"))
        .collect();
    let mut drawn = node("person", "ada", display("Ada"), "n-ada");
    drawn.payload["derivation"] = json!({
        "kind": "summary",
        "processor": "agent-a",
        "sources": notes
            .iter()
            .map(|note| json!({"item_id": note, "version": 1, "range": null, "at": null}))
            .collect::<Vec<_>>()
    });
    accepted(&rig, vec![drawn]);
    let NodeReadResult::Served {
        sources_total,
        sources,
        ..
    } = read(&rig, &by_key("person", "ada"), None).unwrap()
    else {
        panic!("the node is served");
    };
    assert_eq!(sources_total, 7);
    assert_eq!(
        sources
            .iter()
            .map(|source| source.item_id.clone())
            .collect::<Vec<_>>(),
        notes[..SOURCES_PER_NODE]
    );
}

// --- the nodes of a type --------------------------------------------------------

/// Seven persons and one component: pages of three hold every person once,
/// in key order, and the total is the type's whole count on every page.
#[test]
fn a_listing_pages_through_a_type_without_a_repeat_or_a_gap() {
    let rig = seeded();
    let keys = ["ada", "al", "alba", "bob", "cy", "dee", "eve"];
    // Written out of order: the listing's order is the keys', not time's.
    let mut written: Vec<_> = keys
        .iter()
        .rev()
        .map(|key| person(key, &format!("n-{key}")))
        .collect();
    written.push(node("component", "ada-service", json!([]), "n-c"));
    accepted(&rig, written);

    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    loop {
        let (page, total, next) = page(&rig, "person", None, cursor.as_deref(), Some(3));
        assert_eq!(total, 7, "the total counts the type, not the page");
        assert!(page.len() <= 3);
        seen.extend(page);
        pages += 1;
        assert!(pages <= keys.len(), "the pages do not come to an end");
        match next {
            Some(next) => {
                assert_eq!(Some(&next), seen.last(), "the cursor is the last key given");
                cursor = Some(next);
            }
            None => break,
        }
    }
    assert_eq!((seen.as_slice(), pages), (&keys.map(str::to_owned)[..], 3));

    // A page exactly as long as what is left is the last one.
    let (all, _, next) = page(&rig, "person", None, None, Some(7));
    assert_eq!((all.len(), next), (7, None));
    // Without a limit the page holds fifty; the other type has its own keys.
    assert_eq!(page(&rig, "person", None, None, None).0.len(), 7);
    assert_eq!(
        page(&rig, "component", None, None, None),
        (vec!["ada-service".to_owned()], 1, None)
    );
}

#[test]
fn a_listing_keeps_the_keys_with_a_prefix() {
    let rig = seeded();
    for key in ["ada", "al", "alba", "bob"] {
        accepted(&rig, vec![person(key, &format!("n-{key}"))]);
    }
    assert_eq!(
        page(&rig, "person", Some("al"), None, None),
        (vec!["al".to_owned(), "alba".to_owned()], 4, None)
    );
    assert_eq!(
        page(&rig, "person", Some("a"), None, Some(2)),
        (
            vec!["ada".to_owned(), "al".to_owned()],
            4,
            Some("al".to_owned())
        )
    );
    assert_eq!(
        page(&rig, "person", Some("a"), Some("al"), Some(2)),
        (vec!["alba".to_owned()], 4, None)
    );
    // A cursor before the prefix does not bring earlier keys in.
    assert_eq!(
        page(&rig, "person", Some("b"), Some("ada"), None).0,
        ["bob"]
    );
    assert_eq!(
        page(&rig, "person", Some("z"), None, None),
        (vec![], 4, None)
    );
}

#[test]
fn a_listing_holds_current_nodes_only_and_is_empty_for_a_type_without_any() {
    let rig = seeded();
    assert_eq!(page(&rig, "person", None, None, None), (vec![], 0, None));
    accepted(&rig, vec![person("ada", "n-ada"), person("bob", "n-bob")]);
    accepted(&rig, vec![drop_item(&item_id("n-ada"))]);
    assert_eq!(
        page(&rig, "person", None, None, None),
        (vec!["bob".to_owned()], 1, None)
    );
    // Written again under the freed key, it is listed at its new version.
    accepted(&rig, vec![person("ada", "n-ada2")]);
    let NodeListResult::Served { nodes, .. } = list(&rig, "person", None, None, None).unwrap()
    else {
        panic!("the listing is served");
    };
    assert_eq!(
        nodes
            .iter()
            .map(|node| (node.key.as_str(), node.item_id.as_str(), node.version.get()))
            .collect::<Vec<_>>(),
        [("ada", "n-ada2", 1), ("bob", "n-bob", 1)]
    );
}

#[test]
fn a_listing_refuses_what_is_no_node_type_and_a_limit_out_of_bounds() {
    let (rig, _) = ring();
    for missing in ["persn", "owns", "text", "media"] {
        let (code, message) = refusal(list(&rig, missing, None, None, None));
        assert_eq!(code, ErrorCode::TypeNotFound, "{missing}");
        assert!(message.contains("component, person"), "{message}");
    }
    for (limit, admitted) in [(0, false), (1, true), (200, true), (201, false)] {
        match list(&rig, "person", None, None, Some(limit)) {
            Ok(_) => assert!(admitted, "a limit of {limit} is refused"),
            Err(error) => {
                assert!(!admitted, "a limit of {limit} is admitted");
                assert_eq!(error.code, ErrorCode::LimitTooLarge);
            }
        }
    }
}

// --- a walk along edges ----------------------------------------------------------

/// One step out from ada: her two edges and the two items they reach, each
/// described the way its kind is addressed.
#[test]
fn one_step_out_follows_the_edges_that_leave_an_item() {
    let (rig, _) = ring();
    let GraphWalkResult::Served {
        start,
        edges,
        items,
        partial,
        stopped_at,
        position,
    } = walked(&rig, &Asked::from(by_key("person", "ada"))).unwrap()
    else {
        panic!("the walk is served");
    };
    assert_eq!(
        (start, partial, stopped_at, position.0),
        (item_id("n-ada"), false, None, 6)
    );
    let edge = |edge: &WalkedEdge| {
        (
            edge.item_id.to_string(),
            edge.type_.to_string(),
            edge.from.to_string(),
            edge.to.to_string(),
            edge.depth.get(),
        )
    };
    let owned = |parts: (&str, &str, &str, &str, u64)| {
        (
            parts.0.to_owned(),
            parts.1.to_owned(),
            parts.2.to_owned(),
            parts.3.to_owned(),
            parts.4,
        )
    };
    // Edges come in the order of their types' numbers: owns before knows.
    assert_eq!(
        edges.iter().map(edge).collect::<Vec<_>>(),
        [
            owned(("e-ada-billing", "owns", "n-ada", "n-billing", 1)),
            owned(("e-ada-bob", "knows", "n-ada", "n-bob", 1)),
        ]
    );
    let item = |item: &WalkedItem| {
        (
            item.item_id.to_string(),
            item.type_.to_string(),
            item.key.as_ref().map(|key| key.to_string()),
            item.path.is_some(),
            item.version.get(),
            item.depth.get(),
        )
    };
    assert_eq!(
        items.iter().map(item).collect::<Vec<_>>(),
        [
            (
                "n-billing".to_owned(),
                "component".to_owned(),
                Some("billing".to_owned()),
                false,
                1,
                1
            ),
            (
                "n-bob".to_owned(),
                "person".to_owned(),
                Some("bob".to_owned()),
                false,
                1,
                1
            ),
        ]
    );
    // The same walk named by identifier.
    assert_eq!(
        steps(&rig, &Asked::from(by_id("n-ada"))),
        steps(&rig, &Asked::from(by_key("person", "ada")))
    );
}

/// ada knows bob knows cy knows ada: three steps follow every edge once and
/// reach every item once; the edge back to the start is followed and the
/// start is not reached again. A text is reached by its path.
#[test]
fn a_walk_stops_where_edges_form_a_ring() {
    let (rig, note) = ring();
    let asked = Asked {
        edge_types: &["knows"],
        depth: Some(3),
        ..Asked::from(by_key("person", "ada"))
    };
    let (edges, items, stopped_at) = steps(&rig, &asked);
    let mut third = [("e-cy-ada".to_owned(), 3), ("e-cy-note".to_owned(), 3)];
    // The two edges of the third step come in the order of their far ends.
    if note.as_str() < "n-ada" {
        third.reverse();
    }
    assert_eq!(
        edges,
        [named(&[("e-ada-bob", 1), ("e-bob-cy", 2)]), third.to_vec()].concat()
    );
    assert_eq!(
        items,
        named(&[("n-bob", 1), ("n-cy", 2), (note.as_str(), 3)])
    );
    assert_eq!(stopped_at, None);

    let GraphWalkResult::Served { items, .. } = walked(&rig, &asked).unwrap() else {
        panic!("the walk is served");
    };
    let text = items.last().unwrap();
    assert_eq!(
        (
            text.type_.as_str(),
            text.path.as_ref().map(|path| path.as_str()),
            text.key.is_none()
        ),
        ("text", Some("notes/a.md"), true)
    );

    // Both ways around the same ring, from bob: every edge once.
    let both = Asked {
        edge_types: &["knows"],
        direction: Some(WalkDirection::Both),
        depth: Some(3),
        ..Asked::from(by_key("person", "bob"))
    };
    let (edges, items, _) = steps(&rig, &both);
    let mut followed: Vec<&str> = edges.iter().map(|(edge, _)| edge.as_str()).collect();
    followed.sort_unstable();
    assert_eq!(followed, ["e-ada-bob", "e-bob-cy", "e-cy-ada", "e-cy-note"]);
    let mut reached: Vec<&str> = items.iter().map(|(item, _)| item.as_str()).collect();
    reached.sort_unstable();
    let mut expected = vec!["n-ada", "n-cy", note.as_str()];
    expected.sort_unstable();
    assert_eq!(reached, expected);
}

#[test]
fn a_walk_follows_the_direction_and_the_edge_types_asked_for() {
    let (rig, note) = ring();
    let from_ada = |direction, edge_types: &'static [&'static str]| {
        steps(
            &rig,
            &Asked {
                edge_types,
                direction,
                ..Asked::from(by_key("person", "ada"))
            },
        )
    };
    assert_eq!(
        from_ada(Some(WalkDirection::Out), &[]).0,
        named(&[("e-ada-billing", 1), ("e-ada-bob", 1)])
    );
    assert_eq!(
        from_ada(Some(WalkDirection::In), &[]),
        (named(&[("e-cy-ada", 1)]), named(&[("n-cy", 1)]), None)
    );
    assert_eq!(
        from_ada(Some(WalkDirection::Both), &[]).0,
        named(&[("e-ada-billing", 1), ("e-ada-bob", 1), ("e-cy-ada", 1)])
    );
    assert_eq!(
        from_ada(None, &["owns"]),
        (
            named(&[("e-ada-billing", 1)]),
            named(&[("n-billing", 1)]),
            None
        )
    );
    // Naming a type twice, or both types, follows each edge once.
    assert_eq!(
        from_ada(None, &["knows", "owns", "knows"]).0,
        named(&[("e-ada-billing", 1), ("e-ada-bob", 1)])
    );
    assert_eq!(from_ada(Some(WalkDirection::In), &["owns"]).0, vec![]);

    // A text is a place to start: the edge that arrives at the note.
    let at_note = Asked {
        direction: Some(WalkDirection::In),
        ..Asked::from(NodeRef::ItemRef(ItemRef { id: note }))
    };
    assert_eq!(
        steps(&rig, &at_note),
        (named(&[("e-cy-note", 1)]), named(&[("n-cy", 1)]), None)
    );
}

/// The depth is how many steps are taken: each step's items are the start
/// of the next, and nothing past the last step is touched.
#[test]
fn a_walk_takes_as_many_steps_as_asked() {
    let (rig, _) = ring();
    let to_depth = |depth| {
        steps(
            &rig,
            &Asked {
                edge_types: &["knows"],
                depth,
                ..Asked::from(by_key("person", "ada"))
            },
        )
    };
    assert_eq!(to_depth(None), to_depth(Some(1)));
    assert_eq!(
        to_depth(Some(1)),
        (named(&[("e-ada-bob", 1)]), named(&[("n-bob", 1)]), None)
    );
    assert_eq!(
        to_depth(Some(2)),
        (
            named(&[("e-ada-bob", 1), ("e-bob-cy", 2)]),
            named(&[("n-bob", 1), ("n-cy", 2)]),
            None
        )
    );
    assert_eq!(to_depth(Some(3)).0.len(), 4);
}

/// A hub with five edges out, each to a node with one edge on. The edge
/// bound stops the walk in the step where it is met; every earlier step is
/// whole, and a bound that is exactly enough is not a stop.
#[test]
fn a_walk_past_its_edge_bound_stops_in_that_step_and_says_so() {
    let rig = seeded();
    let mut batch = vec![person("hub", "n-hub")];
    for index in 0..5 {
        batch.push(person(&format!("s{index}"), &format!("n-s{index}")));
        batch.push(person(&format!("t{index}"), &format!("n-t{index}")));
    }
    for index in 0..5 {
        batch.push(knows(
            "hub",
            &format!("s{index}"),
            &format!("e-hub-s{index}"),
        ));
        batch.push(knows(
            &format!("s{index}"),
            &format!("t{index}"),
            &format!("e-s{index}-t{index}"),
        ));
    }
    accepted(&rig, batch);
    let with_limit = |limit, depth| {
        steps(
            &rig,
            &Asked {
                limit,
                depth: Some(depth),
                ..Asked::from(by_key("person", "hub"))
            },
        )
    };

    let (edges, items, stopped_at) = with_limit(Some(3), 2);
    assert_eq!(stopped_at, Some(1), "the bound is met in the first step");
    assert_eq!((edges.len(), items.len()), (3, 3));

    // Seven edges: the first step whole, two of the second, stopped there.
    let (edges, items, stopped_at) = with_limit(Some(7), 2);
    assert_eq!(stopped_at, Some(2));
    assert_eq!(
        edges.iter().filter(|(_, step)| *step == 1).count(),
        5,
        "the step before the stop is complete"
    );
    assert_eq!((edges.len(), items.len()), (7, 7));

    // Exactly as many as there are: not a stop.
    assert_eq!(with_limit(Some(5), 1).2, None);
    let (edges, items, stopped_at) = with_limit(Some(10), 2);
    assert_eq!((edges.len(), items.len(), stopped_at), (10, 10, None));
    assert_eq!(
        with_limit(None, 2).0.len(),
        10,
        "fifty is the default bound"
    );
    assert_eq!(with_limit(Some(4), 1).2, Some(1));
}

/// An edge from a node to itself, walked both ways, is followed once and
/// reaches nothing: the node is where the walk started.
#[test]
fn an_edge_from_an_item_to_itself_is_followed_once() {
    let rig = seeded();
    accepted(
        &rig,
        vec![person("ada", "n-ada"), knows("ada", "ada", "e-loop")],
    );
    let both = Asked {
        direction: Some(WalkDirection::Both),
        depth: Some(3),
        ..Asked::from(by_key("person", "ada"))
    };
    assert_eq!(steps(&rig, &both), (named(&[("e-loop", 1)]), vec![], None));
}

#[test]
fn a_walk_names_what_it_cannot_start_from_or_follow() {
    let (rig, _) = ring();
    // An edge type that is not declared, or is a node type: refused with
    // the declared edge types.
    for missing in ["knws", "person"] {
        let asked = Asked {
            edge_types: &["knows", missing],
            ..Asked::from(by_key("person", "ada"))
        };
        let (code, message) = refusal(walked(&rig, &asked));
        assert_eq!(code, ErrorCode::TypeNotFound, "{missing}");
        assert!(message.contains("knows, owns"), "{message}");
    }
    let (code, _) = refusal(walked(&rig, &Asked::from(by_key("persn", "ada"))));
    assert_eq!(code, ErrorCode::TypeNotFound);

    // Nothing current to start from: a key with no node, an identifier
    // nobody has, an edge, a deleted node.
    accepted(&rig, vec![drop_item(&item_id("e-ada-billing"))]);
    accepted(&rig, vec![drop_item(&item_id("n-billing"))]);
    for absent in [
        by_key("person", "zed"),
        by_id("n-zed"),
        by_id("e-ada-bob"),
        by_id("n-billing"),
    ] {
        match walked(&rig, &Asked::from(absent.clone())).unwrap() {
            GraphWalkResult::NotFound { from } => assert_eq!(
                serde_json::to_value(&from).unwrap(),
                serde_json::to_value(&absent).unwrap()
            ),
            other => panic!("{other:?}"),
        }
    }
    // A deleted edge is no longer followed.
    assert_eq!(
        steps(&rig, &Asked::from(by_key("person", "ada"))).0,
        named(&[("e-ada-bob", 1)])
    );

    for (depth, limit, admitted) in [
        (Some(0), None, false),
        (Some(3), None, true),
        (Some(4), None, false),
        (None, Some(0), false),
        (None, Some(200), true),
        (None, Some(201), false),
    ] {
        let asked = Asked {
            depth,
            limit,
            ..Asked::from(by_key("person", "ada"))
        };
        match walked(&rig, &asked) {
            Ok(_) => assert!(admitted, "depth {depth:?} limit {limit:?} is refused"),
            Err(error) => {
                assert!(!admitted, "depth {depth:?} limit {limit:?} is admitted");
                assert_eq!(error.code, ErrorCode::LimitTooLarge);
            }
        }
    }
}

// --- every read waits for the position asked for -------------------------------------

/// With a receipt's position each read sees what was just written; asked
/// for a position the view has not reached, each says so and reads nothing.
#[test]
fn every_structural_read_honours_the_position_asked_for() {
    let (rig, _) = ring();
    let head = rig.view().watermark();
    let ahead = Position::from(head.0 + 1);
    let reader = rig.reader();
    let source = reader.source();
    let ada = by_key("person", "ada");
    let asked = |from| Walk {
        from,
        edge_types: &[],
        direction: None,
        depth: None,
        limit: None,
    };

    assert!(matches!(
        wait(read_node(&source, &ada, None, Some(&head))).unwrap(),
        NodeReadResult::Served { .. }
    ));
    assert!(matches!(
        wait(list_nodes(
            source.view,
            everything(),
            "person",
            None,
            None,
            None,
            Some(&head)
        ))
        .unwrap(),
        NodeListResult::Served { .. }
    ));
    assert!(matches!(
        wait(walk(source.view, everything(), asked(&ada), Some(&head))).unwrap(),
        GraphWalkResult::Served { .. }
    ));

    match wait(read_node(&source, &ada, None, Some(&ahead))).unwrap() {
        NodeReadResult::NotCaughtUp {
            requested,
            watermark,
        } => assert_eq!((requested.0, watermark.0), (head.0 + 1, head.0)),
        other => panic!("{other:?}"),
    }
    match wait(list_nodes(
        source.view,
        everything(),
        "person",
        None,
        None,
        None,
        Some(&ahead),
    ))
    .unwrap()
    {
        NodeListResult::NotCaughtUp {
            requested,
            watermark,
        } => assert_eq!((requested.0, watermark.0), (head.0 + 1, head.0)),
        NodeListResult::Served { .. } => panic!("the view is behind what was asked"),
    }
    match wait(walk(source.view, everything(), asked(&ada), Some(&ahead))).unwrap() {
        GraphWalkResult::NotCaughtUp {
            requested,
            watermark,
        } => assert_eq!((requested.0, watermark.0), (head.0 + 1, head.0)),
        other => panic!("{other:?}"),
    }
    // Behind and asking for something that is not there: still not caught
    // up, so a caller never mistakes lag for absence.
    assert!(matches!(
        wait(read_node(
            &source,
            &by_key("persn", "x"),
            None,
            Some(&ahead)
        ))
        .unwrap(),
        NodeReadResult::NotCaughtUp { .. }
    ));
    drop(reader);
    assert!(matches!(
        rig.write("notes/b.md", "x", None),
        SubmitResult::Applied { .. }
    ));
}
