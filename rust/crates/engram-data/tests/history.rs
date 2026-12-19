//! The version list is a fold of the log.
//!
//! Property guarded: V-4 (versions are contiguous: one row per accepted
//! change, numbered 1 to n) and V-6 (the list is rebuilt from the log alone;
//! the current state is a cache of that fold). Each test names what turns it
//! red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

mod common;

use std::sync::atomic::Ordering;

use common::mem::{MemStates, Rig, applied, attribution, item_id, path, tenant, version, wait};
use common::picture::{Picture, picture};
use common::{Change as ModelChange, Model, Outcome, SEEDS, STEPS, Vocabulary, generate, wire};
use engram_conformance::writes::{MutationKind, Payload, Typed};
use engram_contract::{Position, SubmitResult};
use engram_data::ports::{LoadError, StateStore};
use engram_data::state::{Change, VersionRow};
use engram_data::{ItemKind, catch_up};
use engram_kernel::{Batch, Envelope};

fn rows(state: &Picture, id: &str) -> Vec<VersionRow> {
    state.history[&item_id(id)].rows.clone()
}

/// One row per accepted write, carrying where it was committed and who asked.
/// Dropping the row push from the fold, or taking the position from anywhere
/// but the record, turns this red.
#[test]
fn every_accepted_write_adds_one_row() {
    let rig = Rig::new();
    let receipt = applied(rig.write("notes/a.md", "one", None));
    applied(rig.write("notes/b.md", "other", None));
    applied(rig.append("notes/a.md", " two"));
    applied(rig.write("notes/a.md", "three", None));

    let state = rig.snapshot();
    let id = receipt.item_id.to_string();
    let rows = rows(&state, &id);
    assert_eq!(state.history[&item_id(&id)].kind, ItemKind::Text);
    assert_eq!(
        rows.iter()
            .map(|row| (row.version.get(), row.position.0, row.change))
            .collect::<Vec<_>>(),
        [
            (1, 1, Change::Created),
            (2, 3, Change::Written),
            (3, 4, Change::Written)
        ]
    );
    assert_eq!(
        rows.iter()
            .map(|row| row.intent.as_str())
            .collect::<Vec<_>>(),
        ["tool:text_write", "tool:text_append", "tool:text_write"]
    );
    for row in &rows {
        assert_eq!(row.path, path("notes/a.md"));
        assert_eq!(row.initiated_by, "agent-a");
        assert_eq!(row.occurred_at, "unix:1");
    }
}

/// A rejected write leaves no row. Recording rows before the verdict would
/// turn this red.
#[test]
fn a_rejected_write_adds_no_row() {
    let rig = Rig::new();
    let receipt = applied(rig.write("notes/a.md", "one", None));
    assert!(matches!(
        rig.write("notes/a.md", "two", Some(7)),
        SubmitResult::Rejected { .. }
    ));
    assert_eq!(rows(&rig.snapshot(), &receipt.item_id.to_string()).len(), 1);
}

/// Two envelopes in one record each keep their own attribution: the row of
/// an effect names the envelope that caused it. Reading every row's
/// attribution from the first envelope turns this red.
#[test]
fn two_envelopes_in_one_record_keep_their_own_attribution() {
    let rig = Rig::new();
    let envelope = |at: &str, who: &str| {
        Envelope::from(Typed {
            kind: MutationKind::TextPut,
            item_id: item_id(&rig.writer.mint_item_id()),
            path: path(at),
            payload: Payload::Text {
                body: format!("by {who}"),
                derivation: None,
            },
            based_on: None,
            attribution: attribution(who, &format!("intent of {who}")),
        })
    };
    let result = wait(rig.writer.submit(
        None,
        &Batch {
            envelopes: vec![envelope("a.md", "alice"), envelope("b.md", "bob")],
        },
        &owner(),
    ));
    applied(result);

    let state = rig.snapshot();
    for (at, who) in [("a.md", "alice"), ("b.md", "bob")] {
        let (reference, _) = state.item_at(&path(at)).unwrap();
        let row = &state.history[&reference.item_id].rows[0];
        assert_eq!(row.initiated_by, who);
        assert_eq!(row.intent, format!("intent of {who}"));
        assert_eq!(row.position.0, 1);
    }
}

