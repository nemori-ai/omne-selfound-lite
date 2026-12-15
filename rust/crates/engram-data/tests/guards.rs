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
            domain: DOMAIN,
            caller: &self.owner,
            attribution: attribution("owner", "tool:model_change"),
            now: 1_000,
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
