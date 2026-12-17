//! Changing a domain's definition through changesets, on the real commit
//! path.
//!
//! Guards C17 and the data-plane half of C21: every cell of the changeset
//! table answers as the table says; an activation based on a definition
//! that moved is `stale` and changes nothing; activating twice answers the
//! first activation, also after a restart; an activation whose record is
//! in the log is the definition after a crash before it was applied; two
//! interleaved activations never leave a view whose types come from one
//! changeset and whose covenant from another; a draft is not served; only
//! a change of the definition writes the covenant and changesets, and it
//! needs `define`. Flipping the covenant and the types in two records, not
//! checking the base, flipping a committed changeset again, or serving a
//! draft turns one of these red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test a failed unwrap is the failing assertion"
)]

mod common;

use std::sync::Arc;
use std::sync::atomic::Ordering;

use common::mem::{MemLog, MemStates, Rig, attribution, tenant, wait};
use engram_access::{Grant, Holder, Identity, Kind, Party, Scope, Verb};
use engram_contract::{ErrorCode, ItemId, ItemRef, NodeReadResult, NodeRef, TenantId};
use engram_data::authorize::Caller;
use engram_data::model::{
    self, Apply, Changed, Changeset, Draft, DryRun, Governing, LIFETIME_SECONDS, Refused, Status,
};
use engram_data::ports::{StateStore, StateView};
use engram_data::{Answer, WriterLimits, catch_up, state};
use engram_kernel::evolution::Class;
use engram_kernel::{Batch, COVENANT_TYPE, Envelope, Target};
use serde_json::{Map, Value, json};

const DOMAIN: &str = "default";
const NOW: u64 = 1_000_000;

struct Fixture {
    rig: Rig,
    tenant: TenantId,
    owner: Caller,
}

impl Fixture {
    fn new() -> Self {
        Self::on(Rig::new())
    }

    fn on(rig: Rig) -> Self {
        Self {
            rig,
            tenant: tenant(),
            owner: Caller::owner(tenant()),
        }
    }

    fn as_caller<'a>(&'a self, caller: &'a Caller, now: u64) -> Governing<'a> {
        Governing {
            tenant: &self.tenant,
            writer: &self.rig.writer,
            states: self.rig.states.as_ref(),
            log: self.rig.log.as_ref(),
            keyring: self.rig.keyring.as_ref(),
            domain: DOMAIN,
            caller,
            attribution: attribution("owner", "tool:model_change"),
            now,
            facts: engram_kernel::policy::Facts::default(),
        }
    }

    fn at(&self, now: u64) -> Governing<'_> {
        self.as_caller(&self.owner, now)
    }

    fn propose(&self, id: Option<&str>, draft: Draft) -> Result<Changed, Refused> {
        wait(
            self.at(NOW)
                .propose(id, draft, LIFETIME_SECONDS, Apply::OnActivation),
        )
    }

    fn activate(&self, id: &str) -> Result<Changed, Refused> {
        wait(self.at(NOW).activate(id))
    }

    fn abandon(&self, id: &str) -> Result<Changed, Refused> {
        wait(self.at(NOW).abandon(id))
    }

    fn dry_run(&self, id: &str) -> Result<DryRun, Refused> {
        wait(self.at(NOW).dry_run(id))
    }

    /// Write the `task` keyed `key` with these text fields.
    fn task_node(&self, key: &str, fields: &[(&str, &str)]) -> Answer {
        let fields: Vec<Value> = fields
            .iter()
            .map(|(name, value)| json!({"name": name, "type": "text", "value": value}))
            .collect();
        let envelope = Envelope {
            kind: "node_put".to_owned(),
            target: Target::Key {
                node_type: "task".to_owned(),
                key: key.to_owned(),
                item_id: ItemId::try_from(self.rig.writer.mint_item_id()).unwrap(),
            },
            payload: json!({"form": "node", "fields": fields}),
            based_on: None,
            attribution: attribution("owner", "tool:graph_write"),
        };
        wait(self.rig.writer.settle_in(
            DOMAIN,
            None,
            &Batch {
                envelopes: vec![envelope],
            },
            &self.owner,
        ))
    }

    /// Write an edge of `edge_type` from the `task` keyed `from` to the one
    /// keyed `to`.
    fn task_edge(&self, edge_type: &str, from: &str, to: &str) -> Answer {
        let end = |key: &str| engram_kernel::Ref::Key {
            node_type: "task".to_owned(),
            key: key.to_owned(),
        };
        let envelope = Envelope {
            kind: "edge_put".to_owned(),
            target: Target::Ends {
                edge_type: edge_type.to_owned(),
                from: end(from),
                to: end(to),
                item_id: ItemId::try_from(self.rig.writer.mint_item_id()).unwrap(),
            },
            payload: json!({"form": "edge", "fields": []}),
            based_on: None,
            attribution: attribution("owner", "tool:graph_write"),
        };
        wait(self.rig.writer.settle_in(
            DOMAIN,
            None,
            &Batch {
                envelopes: vec![envelope],
            },
            &self.owner,
        ))
    }

    fn changeset(&self, id: &str) -> Changeset {
        let view = self.rig.view();
        wait(model::changeset(view.as_ref(), DOMAIN, id))
            .unwrap()
            .unwrap()
    }
}

