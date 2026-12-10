//! The same history on every composition answers every read the same.
//!
//! Property guarded: changing the backends under the data plane changes no
//! answer. One generated history is committed through each composition (the
//! in-memory reference, the file directory, the SQLite database); after
//! every few commits each kind of read is asked of each of them, and the
//! answers must be equal one by one, as must every answer a write got and,
//! at the end, every byte of the logs. There are two kinds of history: one
//! of texts and media at paths, and one of structure (declared types, nodes
//! and edges written in batches, and their deletions).
//!
//! This holds because the key layout and the fold exist once and a backend
//! only keeps bytes in order. What turns it red is a backend that does not:
//! the last test puts one whose scan takes its end in beside the reference
//! and requires the comparison to notice.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

mod common;

use std::any::Any;
use std::sync::Arc;

use common::graph::{declaration, display, drawn_from, drop_item, edge, keyed, node};
use common::mem::{
    Driver, MemContent, MemLog, MemStates, StateFault, item_id, path, tenant, version, wait,
};
use common::{MEDIA_COUNT, Model, Outcome, PATHS, STEPS, Vocabulary, generate};
use engram_contract::{
    ItemId, ItemRef, KeyRef, LineageDirection, NodeKey, NodeRef, Position, SubmitResult, TypeName,
    WalkDirection,
};
use engram_data::graph::{list_nodes, list_types, read_node};
use engram_data::lineage::item_lineage;
use engram_data::ports::{LogStore, StateStore};
use engram_data::search::{LiteralQuery, search_literal};
use engram_data::walk::{Walk, walk};
use engram_data::{
    Address, ReadError, Source, Stores, WriterLimits, list_items, list_versions, read_text,
    stat_media, state, structure,
};
use engram_kernel::{Batch, Envelope, Ref};
use engram_store_fs::{FileLog, FileState};
use engram_store_sqlite::{Database, SqliteLog, SqliteState};
use serde::Serialize;
use serde_json::{Value, json};

/// How many histories one run commits.
const SEEDS: u64 = 6;

/// One set of backends with a tenant running on it.
struct Composition {
    name: &'static str,
    log: Arc<dyn LogStore>,
    states: Arc<dyn StateStore>,
    driver: Driver,
    /// What the backends live in, removed when the composition goes.
    _kept: Box<dyn Any>,
}

impl Composition {
    fn start(
        name: &'static str,
        log: Arc<dyn LogStore>,
        states: Arc<dyn StateStore>,
        kept: Box<dyn Any>,
    ) -> Self {
        let driver = Driver::start(
            Stores {
                log: Arc::clone(&log),
                states: Arc::clone(&states),
                // The media bytes are fixtures; the content role is not what
                // is compared here.
                content: Some(Arc::new(MemContent::with_fixtures(MEDIA_COUNT))),
                projector: None,
            },
            1024,
            WriterLimits::default(),
            0,
        );
        Self {
            name,
            log,
            states,
            driver,
            _kept: kept,
        }
    }

    fn reference() -> Self {
        Self::on_memory("reference", MemStates::default())
    }

    fn on_memory(name: &'static str, states: MemStates) -> Self {
        Self::start(
            name,
            Arc::new(MemLog::default()),
            Arc::new(states),
            Box::new(()),
        )
    }

    fn file() -> Self {
        let dir = tempfile::tempdir().unwrap();
        Self::start(
            "file",
            Arc::new(FileLog::new(dir.path())),
            Arc::new(FileState::new(dir.path())),
            Box::new(dir),
        )
    }

    fn sqlite() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let database = Database::open(dir.path().join("engram.db")).unwrap();
        Self::start(
            "sqlite",
            Arc::new(SqliteLog::new(Arc::clone(&database))),
            Arc::new(SqliteState::new(database)),
            Box::new(dir),
        )
    }
}

/// An answer in a form two compositions can be compared in.
fn said<T: Serialize>(answer: Result<T, ReadError>) -> Value {
    match answer {
        Ok(answer) => serde_json::to_value(answer).unwrap(),
        Err(error) => json!({ "refused": error.code.to_string() }),
    }
}

