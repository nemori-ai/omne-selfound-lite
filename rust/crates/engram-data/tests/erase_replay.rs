//! Erasure over the real commit path: the decision table, the fold that
//! makes it hold, and the answers of reads after it.
//!
//! Properties guarded: the erase decision answers each row in order; the
//! incremental fold after erasure is key-for-key the state a fold from the
//! beginning reaches with the item's key destroyed; a key destroyed after
//! an append but before the state advanced is destroyed on the next start;
//! a missing key is a named maintenance failure, never an erasure; reads
//! of an erased item answer by their own name; and the policy declaration
//! reads the composition and the log. Applying one more effect of an
//! erased item, turning a missing key into an erasure, or accepting an
//! erasure the logs cannot purge turns one of these red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test a failed unwrap is the failing assertion"
)]

mod common;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use common::graph::{drop_item, edge, envelope, keyed, node, seeded, settle};
use common::mem::{
    Driver, MemStates, Rig, applied, attribution, everything, item_id, path, tenant, version, wait,
};
use engram_access::{Grant, Holder, Identity, Kind, Party, Scope, Verb};
use engram_conformance::writes::{CitationClaim, DerivationClaim};
use engram_contract::{
    ChangesResult, CitationState, Digest, ErrorCode, ItemId, ItemLineageResult, ItemListResult,
    LineageDirection, Position, SubmitResult, TextReadResult,
};
use engram_data::Address;
use engram_data::authorize::Caller;
use engram_data::changes::{Asked, changes};
use engram_data::keyring::KeyringError;
use engram_data::lineage::item_lineage;
use engram_data::model::{Apply, Changed, Draft, Governing, LIFETIME_SECONDS, Refused};
use engram_data::ports::{BlobId, KeySubject, LogStore, StateStore};
use engram_data::read::{list_items, list_versions, read_text};
use engram_data::record::{
    LogRecord, RecordedEffect, RecordedEffectKind, RecordedReceipt, RecordedValue,
};
use engram_data::seal::SealedRecord;
use engram_data::state;
use engram_data::{Answer, Stores, WriterLimits, catch_up};
use engram_kernel::policy::Facts;
use engram_kernel::{Batch, Envelope, Target};
use engram_store_sqlite::{Database, SqliteKeys, SqliteLog, SqliteState};
use serde_json::{Map, Value, json};

const DOMAIN: &str = "default";
const NOW: u64 = 1_000_000;

fn owner() -> Caller {
    Caller::owner(tenant())
}

fn erase_by_id(item: &ItemId) -> Envelope {
    envelope(
        "item_erase",
        Target::Item {
            item_id: item.clone(),
        },
        json!({"form": "erase"}),
    )
}

fn erase_by_path(at: &str) -> Envelope {
    envelope(
        "item_erase",
        Target::Path {
            path: path(at),
            item_id: item_id("minted-erase"),
        },
        json!({"form": "erase"}),
    )
}

fn governing<'a>(
    rig: &'a Rig,
    tenant: &'a engram_contract::TenantId,
    caller: &'a Caller,
    facts: Facts,
) -> Governing<'a> {
    Governing {
        tenant,
        writer: &rig.writer,
        states: rig.states.as_ref(),
        log: rig.log.as_ref(),
        keyring: rig.keyring.as_ref(),
        domain: DOMAIN,
        caller,
        attribution: attribution("owner", "tool:model_change"),
        now: NOW,
        facts,
    }
}

/// Propose `policy` rules through a changeset, as `model_change` does.
fn propose_with(governing: &Governing<'_>, rules: Value) -> Result<Changed, Refused> {
    let mut policy = Map::new();
    policy.insert("rules".to_owned(), rules);
    let draft = Draft {
        types: Vec::new(),
        constraints: Vec::new(),
        policy,
    };
    wait(governing.propose(None, draft, LIFETIME_SECONDS, Apply::OnActivation))
}

fn propose(rig: &Rig, rules: Value, facts: Facts) -> Result<Changed, Refused> {
    let (tenant, owner) = (tenant(), owner());
    propose_with(&governing(rig, &tenant, &owner, facts), rules)
}

/// Declare `policy` rules: propose them and activate the changeset.
fn declare_with(governing: &Governing<'_>, rules: Value) {
    match propose_with(governing, rules).expect("the declaration is accepted") {
        Changed::Proposed { changeset, .. } => {
            wait(governing.activate(&changeset)).expect("the changeset activates");
        }
        Changed::Activated { .. } => {}
        other => panic!("an unexpected proposal answer: {other:?}"),
    }
}

fn declare(rig: &Rig, rules: Value, facts: Facts) {
    let (tenant, owner) = (tenant(), owner());
    declare_with(&governing(rig, &tenant, &owner, facts), rules);
}

fn declare_refused(rig: &Rig, rules: Value, facts: Facts) -> Refused {
    propose(rig, rules, facts).expect_err("the declaration is refused")
}

fn on_request(rig: &Rig) {
    declare(
        rig,
        json!([{"layer": "domain", "retention": {"kind": "on_request"}}]),
        Facts::default(),
    );
}

fn receipt(result: SubmitResult) -> engram_contract::Receipt {
    applied(result)
}

fn text(rig: &Rig, at: &str, body: &str) -> ItemId {
    receipt(rig.write(at, body, None)).item_id
}

/// A derivation claim over the first version of `item`.
fn claim_over(item: &ItemId) -> DerivationClaim {
    DerivationClaim {
        kind: "extraction".to_owned(),
        processor: "agent-a".to_owned(),
        sources: vec![CitationClaim {
            item_id: item.clone(),
            version: version(1),
            range: None,
            at: None,
        }],
    }
}

fn refusal(answer: Answer) -> ErrorCode {
    match answer {
        Answer::Rejected { violations } => {
            assert_ne!(violations.len(), 0, "a rejection carries a violation");
            violations[0].code
        }
        other => panic!("expected a rejection, got {other:?}"),
    }
}

fn rejection(answer: Answer) -> engram_contract::Violation {
    match answer {
        Answer::Rejected { violations } => violations[0].clone(),
        other => panic!("expected a rejection, got {other:?}"),
    }
}

fn detail<'a>(violation: &'a engram_contract::Violation, key: &str) -> &'a str {
    let Some((_, value)) = violation
        .details
        .iter()
        .find(|(name, _)| name.as_str() == key)
    else {
        panic!("no detail `{key}` in {violation:?}");
    };
    value.as_str()
}

fn person(name: &str, initial: &[(Scope, Verb)]) -> Caller {
    Caller {
        identity: Identity {
            tenant: tenant(),
            actor: Party {
                name: name.to_owned(),
                groups: BTreeSet::new(),
            },
            kind: Kind::Human,
            on_behalf_of: None,
        },
        initial: initial
            .iter()
            .map(|(scope, verb)| Grant {
                holder: Holder::Principal(name.to_owned()),
                scope: scope.clone(),
                verb: *verb,
            })
            .collect(),
    }
}