/// A draft of one node type `task` with these optional text fields.
fn task(fields: &[&str]) -> Draft {
    task_with(fields, &[])
}

/// The same, with the fields in `required` required.
fn task_with(fields: &[&str], required: &[&str]) -> Draft {
    let fields: Vec<Value> = fields
        .iter()
        .map(|name| json!({"name": name, "value": "text", "required": required.contains(name)}))
        .collect();
    Draft {
        types: vec![json!({"kind": "node", "name": "task", "fields": fields})],
        constraints: Vec::new(),
        policy: Map::new(),
    }
}

fn proposed(changed: Result<Changed, Refused>) -> String {
    match changed {
        Ok(Changed::Proposed { changeset, .. }) => changeset,
        other => panic!("expected a proposed changeset, got {other:?}"),
    }
}

fn refused(changed: Result<Changed, Refused>, code: ErrorCode) {
    match changed {
        Err(refusal) => assert_eq!(refusal.code, code, "{}", refusal.message),
        Ok(other) => panic!("expected {code:?}, got {other:?}"),
    }
}

/// The fields of `task` as the schema of `view` declares them, or `None`
/// when it declares no `task`.
fn task_fields(view: &dyn StateView) -> Option<Vec<String>> {
    let schema = wait(state::schema(view, DOMAIN)).unwrap();
    schema
        .find("task")
        .map(|decl| decl.fields.iter().map(|field| field.name.clone()).collect())
}

/// The fields of `task` a draft declares.
fn drafted_fields(draft: &Draft) -> Option<Vec<String>> {
    draft
        .types
        .iter()
        .find(|ty| ty["name"] == "task")
        .map(|ty| {
            ty["fields"]
                .as_array()
                .unwrap()
                .iter()
                .map(|field| field["name"].as_str().unwrap().to_owned())
                .collect()
        })
}

#[test]
fn every_cell_of_the_changeset_table_answers_as_the_table_says() {
    let fixture = Fixture::new();

    // Open: a draft is proposed, then replaced; activating it while its
    // base stands commits it.
    let first = proposed(fixture.propose(None, task(&["title"])));
    // Unless the request says, a changeset lives seven days from its touch.
    assert_eq!(fixture.changeset(&first).expires_at, NOW + 7 * 24 * 60 * 60);
    let again = proposed(fixture.propose(Some(&first), task(&["title", "due"])));
    assert_eq!(first, again, "replacing a draft keeps the changeset");
    let Ok(Changed::Activated {
        position,
        schema_version,
        covenant_version,
        ..
    }) = fixture.activate(&first)
    else {
        panic!("a fresh activation commits")
    };
    assert_eq!((schema_version, covenant_version), (1, 1));
    assert_eq!(
        task_fields(fixture.rig.view().as_ref()),
        Some(vec!["title".to_owned(), "due".to_owned()]),
        "the replaced draft is what was activated"
    );

    // Committed: activating again answers the first activation; a new
    // draft or an abandon is refused as closed.
    match fixture.activate(&first) {
        Ok(Changed::Activated {
            position: again,
            schema_version: 1,
            covenant_version: 1,
            ..
        }) => assert_eq!(again.0, position.0),
        other => panic!("activating a committed changeset again: {other:?}"),
    }
    refused(
        fixture.propose(Some(&first), task(&["x"])),
        ErrorCode::ChangesetClosed,
    );
    refused(fixture.abandon(&first), ErrorCode::ChangesetClosed);

    // Abandoned: closed to a draft and to activation; abandoning again
    // answers where it was closed.
    let dropped = proposed(fixture.propose(None, task(&["title", "due", "owner"])));
    let Ok(Changed::Abandoned { position, .. }) = fixture.abandon(&dropped) else {
        panic!("an open changeset is abandoned")
    };
    match fixture.abandon(&dropped) {
        Ok(Changed::Abandoned {
            position: again, ..
        }) => assert_eq!(again.0, position.0),
        other => panic!("abandoning again: {other:?}"),
    }
    refused(
        fixture.propose(Some(&dropped), task(&["x"])),
        ErrorCode::ChangesetClosed,
    );
    refused(fixture.activate(&dropped), ErrorCode::ChangesetClosed);

    // Open past its lifetime: the next touch abandons it with a record of
    // its own, then answers as abandoned.
    let late = proposed(wait(fixture.at(NOW).propose(
        None,
        task(&["title", "due", "late"]),
        10,
        Apply::OnActivation,
    )));
    let before = fixture.rig.log.len();
    refused(
        wait(fixture.at(NOW + 11).activate(&late)),
        ErrorCode::ChangesetClosed,
    );
    assert_eq!(fixture.rig.log.len(), before + 1, "expiry is a record");
    assert_eq!(fixture.changeset(&late).status, Status::Abandoned);

    assert_eq!(
        fixture.dry_run(&dropped).unwrap_err().code,
        ErrorCode::ChangesetClosed
    );
    // A draft that only relaxes, with if_relaxing, is activated at once and
    // never open; one that does not stays open.
    let relaxing = wait(fixture.at(NOW).propose(
        None,
        task(&["title", "due", "notes"]),
        LIFETIME_SECONDS,
        Apply::IfRelaxing,
    ));
    let Ok(Changed::Activated { changeset, .. }) = relaxing else {
        panic!("a relaxing draft is activated at once: {relaxing:?}")
    };
    let at_once = fixture.changeset(&changeset);
    assert_eq!(
        (at_once.status, at_once.version.unwrap().get()),
        (Status::Committed, 1)
    );
    let held = wait(fixture.at(NOW).propose(
        None,
        task_with(&["title", "due", "notes", "owner"], &["owner"]),
        LIFETIME_SECONDS,
        Apply::IfRelaxing,
    ));
    let Ok(Changed::Rejected { changeset, .. }) = held else {
        panic!("a tightening draft stays open: {held:?}")
    };
    assert_eq!(fixture.changeset(&changeset).status, Status::Open);

    refused(fixture.activate("nowhere"), ErrorCode::NotFound);
}