/// After any sequence, every item's rows are numbered 1 to n, agree with the
/// reference model on change and path, and the path table points at exactly
/// the live items. Letting a write skip its row, or reuse a version, turns
/// this red.
#[test]
fn any_sequence_leaves_contiguous_rows_that_match_the_model() {
    for seed in 0..SEEDS {
        let rig = Rig::new();
        let mut model = Model::default();
        // Model item number to the item id the committer minted for it.
        let mut ids: Vec<String> = Vec::new();
        for (step, op) in generate(seed, STEPS, Vocabulary::Full).iter().enumerate() {
            let result = rig.drive(&model, &ids, op);
            let expected = model.apply(op);
            let context = format!("seed {seed} step {step} {op:?}");
            match (&result, &expected) {
                (SubmitResult::Applied { receipt }, Outcome::Applied { item, version }) => {
                    if *item == ids.len() {
                        ids.push(receipt.item_id.to_string());
                    }
                    assert_eq!(receipt.item_id.to_string(), ids[*item], "{context}");
                    assert_eq!(receipt.version.get(), *version, "{context}");
                }
                (
                    SubmitResult::Unchanged {
                        item_id, version, ..
                    },
                    Outcome::Unchanged { item, version: at },
                ) => {
                    assert_eq!(item_id.to_string(), ids[*item], "{context}");
                    assert_eq!(version.get(), *at, "{context}");
                }
                (SubmitResult::Rejected { violations, .. }, Outcome::Rejected(code)) => {
                    assert_eq!(violations.len(), 1, "{context}");
                    assert_eq!(violations[0].code.to_string(), *code, "{context}");
                }
                other => panic!("{context}: {other:?}"),
            }

            let state = rig.snapshot();
            assert_eq!(state.history.len(), model.items.len(), "{context}");
            for (item, versions) in model.items.iter().enumerate() {
                let rows = rows(&state, &ids[item]);
                assert_eq!(rows.len(), versions.len(), "{context}");
                for (index, (row, expected)) in rows.iter().zip(versions).enumerate() {
                    assert_eq!(row.version.get(), wire(index) + 1, "{context}");
                    assert_eq!(row.path.to_string(), expected.path, "{context}");
                    let change = match expected.change {
                        ModelChange::Created => Change::Created,
                        ModelChange::Written => Change::Written,
                        ModelChange::Moved => Change::Moved,
                        ModelChange::Deleted => Change::Deleted,
                    };
                    assert_eq!(row.change, change, "{context}");
                }
            }
            let paths: Vec<(String, String, u64)> = state
                .items_by_path
                .iter()
                .map(|(path, reference)| {
                    (
                        path.to_string(),
                        reference.item_id.to_string(),
                        reference.version.get(),
                    )
                })
                .collect();
            let expected_paths: Vec<(String, String, u64)> = model
                .paths
                .iter()
                .map(|(path, item)| ((*path).to_owned(), ids[*item].clone(), model.latest(*item)))
                .collect();
            assert_eq!(paths, expected_paths, "{context}");
            assert_eq!(state.items.len(), model.paths.len(), "{context}");
        }
    }
}

/// Folding the whole log again gives the state the running process holds.
/// Anything the fold takes from outside the record turns this red.
#[test]
fn refolding_the_log_reproduces_the_running_state() {
    for seed in 0..SEEDS {
        let rig = Rig::new();
        let mut model = Model::default();
        for op in &generate(seed, STEPS, Vocabulary::Full) {
            rig.drive(&model, &[], op);
            model.apply(op);
        }
        assert!(rig.refold().raw == rig.snapshot().raw, "seed {seed}");
    }
}

fn written_rig() -> Rig {
    let rig = Rig::new();
    applied(rig.write("notes/a.md", "one", None));
    applied(rig.append("notes/a.md", " two"));
    applied(rig.media_write("media/a.bin", 0, None));
    rig
}

/// A state behind the log is caught up from its own watermark, not from
/// position 1, and ends as the state the running process holds. Folding
/// again what was folded before, or stopping short of the head, turns this
/// red.
#[test]
fn a_state_behind_the_log_is_caught_up_from_its_watermark() {
    let rig = Rig::new();
    applied(rig.write("notes/a.md", "one", None));
    let behind = MemStates::default();
    assert_eq!(
        wait(catch_up(&tenant(), rig.log.as_ref(), &behind, &rig.keyring))
            .unwrap()
            .0,
        1
    );
    applied(rig.append("notes/a.md", " two"));
    applied(rig.media_write("media/a.bin", 0, None));

    assert_eq!(
        wait(catch_up(&tenant(), rig.log.as_ref(), &behind, &rig.keyring))
            .unwrap()
            .0,
        3
    );
    assert_eq!(
        behind.applies.load(Ordering::SeqCst),
        2,
        "one apply per redo, the second for positions 2 and 3 only"
    );
    let view = wait(behind.view(&tenant())).unwrap();
    assert_eq!(wait(picture(view.as_ref())).raw, rig.snapshot().raw);
}