fn settle_as(rig: &Rig, caller: &Caller, envelopes: Vec<Envelope>) -> Answer {
    wait(rig.writer.settle(None, &Batch { envelopes }, caller))
}

fn erased_position(answer: Answer) -> u64 {
    match answer {
        Answer::Applied { receipt, .. } => receipt.position.0,
        Answer::Unchanged { position, .. } => position.0,
        other => panic!("expected applied or unchanged, got {other:?}"),
    }
}

/// A small linear congruential generator so a failing case is reproducible
/// from its seed.
struct Lcg(u64);

impl Lcg {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03)
    }

    fn below(&mut self, bound: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(self.0 >> 33).expect("a draw fits a usize") % bound
    }
}

const PATHS: [&str; 4] = ["a.md", "b.md", "dir/c.md", "dir/d.md"];

fn live(rig: &Rig) -> Vec<(ItemId, u64)> {
    rig.snapshot()
        .items
        .into_iter()
        .map(|(id, item)| (id, item.version.get()))
        .collect()
}

/// One random sequence with writes, appends, media, moves, deletes, checks
/// and erasures, then the running state compared key for key with a fold
/// from the beginning.
#[test]
fn erasing_leaves_the_incremental_fold_equal_to_a_fold_from_the_start() {
    const CASES: u64 = 2000;
    let mut erased_cases = 0u64;
    for case in 0..CASES {
        let rig = Rig::new();
        on_request(&rig);
        let mut rng = Lcg::new(case);
        let steps = 3 + rng.below(4);
        for _ in 0..steps {
            let at = PATHS[rng.below(PATHS.len())];
            match rng.below(12) {
                0..=3 => {
                    let body = format!("body {case} {}", rng.below(1000));
                    let _ = rig.write(at, &body, None);
                }
                4..=5 => {
                    let addition = format!(" +{}", rng.below(100));
                    let _ = rig.append(at, &addition);
                }
                6..=7 => {
                    let index = rng.below(3);
                    let _ = rig.media_write(at, index, None);
                }
                8 => {
                    let to = PATHS[rng.below(PATHS.len())];
                    let _ = rig.move_item(at, to, None);
                }
                9 => {
                    let _ = rig.delete(at, None);
                }
                10 => {
                    let items = live(&rig);
                    if let Some((source, at_version)) = items.get(rng.below(items.len().max(1))) {
                        let claim = DerivationClaim {
                            kind: "extraction".to_owned(),
                            processor: "agent-a".to_owned(),
                            sources: vec![CitationClaim {
                                item_id: source.clone(),
                                version: version(*at_version),
                                range: None,
                                at: None,
                            }],
                        };
                        let _ = rig.write_claimed(at, "derived", None, Some(claim));
                    }
                }
                _ => {
                    let items = live(&rig);
                    if let Some((item, _)) = items.get(rng.below(items.len().max(1))) {
                        let answer = settle(&rig, vec![erase_by_id(item)]);
                        if matches!(answer, Answer::Applied { .. }) {
                            erased_cases += 1;
                        }
                    } else {
                        let _ = rig.write(at, "seed", None);
                        if let Some((item, _)) = live(&rig).first() {
                            let answer = settle(&rig, vec![erase_by_id(item)]);
                            if matches!(answer, Answer::Applied { .. }) {
                                erased_cases += 1;
                            }
                        }
                    }
                }
            }
        }
        // Every case ends with at least one erasure of a live item.
        let items = live(&rig);
        if let Some((item, _)) = items.get(rng.below(items.len().max(1))) {
            let answer = settle(&rig, vec![erase_by_id(item)]);
            if matches!(answer, Answer::Applied { .. }) {
                erased_cases += 1;
            }
        }
        let running = rig.snapshot();
        let fresh = rig.refold();
        assert_eq!(
            running.raw, fresh.raw,
            "case {case}: a fold from the start differs after erasure"
        );
    }
    assert!(
        erased_cases >= CASES / 2,
        "only {erased_cases} cases erased"
    );
}

/// A record that landed and whose key was not destroyed before the process
/// died: the next start destroys the key and leaves the folded state as the
/// incremental one.
#[test]
fn a_crash_after_the_erase_record_landed_destroys_the_key_on_the_next_start() {
    let rig = Rig::new();
    on_request(&rig);
    let id = text(&rig, "a.md", "before");
    applied(rig.append("a.md", " and after"));
    let keyring = rig.log.keyring();
    assert!(
        wait(keyring.content_key(&tenant(), &KeySubject::Item(id.clone()))).is_ok(),
        "the item has its key before the erasure"
    );
    let item = rig.snapshot().items[&id].entry.clone();
    let at = wait(rig.log.head(&tenant())).unwrap().0 + 1;
    let record = LogRecord {
        position: at,
        operation_id: None,
        fingerprint: None,
        domain: DOMAIN.to_owned(),
        schema_version: 0,
        batch: Vec::new(),
        attribution: Vec::new(),
        effects: vec![RecordedEffect::Erase {
            item_id: id.clone(),
            version: item.version.clone(),
            kind: RecordedEffectKind::Text,
        }],
        receipt: RecordedReceipt::item(Position::from(at), None, id.clone(), item.version),
        reclaim: None,
    };
    rig.log.push(&record);
    assert_eq!(wait(rig.log.head(&tenant())).unwrap().0, at);
    assert!(
        wait(keyring.content_key(&tenant(), &KeySubject::Item(id.clone()))).is_ok(),
        "the key was not destroyed before the crash"
    );
    // The state never took the record: it stands where the crash left it.
    assert_eq!(rig.view().watermark().0, at - 1);
    // The next start redoes what the crash interrupted: it destroys the key
    // and folds the erasure.
    wait(catch_up(
        &tenant(),
        rig.log.as_ref(),
        rig.states.as_ref(),
        &keyring,
    ))
    .unwrap();
    match wait(keyring.content_key(&tenant(), &KeySubject::Item(id.clone()))) {
        Err(engram_data::keyring::KeyringError::Destroyed { at: destroyed, .. }) => {
            assert_eq!(destroyed.0, at);
        }
        other => panic!("the key of the erased item is not destroyed: {other:?}"),
    }
    {
        let view = rig.view();
        let mark = wait(state::erased(view.as_ref(), &id))
            .unwrap()
            .expect("the erased item leaves its mark");
        assert_eq!(mark.at.0, at);
    }
    assert_eq!(rig.refold().raw, rig.snapshot().raw);
}

