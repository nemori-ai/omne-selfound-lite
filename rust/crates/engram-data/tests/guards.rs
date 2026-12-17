//! Guards on the real commit path.
//!
//! Guards C14 at the data plane: a draft whose guard cannot be registered
//! leaves the changeset as it was and names the rule; activating a guard
//! that a node already standing breaks is refused with the violation, and
//! goes through once the node is put right; after it, a write that breaks
//! the guard is refused with the guard's rule and one that keeps it lands;
//! a warning lands and is told on the receipt, and replays the same; a
//! guard that runs past its budget is answered and the writer goes on.
//! Judging writes without the covenant, activating without checking what
//! stands, or keeping a stale compiled covenant turns these red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test a failed unwrap is the failing assertion"
)]

mod common;

use common::mem::{Rig, attribution, tenant, wait};
use engram_contract::{ErrorCode, ItemId, TenantId};
use engram_data::Answer;
use engram_data::authorize::Caller;
use engram_data::model::{Apply, Changed, Draft, Governing, LIFETIME_SECONDS, Refused};
use engram_kernel::{Batch, Envelope, Target};
use serde_json::{Map, Value, json};

const DOMAIN: &str = "default";

struct Fixture {
    rig: Rig,
    tenant: TenantId,
    owner: Caller,
}

impl Fixture {
    fn new() -> Self {
        Self {
            rig: Rig::new(),
            tenant: tenant(),
            owner: Caller::owner(tenant()),
        }
    }

    fn governing(&self) -> Governing<'_> {
        Governing {
            tenant: &self.tenant,
            writer: &self.rig.writer,
            states: self.rig.states.as_ref(),
            log: self.rig.log.as_ref(),
            keyring: self.rig.keyring.as_ref(),
            domain: DOMAIN,
            caller: &self.owner,
            attribution: attribution("owner", "tool:model_change"),
            now: 1_000,
            facts: engram_kernel::policy::Facts::default(),
        }
    }

    /// Propose `draft` and activate it: a guard tightens, so it is not
    /// applied at once.
    fn change(&self, draft: Draft) -> Result<Changed, Refused> {
        let proposed =
            wait(
                self.governing()
                    .propose(None, draft, LIFETIME_SECONDS, Apply::OnActivation),
            )?;
        let Changed::Proposed { changeset, .. } = proposed else {
            return Ok(proposed);
        };
        wait(self.governing().activate(&changeset))
    }

    fn put(&self, key: &str, fields: &Value) -> Answer {
        wait(
            self.rig
                .writer
                .settle_in(DOMAIN, None, &self.node_put(key, fields), &self.owner),
        )
    }

    fn node_put(&self, key: &str, fields: &Value) -> Batch {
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
        Batch {
            envelopes: vec![envelope],
        }
    }
}

fn task_type() -> Value {
    json!({"kind": "node", "name": "task", "fields": [
        {"name": "title", "value": "text"},
        {"name": "started_at", "value": "time"},
        {"name": "done_at", "value": "time"},
    ]})
}

fn draft(constraints: Vec<Value>) -> Draft {
    Draft {
        types: vec![task_type()],
        constraints,
        policy: Map::new(),
    }
}

fn guard(name: &str, program: &str) -> Value {
    json!({"kind": "guard", "name": name, "on_type": "task", "program": program})
}

const DONE_AFTER_START: &str = "!has(self.done_at) || self.done_at >= self.started_at";

fn times(started: &str, done: &str) -> Value {
    json!([
        {"name": "started_at", "type": "time", "value": started},
        {"name": "done_at", "type": "time", "value": done},
    ])
}

fn early() -> Value {
    times("2026-12-14T10:00:00Z", "2026-12-14T09:00:00Z")
}

fn late() -> Value {
    times("2026-12-14T09:00:00Z", "2026-12-14T10:00:00Z")
}

fn activated(changed: &Result<Changed, Refused>) {
    assert!(
        matches!(changed, Ok(Changed::Activated { .. })),
        "{changed:?}"
    );
}