/// The log is the commit point. A write whose record is appended and whose
/// writes the state then refuses is still applied: its receipt warns that
/// the state is behind, and nothing reads it yet. The next write redoes it
/// from the log before deciding, and while the state cannot be caught up a
/// write is refused as not caught up with nothing appended. Answering the
/// first write as failed, or deciding the next one against the state that
/// is behind, turns this red.
#[test]
fn a_write_the_state_did_not_take_is_redone_before_the_next_one() {
    let rig = Rig::new();
    applied(rig.write("notes/a.md", "one", None));

    rig.states.failing.store(true, Ordering::SeqCst);
    let receipt = applied(rig.write("notes/a.md", "two", Some(1)));
    assert_eq!(receipt.position.0, 2, "the record is in the log");
    let warnings: Vec<String> = receipt
        .warnings
        .iter()
        .map(|warning| warning.code.to_string())
        .collect();
    assert_eq!(warnings, ["state_behind"]);
    assert_eq!(rig.log.len(), 2, "the record is in the log");
    assert_eq!(rig.view().watermark().0, 1, "the state did not take it");

    // Still broken: the next write cannot be decided, and appends nothing.
    match rig.write("notes/a.md", "three", Some(2)) {
        SubmitResult::NotServable { code, .. } => {
            assert_eq!(code, engram_contract::ErrorCode::NotCaughtUp);
        }
        other => panic!("expected not servable, got {other:?}"),
    }
    assert_eq!(rig.log.len(), 2, "a refused write appends nothing");

    // Mended: the write is decided against the state the log folds to, so a
    // base of version 2 holds and version 1 is stale.
    rig.states.failing.store(false, Ordering::SeqCst);
    assert!(matches!(
        rig.write("notes/a.md", "stale", Some(1)),
        SubmitResult::Rejected { .. }
    ));
    let next = applied(rig.write("notes/a.md", "three", Some(2)));
    assert_eq!((next.position.0, next.version.get()), (3, 3));
    assert!(next.warnings.is_empty(), "{:?}", next.warnings);
    assert_eq!(rig.refold().raw, rig.snapshot().raw);
}

/// A state already at the log head is left alone: a redo that has nothing to
/// do applies nothing.
#[test]
fn a_state_at_the_log_head_is_not_folded_again() {
    let rig = written_rig();
    let applies = rig.states.applies.load(Ordering::SeqCst);
    let before = rig.snapshot().raw;
    assert_eq!(
        wait(catch_up(
            &tenant(),
            rig.log.as_ref(),
            rig.states.as_ref(),
            &rig.keyring
        ))
        .unwrap()
        .0,
        3
    );
    assert_eq!(rig.states.applies.load(Ordering::SeqCst), applies);
    assert_eq!(rig.snapshot().raw, before);
}

/// A state ahead of the log is a deviation the redo does not guess about:
/// that is a lost log tail, not a stale cache.
#[test]
fn a_state_ahead_of_the_log_is_refused() {
    let rig = written_rig();
    rig.states.set_watermark(99);
    assert!(matches!(
        wait(catch_up(
            &tenant(),
            rig.log.as_ref(),
            rig.states.as_ref(),
            &rig.keyring
        )),
        Err(LoadError::Maintenance(_))
    ));
}

/// A log whose record skips a version is refused while folding: the list
/// would have a hole. Removing the version check from the fold turns this
/// red.
#[test]
fn a_record_that_skips_a_version_stops_the_fold() {
    let rig = written_rig();
    rig.log.tamper(1, |record| {
        for effect in &mut record.effects {
            if let engram_data::RecordedEffect::PutNode {
                version: stored, ..
            } = effect
            {
                *stored = version(5);
            }
        }
    });
    let error = wait(catch_up(
        &tenant(),
        rig.log.as_ref(),
        &MemStates::default(),
        &rig.keyring,
    ))
    .unwrap_err();
    match error {
        LoadError::Maintenance(message) => assert!(message.contains("version"), "{message}"),
        other => panic!("expected maintenance, got {other:?}"),
    }
}