#[test]
fn a_tightening_is_dry_run_and_refused_while_what_stands_breaks_it() {
    let fixture = Fixture::new();
    assert!(matches!(
        fixture.activate(&proposed(fixture.propose(None, task(&["title", "due"])))),
        Ok(Changed::Activated { .. })
    ));
    // Open but not conforming: making `title` required tightens, and a
    // task that stands has none, so the dry run reports it and the
    // activation is refused with the violation; it stays open.
    assert!(matches!(
        fixture.task_node("untitled", &[]),
        Answer::Applied { .. }
    ));
    let tight = proposed(fixture.propose(None, task_with(&["title", "due"], &["title"])));
    let report = fixture.dry_run(&tight).unwrap();
    assert_eq!(report.classification.class, Class::Tightening);
    assert_eq!(
        (report.found.violations.len(), report.found.partial),
        (1, false)
    );
    assert_eq!(report.found.violations[0].code, ErrorCode::FieldMissing);
    assert_eq!(report.judged, ["task"]);
    let records = fixture.rig.log.len();
    match fixture.activate(&tight) {
        Ok(Changed::Rejected { violations, .. }) => {
            assert_eq!(violations[0].code, ErrorCode::FieldMissing);
        }
        other => panic!("a tightening what stands breaks is rejected: {other:?}"),
    }
    assert_eq!(fixture.changeset(&tight).status, Status::Open);
    assert_eq!(
        fixture.rig.log.len(),
        records,
        "a dry run and a refusal write nothing"
    );
    // Once what stands conforms, the same changeset activates.
    assert!(matches!(
        fixture.task_node("untitled", &[("title", "now titled")]),
        Answer::Applied { .. }
    ));
    assert!(matches!(
        fixture.activate(&tight),
        Ok(Changed::Activated { .. })
    ));
    assert_eq!(
        fixture.dry_run(&tight).unwrap_err().code,
        ErrorCode::ChangesetClosed
    );
}

/// Conversion item 3: an activation based on a definition that moved is
/// `stale`, and the definition is what the other activation left.
#[test]
fn an_activation_based_on_a_moved_definition_is_stale_and_changes_nothing() {
    let fixture = Fixture::new();
    let one = proposed(fixture.propose(None, task(&["title"])));
    let other = proposed(fixture.propose(None, task(&["other"])));
    assert!(matches!(
        fixture.activate(&one),
        Ok(Changed::Activated { .. })
    ));
    let before = fixture.rig.log.len();
    refused(fixture.activate(&other), ErrorCode::Stale);
    assert_eq!(
        fixture.rig.log.len(),
        before,
        "a stale activation is not a record"
    );
    assert_eq!(fixture.changeset(&other).status, Status::Open);
    let view = fixture.rig.view();
    assert_eq!(task_fields(view.as_ref()), Some(vec!["title".to_owned()]));
    let covenant = wait(model::covenant(view.as_ref(), DOMAIN))
        .unwrap()
        .unwrap();
    assert_eq!(covenant.changeset.as_deref(), Some(one.as_str()));
    // A view held keeps the writer from applying.
    drop(view);

    // Proposed again, it is based on the definition as it stands now.
    proposed(fixture.propose(Some(&other), task(&["title", "other"])));
    assert!(matches!(
        fixture.activate(&other),
        Ok(Changed::Activated {
            covenant_version: 2,
            ..
        })
    ));
}

