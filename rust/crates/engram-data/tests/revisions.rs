//! Text versions in the log: keyframes and patches.
//!
//! What these tests hold:
//!
//! - a patch laid on a record of an earlier format folds and reads back;
//! - every version of a text reads back as it was, whichever way the log
//!   kept it, and a restarted process folds the same state;
//! - reading a version back reads no more records than declared;
//! - a small change to a large text adds a small record;
//! - each version's row says what it changed, so an edit written against an
//!   older version is placed across what came after;
//! - a patch that cannot be laid on the version before it is refused by
//!   name, and a replay that is led astray says so.
//!
//! The negative controls: never record a keyframe (the bound on records
//! goes red); always record one (the size goes red); leave out what a
//! version changed (the placing goes red); lay a patch on any body (the
//! refusals go red).

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

mod common;

use std::num::NonZeroU64;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use common::Lcg;
use common::mem::{Driver, MemLog, MemStates, Rig, applied, tenant, version, wait};
use engram_conformance::writes::{MutationKind, Payload};
use engram_contract::{Digest, ErrorCode, ItemId, Position, SubmitResult, TextReadResult};
use engram_data::ports::LoadError;
use engram_data::record::{RecordedEdit, sha256_hex};
use engram_data::revision::{
    EDIT_WINDOW, Gathered, RECORDS_PER_VERSION, Replay, Replayed, patched,
};
use engram_data::{
    Address, Answer, LogRecord, RecordedEffect, RecordedValue, SealedRecord, WriterLimits,
    catch_up, read,
};
use engram_kernel::Batch;
use engram_kernel::edit::Span;
use serde_json::{Value, json};

const OLD_LOG: &str = include_str!("fixtures/third-slice-log.jsonl");

/// One version of an item, read by identifier and version.
fn read_at(rig: &Rig, item: &ItemId, at: u64) -> String {
    let address = Address::Item {
        item_id: item.clone(),
        version: Some(version(at)),
    };
    match wait(read::read_text(&rig.reader().source(), &address, None)).unwrap() {
        TextReadResult::Served { item, .. } => item.body,
        other => panic!("version {at} is not served: {other:?}"),
    }
}

/// How each text version of `item` is kept, oldest first: `true` for a
/// patch.
fn kept_as_patches(rig: &Rig, item: &ItemId) -> Vec<bool> {
    let records = rig.log.records();
    let effects = records.iter().flat_map(|record| &record.effects);
    effects
        .filter_map(|effect| match effect {
            RecordedEffect::PutNode { item_id, value, .. } if item_id == item => {
                Some(matches!(value, RecordedValue::TextPatch { .. }))
            }
            _ => None,
        })
        .collect()
}

fn rejection(result: &SubmitResult) -> (ErrorCode, std::collections::HashMap<String, String>) {
    match result {
        SubmitResult::Rejected { violations, .. } => {
            (violations[0].code, violations[0].details.clone())
        }
        other => panic!("expected a rejection, got {other:?}"),
    }
}

fn replace(old_text: &str, new_text: &str) -> Value {
    json!([{"old_text": old_text, "new_text": new_text}])
}

// --- a patch after records of the earlier formats ---------------------------------------

/// A whole text of format 2, as the program before this one sealed it: the
/// members that hold nothing are written out.
fn format_two(position: u64, item: &ItemId, at: &str, to_version: u64, body: &str) -> SealedRecord {
    let record = json!({
        "position": position,
        "operation_id": null,
        "fingerprint": "f",
        "domain": "default",
        "schema_version": 0,
        "batch": [{
            "kind": "text_put",
            "target": {"by": "path", "path": at, "item_id": "unused"},
            "payload": {"form": "text", "body": body},
            "based_on": null
        }],
        "attribution": [{
            "initiated_by": "tester",
            "intent": "tool:text_write",
            "occurred_at": "unix:1",
            "parent_tx": null
        }],
        "effects": [{
            "op": "put_node",
            "item_id": item,
            "path": at,
            "version": to_version,
            "value": {"kind": "text", "body": body}
        }],
        "receipt": {
            "position": position,
            "operation_id": null,
            "settled": [{"as": "item", "item_id": item, "version": to_version}],
            "warnings": []
        }
    });
    let bytes = serde_json::to_vec(&record).unwrap();
    let checksum = Digest::try_from(format!("sha256:{}", sha256_hex(&bytes))).unwrap();
    SealedRecord::restore(2, Position::from(position), None, bytes, checksum)
}

