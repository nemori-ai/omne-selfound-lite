//! Reclaim over the real commit path: which versions stay, the state the
//! baseline folds to, and the answers of reads after it.
//!
//! Properties guarded: each row of the table of what a reclaim keeps has a
//! version checked against it; the state after a reclaim is the state
//! before it, key for key, but for the rows of the removed versions and the
//! references they held, and it is what a fold of the new log from the
//! start reaches; a removed version and an old feed cursor are answered
//! `history_expired` with the earliest readable position, while every kept
//! version reads as before, a text whose keyframe was removed among them;
//! the operation id of a removed record still replays; a second reclaim has
//! nothing to do; the log holds fewer bytes; a backup hold refuses a reclaim
//! and holds up the deletion of the prefix until it ends. Keeping a version
//! the table removes, removing one it keeps, or folding the baseline to
//! another state turns one of these red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test a failed unwrap is the failing assertion"
)]

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::graph::{declaration, envelope, node, settle};
use common::mem::{
    LogFault, MemLog, MemStates, Rig, applied, item_id, path, tenant, version, wait,
};
use engram_conformance::writes::{MutationKind, Payload};
use engram_contract::{
    ErrorCode, ItemId, ItemRef, NodeReadResult, NodeRef, Position, SubmitResult, TextReadResult,
};
use engram_data::Address;
use engram_data::WriterLimits;
use engram_data::authorize::Caller;
use engram_data::changes::{Asked, changes};
use engram_data::model::{Apply, Changed, Draft, Governing, LIFETIME_SECONDS};
use engram_data::ports::{LogStore, StateStore, Write};
use engram_data::read::{ReadError, read_text};
use engram_data::reclaim::{Outcome, Reclaim, ReclaimError, Replaced, no_longer_promised};
use engram_kernel::policy::{Facts, History, Retention};
use engram_kernel::{Batch, Envelope, Target};
use serde_json::{Map, Value, json};

const DAY: u64 = 86_400;
/// When the history below is reclaimed.
const NOW: u64 = 60 * DAY;

fn at(day: u64) -> String {
    format!("unix:{}", day * DAY)
}

fn owner() -> Caller {
    Caller::owner(tenant())
}

/// The rules every test here works under.
fn rules() -> Value {
    json!([
        {"layer": "prefix", "target": "latest/", "history": "latest"},
        {"layer": "prefix", "target": "period/", "retention": {"kind": "period", "days": 30}},
        {"layer": "prefix", "target": "hold/", "retention": {"kind": "legal_hold", "basis": "case-7"}},
        {"layer": "prefix", "target": "erase/", "retention": {"kind": "on_request"}}
    ])
}

fn declare(rig: &Rig) {
    declare_rules(rig, rules());
}

fn declare_rules(rig: &Rig, rules: Value) {
    let tenant = tenant();
    let owner = owner();
    let governing = || Governing {
        tenant: &tenant,
        writer: &rig.writer,
        states: rig.states.as_ref(),
        log: rig.log.as_ref(),
        keyring: rig.keyring.as_ref(),
        domain: "default",
        caller: &owner,
        attribution: common::mem::attribution("owner", "tool:model_change"),
        now: NOW,
        facts: Facts {
            baseline: true,
            ..Facts::default()
        },
    };
    let mut policy = Map::new();
    policy.insert("rules".to_owned(), rules);
    let draft = Draft {
        types: Vec::new(),
        constraints: Vec::new(),
        policy,
    };
    let proposed = wait(governing().propose(None, draft, LIFETIME_SECONDS, Apply::OnActivation))
        .expect("the rules are accepted");
    if let Changed::Proposed { changeset, .. } = proposed {
        wait(governing().activate(&changeset)).expect("the changeset activates");
    }
}

/// An envelope made on `day`.
fn on(day: u64, mut envelope: Envelope) -> Envelope {
    envelope.attribution.occurred_at = at(day);
    envelope
}

fn put(rig: &Rig, day: u64, at: &str, body: &str) -> ItemId {
    applied(rig.submit(on(day, rig.text(at, body, None)))).item_id
}

fn add(rig: &Rig, day: u64, at: &str, addition: &str) {
    applied(rig.submit(on(
        day,
        rig.envelope(
            MutationKind::TextAppend,
            at,
            Payload::TextAppend {
                addition: addition.to_owned(),
                derivation: None,
            },
            None,
            "tool:text_append",
        ),
    )));
}