/// Conversion item 4: retried and restarted, an activation converges.
#[test]
fn an_activation_retried_or_restarted_is_the_same_activation() {
    let fixture = Fixture::new();
    let id = proposed(fixture.propose(None, task(&["title"])));
    let first = fixture.activate(&id).unwrap();
    let records = fixture.rig.log.len();
    let second = fixture.activate(&id).unwrap();
    assert_eq!(format!("{first:?}"), format!("{second:?}"));
    assert_eq!(fixture.rig.log.len(), records, "a retry writes nothing");

    // What a restarted process folds from the log is the same definition.
    assert_eq!(fixture.rig.refold().raw, fixture.rig.snapshot().raw);
    let restarted = Fixture::on(Rig::over(
        Arc::clone(&fixture.rig.log),
        Arc::new(MemStates::default()),
        64,
        WriterLimits::default(),
    ));
    let view = restarted.rig.view();
    assert_eq!(task_fields(view.as_ref()), Some(vec!["title".to_owned()]));
    drop(view);
    assert_eq!(
        format!("{:?}", restarted.activate(&id).unwrap()),
        format!("{first:?}")
    );
}

/// An activation whose record is in the log is the definition after a
/// crash that kept the state from taking it.
#[test]
fn an_activation_in_the_log_is_the_definition_after_a_crash() {
    let fixture = Fixture::new();
    let id = proposed(fixture.propose(None, task(&["title"])));
    fixture.rig.states.failing.store(true, Ordering::SeqCst);
    assert!(matches!(
        fixture.activate(&id),
        Ok(Changed::Activated { .. })
    ));
    assert_eq!(
        task_fields(fixture.rig.view().as_ref()),
        None,
        "the state did not take the activation"
    );

    let restarted = Fixture::on(Rig::over(
        Arc::clone(&fixture.rig.log),
        Arc::new(MemStates::default()),
        64,
        WriterLimits::default(),
    ));
    let view = restarted.rig.view();
    assert_eq!(task_fields(view.as_ref()), Some(vec!["title".to_owned()]));
    let covenant = wait(model::covenant(view.as_ref(), DOMAIN))
        .unwrap()
        .unwrap();
    assert_eq!(covenant.changeset.as_deref(), Some(id.as_str()));
}

/// Conversion item 2: at every position of the log, the covenant names a
/// committed changeset whose covenant version it is, and the types read
/// are that changeset's draft.
#[test]
fn interleaved_activations_never_show_half_a_definition() {
    let fixture = Fixture::new();
    let one = proposed(fixture.propose(None, task(&["title"])));
    let other = proposed(fixture.propose(None, task(&["title", "due"])));
    fixture.activate(&one).unwrap();
    refused(fixture.activate(&other), ErrorCode::Stale);
    proposed(fixture.propose(Some(&other), task(&["title", "due"])));
    let third = proposed(fixture.propose(None, task(&["title", "due", "owner"])));
    fixture.activate(&other).unwrap();
    proposed(fixture.propose(Some(&third), task(&["title", "due", "owner"])));
    fixture.activate(&third).unwrap();

    let records = fixture.rig.log.records();
    for through in 0..=records.len() {
        let log = MemLog::default();
        for record in &records[..through] {
            log.push(record);
        }
        let states = MemStates::default();
        wait(catch_up(&tenant(), &log, &states, &log.keyring())).unwrap();
        let view = wait(states.view(&tenant())).unwrap();
        let view = view.as_ref();
        let types = task_fields(view);
        let Some(covenant) = wait(model::covenant(view, DOMAIN)).unwrap() else {
            assert_eq!(types, None, "through {through}: types without a covenant");
            continue;
        };
        let named = covenant.changeset.as_deref().unwrap();
        let changeset = wait(model::changeset(view, DOMAIN, named))
            .unwrap()
            .unwrap();
        assert_eq!(changeset.status, Status::Committed, "through {through}");
        assert_eq!(
            changeset.covenant_version,
            Some(covenant.version),
            "through {through}"
        );
        assert_eq!(
            types,
            drafted_fields(&changeset.draft),
            "through {through}: the types and the covenant come from one changeset"
        );
    }
}

/// Conversion item 5: while a changeset is open, writes and reads go by
/// the definition that stands.
#[test]
fn a_draft_is_not_served() {
    let fixture = Fixture::new();
    proposed(fixture.propose(None, task(&["title"])));
    assert_eq!(task_fields(fixture.rig.view().as_ref()), None);
    let node = Envelope {
        kind: "node_put".to_owned(),
        target: Target::Key {
            node_type: "task".to_owned(),
            key: "t1".to_owned(),
            item_id: ItemId::try_from(fixture.rig.writer.mint_item_id()).unwrap(),
        },
        payload: json!({"form": "node", "fields": []}),
        based_on: None,
        attribution: attribution("owner", "tool:graph_write"),
    };
    let answer = wait(fixture.rig.writer.settle_in(
        DOMAIN,
        None,
        &Batch {
            envelopes: vec![node],
        },
        &fixture.owner,
    ));
    match answer {
        Answer::Rejected { violations } => {
            assert_eq!(violations[0].code, ErrorCode::TypeNotFound);
        }
        other => panic!("a type only a draft declares is not there: {other:?}"),
    }
}