/// Every kind of read, asked of one composition: a label and the answer.
/// `ids` are the item ids minted so far, each with its latest version.
fn answers(composition: &Composition, ids: &[(String, u64)]) -> Vec<(String, Value)> {
    let tenant = tenant();
    let view = wait(composition.states.view(&tenant)).unwrap();
    let view = view.as_ref();
    let source = Source {
        tenant: &tenant,
        view,
        log: composition.log.as_ref(),
    };
    let mut answers = vec![("watermark".to_owned(), json!(view.watermark().0))];
    let mut answer = |label: String, value: Value| answers.push((label, value));

    for at in PATHS {
        let address = Address::Path(path(at));
        answer(
            format!("text at {at}"),
            said(wait(read_text(&source, &address, None))),
        );
        answer(
            format!("media at {at}"),
            said(wait(stat_media(&source, &address, None))),
        );
    }
    for (id, latest) in ids {
        let item = |at: Option<u64>| Address::Item {
            item_id: item_id(id),
            version: at.map(version),
        };
        // Every version: the current one from the state, the past ones from
        // the log, and one that does not exist.
        for at in 1..=latest + 1 {
            answer(
                format!("text of {id} at version {at}"),
                said(wait(read_text(&source, &item(Some(at)), None))),
            );
        }
        // Versions, newest first: the first page, and the page before a
        // cursor.
        for (cursor, limit) in [(None, 2), (Some(2), 2), (Some(*latest), 64)] {
            let before = cursor.map(version);
            answer(
                format!("versions of {id} before {cursor:?} limit {limit}"),
                said(wait(list_versions(
                    view,
                    &item(None),
                    before.as_ref(),
                    Some(limit),
                    None,
                ))),
            );
        }
        for direction in [LineageDirection::Sources, LineageDirection::Derived] {
            answer(
                format!("lineage of {id}, {direction:?}"),
                said(wait(item_lineage(
                    &source,
                    &item(None),
                    direction,
                    None,
                    Some(50),
                    None,
                ))),
            );
        }
    }
    // Listings: whole, under a prefix, in pages, after a cursor.
    for (prefix, cursor, limit) in [
        ("", None, 200),
        ("dir/", None, 1),
        ("", Some("a.md"), 2),
        ("", Some("dir/c.md"), 2),
        ("b", None, 5),
    ] {
        let after = cursor.map(path);
        answer(
            format!("list {prefix:?} after {cursor:?} limit {limit}"),
            said(wait(list_items(
                view,
                prefix,
                None,
                after.as_ref(),
                Some(limit),
                None,
            ))),
        );
    }
    for text in ["body", "+", "é"] {
        let query = LiteralQuery {
            text: text.to_owned(),
            prefix: None,
            origin: None,
            cursor: None,
            limit: 3,
        };
        answer(
            format!("search {text:?}"),
            said(wait(search_literal(view, &query, None))),
        );
    }
    answers
}

/// The log as the port gives it back: each record's position and bytes.
fn log_of(composition: &Composition) -> Vec<(u64, Vec<u8>, String)> {
    wait(
        composition
            .log
            .read(&tenant(), Position::from(1u64), usize::MAX / 2),
    )
    .unwrap()
    .iter()
    .map(|record| {
        (
            record.position().0,
            record.bytes().to_vec(),
            record.checksum().to_string(),
        )
    })
    .collect()
}

/// Commit one generated history through every composition and compare, the
/// first one being the one the others are held to. `None` when they never
/// differ; else where they first do.
fn first_difference(seed: u64, compositions: &[Composition]) -> Option<String> {
    let mut model = Model::default();
    // Model item number to the minted item id. Every composition mints the
    // same ids, because each mints in order from the same start.
    let mut ids: Vec<String> = Vec::new();
    let ops = generate(seed, STEPS, Vocabulary::Lineage);
    for (step, op) in ops.iter().enumerate() {
        let context = format!("seed {seed} step {step} {op:?}");
        let written: Vec<Value> = compositions
            .iter()
            .map(|composition| {
                serde_json::to_value(composition.driver.drive(&model, &ids, op)).unwrap()
            })
            .collect();
        for (composition, answer) in compositions.iter().zip(&written).skip(1) {
            if *answer != written[0] {
                return Some(format!(
                    "{context}: the write answered {answer} on {} and {} on {}",
                    composition.name, written[0], compositions[0].name
                ));
            }
        }
        if let Outcome::Applied { item, .. } = model.apply(op)
            && item == ids.len()
        {
            ids.push(
                written[0]["receipt"]["item_id"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            );
        }

        if step % 5 == 4 || step + 1 == ops.len() {
            let known: Vec<(String, u64)> = ids
                .iter()
                .enumerate()
                .map(|(item, id)| (id.clone(), model.latest(item)))
                .collect();
            let expected = answers(&compositions[0], &known);
            for composition in &compositions[1..] {
                let found = answers(composition, &known);
                assert_eq!(found.len(), expected.len(), "{context}");
                for ((label, found), (_, expected)) in found.iter().zip(&expected) {
                    if found != expected {
                        return Some(format!(
                            "{context}: {label} answered {found} on {} and {expected} on {}",
                            composition.name, compositions[0].name
                        ));
                    }
                }
            }
        }
    }
    let expected = log_of(&compositions[0]);
    compositions[1..]
        .iter()
        .find(|composition| log_of(composition) != expected)
        .map(|composition| {
            format!(
                "seed {seed}: the log of {} is not the log of {}",
                composition.name, compositions[0].name
            )
        })
}

#[test]
fn every_composition_answers_every_read_the_same() {
    let mut reads = 0;
    for seed in 0..SEEDS {
        let compositions = [
            Composition::reference(),
            Composition::file(),
            Composition::sqlite(),
        ];
        assert_eq!(first_difference(seed, &compositions), None);
        // The comparison compared something: the history left items behind
        // and the logs are not empty.
        reads += log_of(&compositions[0]).len();
    }
    assert!(reads > 100, "only {reads} records were committed");
}

/// The comparison notices a backend that does not keep to the port: one
/// whose scan takes its end in, and one whose descending scan ascends,
/// each beside the reference.
#[test]
fn a_backend_that_breaks_the_port_answers_differently() {
    for fault in [
        StateFault::ScanIncludesEnd,
        StateFault::ScanIgnoresDirection,
    ] {
        let noticed = (0..SEEDS).any(|seed| {
            let compositions = [
                Composition::reference(),
                Composition::on_memory("broken", MemStates::faulty(fault)),
            ];
            // A broken backend may also fail outright; that is noticed too.
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                first_difference(seed, &compositions)
            }))
            .map_or(true, |difference| difference.is_some())
        });
        assert!(noticed, "{fault:?} went unnoticed");
    }
}