fn applied(answer: &Answer) {
    assert!(matches!(answer, Answer::Applied { .. }), "{answer:?}");
}

#[test]
fn a_guard_that_cannot_be_registered_changes_nothing_and_is_named() {
    let fixture = Fixture::new();
    activated(&fixture.change(draft(Vec::new())));
    let records = fixture.rig.log.len();
    let refused = fixture
        .change(draft(vec![
            guard("syntax", "self.title +"),
            guard("clock", "now() > self.started_at"),
        ]))
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::InvalidRequest);
    for named in ["`syntax`: guard.compile", "`clock`: guard.function"] {
        assert!(refused.message.contains(named), "{}", refused.message);
    }
    assert_eq!(fixture.rig.log.len(), records, "nothing was written");
}

#[test]
fn activating_a_guard_checks_what_stands_and_then_judges_every_write() {
    let fixture = Fixture::new();
    activated(&fixture.change(draft(Vec::new())));
    applied(&fixture.put("t1", &early()));

    // A node that stands breaks the guard: the activation is refused.
    match fixture.change(draft(vec![guard("done_after_start", DONE_AFTER_START)])) {
        Ok(Changed::Rejected { violations, .. }) => {
            assert_eq!(violations.len(), 1);
            let violation = &violations[0];
            assert_eq!(violation.code, ErrorCode::ConstraintViolated);
            assert_eq!(
                violation.rule.as_ref().map(|rule| rule.as_str()),
                Some("done_after_start")
            );
            assert_eq!(violation.details.get("key").map(String::as_str), Some("t1"));
        }
        other => panic!("a guard what stands breaks is not activated: {other:?}"),
    }
    // Writes still go by the definition that stands.
    applied(&fixture.put("t2", &early()));

    applied(&fixture.put("t1", &late()));
    applied(&fixture.put("t2", &late()));
    activated(&fixture.change(draft(vec![guard("done_after_start", DONE_AFTER_START)])));

    match fixture.put("t3", &early()) {
        Answer::Rejected { violations } => {
            let violation = &violations[0];
            assert_eq!(violation.code, ErrorCode::ConstraintViolated);
            assert_eq!(
                (
                    violation.layer.map(std::num::NonZeroU64::get),
                    violation.rule.as_ref().map(|rule| rule.as_str()),
                    violation.severity.map(|severity| severity.to_string()),
                    violation.aggregation_key.as_ref().map(|key| key.as_str()),
                ),
                (
                    Some(2),
                    Some("done_after_start"),
                    Some("error".to_owned()),
                    Some("done_after_start @ task")
                )
            );
        }
        other => panic!("a write that breaks the guard is refused: {other:?}"),
    }
    applied(&fixture.put("t3", &late()));

    // Taken out again, the guard no longer judges.
    activated(&fixture.change(draft(Vec::new())));
    applied(&fixture.put("t4", &early()));
}

#[test]
fn a_warning_lands_and_is_told_on_the_receipt() {
    let fixture = Fixture::new();
    let mut warned = guard("titled", "has(self.title)");
    warned["severity"] = json!("warning");
    activated(&fixture.change(draft(vec![warned])));
    match fixture.put("t1", &late()) {
        Answer::Applied { receipt, .. } => {
            assert_eq!(receipt.warnings.len(), 1, "{:?}", receipt.warnings);
            assert!(receipt.warnings[0].message.contains("titled"));
            // The record keeps the warning it was answered with.
            let record = fixture.rig.log.records().pop().unwrap();
            assert_eq!(record.receipt.warnings.len(), 1);
        }
        other => panic!("a warning does not refuse: {other:?}"),
    }
}

