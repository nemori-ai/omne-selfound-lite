//! The same history on every composition answers every read the same.
//!
//! Property guarded: changing the backends under the data plane changes no
//! answer. One generated history is committed through each composition (the
//! in-memory reference, the file directory, the SQLite database); after
//! every few commits each kind of read is asked of each of them, and the
//! answers must be equal one by one, as must every answer a write got and,
//! at the end, every byte of the logs.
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

use common::mem::{
    Driver, MemContent, MemLog, MemStates, StateFault, item_id, path, tenant, version, wait,
};
use common::{MEDIA_COUNT, Model, Outcome, PATHS, STEPS, Vocabulary, generate};
use engram_contract::{LineageDirection, Position};
use engram_data::lineage::item_lineage;
use engram_data::ports::{LogStore, StateStore};
use engram_data::search::{LiteralQuery, search_literal};
use engram_data::{
    Address, ReadError, Source, Stores, WriterLimits, list_items, list_versions, read_text,
    stat_media,
};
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
