//! Nodes and edges in the data plane: committed like any write, folded into
//! current state, counted, and read back by address.
//!
//! Property guarded: structure is data in the log. The state a restarted
//! process folds is the one the running process holds, key for key; the
//! count of a type is the number of its current items; an item of a batch
//! reads back its own value, not its neighbour's; and no current edge is
//! left without a current end. Removing the adjacency check from deletion
//! turns the last one red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

mod common;

use std::collections::{BTreeMap, BTreeSet};

use common::mem::{Rig, attribution, item_id, path, version, wait};
use engram_contract::{
    CitationState, DerivedEntry, ElementRefList, ErrorCode, ItemHistoryResult,
    ItemHistoryResultKind, ItemId, ItemLineageResult, LineageDirection, SourceEntry,
    SourceEntrySourceKind, SubmitResult, TextReadResult, VersionEntryChange,
};
use engram_data::lineage::item_lineage;
use engram_data::record::{RecordedFieldValue, RecordedSettled};
use engram_data::structure::{self, StructEntry, StructKind};
use engram_data::{Address, Answer, list_versions, read_text, state};
use engram_kernel::{Batch, Envelope, Ref, Target};
use serde_json::{Value, json};

fn envelope(kind: &str, target: Target, payload: Value) -> Envelope {
    Envelope {
        kind: kind.to_owned(),
        target,
        payload,
        based_on: None,
        attribution: attribution("agent-a", "tool:graph_write"),
    }
}

fn declaration(name: &str, payload: Value) -> Envelope {
    envelope(
        "type_declare",
        Target::Type {
            name: name.to_owned(),
        },
        payload,
    )
}

/// A node write; `minted` is the identifier it takes if it creates the node.
fn node(node_type: &str, key: &str, fields: Value, minted: &str) -> Envelope {
    let mut payload = json!({"form": "node"});
    payload["fields"] = fields;
    envelope(
        "node_put",
        Target::Key {
            node_type: node_type.to_owned(),
            key: key.to_owned(),
            item_id: item_id(minted),
        },
        payload,
    )
}

fn keyed(node_type: &str, key: &str) -> Ref {
    Ref::Key {
        node_type: node_type.to_owned(),
        key: key.to_owned(),
    }
}

fn edge(edge_type: &str, from: Ref, to: Ref, minted: &str) -> Envelope {
    envelope(
        "edge_put",
        Target::Ends {
            edge_type: edge_type.to_owned(),
            from,
            to,
            item_id: item_id(minted),
        },
        json!({"form": "edge", "fields": []}),
    )
}

fn drop_item(item: &ItemId) -> Envelope {
    envelope(
        "item_delete",
        Target::Item {
            item_id: item.clone(),
        },
        json!({"form": "delete"}),
    )
}

/// The envelope with a claim that it was drawn from one version of an item.
fn drawn_from(mut envelope: Envelope, source: &ItemId, at: u64) -> Envelope {
    envelope.payload["derivation"] = json!({
        "kind": "extraction",
        "processor": "agent-a",
        "sources": [{"item_id": source, "version": at, "range": null, "at": null}]
    });
    envelope
}

fn display(value: &str) -> Value {
    json!([{"name": "display", "type": "text", "value": value}])
}

fn settle(rig: &Rig, envelopes: Vec<Envelope>) -> Answer {
    wait(rig.writer.settle(None, &Batch { envelopes }))
}

/// The identifiers an accepted batch settled on, one per envelope.
fn accepted(rig: &Rig, envelopes: Vec<Envelope>) -> Vec<(ItemId, u64)> {
    match settle(rig, envelopes) {
        Answer::Applied { receipt } => receipt
            .settled
            .iter()
            .map(|settled| match settled {
                RecordedSettled::Item { item_id, version } => (item_id.clone(), version.get()),
                RecordedSettled::Type { .. } => panic!("a write settles on an item"),
            })
            .collect(),
        other => panic!("{other:?}"),
    }
}

fn refused(rig: &Rig, envelopes: Vec<Envelope>) -> ErrorCode {
    match settle(rig, envelopes) {
        Answer::Rejected { violations } => violations[0].code,
        other => panic!("{other:?}"),
    }
}

/// Persons with a required name, components, `owns` from a person to a
/// component, and `knows` between persons or from a person to a text.
fn seeded() -> Rig {
    let rig = Rig::new();
    let types = [
        (
            "person",
            json!({"form": "type", "kind": "node", "fields": [
                {"name": "display", "value": "text", "required": true}
            ]}),
        ),
        ("component", json!({"form": "type", "kind": "node"})),
        (
            "owns",
            json!({"form": "type", "kind": "edge", "from": ["person"], "to": ["component"]}),
        ),
        (
            "knows",
            json!({"form": "type", "kind": "edge", "from": ["person"], "to": ["person", "text"]}),
        ),
    ];
    for (name, payload) in types {
        assert!(
            matches!(
                settle(&rig, vec![declaration(name, payload)]),
                Answer::Applied { .. }
            ),
            "the declaration of `{name}` is applied"
        );
    }
    rig
}

