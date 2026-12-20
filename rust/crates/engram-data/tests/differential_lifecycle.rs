//! The same history of erasure, rotation and reclaim on every composition
//! answers every read the same.
//!
//! Guards C23 at the data plane: texts written under a domain that keeps
//! only the latest and one that erases on request, one of them erased, the
//! master key rotated and every key rewrapped under the new one, more
//! writes, then a reclaim. The in-memory reference, the file directory,
//! SQLite and a file log beside SQLite's current state answer each write
//! and the reclaim the same, read the same before and after, and keep the
//! same records. A backend that folds an erasure, a rewrapped key or a
//! baseline differently turns it red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

mod common;

use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use common::compositions::{Composition, said};
use common::keys::MemKeys;
use common::mem::{attribution, everything, item_id, path, tenant, version, wait};
use engram_contract::{ItemId, Position};
use engram_data::authorize::Caller;
use engram_data::changes::{Asked, changes};
use engram_data::cipher::{ContentKey, MasterKey};
use engram_data::keyring::Keyring;
use engram_data::model::{Apply, Changed, Draft, Governing, LIFETIME_SECONDS};
use engram_data::ports::{
    KeyStore, MasterKeyError, MasterKeyId, MasterKeys, StateStore, WrappedKey,
};
use engram_data::reclaim::{Outcome, Reclaim};
use engram_data::{Address, Answer, Source, catch_up, list_items, list_versions, read_text};
use engram_kernel::policy::Facts;
use engram_kernel::{Batch, Envelope, Target};
use serde_json::{Map, Value, json};

const NOW: u64 = 1_000_000;

/// The master keys of one deployment: two fixed keys, and which of them is
/// current. Every composition holds the same two, so a rotation means the
/// same on each.
#[derive(Debug)]
struct Masters {
    current: RwLock<usize>,
    keys: [(MasterKeyId, MasterKey); 2],
}

impl Masters {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            current: RwLock::new(0),
            keys: [
                (
                    MasterKeyId::new("mk-first").unwrap(),
                    MasterKey::from_bytes(&[0x11; 32]).unwrap(),
                ),
                (
                    MasterKeyId::new("mk-second").unwrap(),
                    MasterKey::from_bytes(&[0x22; 32]).unwrap(),
                ),
            ],
        })
    }

    fn rotate(&self) {
        *self.current.write().unwrap() = 1;
    }
}

#[async_trait]
impl MasterKeys for Masters {
    fn current(&self) -> MasterKeyId {
        self.keys[*self.current.read().unwrap()].0.clone()
    }

    fn held(&self) -> Vec<MasterKeyId> {
        self.keys.iter().map(|(id, _)| id.clone()).collect()
    }

    async fn wrap(&self, key: &ContentKey) -> Result<WrappedKey, MasterKeyError> {
        let (id, master) = &self.keys[*self.current.read().unwrap()];
        Ok(WrappedKey {
            bytes: master.wrap(key),
            under: id.clone(),
        })
    }

    async fn unwrap(&self, wrapped: &WrappedKey) -> Result<ContentKey, MasterKeyError> {
        let (_, master) = self
            .keys
            .iter()
            .find(|(id, _)| *id == wrapped.under)
            .ok_or_else(|| MasterKeyError::Missing(wrapped.under.clone()))?;
        master
            .unwrap(&wrapped.bytes)
            .map_err(|_| MasterKeyError::Unwrap(wrapped.under.clone()))
    }
}

/// A composition whose keyring rotates.
struct Running {
    composition: Composition,
    masters: Arc<Masters>,
    keyring: Arc<Keyring>,
}

fn running(composition: fn(Arc<Keyring>) -> Composition) -> Running {
    let masters = Masters::new();
    let keys: Arc<dyn KeyStore> = Arc::new(MemKeys::default());
    let keyring = Arc::new(Keyring::new(keys, Arc::<Masters>::clone(&masters)));
    Running {
        composition: composition(Arc::clone(&keyring)),
        masters,
        keyring,
    }
}

fn owner() -> Caller {
    Caller::owner(tenant())
}

fn rules() -> Value {
    json!([
        {"layer": "prefix", "target": "latest/", "history": "latest"},
        {"layer": "prefix", "target": "erase/", "retention": {"kind": "on_request"}}
    ])
}

fn declare(running: &Running) -> Value {
    let (tenant, owner) = (tenant(), owner());
    let composition = &running.composition;
    let governing = Governing {
        tenant: &tenant,
        writer: &composition.driver.writer,
        states: composition.states.as_ref(),
        log: composition.log.as_ref(),
        keyring: running.keyring.as_ref(),
        domain: "default",
        caller: &owner,
        attribution: attribution("owner", "tool:model_change"),
        now: NOW,
        facts: Facts {
            baseline: true,
            ..Facts::default()
        },
    };
    let mut policy = Map::new();
    policy.insert("rules".to_owned(), rules());
    let draft = Draft {
        types: Vec::new(),
        constraints: Vec::new(),
        policy,
    };
    match wait(governing.propose(None, draft, LIFETIME_SECONDS, Apply::OnActivation)) {
        Ok(Changed::Proposed { changeset, .. }) => match wait(governing.activate(&changeset)) {
            Ok(Changed::Activated { position, .. }) => json!({"activated": position.0}),
            other => json!({"activation": format!("{other:?}")}),
        },
        other => json!({"proposal": format!("{other:?}")}),
    }
}