/// A log the earlier releases wrote goes on under this program. A text
/// whose last version is in a record of format 1, and one whose last
/// version is in a record of format 2, each take a patch; every version
/// reads back, the fold from the first record equals the state the program
/// kept as it went, and the rows folded from the old records say what each
/// version changed.
#[test]
fn a_patch_laid_on_a_record_of_an_earlier_format_folds_and_reads_back() {
    let log = MemLog::default();
    for line in OLD_LOG.lines() {
        let sealed = SealedRecord::headerless(line.as_bytes().to_vec()).unwrap();
        log.sealed.lock().unwrap().push(sealed);
    }
    let old = log.records();
    let item_of = |index: usize| match &old[index].effects[0] {
        RecordedEffect::PutNode { item_id, .. } => item_id.clone(),
        other => panic!("record {index} puts no item: {other:?}"),
    };
    let (alpha, beta) = (item_of(0), item_of(3));
    let fourth = "Alpha note about the harbor, revised twice.";
    let sealed = format_two(9, &alpha, "notes/alpha.md", 4, fourth);
    log.sealed.lock().unwrap().push(sealed);

    let rig = Rig::over(
        Arc::new(log),
        Arc::new(MemStates::default()),
        1024,
        WriterLimits::default(),
    );
    applied(rig.append("notes/alpha.md", " And once more."));
    applied(rig.append("archive/beta.md", " (moved)"));

    let formats: Vec<u32> = {
        let sealed = rig.log.sealed.lock().unwrap();
        sealed.iter().map(SealedRecord::format).collect()
    };
    assert_eq!(
        formats,
        [
            1,
            1,
            1,
            1,
            1,
            1,
            1,
            1,
            2,
            engram_data::seal::WRITTEN_FORMAT,
            engram_data::seal::WRITTEN_FORMAT
        ]
    );
    let bases: Vec<u64> = rig.log.records()[9..]
        .iter()
        .map(|record| match &record.effects[0] {
            RecordedEffect::PutNode {
                value: RecordedValue::TextPatch { base, .. },
                ..
            } => base.get(),
            other => panic!("the append is not kept as a patch: {other:?}"),
        })
        .collect();
    assert_eq!(
        bases,
        [9, 5],
        "each patch is laid on the record that holds the version before"
    );

    let third = "Alpha note about the harbor, revised. The tide table is attached.";
    for (at, body) in [
        (1, "Alpha note about the harbor."),
        (2, "Alpha note about the harbor, revised."),
        (3, third),
        (4, fourth),
        (
            5,
            "Alpha note about the harbor, revised twice. And once more.",
        ),
    ] {
        assert_eq!(read_at(&rig, &alpha, at), body, "alpha, version {at}");
    }
    for (at, body) in [
        (1, "Beta note: 灯塔在港口的北面。"),
        (2, "Beta note: 灯塔在港口的北面。"),
        (3, "Beta note: 灯塔在港口的北面。 (moved)"),
    ] {
        assert_eq!(read_at(&rig, &beta, at), body, "beta, version {at}");
    }
    assert!(
        rig.refold().raw == rig.snapshot().raw,
        "the fold from the first record differs from the state kept as it went"
    );

    // Version 2 put ", revised" before the last full stop of version 1 and
    // touched nothing before it: an edit of the first word, written against
    // version 1, lands; one of the last word does not.
    applied(rig.edit(&alpha, 1, replace("Alpha", "ALPHA")));
    let (code, details) = rejection(&rig.edit(&alpha, 1, replace("harbor.", "port.")));
    assert_eq!(code, ErrorCode::EditConflict);
    assert_eq!(details["by_version"], "2");
    assert_eq!(
        read_at(&rig, &alpha, 6),
        "ALPHA note about the harbor, revised twice. And once more."
    );
}

// --- every version reads back ----------------------------------------------------------

const WORDS: [&str; 12] = [
    "harbor", "tide", "灯塔", "keeper", "bell", "é", "north", "wall", "—", "plan", "rope", "\n",
];

fn words(rng: &mut Lcg, count: u64) -> String {
    let mut text = String::new();
    for _ in 0..count {
        text.push_str(WORDS[usize::try_from(rng.below(12)).unwrap()]);
        text.push(' ');
    }
    text
}