/// C21 at the data plane: a batch that does not change the definition
/// cannot write the covenant; no edge type ends at a system type; and
/// changing the definition needs `define`.
#[test]
fn only_a_change_of_the_definition_writes_it_and_it_needs_define() {
    let fixture = Fixture::new();
    let covenant = Envelope {
        kind: "node_put".to_owned(),
        target: Target::Key {
            node_type: COVENANT_TYPE.to_owned(),
            key: model::COVENANT_KEY.to_owned(),
            item_id: ItemId::try_from(fixture.rig.writer.mint_item_id()).unwrap(),
        },
        payload: json!({"form": "node", "fields": []}),
        based_on: None,
        attribution: attribution("owner", "tool:graph_write"),
    };
    let answer = wait(fixture.rig.writer.settle_in(
        DOMAIN,
        None,
        &Batch {
            envelopes: vec![covenant],
        },
        &fixture.owner,
    ));
    match answer {
        Answer::NotServable { code, message } => {
            assert_eq!(code, ErrorCode::InvalidRequest);
            assert!(message.contains("model_change"), "{message}");
        }
        other => panic!("a general batch does not write the covenant: {other:?}"),
    }

    let edge = Draft {
        types: vec![
            json!({"kind": "edge", "name": "rules", "from": ["_covenant"], "to": ["text"]}),
        ],
        constraints: Vec::new(),
        policy: Map::new(),
    };
    let id = proposed(fixture.propose(None, edge));
    match fixture.activate(&id) {
        Ok(Changed::Rejected { violations, .. }) => {
            assert_eq!(violations[0].code, ErrorCode::TypeNotFound);
        }
        other => panic!("no edge ends at a system type: {other:?}"),
    }

    // The covenant's node is not read by identifier.
    let kept = proposed(fixture.propose(None, task(&["title"])));
    assert!(matches!(
        fixture.activate(&kept),
        Ok(Changed::Activated { .. })
    ));
    let covenant = {
        let view = fixture.rig.view();
        let number = wait(state::schema(view.as_ref(), DOMAIN))
            .unwrap()
            .find(COVENANT_TYPE)
            .unwrap()
            .number;
        wait(engram_data::structure::node_in(
            view.as_ref(),
            DOMAIN,
            number,
            model::COVENANT_KEY,
        ))
        .unwrap()
        .unwrap()
    };
    let reader = fixture.rig.reader();
    let read = wait(engram_data::graph::read_node(
        &reader.source(),
        &NodeRef::ItemRef(ItemRef { id: covenant }),
        None,
        None,
    ))
    .unwrap();
    assert!(matches!(read, NodeReadResult::NotFound { .. }), "{read:?}");
    drop(reader);

    let writer = Caller {
        identity: Identity {
            tenant: tenant(),
            actor: Party {
                name: "wren".to_owned(),
                groups: std::collections::BTreeSet::new(),
            },
            kind: Kind::Human,
            on_behalf_of: None,
        },
        initial: vec![Grant {
            holder: Holder::Principal("wren".to_owned()),
            scope: Scope::Tenant,
            verb: Verb::Write,
        }],
    };
    let as_writer = fixture.as_caller(&writer, NOW);
    refused(
        wait(as_writer.propose(None, task(&["x"]), LIFETIME_SECONDS, Apply::OnActivation)),
        ErrorCode::NoGrant,
    );
    refused(wait(as_writer.activate(&id)), ErrorCode::NoGrant);
}

/// A change of the policy alone is not equivalent: a draft that only makes
/// a prefix's history immutable, asked to apply if it relaxes, stays open
/// and names the policy, and the policy that stands is the old one until
/// the changeset is activated. Leaving the policy out of the
/// classification turns this red.
#[test]
fn a_draft_that_changes_only_the_policy_waits_for_its_activation() {
    let fixture = Fixture::new();
    assert!(matches!(
        fixture.activate(&proposed(fixture.propose(None, task(&["title"])))),
        Ok(Changed::Activated { .. })
    ));
    let mut immutable = task(&["title"]);
    immutable.policy.insert(
        "rules".to_owned(),
        json!([{"layer": "prefix", "target": "law/", "history": "immutable"}]),
    );
    let held = wait(
        fixture
            .at(NOW)
            .propose(None, immutable, LIFETIME_SECONDS, Apply::IfRelaxing),
    );
    let Ok(Changed::Rejected {
        changeset,
        violations,
        ..
    }) = held
    else {
        panic!("a change of the policy is not applied at once: {held:?}")
    };
    assert!(
        violations
            .iter()
            .any(|violation| violation.message.contains("policy")),
        "{violations:?}"
    );
    assert_eq!(fixture.changeset(&changeset).status, Status::Open);
    let standing = wait(model::covenant(fixture.rig.view().as_ref(), "default"))
        .unwrap()
        .unwrap();
    assert!(standing.policy.is_empty(), "{:?}", standing.policy);
    assert!(matches!(
        fixture.activate(&changeset),
        Ok(Changed::Activated { .. })
    ));
}