fn number_of(rig: &Rig, name: &str) -> u64 {
    wait(state::schema(rig.view().as_ref()))
        .unwrap()
        .find(name)
        .unwrap()
        .number
}

fn count(rig: &Rig, name: &str) -> u64 {
    wait(state::type_count(rig.view().as_ref(), number_of(rig, name))).unwrap()
}

fn kept(rig: &Rig, item: &ItemId) -> StructEntry {
    wait(structure::entry(rig.view().as_ref(), item))
        .unwrap()
        .unwrap()
}

fn text_id(rig: &Rig, at: &str, body: &str) -> ItemId {
    match rig.write(at, body, None) {
        SubmitResult::Applied { receipt } => receipt.item_id,
        other => panic!("{other:?}"),
    }
}

/// How many keys of each family current state holds.
fn families(rig: &Rig) -> BTreeMap<char, usize> {
    let mut seen = BTreeMap::new();
    for (key, _) in rig.snapshot().raw {
        *seen.entry(char::from(key[0])).or_default() += 1;
    }
    seen
}

#[test]
fn a_node_and_an_edge_are_kept_under_their_identifier_and_found_by_address() {
    let rig = seeded();
    let ids = accepted(
        &rig,
        vec![
            node("person", "ada", display("Ada"), "n-1"),
            node("component", "billing", json!([]), "n-2"),
            edge(
                "owns",
                keyed("person", "ada"),
                keyed("component", "billing"),
                "e-1",
            ),
        ],
    );
    assert_eq!(
        ids,
        [
            (item_id("n-1"), 1),
            (item_id("n-2"), 1),
            (item_id("e-1"), 1)
        ]
    );
    assert_eq!(rig.log.len(), 5, "four declarations, then one batch");

    let view = rig.view();
    let person = number_of(&rig, "person");
    let owns = number_of(&rig, "owns");
    assert_eq!(
        wait(structure::node_at(view.as_ref(), person, "ada")).unwrap(),
        Some(item_id("n-1"))
    );
    assert_eq!(
        wait(structure::node_at(view.as_ref(), person, "bob")).unwrap(),
        None
    );
    assert_eq!(
        wait(structure::edge_at(
            view.as_ref(),
            owns,
            &item_id("n-1"),
            &item_id("n-2")
        ))
        .unwrap(),
        Some(item_id("e-1"))
    );
    // The edge is found from its first end to its second, not back.
    assert_eq!(
        wait(structure::edge_at(
            view.as_ref(),
            owns,
            &item_id("n-2"),
            &item_id("n-1")
        ))
        .unwrap(),
        None
    );

    let ada = kept(&rig, &item_id("n-1"));
    assert_eq!(
        (ada.kind, ada.type_number, ada.key.as_deref()),
        (StructKind::Node, person, Some("ada"))
    );
    assert!(matches!(
        &ada.fields[..],
        [RecordedFieldValue::Text { field: 1, value }] if value == "Ada"
    ));
    assert_eq!(
        ada.schema_version, 4,
        "judged against the four declarations"
    );
    let edge = kept(&rig, &item_id("e-1"));
    assert_eq!(
        (edge.kind, edge.from, edge.to),
        (StructKind::Edge, Some(item_id("n-1")), Some(item_id("n-2")))
    );
    assert_eq!(rig.log.records()[4].schema_version, 4);
}

/// Writes, a rewrite, deletions and a recreated address: the state a
/// restarted process folds from the log is the running one, key for key.
#[test]
fn refolding_the_log_reproduces_structure_key_for_key() {
    let rig = seeded();
    let note = text_id(&rig, "notes/a.md", "Ada owns billing.");
    accepted(
        &rig,
        vec![
            drawn_from(node("person", "ada", display("Ada"), "n-1"), &note, 1),
            node("person", "bob", display("Bob"), "n-2"),
            node("component", "billing", json!([]), "n-3"),
            drawn_from(
                edge(
                    "owns",
                    keyed("person", "ada"),
                    keyed("component", "billing"),
                    "e-1",
                ),
                &note,
                1,
            ),
            edge(
                "knows",
                keyed("person", "ada"),
                keyed("person", "ada"),
                "e-2",
            ),
            edge("knows", keyed("person", "bob"), Ref::Item(note), "e-3"),
        ],
    );
    // Seven structure entries so far, and the keys that lead to them: three
    // node keys, three pairs of ends, and each edge at both of its ends.
    let before = families(&rig);
    assert_eq!(
        (before[&'g'], before[&'k'], before[&'e'], before[&'a']),
        (6, 3, 3, 6)
    );

    accepted(&rig, vec![node("person", "ada", display("Ada L."), "n-9")]);
    accepted(&rig, vec![drop_item(&item_id("e-1"))]);
    accepted(&rig, vec![drop_item(&item_id("n-3"))]);
    accepted(&rig, vec![node("component", "billing", json!([]), "n-4")]);

    let running = rig.snapshot();
    assert_eq!(rig.refold().raw, running.raw, "the refolded state differs");
    // Tombstones keep their entry and leave every key that led to them.
    let after = families(&rig);
    assert_eq!(
        (after[&'g'], after[&'k'], after[&'e'], after[&'a']),
        (7, 3, 2, 4)
    );
    assert!(kept(&rig, &item_id("n-3")).deleted);
    assert_eq!(kept(&rig, &item_id("n-1")).version.get(), 2);
}