/// On SQLite, where the current state and the key role share one database,
/// a start that redoes an erasure lets go of the state it read before the
/// key role folds the destroyed key out of the write-ahead log. Destroying
/// while that read is still open holds the checkpoint up until it gives up.
#[test]
fn redoing_an_erasure_where_state_and_keys_share_a_database_does_not_wait_on_its_own_read() {
    let dir = tempfile::tempdir().unwrap();
    let database = Database::open(dir.path().join("engram.db")).unwrap();
    let log: Arc<dyn LogStore> = Arc::new(SqliteLog::new(Arc::clone(&database)));
    let states: Arc<dyn StateStore> = Arc::new(SqliteState::new(Arc::clone(&database)));
    let keyring = engram_conformance::master::keyring(Arc::new(SqliteKeys::new(database)));
    let driver = Driver::start(
        Stores {
            log: Arc::clone(&log),
            states: Arc::clone(&states),
            content: None,
            projector: None,
            keyring: Arc::clone(&keyring),
        },
        1024,
        WriterLimits::default(),
        0,
    );
    let (tenant, owner) = (tenant(), owner());
    declare_with(
        &Governing {
            tenant: &tenant,
            writer: &driver.writer,
            states: states.as_ref(),
            log: log.as_ref(),
            keyring: keyring.as_ref(),
            domain: DOMAIN,
            caller: &owner,
            attribution: attribution("owner", "tool:model_change"),
            now: NOW,
            facts: Facts::default(),
        },
        json!([{"layer": "domain", "retention": {"kind": "on_request"}}]),
    );
    let id = receipt(driver.write("a.md", "before", None)).item_id;
    let erased_at = erased_position(wait(driver.writer.settle(
        None,
        &Batch {
            envelopes: vec![erase_by_id(&id)],
        },
        &owner,
    )));
    wait(driver.writer.shutdown());
    // The state as a restore leaves it: behind a log that holds the erasure.
    wait(states.reset(&tenant)).unwrap();

    // Its own runtime, so a redo that hangs fails here and is not waited on.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let redone = runtime.block_on(async {
        tokio::time::timeout(
            Duration::from_secs(30),
            catch_up(&tenant, log.as_ref(), states.as_ref(), &keyring),
        )
        .await
    });
    runtime.shutdown_background();
    let head = redone
        .expect("the redo does not wait on the state's own read")
        .unwrap();
    assert_eq!(head.0, erased_at);
    let view = wait(states.view(&tenant)).unwrap();
    let mark = wait(state::erased(view.as_ref(), &id))
        .unwrap()
        .expect("the erased item leaves its mark");
    assert_eq!(mark.at.0, erased_at);
}

/// A log that stops before the erasure, read with the key role as it is
/// after it, as a restore of an older data backup with the current key
/// role reads it: the item's effects are dropped and it answers `erased`,
/// at the position its key was destroyed, as it did before the restore.
#[test]
fn a_log_that_stops_before_the_erasure_still_answers_erased_with_the_key_destroyed() {
    let rig = Rig::new();
    on_request(&rig);
    let id = text(&rig, "a.md", "before");
    applied(rig.append("a.md", " and after"));
    let kept = text(&rig, "b.md", "kept");
    let erased_at = erased_position(settle(&rig, vec![erase_by_id(&id)]));
    let before = {
        let view = rig.view();
        wait(state::erased(view.as_ref(), &id)).unwrap().unwrap()
    };
    // The log as it stood before the erasure, folded with the keys as they
    // are now.
    let older = Rig::over(
        rig.log.cut_before(erased_at),
        Arc::new(MemStates::default()),
        1024,
        WriterLimits::default(),
    );
    let view = older.view();
    let mark = wait(state::erased(view.as_ref(), &id))
        .unwrap()
        .expect("an item whose key was destroyed leaves the erased mark");
    assert_eq!(mark.at.0, erased_at);
    assert_eq!(mark.version, before.version);
    assert_eq!(mark.kind, before.kind);
    assert_eq!(mark.domain, before.domain);
    assert!(wait(state::item(view.as_ref(), &id)).unwrap().is_none());
    assert_eq!(
        refusal_of_read(&older, &id),
        ErrorCode::Erased,
        "a read of the item answers erased"
    );
    assert!(
        wait(state::item(view.as_ref(), &kept)).unwrap().is_some(),
        "the other item reads as before"
    );
    // A fold from the start of that log reaches the same state.
    assert_eq!(older.refold().raw, older.snapshot().raw);
}

/// The same holds for every kind of item: a log cut before the erasures
/// leaves each erased item the mark the full log gave it, of its own kind
/// and at its last version, for media, a node, an edge, a deleted node, and
/// a node and a text written in one record.
#[test]
fn a_log_that_stops_before_the_erasures_marks_each_kind_as_the_full_log_does() {
    let rig = seeded();
    on_request(&rig);
    let media = receipt(rig.media_write("media/a.bin", 0, None)).item_id;
    let ids = common::graph::accepted(
        &rig,
        vec![
            node("person", "ada", common::graph::display("Ada"), "n-1"),
            node("component", "billing", json!([]), "n-2"),
            edge(
                "owns",
                keyed("person", "ada"),
                keyed("component", "billing"),
                "e-1",
            ),
            node("person", "grace", common::graph::display("Grace"), "n-3"),
        ],
    );
    let (edge_id, deleted) = (ids[2].0.clone(), ids[3].0.clone());
    let dropped = settle(&rig, vec![drop_item(&deleted)]);
    assert!(matches!(dropped, Answer::Applied { .. }), "{dropped:?}");
    // One record that writes a node and then a text: each takes its own
    // kind, not the kind of the other item the record left out.
    let mixed = common::graph::accepted(
        &rig,
        vec![
            node("component", "ledger", json!([]), "n-4"),
            rig.text("notes/t.md", "t one", None),
        ],
    );
    let (ledger, note) = (mixed[0].0.clone(), mixed[1].0.clone());
    let first = erased_position(settle(&rig, vec![erase_by_id(&media)]));
    for item in [&edge_id, &deleted, &ledger, &note] {
        let erased = settle(&rig, vec![erase_by_id(item)]);
        assert!(matches!(erased, Answer::Applied { .. }), "{erased:?}");
    }
    let marks = |rig: &Rig| {
        let view = rig.view();
        [&media, &edge_id, &deleted, &ledger, &note].map(|item| {
            let mark = wait(state::erased(view.as_ref(), item))
                .unwrap()
                .expect("an erased item leaves its mark");
            (mark.kind, mark.version)
        })
    };
    let full = marks(&rig);
    assert_eq!(
        full.clone().map(|(kind, _)| kind),
        [
            state::ErasedKind::Media,
            state::ErasedKind::Edge,
            state::ErasedKind::Node,
            state::ErasedKind::Node,
            state::ErasedKind::Text
        ]
    );
    let older = Rig::over(
        rig.log.cut_before(first),
        Arc::new(MemStates::default()),
        1024,
        WriterLimits::default(),
    );
    assert_eq!(marks(&older), full);
    assert_eq!(older.refold().raw, older.snapshot().raw);
}

fn refusal_of_read(rig: &Rig, item: &ItemId) -> ErrorCode {
    let reader = rig.reader();
    match wait(read_text(
        &reader.source(),
        &Address::Item {
            item_id: item.clone(),
            version: None,
        },
        None,
    )) {
        Err(error) => error.code,
        Ok(answer) => panic!("the erased item was read: {answer:?}"),
    }
}