/// What stands is judged again only where the definition moved: a draft
/// that keeps a guard on `task` and adds one on `note` judges the notes
/// and not the tasks, and one that changes nothing judges nothing. Judging
/// every guarded type at every activation turns this red.
#[test]
fn a_dry_run_judges_only_what_the_draft_changes() {
    let fixture = Fixture::new();
    let guard = |on: &str| {
        json!({"kind": "guard", "name": format!("{on}_titled"), "on_type": on,
            "program": "has(self.title)", "severity": "error"})
    };
    let draft = |constraints: Vec<Value>| Draft {
        types: vec![
            json!({"kind": "node", "name": "task", "fields": [{"name": "title", "value": "text"}]}),
            json!({"kind": "node", "name": "note", "fields": [{"name": "title", "value": "text"}]}),
        ],
        constraints,
        policy: Map::new(),
    };
    assert!(matches!(
        fixture.activate(&proposed(fixture.propose(None, draft(vec![guard("task")])))),
        Ok(Changed::Activated { .. })
    ));
    let both = proposed(fixture.propose(None, draft(vec![guard("task"), guard("note")])));
    let report = fixture.dry_run(&both).unwrap();
    assert_eq!(report.judged, ["note"], "{report:?}");
    let same = proposed(fixture.propose(None, draft(vec![guard("task")])));
    let report = fixture.dry_run(&same).unwrap();
    assert!(report.judged.is_empty(), "{report:?}");
}

/// A dry run counts the values that do not conform, not their violations:
/// a task that lacks two fields made required is one task.
#[test]
fn a_dry_run_counts_each_value_that_does_not_conform_once() {
    let fixture = Fixture::new();
    assert!(matches!(
        fixture.activate(&proposed(fixture.propose(None, task(&["title", "owner"])))),
        Ok(Changed::Activated { .. })
    ));
    assert!(matches!(
        fixture.task_node("bare", &[]),
        Answer::Applied { .. }
    ));
    assert!(matches!(
        fixture.task_node("titled", &[("title", "t")]),
        Answer::Applied { .. }
    ));
    let tight =
        proposed(fixture.propose(None, task_with(&["title", "owner"], &["title", "owner"])));
    let report = fixture.dry_run(&tight).unwrap();
    assert_eq!(report.found.violations.len(), 3, "{report:?}");
    assert_eq!(report.found.nonconforming(), 2, "{report:?}");
}

/// A dry run counts each value it judges once. A field made required on an
/// edge type judges each edge of it for its fields, and, where a shape is
/// drawn on the type, for the shape too: two edges are two checked either
/// way, not four.
#[test]
fn a_dry_run_counts_each_edge_it_judges_once() {
    for shaped in [false, true] {
        let fixture = Fixture::new();
        let constraints = if shaped {
            vec![json!({"kind": "shape", "name": "few", "edge_type": "cites", "out": {"max": 5}})]
        } else {
            Vec::new()
        };
        let draft = |required: bool| Draft {
            types: vec![
                json!({"kind": "node", "name": "task", "fields": [{"name": "title", "value": "text"}]}),
                json!({"kind": "edge", "name": "cites", "from": ["task"], "to": ["task"],
                    "fields": [{"name": "why", "value": "text", "required": required}]}),
            ],
            constraints: constraints.clone(),
            policy: Map::new(),
        };
        assert!(matches!(
            fixture.activate(&proposed(fixture.propose(None, draft(false)))),
            Ok(Changed::Activated { .. })
        ));
        for key in ["a", "b", "c"] {
            assert!(matches!(
                fixture.task_node(key, &[]),
                Answer::Applied { .. }
            ));
        }
        for (from, to) in [("a", "b"), ("b", "c")] {
            assert!(matches!(
                fixture.task_edge("cites", from, to),
                Answer::Applied { .. }
            ));
        }
        let tight = proposed(fixture.propose(None, draft(true)));
        let report = fixture.dry_run(&tight).unwrap();
        assert_eq!(report.judged, ["cites"], "shaped {shaped}: {report:?}");
        assert_eq!(
            (report.found.checked, report.found.nonconforming()),
            (2, 2),
            "shaped {shaped}: {report:?}"
        );
    }
}

