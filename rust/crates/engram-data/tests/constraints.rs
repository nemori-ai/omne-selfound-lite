//! Shapes on the real commit path.
//!
//! Guards C15 at the data plane: the writer answers the kernel's
//! adjacency needs from what stands, so an edge that closes a cycle
//! through standing edges, or through edges earlier in its own batch, is
//! refused; activating a shape that the standing edges break is refused
//! with the violation, and goes through once they are put right; an upper
//! bound declared as a warning lets the write through and tells it once
//! on the receipt, which the record keeps. Answering adjacency with
//! nothing, or activating without looking at the standing edges, turns
//! these red.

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
use engram_data::record::RecordedSettled;
use engram_kernel::{Batch, Envelope, Ref, Target};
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

    fn change(&self, constraints: Vec<Value>) -> Result<Changed, Refused> {
        let draft = Draft {
            types: vec![
                json!({"kind": "node", "name": "task", "fields": []}),
                json!({"kind": "edge", "name": "depends_on", "from": ["task"], "to": ["task"], "fields": []}),
            ],
            constraints,
            policy: Map::new(),
        };
        let governing = Governing {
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
        };
        // A shape tightens, so it is proposed and then activated.
        let proposed = wait(governing.propose(None, draft, LIFETIME_SECONDS, Apply::OnActivation))?;
        let Changed::Proposed { changeset, .. } = proposed else {
            return Ok(proposed);
        };
        wait(governing.activate(&changeset))
    }

    fn minted(&self) -> ItemId {
        ItemId::try_from(self.rig.writer.mint_item_id()).unwrap()
    }

    fn write(&self, envelopes: Vec<Envelope>) -> Answer {
        wait(
            self.rig
                .writer
                .settle_in(DOMAIN, None, &Batch { envelopes }, &self.owner),
        )
    }

    fn task(&self, key: &str) -> Envelope {
        envelope(
            "node_put",
            Target::Key {
                node_type: "task".to_owned(),
                key: key.to_owned(),
                item_id: self.minted(),
            },
            json!({"form": "node", "fields": []}),
        )
    }

    fn depends(&self, from: &str, to: &str) -> Envelope {
        let key = |key: &str| Ref::Key {
            node_type: "task".to_owned(),
            key: key.to_owned(),
        };
        envelope(
            "edge_put",
            Target::Ends {
                edge_type: "depends_on".to_owned(),
                from: key(from),
                to: key(to),
                item_id: self.minted(),
            },
            json!({"form": "edge", "fields": []}),
        )
    }
}

fn envelope(kind: &str, target: Target, payload: Value) -> Envelope {
    Envelope {
        kind: kind.to_owned(),
        target,
        payload,
        based_on: None,
        attribution: attribution("owner", "tool:graph_write"),
    }
}

fn shape(name: &str, properties: &Value) -> Value {
    let mut declared = json!({"kind": "shape", "name": name, "edge_type": "depends_on"});
    for (property, value) in properties.as_object().unwrap() {
        declared[property] = value.clone();
    }
    declared
}

fn activated(changed: &Result<Changed, Refused>) {
    assert!(
        matches!(changed, Ok(Changed::Activated { .. })),
        "{changed:?}"
    );
}

/// The item the first envelope of an applied batch settled on.
fn applied(answer: &Answer) -> ItemId {
    match answer {
        Answer::Applied { receipt, .. } => match &receipt.settled[0] {
            RecordedSettled::Item { item_id, .. } => item_id.clone(),
            other @ RecordedSettled::Type { .. } => panic!("not an item: {other:?}"),
        },
        other => panic!("expected applied: {other:?}"),
    }
}

fn refused_under(answer: &Answer) -> Vec<String> {
    match answer {
        Answer::Rejected { violations } => violations
            .iter()
            .map(|violation| {
                violation.rule.as_ref().map_or_else(
                    || format!("{:?}", violation.code),
                    |rule| rule.as_str().to_owned(),
                )
            })
            .collect(),
        other => panic!("expected a refusal: {other:?}"),
    }
}

#[test]
fn an_edge_that_closes_a_cycle_is_refused_through_standing_edges_and_the_batch() {
    let fixture = Fixture::new();
    activated(&fixture.change(vec![shape("no_loops", &json!({"acyclic": true}))]));
    applied(&fixture.write(vec![
        fixture.task("a"),
        fixture.task("b"),
        fixture.task("c"),
        fixture.task("x"),
        fixture.task("y"),
    ]));
    applied(&fixture.write(vec![fixture.depends("a", "b"), fixture.depends("b", "c")]));
    let records = fixture.rig.log.len();
    assert_eq!(
        refused_under(&fixture.write(vec![fixture.depends("c", "a")])),
        ["topology.acyclic"]
    );
    assert_eq!(
        refused_under(&fixture.write(vec![fixture.depends("x", "y"), fixture.depends("y", "x")])),
        ["topology.acyclic"]
    );
    assert_eq!(fixture.rig.log.len(), records, "nothing refused is written");
    applied(&fixture.write(vec![fixture.depends("a", "c")]));
}

#[test]
fn activating_a_shape_checks_the_edges_that_stand() {
    let fixture = Fixture::new();
    activated(&fixture.change(Vec::new()));
    applied(&fixture.write(vec![
        fixture.task("a"),
        fixture.task("b"),
        fixture.task("c"),
    ]));
    applied(&fixture.write(vec![fixture.depends("a", "b")]));
    let second = applied(&fixture.write(vec![fixture.depends("a", "c")]));
    match fixture.change(vec![shape("one_parent", &json!({"functional": true}))]) {
        Ok(Changed::Rejected { violations, .. }) => {
            assert_eq!(violations.len(), 1, "{violations:?}");
            assert_eq!(violations[0].code, ErrorCode::ConstraintViolated);
            assert_eq!(
                violations[0].rule.as_ref().map(|rule| rule.as_str()),
                Some("topology.functional")
            );
        }
        other => panic!("a shape what stands breaks is not activated: {other:?}"),
    }
    applied(&fixture.write(vec![envelope(
        "item_delete",
        Target::Item { item_id: second },
        json!({"form": "delete"}),
    )]));
    activated(&fixture.change(vec![shape("one_parent", &json!({"functional": true}))]));
    assert_eq!(
        refused_under(&fixture.write(vec![fixture.depends("a", "c")])),
        ["topology.functional"]
    );
}

#[test]
fn an_upper_bound_as_a_warning_is_told_once_on_the_receipt_and_kept() {
    let fixture = Fixture::new();
    activated(&fixture.change(vec![shape(
        "busy",
        &json!({"in": {"max": 1}, "severity": "warning"}),
    )]));
    applied(&fixture.write(vec![
        fixture.task("hub"),
        fixture.task("a"),
        fixture.task("b"),
        fixture.task("c"),
    ]));
    match fixture.write(vec![
        fixture.depends("a", "hub"),
        fixture.depends("b", "hub"),
        fixture.depends("c", "hub"),
    ]) {
        Answer::Applied { receipt, .. } => {
            assert_eq!(receipt.warnings.len(), 1, "{:?}", receipt.warnings);
            let told = &receipt.warnings[0].message;
            assert!(
                told.contains("topology.in_degree") && told.contains('2'),
                "{told}"
            );
            let record = fixture.rig.log.records().pop().unwrap();
            assert_eq!(record.receipt.warnings.len(), 1);
        }
        other => panic!("a warning does not refuse: {other:?}"),
    }
}
