//! The writer task: commits made by one task per tenant, a group at a time.
//!
//! Properties guarded:
//!
//! - A group lands as one: its records in one append, its writes and the
//!   new watermark in one apply, positions without a gap, each batch with
//!   its own answer.
//! - Within a group a later batch is decided against what the earlier ones
//!   did, for everything the kernel asks about: the item at a path, a
//!   version that is current, a version that is past.
//! - Nobody is answered before the group is in the log. A group that does
//!   not land gives nobody a receipt; a group the state did not take keeps
//!   its receipts, and the writer accepts nothing more until the state is
//!   caught up.
//! - A writer without the tenant's lease refuses as `not_writer`; a full
//!   queue is waited on and then refused as `writer_busy`.
//! - The writer looks after its lease between groups: idle or busy it keeps
//!   the tenant, a tenant whose writer is gone is taken over unasked, and a
//!   writer that was taken over steps aside at its next renewal.
//! - A caller that stops waiting does not take its batch back.
//!
//! Each test names what turns it red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

mod common;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use common::mem::{
    Driver, MemLog, MemStates, Rig, applied, attribution, path, poll_once, tenant, version, wait,
};
use engram_conformance::writes::{CitationClaim, DerivationClaim, MutationKind, Payload};
use engram_contract::{ErrorCode, ItemId, OperationId, Receipt, SubmitResult, TenantId};
use engram_data::Answer;
use engram_data::authorize::Caller;
use engram_data::model::{Apply, Changed, Draft, Governing, LIFETIME_SECONDS};
use engram_data::{LogStore, RecordedEffect, RecordedValue, Stores, WriterLimits};
use engram_kernel::{Batch, Envelope, RangeUnit, SourceRange, Target};
use serde_json::{Map, json};

fn appends(rig: &Rig) -> u64 {
    rig.log.appends.load(Ordering::SeqCst)
}

fn positions(rig: &Rig) -> Vec<u64> {
    rig.log
        .records()
        .iter()
        .map(|record| record.position)
        .collect()
}

/// The receipt of a batch that was applied.
fn receipt(result: &SubmitResult) -> &Receipt {
    match result {
        SubmitResult::Applied { receipt } => receipt,
        other => panic!("expected applied, got {other:?}"),
    }
}

/// The code a batch was refused service with.
fn refusal(result: &SubmitResult) -> ErrorCode {
    match result {
        SubmitResult::NotServable { code, .. } => *code,
        other => panic!("expected not servable, got {other:?}"),
    }
}

/// The code a batch was rejected with.
fn rejection(result: &SubmitResult) -> ErrorCode {
    match result {
        SubmitResult::Rejected { violations, .. } => violations[0].code,
        other => panic!("expected rejected, got {other:?}"),
    }
}

/// The current body at a path, if a text is there.
fn body(rig: &Rig, at: &str) -> Option<String> {
    let state = rig.snapshot();
    state
        .item_at(&path(at))
        .and_then(|(_, item)| item.body.clone())
}

fn append_to(rig: &Rig, at: &str, addition: &str) -> Envelope {
    rig.envelope(
        MutationKind::TextAppend,
        at,
        Payload::TextAppend {
            addition: addition.to_owned(),
            derivation: None,
        },
        None,
        "tool:text_append",
    )
}

fn move_to(rig: &Rig, from: &str, to: &str) -> Envelope {
    rig.envelope(
        MutationKind::ItemMove,
        from,
        Payload::Move { to: path(to) },
        None,
        "tool:item_move",
    )
}

fn delete(rig: &Rig, at: &str) -> Envelope {
    rig.envelope(
        MutationKind::ItemDelete,
        at,
        Payload::Delete,
        None,
        "tool:item_delete",
    )
}

/// Which part of the cited version a citation names.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    Whole,
    /// Its first ten bytes.
    FirstTen,
}

/// A text at `at` derived from `source` at `cited`.
fn citing(rig: &Rig, at: &str, source: &ItemId, cited: u64, part: Part) -> Envelope {
    rig.envelope(
        MutationKind::TextPut,
        at,
        Payload::Text {
            body: "derived".to_owned(),
            derivation: Some(DerivationClaim {
                kind: "summary".to_owned(),
                processor: "agent-a".to_owned(),
                sources: vec![CitationClaim {
                    item_id: source.clone(),
                    version: version(cited),
                    range: (part == Part::FirstTen)
                        .then(|| SourceRange::new(RangeUnit::Bytes, 0, 9).unwrap()),
                    at: None,
                }],
            }),
        },
        None,
        "tool:text_write",
    )
}

fn limits(change: impl FnOnce(&mut WriterLimits)) -> WriterLimits {
    let mut limits = WriterLimits::default();
    change(&mut limits);
    limits
}

/// A rig with its own log and state and the given limits.
fn rig_with(limits: WriterLimits) -> Rig {
    Rig::over(
        Arc::new(MemLog::default()),
        Arc::new(MemStates::default()),
        1024,
        limits,
    )
}

// --- a group lands as one ----------------------------------------------------