/// Removing a key without a destroyed mark is a maintenance failure naming
/// what is missing, never an erasure.
#[test]
fn deleting_a_key_in_use_answers_maintenance_with_key_missing() {
    let rig = Rig::new();
    on_request(&rig);
    let id = text(&rig, "a.md", "first");
    applied(rig.append("a.md", " second"));
    rig.log
        .keys()
        .forget(&tenant(), &KeySubject::Item(id.clone()));
    let view = rig.view();
    let fresh_keyring = engram_conformance::master::keyring(rig.log.keys());
    let source = engram_data::Source {
        tenant: &tenant(),
        view: view.as_ref(),
        log: rig.log.as_ref(),
        keyring: &fresh_keyring,
        scope: everything(),
    };
    let address = Address::Item {
        item_id: id,
        version: Some(version(1)),
    };
    let error = wait(read_text(&source, &address, None)).unwrap_err();
    assert_eq!(error.code, ErrorCode::Maintenance);
    assert!(error.message.contains("KeyMissing"), "{}", error.message);
    let fresh = common::mem::MemStates::default();
    let load = wait(catch_up(
        &tenant(),
        rig.log.as_ref(),
        &fresh,
        &fresh_keyring,
    ))
    .unwrap_err();
    assert!(
        format!("{load:?}").contains("KeyMissing"),
        "the redo names the missing key: {load:?}"
    );
}

/// Rows 1 to 3 of the erase decision table: no erase grant, an address
/// that is not there, and an item already erased.
#[test]
fn the_erase_table_refuses_without_a_grant_and_answers_erasure_again() {
    // Row 1: no erase grant at the address, even for an item that is not
    // there.
    let rig = Rig::new();
    let bob = person("bob", &[(Scope::Tenant, Verb::Read)]);
    let missing = item_id("never-there");
    match settle_as(&rig, &bob, vec![erase_by_id(&missing)]) {
        Answer::NoGrant { message } => assert!(message.contains("erase"), "{message}"),
        other => panic!("expected no_grant, got {other:?}"),
    }
    on_request(&rig);
    let existing = text(&rig, "a.md", "one");
    match settle_as(&rig, &bob, vec![erase_by_id(&existing)]) {
        Answer::NoGrant { .. } => {}
        other => panic!("expected no_grant, got {other:?}"),
    }

    // Row 2: absent, out of read scope, a type declaration and a system
    // type node are all not_found.
    let by_id = settle_as(&rig, &owner(), vec![erase_by_id(&missing)]);
    assert_eq!(refusal(by_id), ErrorCode::NotFound);
    let by_path = settle_as(&rig, &owner(), vec![erase_by_path("none.md")]);
    assert_eq!(refusal(by_path), ErrorCode::NotFound);
    let far = person(
        "far",
        &[
            (Scope::Tenant, Verb::Erase),
            (
                Scope::Prefix {
                    domain: DOMAIN.to_owned(),
                    prefix: "private/".to_owned(),
                },
                Verb::Read,
            ),
        ],
    );
    let hidden = settle_as(&rig, &far, vec![erase_by_id(&existing)]);
    assert_eq!(refusal(hidden), ErrorCode::NotFound);
    let type_target = envelope(
        "item_erase",
        Target::Type {
            name: "text".to_owned(),
        },
        json!({"form": "erase"}),
    );
    let by_type = settle_as(&rig, &owner(), vec![type_target]);
    assert_eq!(refusal(by_type), ErrorCode::NotFound);

    // Row 3: an item already erased answers unchanged with the position of
    // the erase it already had.
    let first = settle(&rig, vec![erase_by_id(&existing)]);
    let position = match first {
        Answer::Applied { receipt, .. } => receipt.position.0,
        other => panic!("expected applied, got {other:?}"),
    };
    match settle(&rig, vec![erase_by_id(&existing)]) {
        Answer::Unchanged {
            position: previous, ..
        } => assert_eq!(previous.0, position),
        other => panic!("expected unchanged, got {other:?}"),
    }

    // Another write moves the log on; the repeated erase still names the
    // position of the erase that happened, not the head it is answered at.
    let _ = text(&rig, "b.md", "another item");
    match settle(&rig, vec![erase_by_id(&existing)]) {
        Answer::Unchanged {
            position: previous, ..
        } => assert_eq!(previous.0, position),
        other => panic!("expected unchanged, got {other:?}"),
    }
}

/// Rows 4 to 7 of the erase decision table, and the two pairs whose order
/// decides which answer is given.
#[test]
fn the_erase_table_answers_a_hold_a_settled_item_and_the_order_between_rows() {
    // Row 5: an effective retention other than on_request names itself and
    // where it comes from.
    let fresh = Rig::new();
    let undeclared = text(&fresh, "a.md", "one");
    let refused = rejection(settle(&fresh, vec![erase_by_id(&undeclared)]));
    assert_eq!(refused.code, ErrorCode::ErasureNotDeclared);
    assert_ne!(detail(&refused, "retention"), "");
    assert_ne!(detail(&refused, "retention_from"), "");

    // Row 4: a legal hold names its basis and its end.
    let hold = Rig::new();
    declare(
        &hold,
        json!([{
            "layer": "domain",
            "retention": {"kind": "legal_hold", "basis": "case-7", "until": 4_000_000_000u64}
        }]),
        Facts::default(),
    );
    let under = text(&hold, "a.md", "one");
    let refused = rejection(settle(&hold, vec![erase_by_id(&under)]));
    assert_eq!(refused.code, ErrorCode::UnderLegalHold);
    assert_eq!(detail(&refused, "basis"), "case-7");
    assert_eq!(detail(&refused, "until"), "4000000000");

    // Row 6: a node with an edge is refused exactly as a delete is, and a
    // shape's center too.
    let graph_rig = seeded();
    on_request(&graph_rig);
    let ids = common::graph::accepted(
        &graph_rig,
        vec![
            node("person", "ada", common::graph::display("Ada"), "n-1"),
            node("component", "billing", json!([]), "n-2"),
            edge(
                "owns",
                keyed("person", "ada"),
                keyed("component", "billing"),
                "e-1",
            ),
        ],
    );
    let delete_edges = settle(&graph_rig, vec![drop_item(&ids[0].0)]);
    let erase_edges = settle(&graph_rig, vec![erase_by_id(&ids[0].0)]);
    let delete_code = refusal(delete_edges);
    assert_eq!(refusal(erase_edges), delete_code);

    // Row 7: an item in force, and a deleted item, are both erased; erasing
    // a tombstone leaves the same families gone.
    let live = Rig::new();
    on_request(&live);
    let born = text(&live, "a.md", "one");
    let erased = settle(&live, vec![erase_by_id(&born)]);
    assert!(matches!(erased, Answer::Applied { .. }), "{erased:?}");
    let deleted = text(&live, "b.md", "two");
    assert!(matches!(
        live.delete("b.md", None),
        SubmitResult::Applied { .. }
    ));
    let gone = settle(&live, vec![erase_by_id(&deleted)]);
    assert!(matches!(gone, Answer::Applied { .. }), "{gone:?}");

    // Two rows for one item: row 1 (no erase grant) beats row 2 (not
    // there), and row 4 (a legal hold) beats row 5 (not declared).
    let rig = Rig::new();
    let bob = person("bob", &[(Scope::Tenant, Verb::Read)]);
    let missing = item_id("never-there");
    let both = settle_as(&rig, &bob, vec![erase_by_id(&missing)]);
    match both {
        Answer::NoGrant { .. } => {}
        other => panic!("row 1 must beat row 2: {other:?}"),
    }
    let hold_and_on_request = Rig::new();
    declare(
        &hold_and_on_request,
        json!([
            {"layer": "domain", "retention": {"kind": "on_request"}},
            {"layer": "prefix", "target": "case/", "retention": {"kind": "legal_hold", "basis": "stay"}}
        ]),
        Facts::default(),
    );
    let at_case = text(&hold_and_on_request, "case/a.md", "one");
    let refused = rejection(settle(&hold_and_on_request, vec![erase_by_id(&at_case)]));
    assert_eq!(refused.code, ErrorCode::UnderLegalHold);
    assert_eq!(detail(&refused, "basis"), "stay");
}