fn delete(rig: &Rig, day: u64, at: &str) {
    applied(rig.submit(on(
        day,
        rig.envelope(
            MutationKind::ItemDelete,
            at,
            Payload::Delete,
            None,
            "tool:item_delete",
        ),
    )));
}

fn erase(rig: &Rig, at: &str) {
    applied(rig.submit(envelope(
        "item_erase",
        Target::Path {
            path: path(at),
            item_id: item_id("minted-erase"),
        },
        json!({"form": "erase"}),
    )));
}

fn reclaim(rig: &Rig, now: u64) -> Result<Outcome, ReclaimError> {
    let tenant = tenant();
    wait(
        Reclaim {
            tenant: &tenant,
            log: rig.log.as_ref(),
            states: rig.states.as_ref(),
            keyring: rig.keyring.as_ref(),
            blobs: None,
            now,
            upload_grace: std::time::Duration::from_secs(3600),
        }
        .run(),
    )
}

fn read(rig: &Rig, item: &ItemId, at: Option<u64>) -> Result<TextReadResult, ReadError> {
    let reader = rig.reader();
    let address = Address::Item {
        item_id: item.clone(),
        version: at.map(version),
    };
    wait(read_text(&reader.source(), &address, None))
}

fn body(rig: &Rig, item: &ItemId, at: Option<u64>) -> String {
    match read(rig, item, at).unwrap() {
        TextReadResult::Served { item, .. } => item.body,
        other => panic!("expected a served text, got {other:?}"),
    }
}

fn expired(rig: &Rig, item: &ItemId, at: u64) -> String {
    match read(rig, item, Some(at)) {
        Err(error) => {
            assert_eq!(error.code, ErrorCode::HistoryExpired, "{}", error.message);
            error.message
        }
        Ok(other) => panic!("version {at} was served after it was reclaimed: {other:?}"),
    }
}

/// The bytes the log holds: each record's line and its newline.
fn log_bytes(log: &MemLog) -> usize {
    wait(log.read(&tenant(), Position::from(1), 10_000))
        .unwrap()
        .iter()
        .map(|record| record.line().len() + 1)
        .sum()
}

/// The history the tests reclaim, written on the days it names.
struct Written {
    latest: ItemId,
    period: ItemId,
    hold: ItemId,
    kept: ItemId,
    gone: ItemId,
    erased: ItemId,
    media: ItemId,
}

fn history(rig: &Rig) -> Written {
    declare(rig);
    // Only the latest is promised; the latest is a patch on removed ones.
    let latest = put(rig, 0, "latest/a.md", "a one");
    add(rig, 1, "latest/a.md", " two");
    add(rig, 2, "latest/a.md", " three");
    // Kept 30 days after it is replaced.
    let period = put(rig, 0, "period/p.md", "p one");
    put(rig, 10, "period/p.md", "p two");
    put(rig, 50, "period/p.md", "p three");
    put(rig, 55, "period/p.md", "p four");
    let hold = put(rig, 0, "hold/h.md", "h one");
    put(rig, 1, "hold/h.md", "h two");
    let kept = put(rig, 0, "kept/k.md", "k one");
    put(rig, 1, "kept/k.md", "k two");
    // A deleted item under the latest rule: its tombstone stays.
    let gone = put(rig, 0, "latest/gone.md", "gone one");
    put(rig, 1, "latest/gone.md", "gone two");
    delete(rig, 2, "latest/gone.md");
    let erased = put(rig, 0, "erase/e.md", "erased one");
    put(rig, 1, "erase/e.md", "erased two");
    erase(rig, "erase/e.md");
    let media = applied(rig.media_write("latest/m.bin", 0, None)).item_id;
    applied(rig.media_write("latest/m.bin", 1, None));
    Written {
        latest,
        period,
        hold,
        kept,
        gone,
        erased,
        media,
    }
}

/// The feed after a reclaim through `head`: a cursor before it is answered
/// by name, one at it is served.
fn feed_is_read_after(rig: &Rig, head: u64) {
    let reader = rig.reader();
    let old = wait(changes(
        &reader.source(),
        Asked {
            since: None,
            prefix: None,
            limit: None,
        },
    ))
    .unwrap_err();
    assert_eq!(old.code, ErrorCode::HistoryExpired, "{}", old.message);
    let since = Position::from(head);
    assert!(
        wait(changes(
            &reader.source(),
            Asked {
                since: Some(&since),
                prefix: None,
                limit: None,
            },
        ))
        .is_ok(),
        "a cursor at the reclaimed position is served"
    );
    drop(reader);
}