/// Thirty-two writes that arrive together are all applied, at thirty-two
/// positions in a row in the order they arrived, each with its own receipt,
/// in one append and one apply. Committing them one by one, or answering
/// two of them with the same position, turns this red.
#[test]
fn thirty_two_writes_at_once_land_as_one_group() {
    let rig = Rig::new();
    let applies = rig.states.applies.load(Ordering::SeqCst);
    let batches = (0..32)
        .map(|n| {
            (
                None,
                rig.text(&format!("notes/{n:02}.md"), &format!("body {n}"), None),
            )
        })
        .collect();
    let answers = rig.together(batches);

    let landed: Vec<u64> = answers
        .iter()
        .map(|answer| receipt(answer).position.0)
        .collect();
    assert_eq!(landed, (1..=32).collect::<Vec<u64>>());
    let mut items: Vec<String> = answers
        .iter()
        .map(|answer| receipt(answer).item_id.to_string())
        .collect();
    items.sort();
    items.dedup();
    assert_eq!(items.len(), 32, "each batch has its own item");
    assert_eq!(appends(&rig), 1, "one append for the group");
    assert_eq!(
        rig.states.applies.load(Ordering::SeqCst) - applies,
        1,
        "one apply for the group"
    );
    assert_eq!(positions(&rig), (1..=32).collect::<Vec<u64>>());
    assert_eq!(rig.view().watermark().0, 32);
    assert_eq!(body(&rig, "notes/31.md").as_deref(), Some("body 31"));
    assert_eq!(rig.refold().raw, rig.snapshot().raw);
}

/// A group is at most the declared number of batches; what is queued beyond
/// it is the next group. Seventeen batches at a bound of eight are groups
/// of eight, eight and one: taking the whole queue at once, or one batch
/// more than the bound, turns this red.
#[test]
fn a_group_is_bounded() {
    let rig = rig_with(limits(|limits| limits.group = 8));
    let batches = (0..17)
        .map(|n| (None, rig.text(&format!("notes/{n:02}.md"), "x", None)))
        .collect();
    let answers = rig.together(batches);
    let landed: Vec<u64> = answers
        .iter()
        .map(|answer| receipt(answer).position.0)
        .collect();
    assert_eq!(landed, (1..=17).collect::<Vec<u64>>());
    assert_eq!(appends(&rig), 3, "groups of 8, 8 and 1");
}

// --- a later batch sees the earlier ones of its group -------------------------

/// The item at a path: an append finds the text a batch of the same group
/// wrote, and a base version is judged against it. Deciding every batch of
/// a group against the state before the group turns this red.
#[test]
fn a_later_batch_finds_the_item_an_earlier_one_wrote() {
    let rig = Rig::new();
    let answers = rig.together(vec![
        (None, rig.text("a.md", "one", None)),
        (None, append_to(&rig, "a.md", " two")),
        (None, rig.text("a.md", "three", Some(2))),
        (None, rig.text("a.md", "late", Some(2))),
    ]);
    assert_eq!(appends(&rig), 1, "all four were one group");
    assert_eq!(receipt(&answers[0]).version.get(), 1);
    assert_eq!(receipt(&answers[1]).version.get(), 2);
    assert_eq!(receipt(&answers[1]).item_id, receipt(&answers[0]).item_id);
    assert_eq!(receipt(&answers[2]).version.get(), 3);
    assert_eq!(rejection(&answers[3]), ErrorCode::VersionConflict);
    assert_eq!(
        positions(&rig),
        [1, 2, 3],
        "the rejected batch has no record"
    );
    assert_eq!(body(&rig, "a.md").as_deref(), Some("three"));
    // The append was built on the group's own first write: its record
    // keeps what it added, at the end of that body, on that record.
    let second = &rig.log.records()[1];
    let [
        RecordedEffect::PutNode {
            value: RecordedValue::TextPatch { base, edits, .. },
            ..
        },
    ] = &second.effects[..]
    else {
        panic!("the append is not one patch: {:?}", second.effects);
    };
    assert_eq!(base.get(), 1, "laid on the first write's record");
    assert_eq!(
        edits
            .iter()
            .map(|edit| (edit.start, edit.old_len, edit.text.as_str()))
            .collect::<Vec<_>>(),
        [(3, 0, " two")]
    );
}

/// A path an earlier batch freed, by a move or by a delete, is free to the
/// next one, and a path it took is taken. Reading paths from the state
/// before the group turns this red.
#[test]
fn a_later_batch_sees_the_paths_an_earlier_one_freed_and_took() {
    let rig = Rig::new();
    let answers = rig.together(vec![
        (None, rig.text("a.md", "first", None)),
        (None, move_to(&rig, "a.md", "b.md")),
        (None, rig.text("a.md", "second", None)),
        (None, move_to(&rig, "a.md", "b.md")),
        (None, delete(&rig, "b.md")),
        (None, append_to(&rig, "b.md", "x")),
        (None, move_to(&rig, "a.md", "a.md")),
    ]);
    assert_eq!(appends(&rig), 1, "all seven were one group");
    let first = receipt(&answers[0]).item_id.clone();
    assert_eq!(
        (
            receipt(&answers[1]).item_id.clone(),
            receipt(&answers[1]).version.get()
        ),
        (first.clone(), 2),
        "the move found the item"
    );
    let second = receipt(&answers[2]);
    assert_ne!(second.item_id, first, "the freed path holds a new item");
    assert_eq!(second.version.get(), 1);
    assert_eq!(rejection(&answers[3]), ErrorCode::PathOccupied);
    assert_eq!(
        (
            receipt(&answers[4]).item_id.clone(),
            receipt(&answers[4]).version.get()
        ),
        (first, 3),
        "the delete found the moved item"
    );
    assert_eq!(rejection(&answers[5]), ErrorCode::NotFound);
    // Already in the target state: answered at the position the group's
    // state stands at, with no record.
    match &answers[6] {
        SubmitResult::Unchanged {
            item_id,
            version,
            position,
        } => {
            assert_eq!(*item_id, second.item_id);
            assert_eq!(version.get(), 1);
            assert_eq!(position.0, 4);
        }
        other => panic!("expected unchanged, got {other:?}"),
    }
    assert_eq!(positions(&rig), [1, 2, 3, 4]);
    assert_eq!(body(&rig, "a.md").as_deref(), Some("second"));
    assert_eq!(body(&rig, "b.md"), None);
}