/// Run two futures together on this thread, each polled in turn until both
/// are done: what one sends the writer, the other sends before the writer
/// has answered either.
fn both<A: Future, B: Future>(one: A, other: B) -> (A::Output, B::Output) {
    let (mut one, mut other) = (Box::pin(one), Box::pin(other));
    let (mut first, mut second) = (None, None);
    wait(std::future::poll_fn(move |context| {
        if first.is_none()
            && let std::task::Poll::Ready(done) = one.as_mut().poll(context)
        {
            first = Some(done);
        }
        if second.is_none()
            && let std::task::Poll::Ready(done) = other.as_mut().poll(context)
        {
            second = Some(done);
        }
        if first.is_some() && second.is_some() {
            std::task::Poll::Ready((first.take().unwrap(), second.take().unwrap()))
        } else {
            std::task::Poll::Pending
        }
    }))
}

/// Two activations of one changeset sent together: both read it open, the
/// writer takes the first, and the second, finding the changeset moved,
/// answers as it now stands, the same activation at the same position.
/// One record is written. Answering the second with its refusal turns this
/// red.
#[test]
fn two_activations_sent_together_are_one_activation() {
    let fixture = Fixture::new();
    let id = proposed(fixture.propose(None, task(&["title"])));
    let records = fixture.rig.log.len();
    let (first, second) = both(fixture.at(NOW).activate(&id), fixture.at(NOW).activate(&id));
    let (first, second) = (first.unwrap(), second.unwrap());
    assert!(matches!(first, Changed::Activated { .. }), "{first:?}");
    assert_eq!(format!("{first:?}"), format!("{second:?}"));
    assert_eq!(
        fixture.rig.log.len(),
        records + 1,
        "one activation, one record"
    );
}

/// Two abandonments of one changeset sent together: the second finds it
/// moved, reads it again, and answers it abandoned where the first left it.
/// Answering the second with the conflict turns this red.
#[test]
fn two_abandonments_sent_together_are_one_abandonment() {
    let fixture = Fixture::new();
    let id = proposed(fixture.propose(None, task(&["title"])));
    let records = fixture.rig.log.len();
    let (first, second) = both(fixture.at(NOW).abandon(&id), fixture.at(NOW).abandon(&id));
    let (first, second) = (first.unwrap(), second.unwrap());
    assert!(matches!(first, Changed::Abandoned { .. }), "{first:?}");
    assert_eq!(format!("{first:?}"), format!("{second:?}"));
    assert_eq!(
        fixture.rig.log.len(),
        records + 1,
        "one abandonment, one record"
    );
}

/// A draft applied at once if it relaxes is activated before its changeset
/// is ever written. When another activation lands first, its activation is
/// stale and the answer says so; there is no changeset yet to read again.
/// Reading it again answers `not_found` and turns this red.
#[test]
fn a_draft_applied_at_once_behind_another_activation_is_stale() {
    let fixture = Fixture::new();
    fixture
        .activate(&proposed(fixture.propose(None, task(&["title"]))))
        .unwrap();
    let other = proposed(fixture.propose(None, task(&["title", "due"])));
    let (activated, at_once) = both(
        fixture.at(NOW).activate(&other),
        fixture.at(NOW).propose(
            None,
            task(&["title", "owner"]),
            LIFETIME_SECONDS,
            Apply::IfRelaxing,
        ),
    );
    assert!(
        matches!(activated, Ok(Changed::Activated { .. })),
        "{activated:?}"
    );
    refused(at_once, ErrorCode::Stale);
}

/// An activation answers the schema and covenant versions it left, the
/// ones the domain then stands at: each activation moves both.
#[test]
fn an_activation_answers_the_versions_it_left() {
    let fixture = Fixture::new();
    for (fields, version) in [(&["title"][..], 1), (&["title", "due"][..], 2)] {
        let id = proposed(fixture.propose(None, task(fields)));
        let Ok(Changed::Activated {
            schema_version,
            covenant_version,
            ..
        }) = fixture.activate(&id)
        else {
            panic!("activation {version} commits");
        };
        let view = fixture.rig.view();
        let stands = wait(model::based(view.as_ref(), DOMAIN)).unwrap();
        assert_eq!(
            (schema_version, covenant_version),
            (stands.schema, stands.covenant)
        );
        assert_eq!((schema_version, covenant_version), (version, version));
    }
}

/// An activation sent together with a new draft for the same changeset:
/// the writer takes the draft first, so the activation finds the changeset
/// moved and still open; it is answered as refused, and the changeset
/// stays open with the new draft.
#[test]
fn an_activation_behind_a_new_draft_is_refused_and_the_changeset_stays_open() {
    let fixture = Fixture::new();
    let id = proposed(fixture.propose(None, task(&["title"])));
    let (replaced, activated) = both(
        fixture.at(NOW).propose(
            Some(&id),
            task(&["title", "due"]),
            LIFETIME_SECONDS,
            Apply::OnActivation,
        ),
        fixture.at(NOW).activate(&id),
    );
    assert_eq!(proposed(replaced), id);
    match activated {
        Ok(Changed::Rejected { violations, .. }) => assert!(
            violations
                .iter()
                .any(|violation| violation.code == ErrorCode::VersionConflict),
            "{violations:?}"
        ),
        other => panic!("the activation behind a new draft is refused: {other:?}"),
    }
    let now = fixture.changeset(&id);
    assert_eq!(now.status, Status::Open);
    assert_eq!(
        drafted_fields(&now.draft),
        drafted_fields(&task(&["title", "due"]))
    );
}