// --- the same for structure --------------------------------------------------------

/// The keys the structure history plays on.
const PEOPLE: [&str; 4] = ["ada", "bob", "cy", "dee"];
const PARTS: [&str; 2] = ["billing", "search"];

fn key_ref(node_type: &str, key: &str) -> NodeRef {
    NodeRef::KeyRef(KeyRef {
        type_: TypeName::try_from(node_type).unwrap(),
        key: NodeKey::try_from(key).unwrap(),
    })
}

/// The reads of one identifier: the item at several versions, its version
/// list and its lineage both ways.
fn item_answers(source: &Source<'_>, id: &str) -> Vec<(String, Value)> {
    let view = source.view;
    let mut answers = Vec::new();
    let mut answer = |label: String, value: Value| answers.push((label, value));
    let by_id = NodeRef::ItemRef(ItemRef { id: item_id(id) });
    // The current version, two earlier ones and one that never was.
    for at in [None, Some(1), Some(2), Some(99)] {
        let at_version = at.map(version);
        answer(
            format!("item {id} at {at:?}"),
            said(wait(read_node(source, &by_id, at_version.as_ref(), None))),
        );
    }
    let address = Address::Item {
        item_id: item_id(id),
        version: None,
    };
    // Versions, newest first: the first page, and the page before a
    // cursor, which is where a scan's far end shows.
    for cursor in [None, Some(2)] {
        let before = cursor.map(version);
        answer(
            format!("versions of {id} before {cursor:?}"),
            said(wait(list_versions(
                view,
                &address,
                before.as_ref(),
                Some(3),
                None,
            ))),
        );
    }
    for direction in [LineageDirection::Sources, LineageDirection::Derived] {
        answer(
            format!("lineage of {id}, {direction:?}"),
            said(wait(item_lineage(
                source,
                &address,
                direction,
                None,
                Some(50),
                None,
            ))),
        );
    }
    answers
}