/// A version of an item: a citation is grounded in a version a batch of the
/// same group wrote, whether it is still the current one or was already
/// written over inside the group. The cited range fits the first body (ten
/// bytes) and not the second (three), so grounding it in the wrong version,
/// or looking for the record in the log where it is not yet, turns this
/// red.
#[test]
fn a_later_batch_cites_the_versions_an_earlier_one_wrote() {
    let rig = Rig::new();
    let source = rig.text("s.md", "first body", None);
    let engram_kernel::Target::Path { item_id: id, .. } = source.target.clone() else {
        panic!("a text write targets a path");
    };
    let answers = rig.together(vec![
        (None, source),
        (None, citing(&rig, "current.md", &id, 1, Part::FirstTen)),
        (None, rig.text("s.md", "two", None)),
        (None, citing(&rig, "past.md", &id, 1, Part::FirstTen)),
        (None, citing(&rig, "short.md", &id, 2, Part::FirstTen)),
        (None, citing(&rig, "whole.md", &id, 2, Part::Whole)),
        (None, citing(&rig, "ahead.md", &id, 3, Part::Whole)),
    ]);
    assert_eq!(appends(&rig), 1, "all seven were one group");
    assert_eq!(receipt(&answers[0]).item_id, id);
    assert!(
        matches!(answers[1], SubmitResult::Applied { .. }),
        "{:?}",
        answers[1]
    );
    assert_eq!(receipt(&answers[2]).version.get(), 2);
    assert!(
        matches!(answers[3], SubmitResult::Applied { .. }),
        "{:?}",
        answers[3]
    );
    assert_eq!(rejection(&answers[4]), ErrorCode::RangeInvalid);
    assert!(
        matches!(answers[5], SubmitResult::Applied { .. }),
        "{:?}",
        answers[5]
    );
    assert_eq!(rejection(&answers[6]), ErrorCode::SourceNotFound);
    assert_eq!(positions(&rig), [1, 2, 3, 4, 5]);
    assert_eq!(rig.refold().raw, rig.snapshot().raw);
}

/// An operation id an earlier batch of the group used answers as it would
/// from the log: the same request gets that batch's receipt, another
/// request conflicts, and neither adds a record. Looking for operation ids
/// only in the log turns this red.
#[test]
fn an_operation_id_used_earlier_in_the_group_is_on_the_books() {
    let rig = Rig::new();
    let write = rig.text("a.md", "one", None);
    let answers = rig.together(vec![
        (Some("op-1"), write.clone()),
        (Some("op-1"), write),
        (Some("op-1"), rig.text("a.md", "another", None)),
    ]);
    assert_eq!(appends(&rig), 1, "all three were one group");
    let first = receipt(&answers[0]);
    match &answers[1] {
        SubmitResult::Replayed { receipt } => {
            assert_eq!(receipt.position.0, first.position.0);
            assert_eq!(receipt.item_id, first.item_id);
        }
        other => panic!("expected replayed, got {other:?}"),
    }
    assert!(
        matches!(answers[2], SubmitResult::Conflict { .. }),
        "{:?}",
        answers[2]
    );
    assert_eq!(positions(&rig), [1]);
}

// --- the commit point ---------------------------------------------------------

/// Nobody is answered before the group's records are in the log: while the
/// append has not come back, the caller is still waiting and the log is
/// empty. Sending the receipt first and appending after turns this red.
#[test]
fn nobody_is_answered_before_the_append_lands() {
    let rig = Rig::new();
    let batch = Batch {
        envelopes: vec![rig.text("a.md", "one", None)],
    };
    wait(async {
        let appending = rig.log.gate.lock().await;
        let mut answer = Box::pin(rig.writer.submit(None, &batch, &OWNER));
        for _ in 0..8 {
            assert!(
                poll_once(&mut answer).await.is_none(),
                "answered while the append has not landed"
            );
            tokio::task::yield_now().await;
        }
        assert_eq!(rig.log.len(), 0);
        drop(appending);
        assert_eq!(receipt(&answer.await).position.0, 1);
    });
    assert_eq!(rig.log.len(), 1);
}