/// The policy declaration checks, through the `model_change` path.
#[test]
fn the_declaration_checks_answer_from_the_deployment_and_the_log() {
    // on_request accepted when every backend purges and the log has no
    // plaintext record.
    let rig = Rig::new();
    on_request(&rig);

    // A backend that declares no purge refuses naming the backend.
    let no_purge = Rig::new();
    let refused = declare_refused(
        &no_purge,
        json!([{"layer": "domain", "retention": {"kind": "on_request"}}]),
        Facts {
            without_purge: vec!["files".to_owned()],
            ..Facts::default()
        },
    );
    assert_eq!(refused.code, ErrorCode::ErasureUnsupported);
    assert!(refused.message.contains("`files`"), "{}", refused.message);

    // A plaintext record in the log refuses naming its last position.
    let old = Rig::new();
    text(&old, "a.md", "legacy");
    let record = old.log.records()[0].clone();
    let bytes = serde_json::to_vec(&record).unwrap();
    let checksum = Digest::try_from(format!(
        "sha256:{}",
        engram_data::record::sha256_hex(&bytes)
    ))
    .unwrap();
    let plain = SealedRecord::restore(4, Position::from(1), record.operation_id, bytes, checksum);
    *old.log.sealed.lock().unwrap() = vec![plain];
    assert_eq!(old.log.len(), 1);
    let refused = declare_refused(
        &old,
        json!([{"layer": "domain", "retention": {"kind": "on_request"}}]),
        Facts::default(),
    );
    assert_eq!(refused.code, ErrorCode::ErasureUnsupported);
    assert!(refused.message.contains('1'), "{}", refused.message);

    // A legal hold with a basis and without an end is accepted.
    let hold = Rig::new();
    declare(
        &hold,
        json!([{
            "layer": "domain",
            "retention": {"kind": "legal_hold", "basis": "case-12"}
        }]),
        Facts::default(),
    );

    // A period needs a baseline capability; the log role's declaration is
    // the fact.
    let period = json!([{"layer": "domain", "retention": {"kind": "period", "days": 30}}]);
    let without = Rig::new();
    let refused = declare_refused(&without, period.clone(), Facts::default());
    assert_eq!(refused.code, ErrorCode::Unsupported);
    assert!(refused.message.contains("baseline"), "{}", refused.message);
    let with = Rig::new();
    declare(
        &with,
        period,
        Facts {
            baseline: true,
            ..Facts::default()
        },
    );

    // Latest-only attributes and an as-of window are refused as before.
    let latest = Rig::new();
    let refused = declare_refused(
        &latest,
        json!([{"layer": "domain", "attributes": "latest_only"}]),
        Facts::default(),
    );
    assert_eq!(refused.code, ErrorCode::Unsupported);
    let windowed = Rig::new();
    let refused = declare_refused(
        &windowed,
        json!([{
            "layer": "domain",
            "retention": {"kind": "forever"},
            "as_of": {"kind": "window", "days": 7}
        }]),
        Facts::default(),
    );
    assert_eq!(refused.code, ErrorCode::Unsupported);
}

/// A write that reads an old version of an erased item is refused as
/// erased, whether it edits it or claims it as a source.
#[test]
fn writes_over_an_erased_item_are_refused_as_erased() {
    let rig = Rig::new();
    on_request(&rig);
    let id = text(&rig, "notes/a.md", "secret body");
    erased_position(settle(&rig, vec![erase_by_id(&id)]));
    let edit = common::mem::Driver::edit_envelope(
        &id,
        1,
        json!([{"old_text": "secret", "new_text": "x"}]),
    );
    let answer = settle(&rig, vec![edit]);
    assert_eq!(refusal(answer), ErrorCode::Erased);
    match rig.write_claimed("notes/c.md", "citing", None, Some(claim_over(&id))) {
        SubmitResult::Rejected { violations, .. } => {
            assert_eq!(violations[0].code, ErrorCode::Erased);
        }
        other => panic!("a write citing an erased source is refused as erased: {other:?}"),
    }
}

/// The read face after an erasure, read by read: by path, by identifier, by
/// listing and by history.
#[test]
fn reads_of_an_erased_item_answer_by_their_own_name() {
    let rig = Rig::new();
    on_request(&rig);
    let id = text(&rig, "notes/a.md", "secret body");
    text(&rig, "notes/b.md", "outside");
    let position = erased_position(settle(&rig, vec![erase_by_id(&id)]));
    let view = rig.view();
    let keyring = rig.log.keyring();
    let source = engram_data::Source {
        tenant: &tenant(),
        view: view.as_ref(),
        log: rig.log.as_ref(),
        keyring: keyring.as_ref(),
        scope: everything(),
    };

    // By path: the path is free again.
    match wait(read_text(&source, &Address::Path(path("notes/a.md")), None)).unwrap() {
        TextReadResult::NotFound { .. } => {}
        other => panic!("reading an erased item by path: {other:?}"),
    }
    // By id and by (id, version): erased with where it was erased.
    for at in [None, Some(version(1))] {
        let error = wait(read_text(
            &source,
            &Address::Item {
                item_id: id.clone(),
                version: at,
            },
            None,
        ))
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::Erased);
        assert!(
            error.message.contains(&position.to_string()),
            "{}",
            error.message
        );
    }
    // Listing and counting exclude it.
    match wait(list_items(
        view.as_ref(),
        everything(),
        "notes/",
        None,
        None,
        None,
        None,
    ))
    .unwrap()
    {
        ItemListResult::Served { items, total, .. } => {
            assert_eq!(total, 1, "the erased item is not counted");
            assert_eq!(items.len(), 1);
            assert!(items.iter().all(|item| item.path.as_str() != "notes/a.md"));
        }
        ItemListResult::NotCaughtUp { .. } => panic!("the view is caught up"),
    }
    // History is erased by name.
    let error = wait(list_versions(
        view.as_ref(),
        everything(),
        &Address::Item {
            item_id: id,
            version: None,
        },
        None,
        None,
        None,
    ))
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::Erased);
}