/// One batch can write an item and append to it: the record then carries
/// versions 1 and 2 of the same item, and folding the log again must accept
/// them in order. Counting the item's versions once per record instead of
/// once per effect turns this red.
#[test]
fn one_record_can_carry_two_versions_of_one_item() {
    let rig = Rig::new();
    let write = rig.envelope(
        MutationKind::TextPut,
        "notes/a.md",
        Payload::Text {
            body: "one".to_owned(),
            derivation: None,
        },
        None,
        "tool:text_write",
    );
    let append = rig.envelope(
        MutationKind::TextAppend,
        "notes/a.md",
        Payload::TextAppend {
            addition: " two".to_owned(),
            derivation: None,
        },
        None,
        "tool:text_append",
    );
    let receipt = applied(wait(rig.writer.submit(
        None,
        &Batch {
            envelopes: vec![write, append],
        },
        &owner(),
    )));

    let refolded = rig.refold();
    let rows = rows(&refolded, &receipt.item_id.to_string());
    assert_eq!(
        rows.iter()
            .map(|row| (
                row.version.get(),
                row.position.0,
                row.change,
                row.intent.as_str()
            ))
            .collect::<Vec<_>>(),
        [
            (1, 1, Change::Created, "tool:text_write"),
            (2, 1, Change::Written, "tool:text_append")
        ]
    );
}

// --- move and delete records ------------------------------------------------
//
// The decision kernel does not produce these yet. The records below are
// spelled the way the commit path will spell them, appended to the log, and
// folded again: what is pinned is how the fold reads them.

fn push(rig: &Rig, effect: engram_data::RecordedEffect, intent: &str) {
    let position = wire(rig.log.len()) + 1;
    let (item, version) = match &effect {
        engram_data::RecordedEffect::PutNode {
            item_id, version, ..
        }
        | engram_data::RecordedEffect::DeleteNode {
            item_id, version, ..
        } => (item_id.clone(), version.clone()),
        other => panic!("these tests craft effects on items, not {other:?}"),
    };
    let record = engram_data::LogRecord {
        position,
        operation_id: None,
        fingerprint: None,
        domain: "default".to_owned(),
        schema_version: 0,
        batch: Vec::new(),
        attribution: vec![engram_data::record::AttributionRecord {
            initiated_by: "agent-a".to_owned(),
            intent: intent.to_owned(),
            occurred_at: "unix:1".to_owned(),
            parent_tx: None,
            actor_kind: None,
            on_behalf_of: None,
        }],
        effects: vec![effect],
        receipt: engram_data::record::RecordedReceipt::item(
            Position::from(position),
            None,
            item,
            version,
        ),
        reclaim: None,
    };
    rig.log.push(&record);
}

fn moved(id: &str, to: &str, at: u64, body: &str) -> engram_data::RecordedEffect {
    engram_data::RecordedEffect::PutNode {
        item_id: item_id(id),
        path: path(to),
        version: version(at),
        value: engram_data::RecordedValue::Text {
            body: body.to_owned(),
            derivations: Vec::new(),
            changed: Vec::new(),
            continued: None,
        },
        reclaimed: None,
    }
}

fn deleted(id: &str, at_path: &str, at: u64) -> engram_data::RecordedEffect {
    engram_data::RecordedEffect::DeleteNode {
        item_id: item_id(id),
        path: path(at_path),
        version: version(at),
    }
}

/// A put that gives an existing item another path is a move: the old path is
/// freed, the new one points at the same item, and the row says moved. A
/// fold that leaves the old path behind, or records the row as written,
/// turns this red.
#[test]
fn a_put_on_a_new_path_folds_as_a_move() {
    let rig = Rig::new();
    let id = applied(rig.write("a.md", "body", None)).item_id.to_string();
    applied(rig.write("other.md", "other", None));
    push(&rig, moved(&id, "dir/b.md", 2, "body"), "tool:item_move");

    let state = rig.refold();
    assert!(state.item_at(&path("a.md")).is_none());
    let (reference, item) = state.item_at(&path("dir/b.md")).unwrap();
    assert_eq!(reference.item_id, item_id(&id));
    assert_eq!(
        (item.version.get(), item.body.as_deref()),
        (2, Some("body"))
    );
    assert!(state.item_at(&path("other.md")).is_some());
    assert_eq!(
        rows(&state, &id)
            .iter()
            .map(|row| (row.change, row.path.to_string()))
            .collect::<Vec<_>>(),
        [
            (Change::Created, "a.md".to_owned()),
            (Change::Moved, "dir/b.md".to_owned())
        ]
    );
}