#[test]
fn a_guard_past_its_budget_is_answered_and_the_writer_goes_on() {
    let fixture = Fixture::new();
    let ten = "[1,2,3,4,5,6,7,8,9,10]";
    let heavy = format!("{ten}.all(a, {ten}.all(b, {ten}.all(c, has(self.title))))");
    activated(&fixture.change(draft(vec![guard("heavy", &heavy)])));
    match fixture.put(
        "t1",
        &json!([{"name": "title", "type": "text", "value": "x"}]),
    ) {
        Answer::Rejected { violations } => assert_eq!(
            violations[0].rule.as_ref().map(|rule| rule.as_str()),
            Some("guard.budget")
        ),
        other => panic!("past its budget the guard refuses: {other:?}"),
    }
    activated(&fixture.change(draft(Vec::new())));
    applied(&fixture.put("t1", &late()));
}

/// A covenant is judged against the schema that stands now. Declaring an
/// edge type again with one more end relaxes the schema and leaves the
/// covenant as it was; the star drawn on that edge type then holds at the
/// new end too, here as in a process that starts afresh. Keeping the
/// covenant compiled against the schema it was first read with turns this
/// red.
#[test]
fn a_covenant_is_judged_against_the_schema_that_stands() {
    let fixture = Fixture::new();
    let node = |name: &str| json!({"kind": "node", "name": name, "fields": []});
    activated(&fixture.change(Draft {
        types: vec![
            node("task"),
            node("team"),
            node("org"),
            json!({"kind": "edge", "name": "owned_by", "from": ["task"], "to": ["team"], "fields": []}),
        ],
        constraints: vec![json!({"kind": "shape", "name": "star", "edge_type": "owned_by", "center": "hub"})],
        policy: Map::new(),
    }));
    let settle = |envelope: Envelope| {
        wait(fixture.rig.writer.settle_in(
            DOMAIN,
            None,
            &Batch {
                envelopes: vec![envelope],
            },
            &fixture.owner,
        ))
    };
    let hub = ItemId::try_from(fixture.rig.writer.mint_item_id()).unwrap();
    applied(&settle(Envelope {
        kind: "node_put".to_owned(),
        target: Target::Key {
            node_type: "org".to_owned(),
            key: "hub".to_owned(),
            item_id: hub.clone(),
        },
        payload: json!({"form": "node", "fields": []}),
        based_on: None,
        attribution: attribution("owner", "tool:graph_write"),
    }));
    // `org` is not an end of `owned_by` yet: its `hub` is no center.
    applied(&settle(Envelope {
        kind: "type_declare".to_owned(),
        target: Target::Type {
            name: "owned_by".to_owned(),
        },
        payload: json!({"form": "type", "kind": "edge", "fields": [], "from": ["task"], "to": ["org"]}),
        based_on: None,
        attribution: attribution("owner", "tool:type_define"),
    }));
    match settle(Envelope {
        kind: "item_delete".to_owned(),
        target: Target::Item { item_id: hub },
        payload: json!({"form": "delete"}),
        based_on: None,
        attribution: attribution("owner", "tool:graph_write"),
    }) {
        Answer::Rejected { violations } => assert!(
            violations
                .iter()
                .any(|violation| violation.message.contains("center")),
            "{violations:?}"
        ),
        other => panic!("`hub` of `org` is now the center of the star: {other:?}"),
    }
}