fn answered(answer: &Answer) -> Value {
    match answer {
        Answer::Applied { receipt, .. } => {
            let receipt = serde_json::to_value(receipt).unwrap();
            json!({
                "applied": receipt["position"],
                "item": receipt["settled"][0]["item_id"],
                "version": receipt["settled"][0]["version"],
            })
        }
        other => json!({"other": format!("{other:?}")}),
    }
}

fn write(running: &Running, at: &str, body: &str) -> Value {
    let driver = &running.composition.driver;
    answered(&wait(driver.writer.settle(
        None,
        &Batch {
            envelopes: vec![driver.text(at, body, None)],
        },
        &owner(),
    )))
}

fn erase(running: &Running, at: &str) -> Value {
    let envelope = Envelope {
        kind: "item_erase".to_owned(),
        target: Target::Path {
            path: path(at),
            item_id: item_id("minted-erase"),
        },
        payload: json!({"form": "erase"}),
        based_on: None,
        attribution: attribution("owner", "tool:item_erase"),
    };
    answered(&wait(running.composition.driver.writer.settle(
        None,
        &Batch {
            envelopes: vec![envelope],
        },
        &owner(),
    )))
}

fn rotate(running: &Running) -> Value {
    running.masters.rotate();
    json!({"rewrapped": wait(running.keyring.rewrap_all(&tenant())).unwrap()})
}

fn reclaimed(running: &Running) -> Value {
    let tenant = tenant();
    let composition = &running.composition;
    let outcome = wait(
        Reclaim {
            tenant: &tenant,
            log: composition.log.as_ref(),
            states: composition.states.as_ref(),
            keyring: running.keyring.as_ref(),
            blobs: None,
            now: NOW,
            upload_grace: std::time::Duration::from_secs(3600),
        }
        .run(),
    );
    match outcome {
        Ok(Outcome::Reclaimed {
            through, versions, ..
        }) => json!({"reclaimed": through.0, "versions": versions}),
        other => json!({"outcome": format!("{other:?}")}),
    }
}

/// Every read the history is judged by: the texts by path and each version
/// of each item, their histories, the listing, and the change feed from the
/// start and from its last position.
fn reads(running: &Running, items: &[ItemId]) -> Vec<(String, Value)> {
    reads_of(running, running.composition.states.as_ref(), items)
}

/// The reads of [`reads`], answered from `states` beside the composition's
/// log.
fn reads_of(running: &Running, states: &dyn StateStore, items: &[ItemId]) -> Vec<(String, Value)> {
    let tenant = tenant();
    let view = wait(states.view(&tenant)).unwrap();
    let source = Source {
        tenant: &tenant,
        view: view.as_ref(),
        log: running.composition.log.as_ref(),
        keyring: running.keyring.as_ref(),
        scope: everything(),
    };
    let mut found = vec![("watermark".to_owned(), json!(view.watermark().0))];
    for at in ["latest/a.md", "erase/e.md", "erase/f.md", "kept/k.md"] {
        found.push((
            format!("text at {at}"),
            said(wait(read_text(&source, &Address::Path(path(at)), None))),
        ));
    }
    for item in items {
        for at in 1..=4 {
            let address = Address::Item {
                item_id: item.clone(),
                version: Some(version(at)),
            };
            found.push((
                format!("{item:?} at {at}"),
                said(wait(read_text(&source, &address, None))),
            ));
        }
        let address = Address::Item {
            item_id: item.clone(),
            version: None,
        };
        found.push((
            format!("versions of {item:?}"),
            said(wait(list_versions(
                source.view,
                everything(),
                &address,
                None,
                Some(10),
                None,
            ))),
        ));
    }
    found.push((
        "list".to_owned(),
        said(wait(list_items(
            source.view,
            everything(),
            "",
            None,
            None,
            Some(50),
            None,
        ))),
    ));
    let head = Position::from(view.watermark().0);
    for since in [None, Some(&head)] {
        let asked = Asked {
            since,
            prefix: None,
            limit: Some(50),
        };
        found.push((
            format!("changes since {since:?}"),
            said(wait(changes(&source, asked))),
        ));
    }
    found
}

/// One step of the history on one composition: what it answered.
fn step(running: &Running, at: usize) -> Value {
    match at {
        0 => declare(running),
        1 => write(running, "latest/a.md", "a one"),
        2 => write(running, "latest/a.md", "a two"),
        3 => write(running, "erase/e.md", "e one"),
        4 => write(running, "erase/e.md", "e two"),
        5 => write(running, "erase/f.md", "f one"),
        6 => erase(running, "erase/e.md"),
        7 => rotate(running),
        8 => write(running, "latest/a.md", "a three"),
        9 => write(running, "kept/k.md", "k one"),
        10 => erase(running, "erase/f.md"),
        11 => reclaimed(running),
        12 => write(running, "latest/a.md", "a four"),
        _ => json!(null),
    }
}