/// A group whose records do not land gives nobody a receipt: every batch
/// that was accepted, and every batch decided against what the group would
/// have written, is refused. An answer that never depended on the group
/// stands: the receipt of a request already in the log. Nothing is left
/// behind, and the next group lands at the position this one would have.
/// Answering from the group's records although they are not in the log
/// turns this red.
#[test]
fn a_group_that_does_not_land_gives_nobody_a_receipt() {
    let rig = Rig::new();
    let seed = rig.text("seed.md", "seed", None);
    let seeded = rig.together(vec![(Some("op-seed"), seed.clone())]);
    let before = rig.snapshot().raw;

    rig.log.failing.store(true, Ordering::SeqCst);
    let answers = rig.together(vec![
        (None, rig.text("a.md", "one", None)),
        (None, append_to(&rig, "a.md", " two")),
        (None, rig.text("a.md", "late", Some(7))),
        (Some("op-seed"), seed),
        (None, move_to(&rig, "a.md", "a.md")),
    ]);
    assert_eq!(refusal(&answers[0]), ErrorCode::Maintenance);
    assert_eq!(refusal(&answers[1]), ErrorCode::Maintenance);
    assert_eq!(
        refusal(&answers[2]),
        ErrorCode::Maintenance,
        "a rejection decided against a write that never landed is no answer"
    );
    match &answers[3] {
        SubmitResult::Replayed { receipt: replayed } => {
            assert_eq!(replayed.position.0, receipt(&seeded[0]).position.0);
        }
        other => panic!("expected replayed, got {other:?}"),
    }
    assert_eq!(refusal(&answers[4]), ErrorCode::Maintenance);
    assert_eq!(positions(&rig), [1], "nothing of the group is in the log");
    assert_eq!(
        rig.snapshot().raw,
        before,
        "nothing of the group is in the state"
    );

    rig.log.failing.store(false, Ordering::SeqCst);
    let next = applied(rig.write("a.md", "one", None));
    assert_eq!((next.position.0, next.version.get()), (2, 1));
}

/// A tenant with a maintenance mark is refused before anything is decided:
/// the batch is not served, the refusal carries the mark's reason, nothing
/// lands and the state stays as it was. Taking the mark away serves the
/// next batch. Skipping the writer's own check turns this red.
#[test]
fn a_tenant_with_a_maintenance_mark_is_refused_with_its_reason() {
    let rig = Rig::new();
    applied(rig.write("seed.md", "seed", None));
    wait(rig.log.mark_maintenance(&tenant(), "reclaim stopped")).unwrap();
    let before = rig.snapshot().raw;
    match rig.write("a.md", "one", None) {
        SubmitResult::NotServable { code, message } => {
            assert_eq!(code, ErrorCode::Maintenance);
            assert!(message.contains("reclaim stopped"), "{message}");
        }
        other => panic!("expected not servable, got {other:?}"),
    }
    assert_eq!(positions(&rig), [1], "nothing landed");
    assert_eq!(rig.snapshot().raw, before, "the state stays as it was");
    wait(rig.log.clear_maintenance(&tenant())).unwrap();
    let next = applied(rig.write("a.md", "one", None));
    assert_eq!((next.position.0, next.version.get()), (2, 1));
}

/// A group the state did not take keeps its receipts, because the log is
/// the commit point; each carries the warning. The writer then accepts
/// nothing until the state is caught up with the log, and carries on from
/// there once it is. Refusing the group, or deciding the next batch against
/// the state that is behind, turns this red.
#[test]
fn a_group_the_state_did_not_take_keeps_its_receipts() {
    let rig = Rig::new();
    applied(rig.write("a.md", "one", None));

    rig.states.failing.store(true, Ordering::SeqCst);
    let answers = rig.together(vec![
        (None, append_to(&rig, "a.md", " two")),
        (None, rig.text("b.md", "b", None)),
    ]);
    for (answer, position) in answers.iter().zip([2u64, 3]) {
        let receipt = receipt(answer);
        assert_eq!(receipt.position.0, position);
        let codes: Vec<String> = receipt
            .warnings
            .iter()
            .map(|warning| warning.code.to_string())
            .collect();
        assert_eq!(codes, ["state_behind"]);
    }
    assert_eq!(positions(&rig), [1, 2, 3]);
    assert_eq!(
        rig.view().watermark().0,
        1,
        "the state did not take the group"
    );
    // The record in the log carries the receipt as it was issued, without
    // the warning: a replay answers with what was committed.
    assert!(rig.log.records()[1].receipt.warnings.is_empty());

    let refused = rig.together(vec![
        (None, rig.text("c.md", "c", None)),
        (None, rig.text("d.md", "d", None)),
    ]);
    for answer in &refused {
        assert_eq!(refusal(answer), ErrorCode::NotCaughtUp);
    }
    assert_eq!(
        positions(&rig),
        [1, 2, 3],
        "a refused batch appends nothing"
    );

    rig.states.failing.store(false, Ordering::SeqCst);
    let next = applied(rig.write("a.md", "three", Some(2)));
    assert_eq!((next.position.0, next.version.get()), (4, 3));
    assert!(next.warnings.is_empty(), "{:?}", next.warnings);
    assert_eq!(rig.refold().raw, rig.snapshot().raw);
}

// --- the queue ----------------------------------------------------------------