#[test]
fn the_table_says_how_many_first_versions_are_no_longer_promised() {
    let at = |day: u64| Replaced::At(day * DAY);
    let replaced = [at(10), at(50), at(55)];
    let period = Retention::Period { days: 30 };
    let hold = Retention::LegalHold {
        basis: "case".to_owned(),
        until: None,
    };
    let rows: [(History, &Retention, &[Replaced], u64); 7] = [
        (History::Latest, &Retention::Forever, &replaced, 3),
        (History::Latest, &hold, &replaced, 0),
        (History::Versioned, &Retention::Forever, &replaced, 0),
        (History::Immutable, &Retention::OnRequest, &replaced, 0),
        (History::Versioned, &period, &replaced, 1),
        (
            History::Immutable,
            &period,
            &[Replaced::Gone, at(29), at(31)],
            2,
        ),
        (History::Versioned, &period, &[Replaced::Unknown, at(0)], 0),
    ];
    for (history, retention, replaced, expected) in rows {
        assert_eq!(
            no_longer_promised(history, retention, replaced, NOW),
            expected,
            "{history:?} {retention:?} {replaced:?}"
        );
    }
    assert_eq!(
        no_longer_promised(History::Latest, &Retention::Forever, &[], NOW),
        0
    );
}

#[test]
fn a_reclaim_keeps_what_is_promised_and_folds_to_the_same_state() {
    let rig = Rig::new();
    let written = history(&rig);
    let before = rig.snapshot();
    let bytes_before = log_bytes(&rig.log);
    let head = wait(rig.log.head(&tenant())).unwrap().0;

    let outcome = reclaim(&rig, NOW).unwrap();
    let Outcome::Reclaimed {
        through, versions, ..
    } = outcome
    else {
        panic!("expected a reclaim, got {outcome:?}");
    };
    assert_eq!(through.0, head);
    // latest/a.md 1 and 2, period/p.md 1, latest/gone.md 1 and 2, the first
    // media version.
    assert_eq!(versions, 6);
    assert!(
        log_bytes(&rig.log) < bytes_before,
        "the log holds fewer bytes"
    );

    // Each row of the table.
    assert_eq!(body(&rig, &written.latest, None), "a one two three");
    assert_eq!(body(&rig, &written.latest, Some(3)), "a one two three");
    let message = expired(&rig, &written.latest, 1);
    assert!(
        message.contains(&format!("earliest readable position is {}", head + 1)),
        "{message}"
    );
    expired(&rig, &written.latest, 2);
    expired(&rig, &written.period, 1);
    assert_eq!(body(&rig, &written.period, Some(2)), "p two");
    assert_eq!(body(&rig, &written.period, Some(3)), "p three");
    assert_eq!(body(&rig, &written.hold, Some(1)), "h one");
    assert_eq!(body(&rig, &written.kept, Some(1)), "k one");
    expired(&rig, &written.gone, 1);
    match read(&rig, &written.gone, Some(3)).unwrap() {
        TextReadResult::Deleted { .. } => {}
        other => panic!("the tombstone stays: {other:?}"),
    }
    assert_eq!(
        read(&rig, &written.erased, None).unwrap_err().code,
        ErrorCode::Erased
    );

    // The state is what it was, but for the removed rows and references.
    let after = rig.snapshot();
    let removed: Vec<(ItemId, u64)> = vec![
        (written.latest.clone(), 1),
        (written.latest.clone(), 2),
        (written.period.clone(), 1),
        (written.gone.clone(), 1),
        (written.gone.clone(), 2),
        (written.media.clone(), 1),
    ];
    let differs = |key: &[u8]| {
        engram_data::keys::version_of(key).is_some_and(|row| removed.contains(&row))
            || engram_data::keys::refs_of(key).is_some_and(|(_, item)| item == written.media)
            || key == engram_data::keys::earliest().as_slice()
    };
    let kept_before: Vec<_> = before.raw.iter().filter(|(key, _)| !differs(key)).collect();
    let kept_after: Vec<_> = after.raw.iter().filter(|(key, _)| !differs(key)).collect();
    assert_eq!(kept_before, kept_after, "every other key is as it was");
    for row in &removed {
        let key = engram_data::keys::version(&row.0, row.1);
        assert!(
            after.raw.iter().all(|(stored, _)| *stored != key),
            "{row:?}"
        );
    }
    assert_eq!(
        after.raw,
        rig.refold().raw,
        "a fold of the new log from the start"
    );

    feed_is_read_after(&rig, head);

    // Nothing is left to do, and the tenant takes writes again.
    assert!(matches!(
        reclaim(&rig, NOW).unwrap(),
        Outcome::NothingToReclaim { .. }
    ));
    let next = applied(rig.write("latest/a.md", "a four", None));
    assert_eq!(next.position.0, head + 2);
    // Version 3 stays readable until the next reclaim, which goes over the
    // baseline the first one left.
    assert_eq!(body(&rig, &written.latest, Some(3)), "a one two three");
    let again = reclaim(&rig, NOW).unwrap();
    assert!(
        matches!(again, Outcome::Reclaimed { versions: 1, .. }),
        "{again:?}"
    );
    expired(&rig, &written.latest, 3);
    assert_eq!(body(&rig, &written.latest, None), "a four");
    assert_eq!(body(&rig, &written.period, Some(2)), "p two");
    assert_eq!(rig.snapshot().raw, rig.refold().raw);
}