/// The change feed still has the erasure entry and the earlier entry marked
/// erased without path or content.
#[test]
fn the_change_feed_keeps_the_erasure_of_an_erased_item() {
    let rig = Rig::new();
    on_request(&rig);
    let id = text(&rig, "notes/a.md", "secret body");
    erased_position(settle(&rig, vec![erase_by_id(&id)]));
    let view = rig.view();
    let keyring = rig.log.keyring();
    let source = engram_data::Source {
        tenant: &tenant(),
        view: view.as_ref(),
        log: rig.log.as_ref(),
        keyring: keyring.as_ref(),
        scope: everything(),
    };
    let page = wait(changes(
        &source,
        Asked {
            since: None,
            prefix: None,
            limit: None,
        },
    ))
    .unwrap();
    let ChangesResult::Served {
        changes: changes_page,
        ..
    } = page;
    let of_item: Vec<_> = changes_page
        .iter()
        .filter(|change| change.item_id.as_ref() == Some(&id))
        .collect();
    assert!(
        of_item
            .iter()
            .any(|change| change.change.to_string() == "erased")
    );
    let earlier = of_item
        .iter()
        .find(|change| change.change.to_string() != "erased")
        .expect("the earlier change of the erased item stays");
    assert!(earlier.erased.unwrap_or(false));
    assert!(earlier.path.is_none());
    assert_eq!(earlier.version, Some(version(1)), "{earlier:?}");
    assert_eq!(
        earlier.kind,
        engram_contract::ChangedKind::Text,
        "{earlier:?}"
    );
}

/// A deleted tombstone is not erased: its old version still reads, after the
/// write has the view to itself.
#[test]
fn a_deleted_tombstone_keeps_its_old_version() {
    let rig = Rig::new();
    on_request(&rig);
    let cited = text(&rig, "notes/b.md", "outside");
    assert!(matches!(
        rig.delete("notes/b.md", None),
        SubmitResult::Applied { .. }
    ));
    let view = rig.view();
    let keyring = rig.log.keyring();
    let source = engram_data::Source {
        tenant: &tenant(),
        view: view.as_ref(),
        log: rig.log.as_ref(),
        keyring: keyring.as_ref(),
        scope: everything(),
    };
    match wait(read_text(
        &source,
        &Address::Item {
            item_id: cited,
            version: Some(version(1)),
        },
        None,
    ))
    .unwrap()
    {
        TextReadResult::Served { .. } => {}
        other => panic!("a tombstone's old version still reads: {other:?}"),
    }
}

/// A derived item whose source was erased still reads, and its lineage says
/// it lost its grounding without a source path. Locating bytes in the erased
/// item is erased too.
#[test]
fn a_derived_item_whose_source_was_erased_lost_its_grounding() {
    let rig = Rig::new();
    on_request(&rig);
    let id = text(&rig, "notes/a.md", "secret body");
    let derived = receipt(rig.write_claimed(
        "notes/derived.md",
        "from secret",
        None,
        Some(claim_over(&id)),
    ))
    .item_id;
    erased_position(settle(&rig, vec![erase_by_id(&id)]));

    let view = rig.view();
    let keyring = rig.log.keyring();
    let source = engram_data::Source {
        tenant: &tenant(),
        view: view.as_ref(),
        log: rig.log.as_ref(),
        keyring: keyring.as_ref(),
        scope: everything(),
    };
    match wait(read_text(
        &source,
        &Address::Item {
            item_id: derived.clone(),
            version: None,
        },
        None,
    ))
    .unwrap()
    {
        TextReadResult::Served { item, .. } => assert_eq!(item.body, "from secret"),
        other => panic!("the derived text reads normally: {other:?}"),
    }
    match wait(item_lineage(
        &source,
        &Address::Item {
            item_id: derived,
            version: None,
        },
        LineageDirection::Sources,
        None,
        None,
        None,
    ))
    .unwrap()
    {
        ItemLineageResult::Served { sources, .. } => {
            let sources = sources.unwrap_or_default();
            assert_eq!(sources.len(), 1);
            assert_eq!(sources[0].state, CitationState::LostGrounding);
            assert!(sources[0].source_path.is_none());
        }
        other => panic!("{other:?}"),
    }

    // A lineage read addressed at the erased item answers erased, in both
    // directions: the citer learns of the loss from its own sources.
    let error = wait(item_lineage(
        &source,
        &Address::Item {
            item_id: id.clone(),
            version: None,
        },
        LineageDirection::Derived,
        None,
        None,
        None,
    ))
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::Erased);

    // Locating a byte range in an erased item is erased too.
    let error = wait(engram_data::place::item_locate(
        &source,
        &id,
        &version(1),
        &engram_contract::ByteRange { start: 0, end: 0 },
        None,
        None,
    ))
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::Erased);
}

/// A media record as the fold reads it: a value naming the run that holds
/// its bytes.
fn media_record(position: u64, at: &str, item: &str, digest: &str, blob: &str) -> LogRecord {
    let item = item_id(item);
    let version = version(1);
    LogRecord {
        position,
        operation_id: None,
        fingerprint: None,
        domain: DOMAIN.to_owned(),
        schema_version: 0,
        batch: Vec::new(),
        attribution: Vec::new(),
        effects: vec![RecordedEffect::PutNode {
            item_id: item.clone(),
            path: path(at),
            version: version.clone(),
            value: RecordedValue::Media {
                media_type: "application/octet-stream".to_owned(),
                size: 10,
                digest: digest.to_owned(),
                title: None,
                blob: Some(blob.to_owned()),
            },
            reclaimed: None,
        }],
        receipt: RecordedReceipt::item(Position::from(position), None, item, version),
        reclaim: None,
    }
}

/// An erasure keeps the run another item still references: the run named
/// for a digest goes only with the last item that cites it.
#[test]
fn an_erasure_keeps_bytes_another_item_still_references() {
    let rig = Rig::new();
    let digest = format!("sha256:{}", "cd".repeat(32));
    rig.log.push(&media_record(
        1,
        "media/one.bin",
        "item-one",
        &digest,
        "bone",
    ));
    rig.log.push(&media_record(
        2,
        "media/two.bin",
        "item-two",
        &digest,
        "btwo",
    ));
    wait(catch_up(
        &tenant(),
        rig.log.as_ref(),
        rig.states.as_ref(),
        &rig.log.keyring(),
    ))
    .unwrap();
    on_request(&rig);
    let raw = engram_data::keys::raw(&digest);
    let there = |rig: &Rig| rig.snapshot().raw.iter().any(|(key, _)| *key == raw);
    let destroyed = |rig: &Rig, blob: &str| {
        matches!(
            wait(rig.keyring.content_key(
                &tenant(),
                &KeySubject::Blob(BlobId::new(blob).expect("a run name")),
            )),
            Err(KeyringError::Destroyed { .. })
        )
    };
    assert!(there(&rig), "the run is named while both items cite it");
    erased_position(settle(&rig, vec![erase_by_id(&item_id("item-one"))]));
    assert!(there(&rig), "the other item still reads the bytes");
    assert!(
        !destroyed(&rig, "bone"),
        "the run's key stays while another cites it"
    );
    erased_position(settle(&rig, vec![erase_by_id(&item_id("item-two"))]));
    assert!(!there(&rig), "the last item takes the run with it");
    assert!(destroyed(&rig, "bone"), "the last item takes the run's key");
}