/// A part of `body` on character boundaries, as the wire's closed range.
fn some_range(rng: &mut Lcg, body: &str) -> Option<(usize, usize)> {
    let starts: Vec<usize> = body.char_indices().map(|(at, _)| at).collect();
    if starts.len() < 2 {
        return None;
    }
    let first = usize::try_from(rng.below(common::wire(starts.len() - 1))).unwrap();
    let span = 1 + usize::try_from(rng.below(12)).unwrap();
    let last = (first + span).min(starts.len() - 1);
    Some((starts[first], starts[last]))
}

/// One history of one text: whole writes, appends, moves, edits of a part,
/// and two appends in one batch. Returns the item and each version's body.
fn history(rig: &Rig, rng: &mut Lcg, steps: usize) -> (ItemId, Vec<String>) {
    let length = 40 + rng.below(200);
    let first = words(rng, length);
    let item = applied(rig.write("doc.md", &first, None)).item_id;
    let mut bodies = vec![first];
    let mut at = "doc.md";
    for _ in 0..steps {
        let current = bodies.last().unwrap().clone();
        let latest = common::wire(bodies.len());
        match rng.below(8) {
            0 => {
                let length = 20 + rng.below(200);
                let body = words(rng, length);
                applied(rig.write(at, &body, None));
                bodies.push(body);
            }
            1 | 2 => {
                let length = 1 + rng.below(6);
                let addition = words(rng, length);
                applied(rig.append(at, &addition));
                bodies.push(format!("{current}{addition}"));
            }
            3 => {
                let to = if at == "doc.md" { "moved.md" } else { "doc.md" };
                applied(rig.move_item(at, to, None));
                at = to;
                bodies.push(current);
            }
            4 => {
                // A whole write that differs in a small part of the middle.
                let Some((start, end)) = some_range(rng, &current) else {
                    continue;
                };
                let body = format!("{}{}{}", &current[..start], "tide ", &current[end..]);
                if body != current {
                    applied(rig.write(at, &body, None));
                    bodies.push(body);
                }
            }
            5 => {
                let (one, two) = (words(rng, 2), words(rng, 2));
                let envelopes = [&one, &two].map(|addition| {
                    rig.envelope(
                        MutationKind::TextAppend,
                        at,
                        Payload::TextAppend {
                            addition: addition.clone(),
                            derivation: None,
                        },
                        None,
                        "tool:text_append",
                    )
                });
                let answer = wait(rig.writer.submit(
                    None,
                    &Batch {
                        envelopes: envelopes.to_vec(),
                    },
                    &owner(),
                ));
                assert!(matches!(answer, SubmitResult::Applied { .. }), "{answer:?}");
                bodies.push(format!("{current}{one}"));
                bodies.push(format!("{current}{one}{two}"));
            }
            _ => {
                let Some((start, end)) = some_range(rng, &current) else {
                    continue;
                };
                let length = rng.below(4);
                let text = words(rng, length);
                let body = format!("{}{}{}", &current[..start], text, &current[end..]);
                let edits = json!([{"range": {"start": start, "end": end - 1}, "new_text": text}]);
                match rig.edit(&item, latest, edits) {
                    SubmitResult::Applied { .. } => bodies.push(body),
                    SubmitResult::Unchanged { .. } => {
                        assert_eq!(body, current, "an edit that changes nothing");
                    }
                    other => panic!("the edit is refused: {other:?}"),
                }
            }
        }
    }
    (item, bodies)
}

/// Whatever was done to a text, every version of it reads back as it was,
/// and the state a restarted process folds from the log alone is the state
/// the program kept as it went. Both ways of keeping a version occur.
#[test]
fn every_version_reads_back_as_it_was_whichever_way_the_log_kept_it() {
    let (mut patches, mut wholes) = (0, 0);
    for seed in 0..8 {
        let rig = Rig::new();
        let mut rng = Lcg::new(seed);
        let (item, bodies) = history(&rig, &mut rng, 120);
        for (index, body) in bodies.iter().enumerate() {
            let at = common::wire(index) + 1;
            assert_eq!(&read_at(&rig, &item, at), body, "seed {seed}, version {at}");
        }
        let kept = kept_as_patches(&rig, &item);
        assert_eq!(kept.len(), bodies.len(), "one kept value for each version");
        assert!(!kept[0], "the first version is kept whole");
        patches += kept.iter().filter(|patch| **patch).count();
        wholes += kept.iter().filter(|patch| !**patch).count();
        assert!(rig.refold().raw == rig.snapshot().raw, "seed {seed}");
    }
    assert!(
        patches > 200 && wholes > 50,
        "{patches} patches, {wholes} whole"
    );
}