#[test]
fn the_operation_id_of_a_removed_record_still_replays() {
    let rig = Rig::new();
    declare(&rig);
    let first = on(0, rig.text("latest/r.md", "r one", None));
    let asked = applied(rig.together(vec![(Some("op-r1"), first.clone())]).remove(0));
    put(&rig, 1, "latest/r.md", "r two");
    assert!(matches!(
        reclaim(&rig, NOW).unwrap(),
        Outcome::Reclaimed { .. }
    ));
    expired(&rig, &asked.item_id, 1);
    match rig.together(vec![(Some("op-r1"), first)]).remove(0) {
        SubmitResult::Replayed { receipt } => assert_eq!(receipt.position.0, asked.position.0),
        other => panic!("expected the receipt it was given, got {other:?}"),
    }
}

#[test]
fn a_backup_hold_refuses_a_reclaim_and_holds_up_the_deletion() {
    let rig = Rig::new();
    declare(&rig);
    put(&rig, 0, "latest/b.md", "b one");
    put(&rig, 1, "latest/b.md", "b two");
    wait(
        rig.log
            .hold_backup(&tenant(), "backup-1", Duration::from_secs(60)),
    )
    .unwrap();
    let refused = reclaim(&rig, NOW).unwrap_err();
    assert!(matches!(refused, ReclaimError::BackupInProgress));
    assert!(
        refused.to_string().starts_with("BackupInProgress: "),
        "the operator reads the refusal by name: {refused}"
    );
    wait(rig.log.release_backup(&tenant(), "backup-1")).unwrap();

    let log = Arc::new(MemLog::faulty(LogFault::HoldOnBaseline));
    let rig = Rig::over(
        log,
        Arc::new(MemStates::default()),
        1024,
        WriterLimits::default(),
    );
    declare(&rig);
    put(&rig, 0, "latest/b.md", "b one");
    put(&rig, 1, "latest/b.md", "b two");
    let started = Instant::now();
    assert!(matches!(
        reclaim(&rig, NOW).unwrap(),
        Outcome::Reclaimed { .. }
    ));
    assert!(
        started.elapsed() >= Duration::from_millis(250),
        "the prefix was deleted while a backup held the log"
    );
    assert!(wait(rig.log.maintenance(&tenant())).unwrap().is_none());
}

#[test]
fn a_batch_from_before_the_reclaim_is_not_refused_for_it() {
    // A write asked of a version that was reclaimed is judged against what
    // the item has now: nothing it was based on is read from the prefix.
    let rig = Rig::new();
    declare(&rig);
    put(&rig, 0, "latest/c.md", "c one");
    put(&rig, 1, "latest/c.md", "c two");
    assert!(matches!(
        reclaim(&rig, NOW).unwrap(),
        Outcome::Reclaimed { .. }
    ));
    let written = applied(rig.write("latest/c.md", "c three", Some(2)));
    assert_eq!(written.version.get(), 3);
}