/// Two items citing one run, erased in one group: neither counts the other
/// as a holder left behind, so the run and its key go in that same group.
#[test]
fn erasing_two_items_of_one_run_together_takes_the_run_and_its_key() {
    let rig = Rig::new();
    let digest = format!("sha256:{}", "cd".repeat(32));
    rig.log.push(&media_record(
        1,
        "media/one.bin",
        "item-one",
        &digest,
        "bone",
    ));
    rig.log.push(&media_record(
        2,
        "media/two.bin",
        "item-two",
        &digest,
        "bone",
    ));
    wait(catch_up(
        &tenant(),
        rig.log.as_ref(),
        rig.states.as_ref(),
        &rig.log.keyring(),
    ))
    .unwrap();
    on_request(&rig);
    let raw = engram_data::keys::raw(&digest);
    assert!(rig.snapshot().raw.iter().any(|(key, _)| *key == raw));
    erased_position(settle(
        &rig,
        vec![
            erase_by_id(&item_id("item-one")),
            erase_by_id(&item_id("item-two")),
        ],
    ));
    assert!(
        !rig.snapshot().raw.iter().any(|(key, _)| *key == raw),
        "the shared run is not named after both items erase in one group"
    );
    let blob = KeySubject::Blob(BlobId::new("bone").expect("a run name"));
    assert!(
        matches!(
            wait(rig.keyring.content_key(&tenant(), &blob)),
            Err(KeyringError::Destroyed { .. })
        ),
        "the shared run's key is destroyed with the group"
    );
}

/// A media erasure whose record landed before its keys were destroyed: the
/// next start redoes the destruction for the item and the run it leaves.
#[test]
fn a_crash_after_a_media_erasure_landed_destroys_the_run_key_on_the_next_start() {
    let rig = Rig::new();
    let digest = format!("sha256:{}", "cd".repeat(32));
    rig.log.push(&media_record(
        1,
        "media/one.bin",
        "item-one",
        &digest,
        "bone",
    ));
    wait(catch_up(
        &tenant(),
        rig.log.as_ref(),
        rig.states.as_ref(),
        &rig.log.keyring(),
    ))
    .unwrap();
    on_request(&rig);
    let id = item_id("item-one");
    let one = version(1);
    let at = wait(rig.log.head(&tenant())).unwrap().0 + 1;
    let record = LogRecord {
        position: at,
        operation_id: None,
        fingerprint: None,
        domain: DOMAIN.to_owned(),
        schema_version: 0,
        batch: Vec::new(),
        attribution: Vec::new(),
        effects: vec![RecordedEffect::Erase {
            item_id: id.clone(),
            version: one.clone(),
            kind: RecordedEffectKind::Media,
        }],
        receipt: RecordedReceipt::item(Position::from(at), None, id, one),
        reclaim: None,
    };
    rig.log.push(&record);
    assert_eq!(wait(rig.log.head(&tenant())).unwrap().0, at);
    assert_eq!(rig.view().watermark().0, at - 1);
    let keyring = rig.log.keyring();
    wait(catch_up(
        &tenant(),
        rig.log.as_ref(),
        rig.states.as_ref(),
        &keyring,
    ))
    .unwrap();
    let blob = KeySubject::Blob(BlobId::new("bone").expect("a run name"));
    assert!(
        matches!(
            wait(keyring.content_key(&tenant(), &blob)),
            Err(KeyringError::Destroyed { at: destroyed, .. }) if destroyed.0 == at
        ),
        "the run's key is destroyed by the redo"
    );
    let raw = engram_data::keys::raw(&digest);
    assert!(
        !rig.snapshot().raw.iter().any(|(key, _)| *key == raw),
        "the run is not named after the redo"
    );
}

/// Erasing a node counts it out of its type once: a node erased after it was
/// deleted was already counted out by the deletion.
#[test]
fn erasing_a_node_counts_it_out_of_its_type_once() {
    let rig = seeded();
    on_request(&rig);
    let ids = common::graph::accepted(
        &rig,
        vec![
            node("person", "ada", common::graph::display("Ada"), "n-1"),
            node("person", "grace", common::graph::display("Grace"), "n-2"),
            node("person", "linus", common::graph::display("Linus"), "n-3"),
        ],
    );
    let number = {
        let view = rig.view();
        wait(engram_data::structure::entry(view.as_ref(), &ids[0].0))
            .unwrap()
            .expect("the node is there")
            .type_number
    };
    let counted = |rig: &Rig| {
        let view = rig.view();
        wait(state::type_count(view.as_ref(), DOMAIN, number)).unwrap()
    };
    assert_eq!(counted(&rig), 3);
    let deleted = settle(&rig, vec![drop_item(&ids[1].0)]);
    assert!(matches!(deleted, Answer::Applied { .. }), "{deleted:?}");
    assert_eq!(counted(&rig), 2);
    let gone = settle(&rig, vec![erase_by_id(&ids[1].0)]);
    assert!(matches!(gone, Answer::Applied { .. }), "{gone:?}");
    assert_eq!(counted(&rig), 2, "a tombstone was counted out already");
    let erased = settle(&rig, vec![erase_by_id(&ids[0].0)]);
    assert!(matches!(erased, Answer::Applied { .. }), "{erased:?}");
    assert_eq!(counted(&rig), 1);
}

/// A record of an older format keeps its content in the clear; an item
/// whose key was destroyed later has that record's effects left out, so the
/// change feed shows neither its path nor its body.
#[test]
fn a_plaintext_record_of_an_erased_item_keeps_no_content_in_the_feed() {
    let rig = Rig::new();
    on_request(&rig);
    let id = text(&rig, "notes/a.md", "secret body");
    // The item's own record, rewritten as the last plaintext format.
    let record = rig
        .log
        .records()
        .last()
        .cloned()
        .expect("the item's record is in the log");
    let bytes = serde_json::to_vec(&record).unwrap();
    let checksum = Digest::try_from(format!(
        "sha256:{}",
        engram_data::record::sha256_hex(&bytes)
    ))
    .unwrap();
    let plain = SealedRecord::restore(
        4,
        Position::from(record.position),
        record.operation_id.clone(),
        bytes,
        checksum,
    );
    {
        let mut sealed = rig.log.sealed.lock().unwrap();
        let at = sealed
            .iter()
            .position(|sealed| sealed.position().0 == record.position)
            .expect("the record is in the log");
        sealed[at] = plain;
    }
    erased_position(settle(&rig, vec![erase_by_id(&id)]));

    let view = rig.view();
    let keyring = rig.log.keyring();
    let source = engram_data::Source {
        tenant: &tenant(),
        view: view.as_ref(),
        log: rig.log.as_ref(),
        keyring: keyring.as_ref(),
        scope: everything(),
    };
    let page = wait(changes(
        &source,
        Asked {
            since: None,
            prefix: None,
            limit: None,
        },
    ))
    .unwrap();
    let ChangesResult::Served {
        changes: changes_page,
        ..
    } = page;
    let earlier = changes_page
        .iter()
        .find(|change| {
            change.item_id.as_ref() == Some(&id) && change.change.to_string() != "erased"
        })
        .expect("the earlier entry of the erased item stays");
    assert_eq!(earlier.erased, Some(true), "{earlier:?}");
    assert!(earlier.path.is_none(), "{earlier:?}");
}