/// The count beside a type is the number of its current items: a new
/// address adds one, another version of it adds none, a deletion takes one.
#[test]
fn the_count_of_a_type_follows_what_is_current() {
    let rig = seeded();
    assert_eq!((count(&rig, "person"), count(&rig, "knows")), (0, 0));

    accepted(&rig, vec![node("person", "ada", display("Ada"), "n-1")]);
    assert_eq!(count(&rig, "person"), 1);
    accepted(&rig, vec![node("person", "ada", display("Ada L."), "n-x")]);
    assert_eq!(count(&rig, "person"), 1, "a new version is the same node");
    assert!(matches!(
        settle(&rig, vec![node("person", "ada", display("Ada L."), "n-y")]),
        Answer::Unchanged { .. }
    ));
    assert_eq!(count(&rig, "person"), 1);

    accepted(
        &rig,
        vec![
            node("person", "bob", display("Bob"), "n-2"),
            node("person", "cy", display("Cy"), "n-3"),
            edge(
                "knows",
                keyed("person", "ada"),
                keyed("person", "bob"),
                "e-1",
            ),
            edge(
                "knows",
                keyed("person", "bob"),
                keyed("person", "cy"),
                "e-2",
            ),
        ],
    );
    assert_eq!((count(&rig, "person"), count(&rig, "knows")), (3, 2));
    assert_eq!(count(&rig, "component"), 0, "each type has its own count");

    accepted(&rig, vec![drop_item(&item_id("e-2"))]);
    accepted(&rig, vec![drop_item(&item_id("n-3"))]);
    assert_eq!((count(&rig, "person"), count(&rig, "knows")), (2, 1));
}

/// How many edges hold an item: each current edge once, a loop once.
#[test]
fn the_edges_at_an_item_are_counted_once_each() {
    let rig = seeded();
    let note = text_id(&rig, "notes/a.md", "x");
    accepted(
        &rig,
        vec![
            node("person", "ada", display("Ada"), "n-1"),
            node("person", "bob", display("Bob"), "n-2"),
            edge(
                "knows",
                keyed("person", "ada"),
                keyed("person", "ada"),
                "e-1",
            ),
        ],
    );
    let at = |item: &ItemId| wait(structure::edge_count(rig.view().as_ref(), item)).unwrap();
    assert_eq!(at(&item_id("n-1")), 1, "a loop is one edge");
    assert_eq!(at(&item_id("n-2")), 0);

    accepted(
        &rig,
        vec![
            edge(
                "knows",
                keyed("person", "bob"),
                keyed("person", "ada"),
                "e-2",
            ),
            edge(
                "knows",
                keyed("person", "ada"),
                Ref::Item(note.clone()),
                "e-3",
            ),
        ],
    );
    assert_eq!(
        (at(&item_id("n-1")), at(&item_id("n-2")), at(&note)),
        (3, 1, 1)
    );
    // The refusal carries that number, for a node and for a text alike.
    for envelope in [
        drop_item(&item_id("n-1")),
        rig.delete_envelope("notes/a.md", None),
    ] {
        match settle(&rig, vec![envelope]) {
            Answer::Rejected { violations } => {
                assert_eq!(violations[0].code, ErrorCode::HasEdges);
            }
            other => panic!("{other:?}"),
        }
    }
    accepted(&rig, vec![drop_item(&item_id("e-3"))]);
    assert_eq!((at(&item_id("n-1")), at(&note)), (2, 0));
    assert!(matches!(
        rig.delete("notes/a.md", None),
        SubmitResult::Applied { .. }
    ));
}