/// Every read of structure, asked of one composition: a label and the
/// answer. `minted` are the identifiers the history handed out so far,
/// whether or not the write that carried them was accepted.
fn structure_answers(composition: &Composition, minted: &[String]) -> Vec<(String, Value)> {
    let tenant = tenant();
    let view = wait(composition.states.view(&tenant)).unwrap();
    let view = view.as_ref();
    let source = Source {
        tenant: &tenant,
        view,
        log: composition.log.as_ref(),
    };
    let mut answers = vec![("watermark".to_owned(), json!(view.watermark().0))];
    let mut answer = |label: String, value: Value| answers.push((label, value));

    answer("types".to_owned(), said(wait(list_types(view, None))));
    // Listings: whole, in pages, under a prefix, after a cursor, and of
    // types that have no node or are not declared.
    for (node_type, prefix, cursor, limit) in [
        ("person", None, None, 200),
        ("person", None, None, 2),
        ("person", Some("b"), None, 2),
        ("person", None, Some("bob"), 2),
        ("component", None, None, 1),
        ("team", None, None, 5),
        ("knows", None, None, 5),
    ] {
        answer(
            format!("nodes of {node_type} with {prefix:?} after {cursor:?} limit {limit}"),
            said(wait(list_nodes(
                view,
                node_type,
                prefix,
                cursor,
                Some(limit),
                None,
            ))),
        );
    }
    let knows = [TypeName::try_from("knows").unwrap()];
    for key in PEOPLE {
        let from = key_ref("person", key);
        answer(
            format!("person {key}"),
            said(wait(read_node(&source, &from, None, None))),
        );
        // Walks: each way, to each depth, all edge types and one, whole and
        // cut short by the edge bound.
        for (direction, depth, limit, edge_types) in [
            (WalkDirection::Out, 1, 50, &[][..]),
            (WalkDirection::In, 2, 50, &[][..]),
            (WalkDirection::Both, 3, 200, &[][..]),
            (WalkDirection::Both, 3, 2, &[][..]),
            (WalkDirection::Out, 3, 50, &knows[..]),
        ] {
            let asked = Walk {
                from: &from,
                edge_types,
                direction: Some(direction),
                depth: Some(depth),
                limit: Some(limit),
            };
            answer(
                format!(
                    "walk from {key} {direction:?} depth {depth} limit {limit} along {}",
                    edge_types.len()
                ),
                said(wait(walk(view, asked, None))),
            );
        }
    }
    for id in minted {
        answers.extend(item_answers(&source, id));
    }
    answers
}

/// The node the reference composition holds at a key now, for a deletion
/// that has to name an identifier.
fn node_held(reference: &Composition, key: &str) -> Option<ItemId> {
    let view = wait(reference.states.view(&tenant())).unwrap();
    let view = view.as_ref();
    let person = wait(state::schema(view)).unwrap().find("person")?.number;
    wait(structure::node_at(view, person, key)).unwrap()
}

/// The `knows` edge the reference composition holds between two keys now.
fn edge_held(reference: &Composition, first: &str, second: &str) -> Option<ItemId> {
    let (from, to) = (node_held(reference, first)?, node_held(reference, second)?);
    let view = wait(reference.states.view(&tenant())).unwrap();
    let view = view.as_ref();
    let knows = wait(state::schema(view)).unwrap().find("knows")?.number;
    wait(structure::edge_at(view, knows, &from, &to)).unwrap()
}

/// One envelope of the structure history. `pick` draws the next number
/// below a bound; `minted` is the identifier the envelope takes if it
/// creates an item. `None` when the step would delete what is not there.
fn structure_envelope(
    pick: &mut impl FnMut(u64) -> usize,
    reference: &Composition,
    note: &ItemId,
    minted: &str,
) -> Option<Envelope> {
    let first = PEOPLE[pick(4)];
    let second = PEOPLE[pick(4)];
    let part = PARTS[pick(2)];
    Some(match pick(12) {
        0 | 1 => node("person", first, display(minted), minted),
        2 => drawn_from(node("person", first, display(first), minted), note, 1),
        3 => node("component", part, json!([]), minted),
        4 | 5 => edge(
            "knows",
            keyed("person", first),
            keyed("person", second),
            minted,
        ),
        6 => drawn_from(
            edge(
                "owns",
                keyed("person", first),
                keyed("component", part),
                minted,
            ),
            note,
            1,
        ),
        7 => edge(
            "knows",
            keyed("person", first),
            Ref::Item(note.clone()),
            minted,
        ),
        8 => drop_item(&node_held(reference, first)?),
        9 => drop_item(&edge_held(reference, first, second)?),
        // A relaxation of a type that nodes already have, and a new type.
        10 => declaration(
            "person",
            json!({"form": "type", "kind": "node", "fields": [
                {"name": "display", "value": "text"},
                {"name": "nick", "value": "text"}
            ]}),
        ),
        _ => declaration("team", json!({"form": "type", "kind": "node"})),
    })
}

/// What a history of structure came to, counted over every composition's
/// first: how many batches were applied, refused, and left things as they
/// were.
#[derive(Default)]
struct Came {
    applied: usize,
    refused: usize,
    unchanged: usize,
}

/// One batch, settled on every composition: what each answered.
fn settle_on_all(compositions: &[Composition], envelopes: &[Envelope]) -> Vec<String> {
    compositions
        .iter()
        .map(|composition| {
            let batch = Batch {
                envelopes: envelopes.to_vec(),
            };
            format!("{:?}", wait(composition.driver.writer.settle(None, &batch)))
        })
        .collect()
}