// --- the bound on a read, and the size of a record -------------------------------------

/// Two hundred small changes to one text: each version reads back, and no
/// read of a version takes more records from the log than declared. The
/// keyframes that keep it so are where the rule puts them.
#[test]
fn reading_any_version_back_reads_no_more_records_than_declared() {
    let rig = Rig::new();
    let first = "The harbor log, kept by the keeper on watch.\n".repeat(400);
    let item = applied(rig.write("log.md", &first, None)).item_id;
    let mut bodies = vec![first];
    for line in 0..200u32 {
        let addition = format!("entry {line:>4}: calm water, the bell rang.\n");
        applied(rig.append("log.md", &addition));
        bodies.push(format!("{}{addition}", bodies.last().unwrap()));
    }
    let mut most = 0;
    for (index, body) in bodies.iter().enumerate() {
        let at = common::wire(index) + 1;
        let before = rig.log.reads.load(Ordering::SeqCst);
        assert_eq!(&read_at(&rig, &item, at), body, "version {at}");
        let read = rig.log.reads.load(Ordering::SeqCst) - before;
        assert!(
            read <= RECORDS_PER_VERSION,
            "version {at} took {read} records"
        );
        most = most.max(read);
    }
    assert_eq!(
        most, RECORDS_PER_VERSION,
        "the longest run of patches reaches the bound and stops there"
    );
    let whole: Vec<usize> = kept_as_patches(&rig, &item)
        .iter()
        .enumerate()
        .filter(|(_, patch)| !**patch)
        .map(|(index, _)| index + 1)
        .collect();
    assert_eq!(whole, [1, 65, 129, 193], "the versions kept whole");
}

/// A 40-byte change to a 100 KB text adds a record far smaller than the
/// text, whether it is an append or an edit of a part. The bound leaves
/// room for the header a backend's line puts around the record, so the line
/// stays under 1.5 KiB: sealing adds a fixed amount to every record (for
/// each owner a nonce, a tag and the list of members it holds), which does
/// not grow with the text.
#[test]
fn a_small_change_to_a_large_text_adds_a_small_record() {
    // The header of a line, and what a real identifier and a real clock
    // add to the short ones this rig mints.
    const LINE_HEADER: usize = 124 + 100;
    let rig = Rig::new();
    let line = "the quick brown fox jumps over the lazy dog, again and again.\n";
    let body: String = line.repeat(1700).chars().take(100_000).collect();
    let item = applied(rig.write("docs/big.md", &body, None)).item_id;
    applied(rig.append("docs/big.md", &format!("{}\n", "x".repeat(39))));
    let middle = json!([{
        "range": {"start": 50_003, "end": 50_042},
        "new_text": "y".repeat(40)
    }]);
    applied(rig.edit(&item, 2, middle));
    applied(rig.edit(&item, 3, replace(&"y".repeat(40), &"z".repeat(40))));

    let sizes: Vec<usize> = {
        let sealed = rig.log.sealed.lock().unwrap();
        sealed.iter().map(|record| record.bytes().len()).collect()
    };
    assert!(sizes[0] > 200_000, "the first write keeps the text twice");
    for (index, size) in sizes.iter().enumerate().skip(1) {
        assert!(
            size + LINE_HEADER <= 1536,
            "record {} is {size} bytes",
            index + 1
        );
    }
    let appended = format!("{body}{}\n", "x".repeat(39));
    assert_eq!(read_at(&rig, &item, 2), appended);
    assert_eq!(
        read_at(&rig, &item, 4),
        format!(
            "{}{}{}",
            &appended[..50_003],
            "z".repeat(40),
            &appended[50_043..]
        )
    );
    // What the three small records come to, so a change in them is seen.
    assert_eq!(
        &sizes[1..],
        [1103, 1128, 1152],
        "the sizes of the three records"
    );
}