/// Several items written by one record, then by another: a past version of
/// each reads back its own value. A lookup that took the first effect of
/// the record, whichever item it wrote, turns this red.
#[test]
fn each_item_of_a_batch_reads_back_its_own_past_value() {
    let rig = seeded();
    let first = accepted(
        &rig,
        vec![
            rig.text("a.md", "first of a", None),
            rig.text("b.md", "first of b", None),
        ],
    );
    accepted(
        &rig,
        vec![
            rig.text("a.md", "second of a", None),
            rig.text("b.md", "second of b", None),
        ],
    );
    let reader = rig.reader();
    for ((item, _), body) in first.iter().zip(["first of a", "first of b"]) {
        let address = Address::Item {
            item_id: item.clone(),
            version: Some(version(1)),
        };
        match wait(read_text(&reader.source(), &address, None)).unwrap() {
            TextReadResult::Served { item, .. } => assert_eq!(item.body, body),
            other => panic!("{other:?}"),
        }
    }
    // A reader holds a view, and a write waits for every view to close.
    drop(reader);

    // The same for two nodes: each first version cites its own source.
    accepted(
        &rig,
        vec![
            drawn_from(node("person", "ada", display("Ada"), "n-1"), &first[0].0, 1),
            drawn_from(node("person", "bob", display("Bob"), "n-2"), &first[1].0, 2),
        ],
    );
    accepted(
        &rig,
        vec![
            node("person", "ada", display("Ada L."), "n-x"),
            node("person", "bob", display("Bob M."), "n-y"),
        ],
    );
    let reader = rig.reader();
    for (node, (source, cited)) in [("n-1", (&first[0].0, 1)), ("n-2", (&first[1].0, 2))] {
        let address = Address::Item {
            item_id: item_id(node),
            version: Some(version(1)),
        };
        let page = wait(item_lineage(
            &reader.source(),
            &address,
            LineageDirection::Sources,
            None,
            None,
            None,
        ))
        .unwrap();
        match page {
            ItemLineageResult::Served { sources, .. } => {
                let sources = sources.unwrap();
                assert_eq!(sources.len(), 1);
                assert_eq!(&sources[0].item_id, source);
                assert_eq!(sources[0].version.get(), cited);
            }
            other => panic!("{other:?}"),
        }
    }
}

/// A relaxation never turns an admitted value away: what was written under
/// the stricter type is written again unchanged under the looser one, and
/// the looser one admits what the stricter one refused.
#[test]
fn a_value_admitted_before_a_relaxation_is_admitted_after_it() {
    let rig = seeded();
    accepted(&rig, vec![node("person", "ada", display("Ada"), "n-1")]);
    assert_eq!(
        refused(&rig, vec![node("person", "bob", json!([]), "n-2")]),
        ErrorCode::FieldMissing
    );

    let relaxed = json!({"form": "type", "kind": "node", "fields": [
        {"name": "display", "value": "text"},
        {"name": "nick", "value": "text"}
    ]});
    assert!(matches!(
        settle(&rig, vec![declaration("person", relaxed)]),
        Answer::Applied { .. }
    ));
    assert!(matches!(
        settle(&rig, vec![node("person", "ada", display("Ada"), "n-x")]),
        Answer::Unchanged { .. }
    ));
    assert_eq!(
        accepted(&rig, vec![node("person", "bob", json!([]), "n-2")]),
        [(item_id("n-2"), 1)]
    );
    // The kept node was judged against the schema of its own write.
    assert_eq!(kept(&rig, &item_id("n-1")).schema_version, 4);
    assert_eq!(kept(&rig, &item_id("n-2")).schema_version, 5);
}

/// Every current edge of the state, read from the keys that lead to edges:
/// the edge, its two ends.
fn current_edges(rig: &Rig) -> Vec<(ItemId, ItemId, ItemId)> {
    rig.snapshot()
        .raw
        .into_iter()
        .filter(|(key, _)| key.first() == Some(&b'e'))
        .map(|(_, value)| {
            let edge = ItemId::try_from(String::from_utf8(value).unwrap()).unwrap();
            let entry = kept(rig, &edge);
            assert!(!entry.deleted, "a pair of ends leads to a deleted edge");
            (edge, entry.from.unwrap(), entry.to.unwrap())
        })
        .collect()
}

fn is_current(rig: &Rig, item: &ItemId) -> bool {
    let view = rig.view();
    let structure = wait(structure::entry(view.as_ref(), item)).unwrap();
    let text = wait(state::item(view.as_ref(), item)).unwrap();
    structure.is_some_and(|entry| !entry.deleted) || text.is_some_and(|entry| !entry.deleted)
}