#[test]
fn a_finish_clears_the_mark_only_over_the_state_its_baseline_folds_to() {
    // A run that finds its own baseline installed only clears the mark once
    // the state is what that baseline folds to; a state at the reclaim
    // record that holds anything else is reported, and the mark stays.
    let rig = Rig::new();
    declare(&rig);
    put(&rig, 0, "latest/d.md", "d one");
    put(&rig, 1, "latest/d.md", "d two");
    assert!(matches!(
        reclaim(&rig, NOW).unwrap(),
        Outcome::Reclaimed { .. }
    ));
    let tenant = tenant();
    let baseline = wait(rig.log.baseline(&tenant)).unwrap().unwrap();
    let at = wait(rig.states.view(&tenant)).unwrap().watermark();

    // Run again over the state it left, the reclaim only finishes.
    let reason = format!("{}: a reclaim is under way", baseline.id);
    wait(rig.log.mark_maintenance(&tenant, &reason)).unwrap();
    assert!(matches!(
        reclaim(&rig, NOW).unwrap(),
        Outcome::Finished { .. }
    ));
    assert!(wait(rig.log.maintenance(&tenant)).unwrap().is_none());

    wait(rig.states.reset(&tenant)).unwrap();
    wait(rig.states.apply(
        &tenant,
        Position::from(1),
        at.clone(),
        &[Write::Put(b"stray".to_vec(), b"key".to_vec())],
    ))
    .unwrap();
    wait(rig.log.mark_maintenance(&tenant, &reason)).unwrap();

    let refused = reclaim(&rig, NOW);
    assert!(
        matches!(refused, Err(ReclaimError::Differs(_))),
        "a finish over a state at {at:?} that is not the baseline's: {refused:?}"
    );
    let said = refused.unwrap_err().to_string();
    assert!(
        said.starts_with("the baseline does not fold to the current state"),
        "the operator is told what failed: {said}"
    );
    assert_eq!(
        wait(rig.log.maintenance(&tenant)).unwrap().as_deref(),
        Some(reason.as_str()),
        "the mark stays while the state differs"
    );
}

/// A change made to the state behind the log's back.
type Damage = fn(&Rig, &ItemId);

#[test]
fn a_state_the_log_does_not_fold_to_is_refused_and_nothing_is_written() {
    // The baseline's fold is compared with the state key by key before
    // anything is written: a changed row, or a version row of an item none
    // of whose versions is removed, is reported by name.
    let damages: [(&str, Damage); 2] = [
        ("a changed row", |rig, kept| {
            rig.states
                .rewrite(&engram_data::keys::version(kept, 1), |value| {
                    let mut changed = value.to_vec();
                    changed.push(b' ');
                    changed
                });
        }),
        ("a row the log never wrote", |rig, kept| {
            rig.states
                .insert(engram_data::keys::version(kept, 9), b"{}".to_vec());
        }),
    ];
    for (damage, apply) in damages {
        let rig = Rig::new();
        declare(&rig);
        let kept = put(&rig, 0, "kept/k.md", "k one");
        put(&rig, 0, "latest/a.md", "a one");
        put(&rig, 1, "latest/a.md", "a two");
        apply(&rig, &kept);
        let refused = reclaim(&rig, NOW);
        assert!(
            matches!(refused, Err(ReclaimError::Differs(_))),
            "{damage}: {refused:?}"
        );
        let said = refused.unwrap_err().to_string();
        assert!(
            said.contains("does not fold to the current state") && said.contains("keys"),
            "{damage}: the operator reads what differs: {said}"
        );
        assert!(
            wait(rig.log.baseline(&tenant())).unwrap().is_none(),
            "{damage}: no baseline is installed"
        );
        assert!(
            wait(rig.log.maintenance(&tenant())).unwrap().is_none(),
            "{damage}: no mark is left"
        );
    }
}

#[test]
fn a_record_that_also_wrote_an_erased_item_is_kept_as_it_was() {
    let rig = Rig::new();
    declare(&rig);
    let together = Batch {
        envelopes: vec![
            on(0, rig.text("erase/x.md", "x one", None)),
            on(0, rig.text("kept/y.md", "y one", None)),
        ],
    };
    applied(wait(rig.writer.submit(None, &together, &owner())));
    put(&rig, 0, "latest/z.md", "z one");
    put(&rig, 1, "latest/z.md", "z two");
    erase(&rig, "erase/x.md");
    let outcome = reclaim(&rig, NOW).unwrap();
    assert!(
        matches!(outcome, Outcome::Reclaimed { versions: 1, .. }),
        "{outcome:?}"
    );
    let at_path = Address::Path(path("kept/y.md"));
    match wait(read_text(&rig.reader().source(), &at_path, None)).unwrap() {
        TextReadResult::Served { item, .. } => assert_eq!(item.body, "y one"),
        other => panic!("the other item of the kept record reads: {other:?}"),
    }
    assert_eq!(rig.snapshot().raw, rig.refold().raw);
}