/// A batch that finds the queue full waits for room up to the declared
/// time and is then refused as `writer_busy`; it leaves nothing behind, and
/// the batches that were queued land. Queueing without a bound, or refusing
/// at once, turns this red.
#[test]
fn a_full_queue_is_waited_on_then_refused_as_busy() {
    let wait_for_room = Duration::from_millis(40);
    let rig = rig_with(limits(|limits| {
        limits.queue = 1;
        limits.wait = wait_for_room;
    }));
    let batch = |at: &str| Batch {
        envelopes: vec![rig.text(at, "x", None)],
    };
    let (first, second, third) = (batch("a.md"), batch("b.md"), batch("c.md"));
    wait(async {
        // The writer takes the first batch and stays in its append.
        let appending = rig.log.gate.lock().await;
        let mut first = Box::pin(rig.writer.submit(None, &first, &OWNER));
        assert!(poll_once(&mut first).await.is_none());
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        // The second fills the queue; the third finds no room.
        let mut second = Box::pin(rig.writer.submit(None, &second, &OWNER));
        assert!(poll_once(&mut second).await.is_none());
        let asked = std::time::Instant::now();
        let busy = rig.writer.submit(None, &third, &OWNER).await;
        assert_eq!(refusal(&busy), ErrorCode::WriterBusy);
        assert!(asked.elapsed() >= wait_for_room, "it waited for room first");

        drop(appending);
        assert_eq!(receipt(&first.await).position.0, 1);
        assert_eq!(receipt(&second.await).position.0, 2);
    });
    assert_eq!(positions(&rig), [1, 2]);
    assert_eq!(body(&rig, "c.md"), None);
}

/// A caller that stops waiting does not take its batch back: once the
/// batch is in the writer's queue it is committed, whether the caller left
/// before the writer took it or while the append was under way, and asking
/// again under the same operation id gets the receipt. Tying the commit to
/// the caller's future turns this red.
#[test]
fn a_caller_that_stops_waiting_does_not_take_its_batch_back() {
    let rig = Rig::new();
    let operation = |name: &str| Some(OperationId::try_from(name).unwrap());
    let queued = Batch {
        envelopes: vec![rig.text("queued.md", "left in the queue", None)],
    };
    let appending = Batch {
        envelopes: vec![rig.text("appending.md", "left mid-append", None)],
    };
    wait(async {
        // Left before the writer has run at all.
        let mut asked = Box::pin(rig.writer.submit(operation("op-queued"), &queued, &OWNER));
        assert!(poll_once(&mut asked).await.is_none());
        drop(asked);

        // Left while the writer is in the append.
        let gate = rig.log.gate.lock().await;
        let mut asked = Box::pin(
            rig.writer
                .submit(operation("op-appending"), &appending, &OWNER),
        );
        assert!(poll_once(&mut asked).await.is_none());
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        drop(asked);
        drop(gate);
    });

    for (name, batch, at) in [
        ("op-queued", &queued, "queued.md"),
        ("op-appending", &appending, "appending.md"),
    ] {
        match wait(rig.writer.submit(operation(name), batch, &OWNER)) {
            SubmitResult::Replayed { receipt } => assert_eq!(receipt.version.get(), 1, "{name}"),
            other => panic!("{name}: expected replayed, got {other:?}"),
        }
        assert!(body(&rig, at).is_some(), "{name}");
    }
    assert_eq!(
        positions(&rig),
        [1, 2],
        "one record each, no second version"
    );
}

// --- no content role ----------------------------------------------------------

/// A deployment without a content role takes no media: a batch that
/// registers media is rejected by name and leaves nothing, and text in the
/// same group lands as ever. Passing the media through unchecked turns
/// this red.
#[test]
fn without_a_content_role_media_is_refused_by_name() {
    let log = Arc::new(MemLog::default());
    let states = Arc::new(MemStates::default());
    let driver = Driver::start(
        Stores {
            log: Arc::<MemLog>::clone(&log),
            states: Arc::<MemStates>::clone(&states),
            content: None,
            projector: None,
            keyring: log.keyring(),
        },
        1024,
        WriterLimits::default(),
        0,
    );
    let media = driver.media_write("pictures/a.png", 0, None);
    assert_eq!(rejection(&media), ErrorCode::Unsupported);
    assert_eq!(log.len(), 0, "nothing landed");
    assert_eq!(applied(driver.write("a.md", "text", None)).position.0, 1);
}

// --- the lease ----------------------------------------------------------------

/// A second writer on a store whose lease is held refuses every batch as
/// `not_writer` and appends nothing, while reads of the shared state go on.
/// Letting it write, or holding its batch until it can, turns this red.
#[test]
fn a_writer_without_the_lease_refuses_as_not_writer() {
    let first = Rig::new();
    applied(first.write("a.md", "one", None));
    let second = Rig::over(
        Arc::clone(&first.log),
        Arc::clone(&first.states),
        1024,
        WriterLimits::default(),
    );
    let refused = second.together(vec![
        (None, second.text("b.md", "b", None)),
        (None, second.text("c.md", "c", None)),
    ]);
    for answer in &refused {
        assert_eq!(refusal(answer), ErrorCode::NotWriter);
    }
    assert!(
        first.writer.holds_lease(),
        "the first says it is the writer"
    );
    assert!(!second.writer.holds_lease(), "the second says it is not");
    assert_eq!(positions(&first), [1]);
    assert_eq!(body(&second, "a.md").as_deref(), Some("one"), "reads go on");
    assert_eq!(applied(first.write("a.md", "two", Some(1))).position.0, 2);
    assert_eq!(first.log.epoch(), 1);
}