/// An edge that stands with an end a guard cannot read is a violation of
/// the edge guard being activated, not a store that does not read: the
/// activation is refused under `guard.error` and names the edge, and the
/// domain's next activation goes on as ever. Answering the activation as
/// maintenance turns this red.
#[test]
fn an_end_a_guard_cannot_read_refuses_the_activation_by_name() {
    let fixture = Fixture::new();
    let mut types = vec![task_type()];
    types.push(json!({"kind": "edge", "name": "depends_on", "from": ["task"], "to": ["task"], "fields": []}));
    let with = |constraints: Vec<Value>| Draft {
        types: types.clone(),
        constraints,
        policy: Map::new(),
    };
    activated(&fixture.change(with(Vec::new())));
    applied(&fixture.put(
        "ancient",
        &json!([{"name": "done_at", "type": "time", "value": "0000-01-01T00:00:00Z"}]),
    ));
    applied(&fixture.put("recent", &late()));
    let key = |key: &str| engram_kernel::Ref::Key {
        node_type: "task".to_owned(),
        key: key.to_owned(),
    };
    applied(&wait(fixture.rig.writer.settle_in(
        DOMAIN,
        None,
        &Batch {
            envelopes: vec![Envelope {
                kind: "edge_put".to_owned(),
                target: Target::Ends {
                    edge_type: "depends_on".to_owned(),
                    from: key("ancient"),
                    to: key("recent"),
                    item_id: ItemId::try_from(fixture.rig.writer.mint_item_id()).unwrap(),
                },
                payload: json!({"form": "edge", "fields": []}),
                based_on: None,
                attribution: attribution("owner", "tool:graph_write"),
            }],
        },
        &fixture.owner,
    )));
    let edge_guard = json!({"kind": "guard", "name": "in_time", "on_type": "depends_on",
        "program": "!has(from.done_at) || from.done_at < timestamp('2030-01-01T00:00:00Z')"});
    match fixture.change(with(vec![edge_guard])) {
        Ok(Changed::Rejected { violations, .. }) => {
            assert_eq!(
                violations[0].rule.as_ref().map(|rule| rule.as_str()),
                Some("guard.error"),
                "{violations:?}"
            );
        }
        other => panic!("an end that does not read is the guard's violation: {other:?}"),
    }
    activated(&fixture.change(with(Vec::new())));
}