/// Whether the reference answered a step as the history means it to.
fn intended(at: usize, answer: &Value) -> bool {
    match at {
        0 => answer["activated"].is_u64(),
        7 => answer["rewrapped"].as_u64().is_some_and(|count| count > 0),
        11 => answer["reclaimed"].is_u64() && answer["versions"].as_u64() == Some(2),
        _ => answer["applied"].is_u64(),
    }
}

/// Run the history on every composition, the first being the one the
/// others are held to; panics where they first differ, and gives the reads
/// compared and the items asked about.
fn compared(compositions: &[Running]) -> (usize, Vec<ItemId>) {
    let mut checked = 0;
    let mut items: Vec<ItemId> = Vec::new();
    for at in 0..13 {
        let answers: Vec<Value> = compositions
            .iter()
            .map(|running| step(running, at))
            .collect();
        assert!(
            intended(at, &answers[0]),
            "step {at} on the reference: {}",
            answers[0]
        );
        if let Some(id) = answers[0]["item"].as_str()
            && !items.iter().any(|item| String::from(item.clone()) == id)
        {
            items.push(item_id(id));
        }
        for (running, answer) in compositions.iter().zip(&answers).skip(1) {
            assert_eq!(
                answer, &answers[0],
                "step {at} on {} against {}",
                running.composition.name, compositions[0].composition.name
            );
        }
        if at == 9 || at == 12 {
            let reference = reads(&compositions[0], &items);
            for running in &compositions[1..] {
                assert_eq!(
                    reads(running, &items),
                    reference,
                    "after step {at} on {}",
                    running.composition.name
                );
            }
            checked += reference.len();
        }
    }
    for running in &compositions[1..] {
        assert_eq!(
            log_of_with(running),
            log_of_with(&compositions[0]),
            "the log of {}",
            running.composition.name
        );
    }
    (checked, items)
}

#[test]
fn a_history_of_erasure_rotation_and_reclaim_answers_the_same_on_every_composition() {
    let compositions = [
        running(Composition::reference_with),
        running(Composition::file_with),
        running(Composition::sqlite_with),
        running(Composition::mixed_with),
    ];
    let (checked, items) = compared(&compositions);
    // The comparison compared something: a removed version, an erased
    // item and a version served after the rotation are among the reads.
    let reference: Vec<String> = reads(&compositions[0], &items)
        .into_iter()
        .map(|(label, value)| format!("{label}: {value}"))
        .collect();
    assert!(
        reference
            .iter()
            .any(|read| read.contains("history_expired")),
        "{reference:?}"
    );
    assert!(
        reference.iter().any(|read| read.contains("erased")),
        "{reference:?}"
    );
    assert!(checked > 40, "only {checked} reads were compared");
    // A fold from the start of each reclaimed log reaches the same reads.
    for running in &compositions {
        let states = common::mem::MemStates::default();
        wait(catch_up(
            &tenant(),
            running.composition.log.as_ref(),
            &states,
            &running.keyring,
        ))
        .unwrap();
        assert_eq!(
            reads_of(running, &states, &items),
            reads(running, &items),
            "a refold of {}",
            running.composition.name
        );
    }
}

/// The log as the port gives it back, opened with the composition's own
/// keyring. A reclaim record's digest is a checksum over the baseline's
/// sealed bytes, which differ between compositions as every sealed byte
/// does; its baseline and reach do not, and are compared.
fn log_of_with(running: &Running) -> Vec<(u64, u32, Value)> {
    let sealed = wait(running.composition.log.read(
        &tenant(),
        Position::from(1u64),
        usize::MAX / 2,
    ))
    .unwrap();
    sealed
        .iter()
        .map(|record| {
            let opened = wait(record.open_opened(&tenant(), &running.keyring)).unwrap();
            let mut value = serde_json::to_value(opened.record).unwrap();
            if let Some(reclaim) = value.get_mut("reclaim").and_then(Value::as_object_mut) {
                reclaim.remove("digest");
            }
            (record.position().0, record.format(), value)
        })
        .collect()
}

/// The comparison notices a state backend that leaves the keys an apply was
/// told to delete, beside the reference: an erasure and a reclaim are the
/// steps of this history that delete.
#[test]
fn a_backend_that_keeps_what_it_should_delete_answers_differently() {
    let compositions = [
        running(Composition::reference_with),
        running(|keyring| {
            Composition::on_memory_with(
                "broken",
                common::mem::MemStates::faulty(common::mem::StateFault::DeleteSkipped),
                keyring,
            )
        }),
    ];
    let noticed =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| compared(&compositions))).is_err();
    assert!(noticed, "a state that keeps deleted keys went unnoticed");
}