/// A delete removes the item from the current state, frees its path and
/// leaves a tombstone row at the path it had; the rows before it stay. A
/// fold that keeps the item current, or drops its history, turns this red.
#[test]
fn a_delete_frees_the_path_and_leaves_a_tombstone_row() {
    let rig = Rig::new();
    let id = applied(rig.write("a.md", "one", None)).item_id.to_string();
    applied(rig.append("a.md", " two"));
    push(&rig, deleted(&id, "a.md", 3), "tool:item_delete");

    let state = rig.refold();
    assert!(state.item_at(&path("a.md")).is_none());
    assert!(!state.items.contains_key(&item_id(&id)));
    let history = &state.history[&item_id(&id)];
    assert_eq!(history.kind, ItemKind::Text);
    assert_eq!(
        history
            .rows
            .iter()
            .map(|row| (row.version.get(), row.change, row.position.0))
            .collect::<Vec<_>>(),
        [
            (1, Change::Created, 1),
            (2, Change::Written, 2),
            (3, Change::Deleted, 3)
        ]
    );
    assert_eq!(history.rows[2].path, path("a.md"));
    assert_eq!(history.rows[2].intent, "tool:item_delete");
}

/// Records the fold must not accept: a delete of an item that never
/// existed, any change to an item after its tombstone (ids are never
/// reused), and a delete whose version does not follow. Each stops the load
/// by name; dropping the corresponding check turns this red.
/// A name for the case, and the records it appends after one written item.
type BrokenCase = (
    &'static str,
    fn(&str) -> Vec<(engram_data::RecordedEffect, &'static str)>,
);

#[test]
fn records_that_break_the_version_list_stop_the_fold() {
    let cases: [BrokenCase; 3] = [
        ("unknown item", |_| {
            vec![(deleted("no-such-item", "x.md", 1), "tool:item_delete")]
        }),
        ("after the tombstone", |id| {
            vec![
                (deleted(id, "a.md", 2), "tool:item_delete"),
                (moved(id, "a.md", 3, "back"), "tool:text_write"),
            ]
        }),
        ("version does not follow", |id| {
            vec![(deleted(id, "a.md", 4), "tool:item_delete")]
        }),
    ];
    for (name, records) in cases {
        let rig = Rig::new();
        let id = applied(rig.write("a.md", "one", None)).item_id.to_string();
        for (effect, intent) in records(&id) {
            push(&rig, effect, intent);
        }
        let error = wait(catch_up(
            &tenant(),
            rig.log.as_ref(),
            &MemStates::default(),
            &rig.keyring,
        ));
        assert!(
            matches!(error, Err(LoadError::Maintenance(_))),
            "{name}: {error:?}"
        );
    }
}

/// A record keeps the batch as it was asked: each envelope's kind by name,
/// what it addressed, its payload as data and the version it was based on.
/// A record with an empty batch, or one that kept the judged value in the
/// place of the request, turns this red.
#[test]
fn a_record_keeps_each_envelope_as_it_was_asked() {
    let rig = Rig::new();
    let written = applied(rig.write("notes/a.md", "one", None));
    applied(rig.write("notes/a.md", "two", Some(1)));

    let records = rig.log.records();
    assert_eq!(records.len(), 2);
    let asked: Vec<serde_json::Value> = records
        .iter()
        .flat_map(|record| record.batch.iter())
        .map(|envelope| serde_json::to_value(envelope).unwrap())
        .collect();
    let target = serde_json::json!({
        "by": "path",
        "path": "notes/a.md",
        "item_id": written.item_id,
    });
    assert_eq!(asked[0]["kind"], "text_put");
    assert_eq!(asked[0]["target"]["by"], target["by"]);
    assert_eq!(asked[0]["target"]["path"], target["path"]);
    assert_eq!(
        asked[0]["payload"],
        serde_json::json!({"form": "text", "body": "one"})
    );
    assert_eq!(asked[0]["based_on"], serde_json::Value::Null);
    assert_eq!(
        asked[1]["payload"],
        serde_json::json!({"form": "text", "body": "two"})
    );
    assert_eq!(asked[1]["based_on"], 1);
    assert!(records.iter().all(|record| record.domain == "default"));
}

/// The tenant's owner: every verb on the whole tenant.
fn owner() -> engram_data::authorize::Caller {
    engram_data::authorize::Caller::owner(
        engram_contract::TenantId::try_from("owner").expect("a tenant id"),
    )
}