/// After any run of writes and deletions, whatever was refused on the way,
/// both ends of every current edge are current, the edges at each end are
/// the ones that name it, and the log refolds to the same state.
#[test]
fn no_run_of_batches_leaves_a_current_edge_without_an_end() {
    const SEEDS: u64 = 24;
    const STEPS: u64 = 60;
    let people = ["ada", "bob", "cy", "dee"];
    let mut observed = (0u64, 0u64, 0u64);
    for seed in 0..SEEDS {
        let rig = seeded();
        let note = text_id(&rig, "notes/a.md", "x");
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut pick = |bound: u64| usize::try_from(next() % bound).unwrap();
        for step in 0..STEPS {
            let minted = format!("s{seed}-{step}");
            let a = people[pick(4)];
            let b = people[pick(4)];
            let envelope = match pick(6) {
                0 | 1 => node("person", a, display(&minted), &minted),
                2 => edge("knows", keyed("person", a), keyed("person", b), &minted),
                3 => edge(
                    "knows",
                    keyed("person", a),
                    Ref::Item(note.clone()),
                    &minted,
                ),
                4 => {
                    // Delete whichever node has this key now, if any.
                    let number = number_of(&rig, "person");
                    match wait(structure::node_at(rig.view().as_ref(), number, a)).unwrap() {
                        Some(found) => drop_item(&found),
                        None => continue,
                    }
                }
                _ => match current_edges(&rig).into_iter().nth(pick(3)) {
                    Some((found, _, _)) => drop_item(&found),
                    None => rig.delete_envelope("notes/a.md", None),
                },
            };
            match settle(&rig, vec![envelope]) {
                Answer::Applied { .. } => observed.0 += 1,
                Answer::Rejected { .. } => observed.1 += 1,
                Answer::Unchanged { .. } => {}
                other => panic!("seed {seed} step {step}: {other:?}"),
            }

            let edges = current_edges(&rig);
            let mut held: BTreeMap<ItemId, BTreeSet<ItemId>> = BTreeMap::new();
            for (edge, from, to) in &edges {
                observed.2 += 1;
                for end in [from, to] {
                    assert!(
                        is_current(&rig, end),
                        "seed {seed} step {step}: an end of a current edge is gone"
                    );
                    held.entry(end.clone()).or_default().insert(edge.clone());
                }
            }
            for (end, holding) in &held {
                let counted = wait(structure::edge_count(rig.view().as_ref(), end)).unwrap();
                assert_eq!(
                    counted,
                    u64::try_from(holding.len()).unwrap(),
                    "seed {seed} step {step}: the edges kept at an end are not the ones naming it"
                );
            }
        }
        assert_eq!(rig.refold().raw, rig.snapshot().raw, "seed {seed}");
    }
    // The run met what it is about: accepted and refused batches, and edges.
    assert!(
        observed.0 > 200 && observed.1 > 20 && observed.2 > 200,
        "{observed:?}"
    );
}

fn lineage(
    rig: &Rig,
    item: &ItemId,
    at: Option<u64>,
    direction: LineageDirection,
) -> ItemLineageResult {
    let reader = rig.reader();
    let address = Address::Item {
        item_id: item.clone(),
        version: at.map(version),
    };
    wait(item_lineage(
        &reader.source(),
        &address,
        direction,
        None,
        None,
        None,
    ))
    .unwrap()
}

fn sources_of(rig: &Rig, item: &ItemId, at: Option<u64>) -> Vec<SourceEntry> {
    match lineage(rig, item, at, LineageDirection::Sources) {
        ItemLineageResult::Served { sources, .. } => sources.unwrap(),
        other => panic!("{other:?}"),
    }
}

fn derived_of(rig: &Rig, item: &ItemId, at: Option<u64>) -> Vec<DerivedEntry> {
    match lineage(rig, item, at, LineageDirection::Derived) {
        ItemLineageResult::Served { derived, .. } => derived.unwrap(),
        other => panic!("{other:?}"),
    }
}