/// When the lease has run out, a writer that still holds it finishes its
/// write if nobody took over. Once another writer has taken over, the old
/// one's append is refused in the same step that would have landed it: it
/// answers `not_writer`, nothing of its group is in the log, and it is not
/// the writer afterwards. The new writer first brings its own state up to
/// the log. Appending under an old epoch turns this red.
#[test]
fn a_writer_whose_lease_was_taken_over_cannot_append() {
    let old = Rig::new();
    applied(old.write("a.md", "one", None));
    // Another process: the same log, a state of its own.
    let new = Rig::over(
        Arc::clone(&old.log),
        Arc::new(MemStates::default()),
        1024,
        WriterLimits::default(),
    );

    old.log.expire_lease();
    let late = applied(old.write("a.md", "two", Some(1)));
    assert_eq!(
        late.position.0, 2,
        "expired, not taken over: still the writer"
    );
    assert_eq!(
        new.view().watermark().0,
        1,
        "the other state has not seen it"
    );

    // The other process takes over. Its base is the version it has not
    // folded yet, so it holds only if the state is redone first.
    old.log.expire_lease();
    let taken = applied(new.write("a.md", "three", Some(2)));
    assert_eq!((taken.position.0, taken.version.get()), (3, 3));
    assert_eq!(old.log.epoch(), 2);

    for _ in 0..2 {
        let refused = old.together(vec![
            (None, old.text("b.md", "b", None)),
            (None, old.text("c.md", "c", None)),
        ]);
        for answer in &refused {
            assert_eq!(refusal(answer), ErrorCode::NotWriter);
        }
    }
    assert!(
        !old.writer.holds_lease(),
        "the old writer learnt it at its append"
    );
    assert!(new.writer.holds_lease());
    assert_eq!(
        positions(&new),
        [1, 2, 3],
        "nothing of the old writer's landed"
    );
    assert_eq!(applied(new.write("b.md", "b", None)).position.0, 4);
    assert_eq!(
        old.log.epoch(),
        2,
        "the old writer did not get the lease back"
    );
}

/// A writer that is shut down commits what was queued, gives the lease up
/// and refuses everything after; the next writer takes the tenant at once,
/// in a new epoch. Keeping the lease until it runs out turns this red.
#[test]
fn a_writer_that_shuts_down_gives_the_lease_up() {
    let first = Rig::new();
    let batch = Batch {
        envelopes: vec![first.text("a.md", "one", None)],
    };
    let queued = wait(async {
        let mut queued = Box::pin(first.writer.submit(None, &batch, &OWNER));
        assert!(poll_once(&mut queued).await.is_none());
        // The stop is queued behind the batch.
        let mut stopping = Box::pin(first.writer.shutdown());
        assert!(poll_once(&mut stopping).await.is_none());
        let answer = queued.await;
        stopping.await;
        answer
    });
    assert_eq!(
        receipt(&queued).position.0,
        1,
        "what was queued is committed"
    );
    assert!(!first.writer.holds_lease(), "it gave the tenant up");
    assert_eq!(
        refusal(&first.write("b.md", "b", None)),
        ErrorCode::NotWriter
    );

    let second = Rig::over(
        Arc::clone(&first.log),
        Arc::clone(&first.states),
        1024,
        WriterLimits::default(),
    );
    assert_eq!(applied(second.write("b.md", "b", None)).position.0, 2);
    assert_eq!(first.log.epoch(), 2);
}

// --- the lease, looked after between groups --------------------------------------

/// A lease and a renewal interval short enough for a test to wait through.
fn quick() -> WriterLimits {
    limits(|limits| {
        limits.lease = Duration::from_millis(200);
        limits.renew = Duration::from_millis(50);
    })
}

/// Let the writers' tasks run for this long.
fn pass(millis: u64) {
    wait(async { tokio::time::sleep(Duration::from_millis(millis)).await });
}

/// Give the writers' tasks time until `holds`, for at most three seconds.
fn until(what: &str, holds: impl Fn() -> bool) {
    for _ in 0..300 {
        if holds() {
            return;
        }
        pass(10);
    }
    panic!("not within three seconds: {what}");
}

/// A writer with nothing to commit keeps the tenant. It renews its lease
/// without being asked, so after several lease lengths of idleness another
/// process still cannot take over, and the next write lands in the epoch
/// the first one did. It renews once an interval, not as fast as it can.
/// Renewing only when a batch comes, or without pause, turns this red.
#[test]
fn an_idle_writer_keeps_the_tenant() {
    let started = std::time::Instant::now();
    let first = rig_with(quick());
    applied(first.write("a.md", "one", None));
    let second = Rig::over(
        Arc::clone(&first.log),
        Arc::clone(&first.states),
        1024,
        quick(),
    );
    pass(700);
    assert!(first.writer.holds_lease(), "the first is still the writer");
    assert!(!second.writer.holds_lease(), "the second did not get in");
    assert_eq!(
        refusal(&second.write("b.md", "b", None)),
        ErrorCode::NotWriter
    );
    assert_eq!(applied(first.write("a.md", "two", Some(1))).position.0, 2);
    assert_eq!(first.log.epoch(), 1, "one grant, renewed");
    let renewals = u128::from(first.log.renewals.load(Ordering::SeqCst));
    let most = started.elapsed().as_millis() / 50 + 2;
    assert!(
        (4..=most).contains(&renewals),
        "one renewal per 50 ms: at least 4 and at most {most}, got {renewals}"
    );
}