/// The rule, at its edges: the count of records a read may take, and the
/// patched bytes against the size of the text.
#[test]
fn a_version_is_kept_whole_when_its_patches_would_reach_a_bound() {
    let far = RECORDS_PER_VERSION;
    let after = |patches: u64, bytes: u64| Gathered { patches, bytes };
    assert!(!after(0, 0).keyframe_due(40, 100_000));
    assert!(
        !after(far - 2, 0).keyframe_due(40, 100_000),
        "the last patch that fits"
    );
    assert!(
        after(far - 1, 0).keyframe_due(40, 100_000),
        "one more would not fit"
    );
    assert!(
        !after(3, 59).keyframe_due(40, 100),
        "one byte short of the text"
    );
    assert!(
        after(3, 60).keyframe_due(40, 100),
        "as many bytes as the text"
    );
    assert!(
        after(0, 0).keyframe_due(0, 0),
        "an empty text is always kept whole"
    );
    assert_eq!(after(3, 60).and(40), after(4, 100));
}

// --- what a version changed ------------------------------------------------------------

/// Each version's row says what it changed, so an edit written against an
/// older version is placed across appends, whole writes and moves that came
/// after, a part a later version touched is a conflict that names the
/// version, and a base further back than the window is too old.
#[test]
fn an_edit_written_against_an_older_version_is_placed_across_what_came_after() {
    let rig = Rig::new();
    let item = applied(rig.write("a.md", "one two three four", None)).item_id;
    applied(rig.append("a.md", " five"));
    applied(rig.write("a.md", "one two 3 four five", None));
    applied(rig.move_item("a.md", "b.md", None));
    applied(rig.edit(&item, 1, replace("one", "1")));
    assert_eq!(read_at(&rig, &item, 5), "1 two 3 four five");
    let (code, details) = rejection(&rig.edit(&item, 1, replace("three", "III")));
    assert_eq!(code, ErrorCode::EditConflict);
    assert_eq!(
        (details["edit"].as_str(), details["by_version"].as_str()),
        ("0", "3")
    );

    for _ in 0..EDIT_WINDOW {
        applied(rig.append("b.md", "."));
    }
    let latest = 5 + EDIT_WINDOW;
    let (code, details) = rejection(&rig.edit(&item, 4, replace("two", "2")));
    assert_eq!(code, ErrorCode::BaseTooOld);
    assert_eq!(details["current_version"], latest.to_string());
    applied(rig.edit(&item, 5, replace("two", "2")));
    assert!(read_at(&rig, &item, latest + 1).starts_with("1 2 3 four five."));
}

/// The answer to an edit says where each replacement is in the version it
/// made, in the order the request gave them and across what was committed
/// after the version it was written against. A part that was only taken
/// out is the point it was taken from.
#[test]
fn an_applied_edit_says_where_each_replacement_landed() {
    let rig = Rig::new();
    let item = applied(rig.write("a.md", "one two three", None)).item_id;
    applied(rig.edit(&item, 1, json!([{"before": 0, "new_text": ">> "}])));
    let edits = json!([
        {"old_text": "three", "new_text": "3"},
        {"old_text": "one ", "new_text": ""},
    ]);
    let answer = wait(rig.writer.settle(
        None,
        &Batch {
            envelopes: vec![Driver::edit_envelope(&item, 1, edits)],
        },
        &owner(),
    ));
    let Answer::Applied { landed, .. } = answer else {
        panic!("expected applied, got {answer:?}");
    };
    assert_eq!(read_at(&rig, &item, 3), ">> two 3");
    assert_eq!(
        landed,
        vec![vec![Span { start: 7, end: 8 }, Span { start: 3, end: 3 }]]
    );
}

// --- a patch that cannot be laid, a replay led astray ----------------------------------