/// A node, an edge and a text drawn from one note: each names the note as
/// its source, and the note lists all three, a text by its path, a node by
/// its type and key, an edge by its type.
#[test]
fn structure_names_its_sources_and_a_source_lists_structure() {
    let rig = seeded();
    let note = text_id(&rig, "notes/a.md", "Ada owns billing.");
    accepted(
        &rig,
        vec![
            drawn_from(node("person", "ada", display("Ada"), "n-1"), &note, 1),
            node("component", "billing", json!([]), "n-2"),
            drawn_from(
                edge(
                    "owns",
                    keyed("person", "ada"),
                    keyed("component", "billing"),
                    "e-1",
                ),
                &note,
                1,
            ),
        ],
    );

    for item in ["n-1", "e-1"] {
        let rows = sources_of(&rig, &item_id(item), None);
        assert_eq!(rows.len(), 1, "{item}");
        assert_eq!(
            (&rows[0].item_id, rows[0].version.get(), rows[0].state),
            (&note, 1, CitationState::Current)
        );
        assert_eq!(rows[0].source_kind, SourceEntrySourceKind::Text);
        assert_eq!(
            rows[0].source_path.as_ref().map(|path| path.as_str()),
            Some("notes/a.md")
        );
    }
    assert!(sources_of(&rig, &item_id("n-2"), None).is_empty());

    let rows = derived_of(&rig, &note, None);
    let seen: Vec<_> = rows
        .iter()
        .map(|row| {
            (
                row.item_id.as_str(),
                row.type_.as_ref().map(|name| name.as_str()),
                row.key.as_ref().map(|key| key.as_str()),
                row.path.is_some(),
                row.state,
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            ("e-1", Some("owns"), None, false, CitationState::Current),
            (
                "n-1",
                Some("person"),
                Some("ada"),
                false,
                CitationState::Current
            ),
        ],
        "rows in the order of the citing items' identifiers"
    );

    // The note written again: every citation of its first version is stale.
    assert!(matches!(
        rig.write("notes/a.md", "Ada owns billing and search.", None),
        SubmitResult::Applied { .. }
    ));
    for item in ["n-1", "e-1"] {
        let rows = sources_of(&rig, &item_id(item), None);
        assert_eq!(
            (rows[0].state, rows[0].latest_version.get()),
            (CitationState::Stale, 2)
        );
    }
    assert!(
        derived_of(&rig, &note, None)
            .iter()
            .all(|row| row.state == CitationState::Stale)
    );
    // Asked about the second version, the note has nothing drawn from it.
    assert!(derived_of(&rig, &note, Some(2)).is_empty());
    assert_eq!(derived_of(&rig, &note, Some(1)).len(), 2);
}

/// A node is a source like a text is: its citers see it written again and
/// deleted, it lists them, and it has no path at any point.
#[test]
fn a_node_is_cited_whole_and_its_state_follows_its_versions() {
    let rig = seeded();
    accepted(&rig, vec![node("person", "ada", display("Ada"), "n-1")]);
    accepted(
        &rig,
        vec![drawn_from(
            node("component", "billing", json!([]), "n-2"),
            &item_id("n-1"),
            1,
        )],
    );
    let row = |rig: &Rig| sources_of(rig, &item_id("n-2"), None).remove(0);
    let first = row(&rig);
    assert_eq!(
        (first.source_kind, first.state, first.latest_version.get()),
        (SourceEntrySourceKind::Node, CitationState::Current, 1)
    );
    assert!(first.source_path.is_none(), "a node has no path");
    let back = derived_of(&rig, &item_id("n-1"), None);
    assert_eq!(
        (
            back.len(),
            back[0].item_id.clone(),
            back[0].key.as_ref().map(|key| key.as_str())
        ),
        (1, item_id("n-2"), Some("billing"))
    );

    accepted(&rig, vec![node("person", "ada", display("Ada L."), "n-x")]);
    let second = row(&rig);
    assert_eq!(
        (second.state, second.latest_version.get()),
        (CitationState::Stale, 2)
    );

    accepted(&rig, vec![drop_item(&item_id("n-1"))]);
    let third = row(&rig);
    assert_eq!(
        (third.state, third.latest_version.get()),
        (CitationState::SourceDeleted, 3)
    );
    // The deleted node has no sources to list, and still lists its citers.
    match lineage(&rig, &item_id("n-1"), None, LineageDirection::Sources) {
        ItemLineageResult::Deleted {
            item_id: gone,
            version: at,
            path,
            ..
        } => {
            assert_eq!((gone, at.get()), (item_id("n-1"), 3));
            assert!(path.is_none());
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(derived_of(&rig, &item_id("n-1"), None).len(), 1);
    // A version it never had, and an identifier nobody has, are not found.
    for (item, at) in [("n-1", Some(4)), ("n-9", None)] {
        assert!(matches!(
            lineage(&rig, &item_id(item), at, LineageDirection::Sources),
            ItemLineageResult::NotFound { .. }
        ));
    }
    // A citing node that is deleted leaves the index of citers.
    accepted(&rig, vec![drop_item(&item_id("n-2"))]);
    assert!(derived_of(&rig, &item_id("n-1"), None).is_empty());
}

fn versions(
    rig: &Rig,
    address: &Address,
    cursor: Option<u64>,
    limit: Option<u64>,
) -> ItemHistoryResult {
    let cursor = cursor.map(version);
    wait(list_versions(
        rig.view().as_ref(),
        address,
        cursor.as_ref(),
        limit,
        None,
    ))
    .unwrap()
}

/// A text, a node written three times, and an edge written and deleted.
fn versioned() -> Rig {
    let rig = seeded();
    text_id(&rig, "notes/a.md", "x");
    accepted(
        &rig,
        vec![
            node("person", "ada", display("Ada"), "n-1"),
            node("person", "bob", display("Bob"), "n-2"),
            edge(
                "knows",
                keyed("person", "ada"),
                keyed("person", "bob"),
                "e-1",
            ),
        ],
    );
    accepted(&rig, vec![node("person", "ada", display("Ada L."), "n-x")]);
    accepted(&rig, vec![node("person", "ada", display("Ada K."), "n-y")]);
    accepted(&rig, vec![drop_item(&item_id("e-1"))]);
    rig
}

fn by_id(item: &str) -> Address {
    Address::Item {
        item_id: item_id(item),
        version: None,
    }
}

/// Every write and the deletion of a node or an edge is a version, newest
/// first, a page at a time; none of them has a path, and a text's still do.
#[test]
fn a_node_and_an_edge_list_their_versions() {
    let rig = versioned();
    let ItemHistoryResult::Served {
        kind,
        entries,
        total,
        partial,
        latest_version,
        deleted,
        ..
    } = versions(&rig, &by_id("n-1"), None, None)
    else {
        panic!("the node's versions are served");
    };
    assert_eq!(kind, ItemHistoryResultKind::Node);
    assert_eq!(
        (total, latest_version.get(), deleted, partial),
        (3, 3, false, false)
    );
    assert_eq!(
        entries
            .iter()
            .map(|entry| (entry.version.get(), entry.change, entry.position.0))
            .collect::<Vec<_>>(),
        [
            (3, VersionEntryChange::Written, 8),
            (2, VersionEntryChange::Written, 7),
            (1, VersionEntryChange::Created, 6)
        ]
    );
    assert!(entries.iter().all(|entry| entry.path.is_none()));
    assert!(
        entries
            .iter()
            .all(|entry| entry.intent == "tool:graph_write")
    );

    let ItemHistoryResult::Served {
        kind,
        entries,
        deleted,
        ..
    } = versions(&rig, &by_id("e-1"), None, None)
    else {
        panic!("the edge's versions are served");
    };
    assert_eq!((kind, deleted), (ItemHistoryResultKind::Edge, true));
    assert_eq!(
        entries.iter().map(|entry| entry.change).collect::<Vec<_>>(),
        [VersionEntryChange::Deleted, VersionEntryChange::Created]
    );

    let ItemHistoryResult::Served { kind, entries, .. } =
        versions(&rig, &Address::Path(path("notes/a.md")), None, None)
    else {
        panic!("the text's versions are served");
    };
    assert_eq!(kind, ItemHistoryResultKind::Text);
    assert!(entries.iter().all(|entry| entry.path.is_some()));
    assert!(matches!(
        versions(&rig, &by_id("n-9"), None, None),
        ItemHistoryResult::NotFound { .. }
    ));
}

/// A refused graph write says, for each violation, which element it is
/// about: the list the element came in and its place in that list. A write
/// that is no graph element names none.
#[test]
fn a_refused_batch_names_the_element_of_each_violation() {
    let rig = seeded();
    accepted(&rig, vec![node("component", "billing", json!([]), "n-0")]);
    let answer = settle(
        &rig,
        vec![
            node("persn", "x", json!([]), "n-1"),
            node("person", "bob", display("Bob"), "n-2"),
            node("person", "cy", json!([]), "n-3"),
            edge(
                "owns",
                keyed("person", "bob"),
                keyed("component", "billing"),
                "e-1",
            ),
            edge(
                "owns",
                keyed("person", "nobody"),
                keyed("component", "billing"),
                "e-2",
            ),
        ],
    );
    let Answer::Rejected { violations } = answer else {
        panic!("the batch is refused");
    };
    let seen: Vec<_> = violations
        .iter()
        .map(|violation| {
            let element = violation.element.as_ref().unwrap();
            (violation.code, element.list, element.index)
        })
        .collect();
    assert_eq!(
        seen,
        [
            (ErrorCode::TypeNotFound, ElementRefList::Nodes, 0),
            (ErrorCode::FieldMissing, ElementRefList::Nodes, 2),
            (ErrorCode::EndpointNotFound, ElementRefList::Edges, 1),
        ]
    );
    assert_eq!(
        count(&rig, "person"),
        0,
        "nothing of a refused batch is kept"
    );

    // A deletion, by path or by identifier, is no element of a list.
    for envelope in [
        rig.delete_envelope("nothing/here.md", None),
        drop_item(&item_id("nobody")),
    ] {
        let Answer::Rejected { violations } = settle(&rig, vec![envelope]) else {
            panic!("the write is refused");
        };
        assert_eq!(violations.len(), 1);
        assert!(violations[0].element.is_none());
    }
}

/// What is deleted is not current: it is no end for an edge and cannot be
/// deleted again; its last version has no value to cite, and the versions
/// before it still do.
#[test]
fn a_deleted_item_is_no_end_and_its_tombstone_is_no_source() {
    let rig = seeded();
    let note = text_id(&rig, "notes/a.md", "x");
    accepted(
        &rig,
        vec![
            drawn_from(node("person", "ada", display("Ada"), "n-1"), &note, 1),
            node("person", "bob", display("Bob"), "n-2"),
        ],
    );
    assert_eq!(derived_of(&rig, &note, None).len(), 1);
    accepted(&rig, vec![drop_item(&item_id("n-1"))]);
    assert!(
        derived_of(&rig, &note, None).is_empty(),
        "a deleted node no longer cites"
    );
    assert!(matches!(
        rig.delete("notes/a.md", None),
        SubmitResult::Applied { .. }
    ));

    let tombstone = kept(&rig, &item_id("n-1"));
    assert!(tombstone.deleted);
    assert!(
        tombstone.fields.is_empty() && tombstone.derivations.is_empty(),
        "a tombstone keeps its address and none of its value"
    );
    assert_eq!(tombstone.key.as_deref(), Some("ada"));

    for gone in [item_id("n-1"), note] {
        assert_eq!(
            refused(
                &rig,
                vec![edge(
                    "knows",
                    keyed("person", "bob"),
                    Ref::Item(gone),
                    "e-1"
                )]
            ),
            ErrorCode::EndpointNotFound
        );
    }
    assert_eq!(
        refused(&rig, vec![drop_item(&item_id("n-1"))]),
        ErrorCode::NotFound
    );

    // The deletion is version 2 and has no value; version 1 still has one.
    assert_eq!(
        refused(
            &rig,
            vec![drawn_from(
                node("component", "x", json!([]), "n-3"),
                &item_id("n-1"),
                2
            )]
        ),
        ErrorCode::SourceNotFound
    );
    accepted(
        &rig,
        vec![drawn_from(
            node("component", "x", json!([]), "n-3"),
            &item_id("n-1"),
            1,
        )],
    );
    assert_eq!(
        sources_of(&rig, &item_id("n-3"), None)[0].state,
        CitationState::SourceDeleted
    );
}

/// Batches that reach the writer together are committed as one group. A
/// later batch of the group may cite a version an earlier batch of it
/// wrote, even one that a batch between them has already replaced: the
/// value is read from the record that waits to be appended.
#[test]
fn a_batch_cites_a_version_an_earlier_batch_of_its_group_wrote() {
    let rig = seeded();
    accepted(&rig, vec![node("person", "ada", display("Ada"), "n-1")]);
    let answers = rig.together(vec![
        (None, node("person", "ada", display("Ada L."), "n-x")),
        (None, node("person", "ada", display("Ada K."), "n-y")),
        (
            None,
            drawn_from(
                node("component", "billing", json!([]), "n-2"),
                &item_id("n-1"),
                2,
            ),
        ),
    ]);
    assert!(
        answers
            .iter()
            .all(|answer| matches!(answer, SubmitResult::Applied { .. })),
        "{answers:?}"
    );
    let row = sources_of(&rig, &item_id("n-2"), None).remove(0);
    assert_eq!(
        (row.version.get(), row.state, row.latest_version.get()),
        (2, CitationState::Stale, 3)
    );
}

/// A page of versions is bounded and resumes from the cursor it hands out;
/// a page exactly as long as the list is the whole list.
#[test]
fn a_page_of_versions_resumes_from_its_cursor() {
    let rig = versioned();
    // A page holds from one version to the most a list read gives.
    for (limit, admitted) in [(0, false), (1, true), (200, true), (201, false)] {
        let page = wait(list_versions(
            rig.view().as_ref(),
            &by_id("n-1"),
            None,
            Some(limit),
            None,
        ));
        match page {
            Ok(_) => assert!(admitted, "a limit of {limit} is refused"),
            Err(error) => {
                assert!(!admitted, "a limit of {limit} is admitted");
                assert_eq!(error.code, ErrorCode::LimitTooLarge);
            }
        }
    }
    // A page of two, then the rest from the cursor it hands out.
    let ItemHistoryResult::Served {
        entries,
        partial,
        next,
        ..
    } = versions(&rig, &by_id("n-1"), None, Some(2))
    else {
        panic!("a page is served");
    };
    assert_eq!(
        (entries.len(), partial, next.as_ref().map(|next| next.get())),
        (2, true, Some(2))
    );
    let ItemHistoryResult::Served {
        entries, partial, ..
    } = versions(&rig, &by_id("n-1"), Some(2), Some(2))
    else {
        panic!("the rest is served");
    };
    assert_eq!(
        (
            entries
                .iter()
                .map(|entry| entry.version.get())
                .collect::<Vec<_>>(),
            partial
        ),
        (vec![1], false)
    );

    // A page exactly as long as the list is the whole list.
    let ItemHistoryResult::Served {
        entries,
        partial,
        next,
        ..
    } = versions(&rig, &by_id("n-1"), None, Some(3))
    else {
        panic!("the whole list is served");
    };
    assert_eq!((entries.len(), partial, next.is_none()), (3, false, true));
}