/// A draft's constraints are registered against its types as the draft
/// numbers them: each new type a number of its own. An edge type whose
/// ends are both edge types has no node end, so a center on it is refused
/// when the draft is proposed; numbering two new types alike would let it
/// stand on a node type that is not its end.
#[test]
fn a_draft_s_new_types_are_numbered_apart_when_its_constraints_are_registered() {
    let fixture = Fixture::new();
    let draft = Draft {
        types: vec![
            json!({"kind": "node", "name": "task", "fields": []}),
            json!({"kind": "edge", "name": "links", "from": ["task"], "to": ["task"], "fields": []}),
            json!({"kind": "edge", "name": "meta", "from": ["links"], "to": ["links"], "fields": []}),
        ],
        constraints: vec![
            json!({"kind": "shape", "name": "hub", "edge_type": "meta", "center": "x"}),
        ],
        policy: Map::new(),
    };
    match fixture.propose(None, draft) {
        Err(refusal) => {
            assert_eq!(refusal.code, ErrorCode::InvalidRequest);
            assert!(
                refusal.message.contains("shape.center"),
                "{}",
                refusal.message
            );
        }
        other => panic!("a center with no node end is refused: {other:?}"),
    }
}

/// A shape's violation over the edges together names no value, and is
/// counted as one value that does not conform.
#[test]
fn a_dry_run_counts_a_cycle_as_one() {
    let fixture = Fixture::new();
    let draft = |constraints: Vec<Value>| Draft {
        types: vec![
            json!({"kind": "node", "name": "task", "fields": [{"name": "title", "value": "text"}]}),
            json!({"kind": "edge", "name": "depends_on", "from": ["task"], "to": ["task"], "fields": []}),
        ],
        constraints,
        policy: Map::new(),
    };
    assert!(matches!(
        fixture.activate(&proposed(fixture.propose(None, draft(Vec::new())))),
        Ok(Changed::Activated { .. })
    ));
    for key in ["a", "b"] {
        assert!(matches!(
            fixture.task_node(key, &[]),
            Answer::Applied { .. }
        ));
    }
    for (from, to) in [("a", "b"), ("b", "a")] {
        assert!(matches!(
            fixture.task_edge("depends_on", from, to),
            Answer::Applied { .. }
        ));
    }
    let acyclic =
        json!({"kind": "shape", "name": "no_loops", "edge_type": "depends_on", "acyclic": true});
    let report = fixture
        .dry_run(&proposed(fixture.propose(None, draft(vec![acyclic]))))
        .unwrap();
    assert_eq!(report.found.violations.len(), 1, "{report:?}");
    assert_eq!(report.found.nonconforming(), 1, "{report:?}");
}

/// A dry run judges what the draft changes and counts only that: a shape
/// that stood before and stands after is kept by what stands already, so
/// the edges it is drawn on are neither judged nor counted again.
#[test]
fn a_dry_run_does_not_count_the_edges_of_a_shape_that_stood_already() {
    let fixture = Fixture::new();
    let acyclic =
        json!({"kind": "shape", "name": "no_loops", "edge_type": "depends_on", "acyclic": true});
    let draft = |constraints: Vec<Value>| Draft {
        types: vec![
            json!({"kind": "node", "name": "task", "fields": [{"name": "title", "value": "text"}]}),
            json!({"kind": "edge", "name": "depends_on", "from": ["task"], "to": ["task"], "fields": []}),
        ],
        constraints,
        policy: Map::new(),
    };
    assert!(matches!(
        fixture.activate(&proposed(
            fixture.propose(None, draft(vec![acyclic.clone()]))
        )),
        Ok(Changed::Activated { .. })
    ));
    for key in ["a", "b"] {
        assert!(matches!(
            fixture.task_node(key, &[("title", key)]),
            Answer::Applied { .. }
        ));
    }
    assert!(matches!(
        fixture.task_edge("depends_on", "a", "b"),
        Answer::Applied { .. }
    ));
    let titled = json!({"kind": "guard", "name": "titled", "on_type": "task",
        "program": "has(self.title)", "severity": "error"});
    let report = fixture
        .dry_run(&proposed(
            fixture.propose(None, draft(vec![acyclic, titled])),
        ))
        .unwrap();
    assert_eq!(report.judged, ["task"], "{report:?}");
    assert_eq!(report.found.checked, 2, "the two tasks: {report:?}");
}