/// A writer that is never idle renews all the same: writes that keep
/// coming for several lease lengths do not let the lease run out under
/// them. Renewing only when the queue is empty turns this red.
#[test]
fn a_busy_writer_keeps_the_tenant() {
    let first = rig_with(quick());
    let second = Rig::over(
        Arc::clone(&first.log),
        Arc::clone(&first.states),
        1024,
        quick(),
    );
    let started = std::time::Instant::now();
    let mut written = 0_u64;
    while started.elapsed() < Duration::from_millis(700) {
        let landed = applied(first.write(&format!("busy/{written}.md"), "x", None));
        written += 1;
        assert_eq!(landed.position.0, written);
    }
    assert!(!second.writer.holds_lease(), "the second did not get in");
    assert_eq!(first.log.epoch(), 1, "one grant, renewed under load");
}

/// A writer cut off from its store for longer than the lease loses the
/// tenant to another process, which takes over without anyone writing to
/// it and brings its own state up to the log first. Back in reach, the old
/// writer learns at its next renewal that it is not the writer: it steps
/// aside without a write having to fail first, refuses as `not_writer`, and
/// nothing of it is in the log. Taking over only when a batch comes, or
/// asking for the tenant back under the old grant, turns this red.
#[test]
fn a_writer_cut_off_past_its_lease_is_taken_over_and_steps_aside() {
    let old = rig_with(quick());
    applied(old.write("a.md", "one", None));
    // Another process: the same log, a state of its own.
    let new = Rig::over(
        Arc::clone(&old.log),
        Arc::new(MemStates::default()),
        1024,
        quick(),
    );
    assert!(!new.writer.holds_lease());
    // A write the other process's state has not folded.
    applied(old.write("a.md", "two", Some(1)));
    assert_eq!(new.view().watermark().0, 1);

    old.log.cut_the_holder_off();
    until("the other process takes the tenant over", || {
        new.writer.holds_lease()
    });
    assert_eq!(old.log.epoch(), 2, "a takeover is a new epoch");
    assert_eq!(
        new.view().watermark().0,
        2,
        "the new writer redid its state before anything was asked of it"
    );

    old.log.reconnect();
    until("the old writer learns it was taken over", || {
        !old.writer.holds_lease()
    });
    assert_eq!(refusal(&old.write("b.md", "b", None)), ErrorCode::NotWriter);
    pass(300);
    assert!(new.writer.holds_lease(), "the new writer keeps the tenant");
    assert!(!old.writer.holds_lease());
    assert_eq!(old.log.epoch(), 2, "the old writer did not get it back");
    assert_eq!(
        positions(&new),
        [1, 2],
        "nothing of the old writer's landed after it was cut off"
    );
    assert_eq!(applied(new.write("b.md", "b", None)).position.0, 3);
}

/// A renewal that fails is not a lost lease. A writer cut off from its
/// store while nobody else asks for the tenant is still the writer when it
/// is back, in the same epoch, even though the lease ran out meanwhile.
/// Giving the tenant up at the first failed renewal turns this red.
#[test]
fn a_failed_renewal_alone_does_not_cost_the_tenant() {
    let only = rig_with(quick());
    applied(only.write("a.md", "one", None));
    only.log.cut_the_holder_off();
    pass(500);
    assert!(only.writer.holds_lease());
    only.log.reconnect();
    assert_eq!(applied(only.write("a.md", "two", Some(1))).position.0, 2);
    assert_eq!(only.log.epoch(), 1);
}

// --- saying that a group has landed --------------------------------------------

/// A reader that waits for a change takes a watch first and reads after.
/// The watch does not count what landed before it was taken, hears the
/// next group, and carries the position that group ends at. A writer that
/// commits without saying so turns this red.
#[test]
fn a_watch_taken_before_a_commit_hears_it_and_nothing_before_it() {
    let rig = Rig::new();
    applied(rig.write("a.md", "one", None));
    let mut watch = rig.writer.landed();
    assert!(
        !watch.has_changed().unwrap(),
        "what landed before the watch was taken is not news"
    );
    applied(rig.append("a.md", " two"));
    assert!(watch.has_changed().unwrap(), "the group was not announced");
    assert_eq!(*watch.borrow_and_update(), 2);
    assert!(!watch.has_changed().unwrap());
    // A batch that changes nothing lands nothing.
    let same = rig.move_item("a.md", "a.md", None);
    assert!(matches!(same, SubmitResult::Unchanged { .. }), "{same:?}");
    assert!(!watch.has_changed().unwrap());
}