/// The state cannot be folded from a log whose patch is laid on another
/// record than the one that holds the version before, or whose parts do not
/// fit that version: the fold says which record, and folds nothing after.
#[test]
fn a_patch_that_does_not_fit_the_version_before_is_refused_by_name() {
    type Damage = fn(&mut NonZeroU64, &mut Vec<RecordedEdit>);
    let damages: [(&str, Damage); 3] = [
        ("not the one before it", |base, _| {
            *base = NonZeroU64::new(1).unwrap();
        }),
        ("do not fit", |_, edits| edits[0].start = 400),
        ("do not fit", |_, edits| edits[0].old_len = 400),
    ];
    for (why, damage) in damages {
        let rig = Rig::new();
        applied(rig.write("a.md", "one two three", None));
        applied(rig.append("a.md", " four"));
        applied(rig.append("a.md", " five"));
        rig.log.tamper(2, |record| {
            let RecordedEffect::PutNode {
                value: RecordedValue::TextPatch { base, edits, .. },
                ..
            } = &mut record.effects[0]
            else {
                panic!("the append is not kept as a patch");
            };
            damage(base, edits);
        });
        let fresh = MemStates::default();
        match wait(catch_up(&tenant(), rig.log.as_ref(), &fresh, &rig.keyring)) {
            Err(LoadError::Maintenance(reason)) => {
                assert!(
                    reason.starts_with("record 3 patches") && reason.contains(why),
                    "{reason}"
                );
            }
            other => panic!("the fold went on: {other:?}"),
        }
    }
}

fn patch_record(position: u64, item: &ItemId, values: &[(u64, Value)]) -> LogRecord {
    let effects: Vec<Value> = values
        .iter()
        .map(|(at, value)| {
            json!({"op": "put_node", "item_id": item, "path": "a.md", "version": at, "value": value})
        })
        .collect();
    serde_json::from_value(json!({
        "position": position,
        "fingerprint": "f",
        "domain": "default",
        "schema_version": 0,
        "batch": [],
        "attribution": [],
        "effects": effects,
        "receipt": {"position": position, "settled": []}
    }))
    .unwrap()
}

/// A replay walks from a version back to its keyframe and lays the patches
/// on, oldest first; two versions in one record are walked without asking
/// for the record again. A record that does not hold the version, a patch
/// that points past itself or before the first version, and a patch that
/// does not fit all end the replay with the reason.
#[test]
fn a_replay_walks_back_to_the_keyframe_and_says_when_it_cannot() {
    let item = ItemId::try_from("i1").unwrap();
    let whole = patch_record(1, &item, &[(1, json!({"kind": "text", "body": "one"}))]);
    let insert = |base: u64, start: u64, text: &str| json!({"kind": "text_patch", "base": base, "edits": [{"start": start, "old_len": 0, "text": text}]});
    let twice = patch_record(
        2,
        &item,
        &[(2, insert(1, 3, " two")), (3, insert(2, 7, " three"))],
    );

    let mut replay = Replay::of(&item, &version(3));
    assert_eq!(replay.take(&twice), Ok(Replayed::Before(1)));
    assert_eq!(
        replay.take(&whole),
        Ok(Replayed::Whole {
            body: "one two three".to_owned(),
            derivations: Vec::new(),
        })
    );

    let reason = |record: &LogRecord, at: u64| {
        Replay::of(&item, &version(at))
            .take(record)
            .expect_err("the replay went on")
    };
    assert!(reason(&whole, 2).contains("does not carry version 2"));
    let ahead = patch_record(2, &item, &[(2, insert(3, 3, "!"))]);
    assert!(reason(&ahead, 2).contains("cannot be before it"));
    let first = patch_record(1, &item, &[(1, insert(1, 0, "!"))]);
    assert!(reason(&first, 1).contains("cannot be before it"));
    let media =
        json!({"kind": "media", "media_type": "a/b", "size": 1, "digest": "d", "title": null});
    assert!(reason(&patch_record(1, &item, &[(1, media)]), 1).contains("as a text"));

    let mut misfit = Replay::of(&item, &version(2));
    let beyond = patch_record(2, &item, &[(2, insert(1, 40, "!"))]);
    assert_eq!(misfit.take(&beyond), Ok(Replayed::Before(1)));
    assert!(misfit.take(&whole).unwrap_err().contains("does not fit"));

    assert_eq!(patched("héllo", &[]), Some("héllo".to_owned()));
    let inside_a_character = RecordedEdit {
        start: 2,
        old_len: 0,
        text: "!".to_owned(),
    };
    assert_eq!(patched("héllo", &[inside_a_character]), None);
}

/// The tenant's owner: every verb on the whole tenant.
fn owner() -> engram_data::authorize::Caller {
    engram_data::authorize::Caller::owner(
        engram_contract::TenantId::try_from("owner").expect("a tenant id"),
    )
}