/// Every composition starts from the same note and the same four types.
/// Returns the note's identifier, which each of them minted alike.
fn structure_start(compositions: &[Composition]) -> ItemId {
    let mut notes = compositions.iter().map(|composition| {
        match composition
            .driver
            .write("notes/a.md", "Ada owns billing.", None)
        {
            SubmitResult::Applied { receipt } => receipt.item_id,
            other => panic!("{other:?}"),
        }
    });
    let note = notes.next().unwrap();
    assert!(
        notes.all(|other| other == note),
        "every composition mints alike"
    );
    for (name, payload) in [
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
    ] {
        settle_on_all(compositions, &[declaration(name, payload)]);
    }
    note
}

/// The first read of structure that a composition answers unlike the first
/// one, if any.
fn structure_read_differently(compositions: &[Composition], minted: &[String]) -> Option<String> {
    let expected = structure_answers(&compositions[0], minted);
    for composition in &compositions[1..] {
        let found = structure_answers(composition, minted);
        assert_eq!(
            found.len(),
            expected.len(),
            "every composition is asked the same reads"
        );
        for ((label, found), (_, expected)) in found.iter().zip(&expected) {
            if found != expected {
                return Some(format!(
                    "{label} answered {found} on {} and {expected} on {}",
                    composition.name, compositions[0].name
                ));
            }
        }
    }
    None
}

/// Commit one generated history of structure through every composition and
/// compare, as [`first_difference`] does for texts.
fn first_structural_difference(
    seed: u64,
    compositions: &[Composition],
    came: &mut Came,
) -> Option<String> {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut pick = move |bound: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        usize::try_from(state % bound).unwrap()
    };

    let note = structure_start(compositions);
    let mut minted = vec![String::from(note.clone())];
    for step in 0..STEPS {
        let context = format!("seed {seed} step {step}");
        let mut envelopes = Vec::new();
        for part in 0..=pick(3) {
            let name = format!("s{seed}-{step}-{part}");
            if let Some(envelope) = structure_envelope(&mut pick, &compositions[0], &note, &name) {
                envelopes.push(envelope);
                minted.push(name);
            }
        }
        if envelopes.is_empty() {
            continue;
        }
        let answered = settle_on_all(compositions, &envelopes);
        for (composition, answer) in compositions.iter().zip(&answered).skip(1) {
            if *answer != answered[0] {
                return Some(format!(
                    "{context}: the write answered {answer} on {} and {} on {}",
                    composition.name, answered[0], compositions[0].name
                ));
            }
        }
        match answered[0].split_whitespace().next() {
            Some("Applied") => came.applied += 1,
            Some("Rejected") => came.refused += 1,
            Some("Unchanged") => came.unchanged += 1,
            other => panic!("{context}: the write answered {other:?}"),
        }

        if (step % 5 == 4 || step + 1 == STEPS)
            && let Some(difference) = structure_read_differently(compositions, &minted)
        {
            return Some(format!("{context}: {difference}"));
        }
    }
    let expected = log_of(&compositions[0]);
    compositions[1..]
        .iter()
        .find(|composition| log_of(composition) != expected)
        .map(|composition| {
            format!(
                "seed {seed}: the log of {} is not the log of {}",
                composition.name, compositions[0].name
            )
        })
}

#[test]
fn every_composition_answers_every_read_of_structure_the_same() {
    let mut came = Came::default();
    for seed in 0..SEEDS {
        let compositions = [
            Composition::reference(),
            Composition::file(),
            Composition::sqlite(),
        ];
        assert_eq!(
            first_structural_difference(seed, &compositions, &mut came),
            None
        );
    }
    // The histories met what the comparison is about: writes that landed,
    // writes that were refused, and writes that changed nothing.
    assert!(
        came.applied > 60 && came.refused > 20 && came.unchanged > 0,
        "applied {}, refused {}, unchanged {}",
        came.applied,
        came.refused,
        came.unchanged
    );
}

/// The comparison of structure notices a backend that breaks the port, as
/// the comparison of texts does: the listings and the walks are scans.
#[test]
fn a_backend_that_breaks_the_port_answers_structure_differently() {
    for fault in [
        StateFault::ScanIncludesEnd,
        StateFault::ScanIgnoresDirection,
    ] {
        let noticed = (0..SEEDS).any(|seed| {
            let compositions = [
                Composition::reference(),
                Composition::on_memory("broken", MemStates::faulty(fault)),
            ];
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                first_structural_difference(seed, &compositions, &mut Came::default())
            }))
            .map_or(true, |difference| difference.is_some())
        });
        assert!(noticed, "{fault:?} went unnoticed");
    }
}