/// A policy that keeps a node type's values immutable is kept: a node of
/// that type is written once, written again the same, and neither replaced
/// nor deleted; an edge of a type the policy names likewise. A node of a
/// type no rule names changes as ever. Accepting the rule and letting the
/// writes through turns this red.
#[test]
fn an_immutable_node_or_edge_is_neither_replaced_nor_deleted() {
    let fixture = Fixture::new();
    let node = |name: &str| json!({"kind": "node", "name": name, "fields": [{"name": "title", "value": "text"}]});
    let types = vec![
        node("task"),
        node("note"),
        json!({"kind": "edge", "name": "cites", "from": ["note"], "to": ["note"], "fields": [{"name": "why", "value": "text"}]}),
    ];
    let mut policy = Map::new();
    policy.insert(
        "rules".to_owned(),
        json!([
            {"layer": "type", "target": "task", "history": "immutable"},
            {"layer": "type", "target": "cites", "history": "immutable"},
        ]),
    );
    activated(&fixture.change(Draft {
        types,
        constraints: Vec::new(),
        policy,
    }));
    let settle = |envelope: Envelope| {
        wait(fixture.rig.writer.settle_in(
            DOMAIN,
            None,
            &Batch {
                envelopes: vec![envelope],
            },
            &fixture.owner,
        ))
    };
    let put = |node_type: &str, key: &str, title: &str| Envelope {
        kind: "node_put".to_owned(),
        target: Target::Key {
            node_type: node_type.to_owned(),
            key: key.to_owned(),
            item_id: ItemId::try_from(fixture.rig.writer.mint_item_id()).unwrap(),
        },
        payload: json!({"form": "node", "fields": [{"name": "title", "type": "text", "value": title}]}),
        based_on: None,
        attribution: attribution("owner", "tool:graph_write"),
    };
    let delete = |item_id: ItemId| Envelope {
        kind: "item_delete".to_owned(),
        target: Target::Item { item_id },
        payload: json!({"form": "delete"}),
        based_on: None,
        attribution: attribution("owner", "tool:graph_write"),
    };
    let refused_as_immutable = |answer: Answer, case: &str| match answer {
        Answer::Rejected { violations } => {
            assert_eq!(
                violations[0].code,
                ErrorCode::ImmutableValue,
                "{case}: {violations:?}"
            );
        }
        other => panic!("{case}: an immutable value stays as it is: {other:?}"),
    };
    let item = |answer: Answer| match answer {
        Answer::Applied { receipt, .. } => match &receipt.settled[0] {
            engram_data::record::RecordedSettled::Item { item_id, .. } => item_id.clone(),
            other @ engram_data::record::RecordedSettled::Type { .. } => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    };

    let task = item(settle(put("task", "t1", "first")));
    assert!(
        matches!(settle(put("task", "t1", "first")), Answer::Unchanged { .. }),
        "the same value again"
    );
    refused_as_immutable(settle(put("task", "t1", "second")), "replace a node");
    refused_as_immutable(settle(delete(task)), "delete a node");
    settle(put("note", "n1", "first"));
    applied(&settle(put("note", "n1", "second")));
    settle(put("note", "n2", "other"));
    let key = |key: &str| engram_kernel::Ref::Key {
        node_type: "note".to_owned(),
        key: key.to_owned(),
    };
    let cite = |why: &str| Envelope {
        kind: "edge_put".to_owned(),
        target: Target::Ends {
            edge_type: "cites".to_owned(),
            from: key("n1"),
            to: key("n2"),
            item_id: ItemId::try_from(fixture.rig.writer.mint_item_id()).unwrap(),
        },
        payload: json!({"form": "edge", "fields": [{"name": "why", "type": "text", "value": why}]}),
        based_on: None,
        attribution: attribution("owner", "tool:graph_write"),
    };
    let edge = item(settle(cite("first")));
    refused_as_immutable(settle(cite("second")), "replace an edge");
    refused_as_immutable(settle(delete(edge)), "delete an edge");
}

/// An edge guard activated over edges that stand reads each edge's ends:
/// one that the ends keep is activated, one they break is refused under
/// its own name. Judging the edges without their ends answers both with
/// `guard.error` and turns this red.
#[test]
fn an_edge_guard_reads_the_ends_of_the_edges_that_stand() {
    let fixture = Fixture::new();
    let types = vec![
        task_type(),
        json!({"kind": "edge", "name": "depends_on", "from": ["task"], "to": ["task"], "fields": []}),
    ];
    let with = |constraints: Vec<Value>| Draft {
        types: types.clone(),
        constraints,
        policy: Map::new(),
    };
    activated(&fixture.change(with(Vec::new())));
    applied(&fixture.put("first", &late()));
    applied(&fixture.put("then", &late()));
    let key = |key: &str| engram_kernel::Ref::Key {
        node_type: "task".to_owned(),
        key: key.to_owned(),
    };
    applied(&wait(fixture.rig.writer.settle_in(
        DOMAIN,
        None,
        &Batch {
            envelopes: vec![Envelope {
                kind: "edge_put".to_owned(),
                target: Target::Ends {
                    edge_type: "depends_on".to_owned(),
                    from: key("first"),
                    to: key("then"),
                    item_id: ItemId::try_from(fixture.rig.writer.mint_item_id()).unwrap(),
                },
                payload: json!({"form": "edge", "fields": []}),
                based_on: None,
                attribution: attribution("owner", "tool:graph_write"),
            }],
        },
        &fixture.owner,
    )));
    let in_time = json!({"kind": "guard", "name": "in_time", "on_type": "depends_on",
        "program": "!has(from.done_at) || from.done_at < timestamp('2030-01-01T00:00:00Z')"});
    activated(&fixture.change(with(vec![in_time.clone()])));
    let too_soon = json!({"kind": "guard", "name": "too_soon", "on_type": "depends_on",
        "program": "!has(from.done_at) || from.done_at < timestamp('2020-01-01T00:00:00Z')"});
    match fixture.change(with(vec![in_time, too_soon])) {
        Ok(Changed::Rejected { violations, .. }) => {
            let rules: Vec<_> = violations
                .iter()
                .map(|violation| violation.rule.as_ref().map(|rule| rule.as_str()))
                .collect();
            assert_eq!(rules, [Some("too_soon")], "{violations:?}");
        }
        other => panic!("an edge its ends break is refused by the guard's name: {other:?}"),
    }
}