/// An erased media item whose bytes another item also holds: after a
/// reclaim the other item still holds them, and the state is what a fold
/// of the new log gives.
#[test]
fn an_erased_media_item_sharing_its_bytes_folds_in_the_baseline_as_in_the_state() {
    let rig = Rig::new();
    declare(&rig);
    let shared = applied(rig.media_write("erase/m.bin", 0, None)).item_id;
    let holder = applied(rig.media_write("kept/n.bin", 0, None)).item_id;
    put(&rig, 0, "latest/z.md", "z one");
    put(&rig, 1, "latest/z.md", "z two");
    erase(&rig, "erase/m.bin");
    let held = |item: &ItemId| {
        rig.snapshot()
            .raw
            .iter()
            .any(|(key, _)| engram_data::keys::refs_of(key).is_some_and(|(_, by)| by == *item))
    };
    assert!(!held(&shared), "the erasure dropped its reference");
    assert!(held(&holder), "the other item keeps its own");
    let outcome = reclaim(&rig, NOW).unwrap();
    assert!(
        matches!(outcome, Outcome::Reclaimed { versions: 1, .. }),
        "{outcome:?}"
    );
    assert!(held(&holder));
    assert_eq!(rig.snapshot().raw, rig.refold().raw);
}

#[test]
fn a_removed_version_leaves_none_of_its_content_in_the_baseline() {
    let rig = Rig::new();
    declare(&rig);
    put(&rig, 0, "latest/a.md", "a removed body");
    put(&rig, 1, "latest/a.md", "a kept body");
    assert!(matches!(
        reclaim(&rig, NOW).unwrap(),
        Outcome::Reclaimed { versions: 1, .. }
    ));
    let tenant = tenant();
    let baseline = wait(rig.log.baseline(&tenant)).unwrap().unwrap();
    let records = wait(rig.log.baseline_records(&tenant, &baseline.id))
        .unwrap()
        .unwrap();
    let opened: Vec<String> = records
        .iter()
        .map(|sealed| {
            let record = wait(sealed.open(&tenant, &rig.keyring)).unwrap();
            serde_json::to_string(&record).unwrap()
        })
        .collect();
    assert!(
        opened.iter().any(|record| record.contains("a kept body")),
        "the kept version is read back"
    );
    let left: Vec<&String> = opened
        .iter()
        .filter(|record| record.contains("a removed body"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn a_node_under_only_the_latest_keeps_its_current_version() {
    // A node type whose rule keeps only the latest loses its earlier
    // versions; a node type kept for good keeps every one. Reading a lost
    // version of a node answers the same way a text does.
    let rig = Rig::new();
    for (name, payload) in [
        (
            "task",
            json!({"form": "type", "kind": "node", "fields": [{"name": "title", "value": "text"}]}),
        ),
        (
            "note",
            json!({"form": "type", "kind": "node", "fields": [{"name": "title", "value": "text"}]}),
        ),
    ] {
        assert!(matches!(
            settle(&rig, vec![declaration(name, payload)]),
            engram_data::Answer::Applied { .. }
        ));
    }
    declare_rules(
        &rig,
        json!([
            {"layer": "type", "target": "task", "history": "latest"},
            {"layer": "type", "target": "note", "history": "versioned"}
        ]),
    );
    let title = |value: &str| json!([{"name": "title", "type": "text", "value": value}]);
    let write = |node_type: &str, value: &str, minted: &str| {
        let mut envelope = node(node_type, "one", title(value), minted);
        envelope.attribution.occurred_at = at(0);
        applied(rig.submit(envelope)).item_id
    };
    let task = write("task", "task one", "minted-task");
    write("task", "task two", "minted-task");
    let note = write("note", "note one", "minted-note");
    write("note", "note two", "minted-note");

    let outcome = reclaim(&rig, NOW).unwrap();
    assert!(
        matches!(outcome, Outcome::Reclaimed { versions: 1, .. }),
        "{outcome:?}"
    );
    let reader = rig.reader();
    let source = reader.source();
    let read = |item: &ItemId, at: Option<u64>| {
        wait(engram_data::graph::read_node(
            &source,
            &NodeRef::ItemRef(ItemRef { id: item.clone() }),
            at.map(version).as_ref(),
            None,
        ))
    };
    let lost = read(&task, Some(1)).unwrap_err();
    assert_eq!(lost.code, ErrorCode::HistoryExpired, "{lost:?}");
    assert!(matches!(
        read(&task, None).unwrap(),
        NodeReadResult::Served { .. }
    ));
    assert!(matches!(
        read(&note, Some(1)).unwrap(),
        NodeReadResult::Served { .. }
    ));
    drop(reader);
    assert_eq!(rig.snapshot().raw, rig.refold().raw);
}

/// Governance keeps every version whatever the domain's rules say: under a
/// rule that keeps only the latest of everything in the domain, a covenant
/// declared twice keeps both versions through a reclaim, while a text there
/// loses its first.
#[test]
fn governance_keeps_every_version_under_a_rule_that_keeps_only_the_latest() {
    let rig = Rig::new();
    declare_rules(&rig, json!([{"layer": "domain", "history": "latest"}]));
    declare_rules(
        &rig,
        json!([
            {"layer": "domain", "history": "latest"},
            {"layer": "prefix", "target": "kept/", "history": "versioned"}
        ]),
    );
    let text = put(&rig, 0, "notes/a.md", "a one");
    put(&rig, 1, "notes/a.md", "a two");
    let governed: Vec<u64> = engram_kernel::Schema::domain_types()
        .iter()
        .map(|declared| declared.number)
        .collect();
    let governance_rows = |rig: &Rig| -> Vec<(ItemId, u64)> {
        let view = rig.view();
        rig.snapshot()
            .raw
            .iter()
            .filter_map(|(key, _)| engram_data::keys::version_of(key))
            .filter(|(item, _)| {
                wait(engram_data::structure::entry(view.as_ref(), item))
                    .unwrap()
                    .is_some_and(|entry| governed.contains(&entry.type_number))
            })
            .collect()
    };
    let before = governance_rows(&rig);
    assert!(
        before.iter().any(|(_, number)| *number > 1),
        "a governance node has a version before its latest: {before:?}"
    );
    let outcome = reclaim(&rig, NOW).unwrap();
    assert!(
        matches!(outcome, Outcome::Reclaimed { versions: 1, .. }),
        "only the text's first version goes: {outcome:?}"
    );
    assert_eq!(governance_rows(&rig), before);
    expired(&rig, &text, 1);
}

#[test]
fn fold_read_only_matches_state_and_refuses_a_hole() {
    let rig = Rig::new();
    declare(&rig);
    put(&rig, 0, "latest/a.md", "one");
    put(&rig, 1, "latest/a.md", "two");
    let tenant = tenant();
    let (head, view) = wait(engram_data::reclaim::fold_read_only(
        &tenant,
        rig.log.as_ref(),
        rig.keyring.as_ref(),
    ))
    .unwrap();
    assert_eq!(head.0, view.watermark().0);
    assert_eq!(head.0, wait(rig.log.head(&tenant)).unwrap().0);
    let live_view = rig.view();
    let all = engram_data::ports::KeyRange {
        start: Vec::new(),
        end: vec![0xff],
    };
    let live_entries = wait(engram_data::state::scan_all(
        live_view.as_ref(),
        all.clone(),
    ))
    .unwrap();
    drop(live_view);
    let folded_entries = wait(engram_data::state::scan_all(view.as_ref(), all)).unwrap();
    assert_eq!(folded_entries, live_entries);

    // After reclaim, fold_read_only starts from the baseline and still matches.
    let outcome = reclaim(&rig, NOW).unwrap();
    assert!(matches!(outcome, Outcome::Reclaimed { versions: 1, .. }));
    let (head2, view2) = wait(engram_data::reclaim::fold_read_only(
        &tenant,
        rig.log.as_ref(),
        rig.keyring.as_ref(),
    ))
    .unwrap();
    assert_eq!(head2.0, view2.watermark().0);
    assert_eq!(head2.0, wait(rig.log.head(&tenant)).unwrap().0);
}