/// The tenant's owner: every verb on the whole tenant.
fn owner() -> engram_data::authorize::Caller {
    engram_data::authorize::Caller::owner(
        engram_contract::TenantId::try_from("owner").expect("a tenant id"),
    )
}

static OWNER: std::sync::LazyLock<engram_data::authorize::Caller> = std::sync::LazyLock::new(owner);

// --- the covenant a writer compiled ---------------------------------------------

/// A draft with a `task` type of two times and `guard` on it.
fn guarded(guard: Option<(&str, &str)>) -> Draft {
    Draft {
        types: vec![json!({"kind": "node", "name": "task", "fields": [
            {"name": "started_at", "value": "time"},
            {"name": "done_at", "value": "time"},
        ]})],
        constraints: guard
            .map(|(name, program)| {
                json!({"kind": "guard", "name": name, "on_type": "task", "program": program})
            })
            .into_iter()
            .collect(),
        policy: Map::new(),
    }
}

/// The owner changing the default domain's definition through `rig`.
fn governing<'a>(rig: &'a Rig, tenant: &'a TenantId, owner: &'a Caller) -> Governing<'a> {
    Governing {
        tenant,
        writer: &rig.writer,
        states: rig.states.as_ref(),
        log: rig.log.as_ref(),
        keyring: rig.keyring.as_ref(),
        domain: "default",
        caller: owner,
        attribution: attribution("owner", "tool:model_change"),
        now: 1_000,
        facts: engram_kernel::policy::Facts::default(),
    }
}

/// A `task` that was done an hour after it started.
fn done_late(rig: &Rig, key: &str) -> Batch {
    Batch {
        envelopes: vec![Envelope {
            kind: "node_put".to_owned(),
            target: Target::Key {
                node_type: "task".to_owned(),
                key: key.to_owned(),
                item_id: ItemId::try_from(rig.writer.mint_item_id()).unwrap(),
            },
            payload: json!({"form": "node", "fields": [
                {"name": "started_at", "type": "time", "value": "2026-12-14T09:00:00Z"},
                {"name": "done_at", "type": "time", "value": "2026-12-14T10:00:00Z"},
            ]}),
            based_on: None,
            attribution: attribution("owner", "tool:graph_write"),
        }],
    }
}

/// A covenant compiled from a group that did not land is not kept. A writer
/// whose tenant was taken over decides an activation and a write after it
/// in one group, and the append is refused. The other process activates
/// another covenant at the same version and gives the tenant back; the
/// first writer, the tenant's again, judges its next write by the covenant
/// that landed. Keeping what the refused group compiled turns this red.
#[test]
fn a_covenant_from_a_group_that_did_not_land_is_not_kept() {
    let first = rig_with(quick());
    let tenant = tenant();
    let owner = Caller::owner(tenant.clone());
    let proposed = |rig: &Rig, draft: Draft| match wait(governing(rig, &tenant, &owner).propose(
        None,
        draft,
        LIFETIME_SECONDS,
        Apply::OnActivation,
    )) {
        Ok(Changed::Proposed { changeset, .. }) => changeset,
        other => panic!("expected an open changeset, got {other:?}"),
    };
    let activated = |rig: &Rig, changeset: &str| {
        let changed = wait(governing(rig, &tenant, &owner).activate(changeset));
        assert!(
            matches!(changed, Ok(Changed::Activated { .. })),
            "{changed:?}"
        );
    };
    let plain = proposed(&first, guarded(None));
    activated(&first, &plain);
    let after_start = proposed(
        &first,
        guarded(Some((
            "after_start",
            "!has(self.done_at) || self.done_at >= self.started_at",
        ))),
    );

    let second = Rig::over(
        Arc::clone(&first.log),
        Arc::new(MemStates::default()),
        1024,
        quick(),
    );
    first.log.cut_the_holder_off();
    until("the other process takes the tenant over", || {
        second.writer.holds_lease()
    });
    let following = done_late(&first, "following");
    wait(async {
        let first_governing = governing(&first, &tenant, &owner);
        let mut activating = Box::pin(first_governing.activate(&after_start));
        assert!(poll_once(&mut activating).await.is_none());
        let mut writing = Box::pin(first.writer.settle_in("default", None, &following, &owner));
        assert!(poll_once(&mut writing).await.is_none());
        let refused = activating.await.unwrap_err();
        assert_eq!(refused.code, ErrorCode::NotWriter, "{refused:?}");
        let written = writing.await;
        assert!(
            matches!(
                &written,
                Answer::NotServable {
                    code: ErrorCode::NotWriter,
                    ..
                }
            ),
            "{written:?}"
        );
    });

    let before_start = proposed(
        &second,
        guarded(Some((
            "before_start",
            "!has(self.done_at) || self.done_at <= self.started_at",
        ))),
    );
    activated(&second, &before_start);
    wait(second.writer.shutdown());
    first.log.reconnect();

    match wait(
        first
            .writer
            .settle_in("default", None, &done_late(&first, "t1"), &owner),
    ) {
        Answer::Rejected { violations } => assert_eq!(
            violations[0].rule.as_ref().map(|rule| rule.as_str()),
            Some("before_start")
        ),
        other => panic!("the guard that landed refuses this: {other:?}"),
    }
}