/// An erased original has no visible citer: the bytes are not served, which
/// the content endpoint answers as not found.
#[test]
fn an_erased_original_has_no_visible_citer() {
    let rig = Rig::new();
    on_request(&rig);
    let media = receipt(rig.media_write("media/a.bin", 0, None)).item_id;
    let digest = common::mem::media_digest(0).to_string();
    let reader = person(
        "media-reader",
        &[(
            Scope::Prefix {
                domain: DOMAIN.to_owned(),
                prefix: "media/".to_owned(),
            },
            Verb::Read,
        )],
    );
    {
        let view = rig.view();
        let scope = wait(engram_data::scope::ReadScope::of(
            view.as_ref(),
            &reader,
            DOMAIN,
        ))
        .unwrap();
        assert!(
            wait(scope.sees_media(view.as_ref(), &digest)).unwrap(),
            "the original is served while a visible item references it"
        );
    }
    assert!(matches!(
        settle(&rig, vec![erase_by_id(&media)]),
        Answer::Applied { .. }
    ));
    {
        let view = rig.view();
        let scope = wait(engram_data::scope::ReadScope::of(
            view.as_ref(),
            &reader,
            DOMAIN,
        ))
        .unwrap();
        assert!(
            !wait(scope.sees_media(view.as_ref(), &digest)).unwrap(),
            "no visible citer is left, so the bytes are not served"
        );
    }
}

/// An erase by path judges the item that is there, not only the path's
/// verb for a text: an item of another kind the caller may read is refused
/// by the grant of that kind, and a type target is refused before it is
/// looked up.
#[test]
fn an_erase_by_path_judges_the_kind_of_the_item_that_is_there() {
    let rig = Rig::new();
    on_request(&rig);
    let _ = text(&rig, "notes/visible.md", "body");
    let answer = settle(&rig, vec![erase_by_path("notes/visible.md")]);
    assert!(
        matches!(answer, Answer::Applied { .. }),
        "a readable item named by path is erased: {answer:?}"
    );

    let _ = receipt(rig.media_write("media/clip.bin", 0, None)).item_id;
    let limited = person(
        "limited",
        &[
            (Scope::Domain(DOMAIN.to_owned()), Verb::Read),
            (
                Scope::Type {
                    domain: DOMAIN.to_owned(),
                    name: "text".to_owned(),
                },
                Verb::Erase,
            ),
        ],
    );
    match settle_as(&rig, &limited, vec![erase_by_path("media/clip.bin")]) {
        Answer::NoGrant { message } => assert!(message.contains("erase"), "{message}"),
        other => panic!("expected no_grant, got {other:?}"),
    }

    let reader = person("reader", &[(Scope::Domain(DOMAIN.to_owned()), Verb::Read)]);
    let by_type = envelope(
        "item_erase",
        Target::Type {
            name: "text".to_owned(),
        },
        json!({"form": "erase"}),
    );
    match settle_as(&rig, &reader, vec![by_type]) {
        Answer::NoGrant { message } => assert!(message.contains("erase"), "{message}"),
        other => panic!("expected no_grant, got {other:?}"),
    }
}

/// A refs entry counts the versions of an item that cite one digest; a
/// missing entry counts none.
#[test]
fn a_refs_count_is_what_the_state_holds_for_that_item_and_digest() {
    use engram_data::ports::{StateStore, Write};
    let states = common::mem::MemStates::default();
    let id = item_id("0190aaaa-item");
    let digest = format!("sha256:{}", "ab".repeat(32));
    {
        let view = wait(states.view(&tenant())).unwrap();
        let absent = wait(engram_data::state::refs(view.as_ref(), &digest, &id)).unwrap();
        assert_eq!(absent, 0);
    }
    wait(states.apply(
        &tenant(),
        Position::from(1u64),
        Position::from(1u64),
        &[Write::Put(
            engram_data::keys::refs(&digest, &id),
            serde_json::to_vec(&3u64).unwrap(),
        )],
    ))
    .unwrap();
    let view = wait(states.view(&tenant())).unwrap();
    assert_eq!(
        wait(engram_data::state::refs(view.as_ref(), &digest, &id)).unwrap(),
        3
    );
}

/// The scan for an older plaintext record walks the log a page at a time;
/// an old record at the first position is still found when more than a page
/// of seals follows it.
#[test]
fn a_plaintext_record_is_found_past_the_first_page() {
    let rig = Rig::new();
    let id = text(&rig, "notes/a.md", "legacy");
    let mut made = 1usize;
    while made < 300 {
        let answer = rig.append("notes/a.md", &format!(" early {made}"));
        assert!(matches!(answer, SubmitResult::Applied { .. }), "{answer:?}");
        made += 1;
    }
    let answer = rig.append("notes/a.md", " legacy page");
    assert!(matches!(answer, SubmitResult::Applied { .. }), "{answer:?}");
    let record = rig
        .log
        .records()
        .last()
        .cloned()
        .expect("the item's record is in the log");
    let position = record.position;
    assert!(
        position > 256,
        "the plaintext record is past the first page"
    );
    let bytes = serde_json::to_vec(&record).unwrap();
    let checksum = Digest::try_from(format!(
        "sha256:{}",
        engram_data::record::sha256_hex(&bytes)
    ))
    .unwrap();
    let plain = SealedRecord::restore(
        4,
        Position::from(position),
        record.operation_id,
        bytes,
        checksum,
    );
    {
        let mut sealed = rig.log.sealed.lock().unwrap();
        let at = sealed
            .iter()
            .position(|sealed| sealed.position().0 == position)
            .expect("the record is in the log");
        sealed[at] = plain;
    }
    for index in 0..256 {
        let answer = rig.append("notes/a.md", &format!(" more {index}"));
        assert!(matches!(answer, SubmitResult::Applied { .. }), "{answer:?}");
    }
    assert!(rig.log.len() > 256);
    let refused = declare_refused(
        &rig,
        json!([{"layer": "domain", "retention": {"kind": "on_request"}}]),
        Facts::default(),
    );
    assert_eq!(refused.code, ErrorCode::ErasureUnsupported);
    assert!(
        refused.message.contains(&position.to_string()),
        "{}",
        refused.message
    );
    let _ = id;
}
