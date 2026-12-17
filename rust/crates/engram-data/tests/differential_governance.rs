//! The same history of governance on every composition answers every read
//! the same.
//!
//! Guards C24 at the data plane: grants given and taken back, a domain
//! created, changesets activated with guards, shapes and a policy, and
//! writes the covenant judges (applied, refused and warned), committed on
//! the in-memory reference, the file directory, SQLite, and a file log
//! beside SQLite's current state, answer each
//! write the same, leave the same definition and the same reads behind,
//! and the same log byte for byte. A backend that answers one read
//! differently turns it red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

mod common;

use common::compositions::{Composition, log_of, said};
use common::mem::{attribution, tenant, wait};
use engram_access::{Grant, Holder, Identity, Kind, Party, Scope, Verb};
use engram_data::authorize::{Caller, all_kept_grants, grant_key, grant_payload, in_force};
use engram_data::graph::list_types;
use engram_data::model::{self, Apply, Changed, Draft, Governing, LIFETIME_SECONDS};
use engram_data::scope::ReadScope;
use engram_data::{Answer, Source};
use engram_kernel::{Batch, DOMAIN_TYPE, Envelope, GRANT_TYPE, Ref, Target};
use serde_json::{Map, Value, json};

const NOW: u64 = 1_000_000;

static TENANT: std::sync::LazyLock<engram_contract::TenantId> = std::sync::LazyLock::new(tenant);

fn owner() -> Caller {
    Caller::owner(tenant())
}

fn one(envelope: Envelope) -> Batch {
    Batch {
        envelopes: vec![envelope],
    }
}

fn minted(composition: &Composition) -> engram_contract::ItemId {
    engram_contract::ItemId::try_from(composition.driver.writer.mint_item_id()).unwrap()
}

fn node(composition: &Composition, node_type: &str, key: &str, fields: &Value) -> Envelope {
    Envelope {
        kind: "node_put".to_owned(),
        target: Target::Key {
            node_type: node_type.to_owned(),
            key: key.to_owned(),
            item_id: minted(composition),
        },
        payload: json!({"form": "node", "fields": fields}),
        based_on: None,
        attribution: attribution("owner", "tool:graph_write"),
    }
}

fn edge(composition: &Composition, from: &str, to: &str) -> Envelope {
    let key = |key: &str| Ref::Key {
        node_type: "task".to_owned(),
        key: key.to_owned(),
    };
    Envelope {
        kind: "edge_put".to_owned(),
        target: Target::Ends {
            edge_type: "depends_on".to_owned(),
            from: key(from),
            to: key(to),
            item_id: minted(composition),
        },
        payload: json!({"form": "edge", "fields": []}),
        based_on: None,
        attribution: attribution("owner", "tool:graph_write"),
    }
}

fn titled(title: &str) -> Value {
    json!([{"name": "title", "type": "text", "value": title}])
}

fn governing<'a>(
    composition: &'a Composition,
    caller: &'a Caller,
    domain: &'a str,
) -> Governing<'a> {
    Governing {
        tenant: &TENANT,
        writer: &composition.driver.writer,
        states: composition.states.as_ref(),
        log: composition.log.as_ref(),
        keyring: composition.keyring.as_ref(),
        domain,
        caller,
        attribution: attribution("owner", "tool:model_change"),
        now: NOW,
        facts: engram_kernel::policy::Facts::default(),
    }
}

/// What a change of the definition came to, in a form that compares.
fn changed(answer: Result<Changed, model::Refused>) -> Value {
    match answer {
        Ok(Changed::Proposed {
            changeset,
            classification,
            ..
        }) => json!({
            "proposed": changeset,
            "class": classification.map(|classification| classification.class.as_str()),
        }),
        Ok(Changed::Activated {
            changeset,
            schema_version,
            covenant_version,
            position,
        }) => json!({
            "activated": changeset, "schema": schema_version, "covenant": covenant_version,
            "at": position.0,
        }),
        Ok(Changed::Abandoned {
            changeset,
            position,
        }) => {
            json!({"abandoned": changeset, "at": position.0})
        }
        Ok(Changed::Rejected {
            changeset,
            violations,
            ..
        }) => json!({
            "rejected": changeset,
            "violations": violations.iter().map(|v| v.code.to_string()).collect::<Vec<_>>(),
        }),
        Err(refused) => json!({"refused": refused.code.to_string(), "why": refused.message}),
    }
}

fn answered(answer: &Answer) -> Value {
    match answer {
        Answer::Applied { receipt, .. } => json!({
            "applied": receipt.position.0,
            "warnings": receipt.warnings.iter().map(|w| w.message.clone()).collect::<Vec<_>>(),
        }),
        Answer::Rejected { violations } => json!({
            "rejected": violations
                .iter()
                .map(|v| (v.code.to_string(), v.rule.as_ref().map(|rule| rule.as_str().to_owned())))
                .collect::<Vec<_>>(),
        }),
        other => json!({"other": format!("{other:?}")}),
    }
}

/// Propose a draft in `domain` and activate it, answering both steps.
fn activate(composition: &Composition, domain: &str, draft: Draft) -> Value {
    let caller = owner();
    let governing = governing(composition, &caller, domain);
    let proposed = wait(governing.propose(None, draft, LIFETIME_SECONDS, Apply::OnActivation));
    let id = match &proposed {
        Ok(Changed::Proposed { changeset, .. }) => Some(changeset.clone()),
        _ => None,
    };
    let first = changed(proposed);
    let second = id.map(|id| changed(wait(governing.activate(&id))));
    json!([first, second])
}

fn draft(types: Vec<Value>, constraints: Vec<Value>, policy: Value) -> Draft {
    Draft {
        types,
        constraints,
        policy: match policy {
            Value::Object(policy) => policy,
            _ => Map::new(),
        },
    }
}

fn task_types() -> Vec<Value> {
    vec![
        json!({"kind": "node", "name": "task", "fields": [{"name": "title", "value": "text"}]}),
        json!({"kind": "edge", "name": "depends_on", "from": ["task"], "to": ["task"], "fields": []}),
    ]
}

/// One step of the history, on one composition: what it answered.
fn step(composition: &Composition, at: usize) -> Value {
    let caller = owner();
    let settle = |domain: &str, envelopes: Vec<Envelope>| {
        answered(&wait(composition.driver.writer.settle_in(
            domain,
            None,
            &Batch { envelopes },
            &caller,
        )))
    };
    match at {
        0 => answered(&wait(composition.driver.writer.govern(
            None,
            &one(node(composition, DOMAIN_TYPE, "research", &json!([]))),
            &caller,
        ))),
        1 => grant_reader(composition, &caller, "notes/"),
        14 => grant_reader(composition, &caller, "drafts/"),
        15 => revoke_reader(composition, &caller, "drafts/"),
        2 => activate(
            composition,
            "default",
            draft(
                task_types(),
                vec![
                    json!({"kind": "guard", "name": "titled", "on_type": "task", "program": "has(self.title)"}),
                    json!({"kind": "shape", "name": "no_loops", "edge_type": "depends_on", "acyclic": true}),
                    json!({"kind": "shape", "name": "busy", "edge_type": "depends_on", "in": {"max": 1}, "severity": "warning"}),
                ],
                json!({"rules": [{"layer": "prefix", "target": "law/", "history": "immutable"}]}),
            ),
        ),
        3 => settle(
            "default",
            vec![
                node(composition, "task", "a", &titled("a")),
                node(composition, "task", "b", &titled("b")),
                node(composition, "task", "c", &titled("c")),
            ],
        ),
        4 => settle(
            "default",
            vec![node(composition, "task", "untitled", &json!([]))],
        ),
        5 => settle(
            "default",
            vec![edge(composition, "a", "b"), edge(composition, "b", "c")],
        ),
        6 => settle("default", vec![edge(composition, "c", "a")]),
        7 => settle("default", vec![edge(composition, "a", "c")]),
        8 => settle(
            "default",
            vec![composition.driver.text("law/a.md", "Article.", None)],
        ),
        9 => settle(
            "default",
            vec![composition.driver.text("law/a.md", "Rewritten.", None)],
        ),
        10 => activate(
            composition,
            "research",
            draft(task_types(), Vec::new(), json!({})),
        ),
        11 => settle("research", vec![node(composition, "task", "a", &json!([]))]),
        12 => tighten(composition, &caller),
        13 | 16 => reader_grants(composition),
        _ => json!(null),
    }
}

fn reading(prefix: &str) -> Grant {
    Grant {
        holder: Holder::Principal("reader".to_owned()),
        scope: Scope::Prefix {
            domain: "default".to_owned(),
            prefix: prefix.to_owned(),
        },
        verb: Verb::Read,
    }
}

/// Give `reader` the reading of `prefix` in the default domain.
fn grant_reader(composition: &Composition, caller: &Caller, prefix: &str) -> Value {
    let grant = reading(prefix);
    let envelope = Envelope {
        kind: "node_put".to_owned(),
        target: Target::Key {
            node_type: GRANT_TYPE.to_owned(),
            key: grant_key(&grant),
            item_id: minted(composition),
        },
        payload: grant_payload(&grant),
        based_on: None,
        attribution: attribution("owner", "tool:access_grant"),
    };
    answered(&wait(composition.driver.writer.govern(
        None,
        &one(envelope),
        caller,
    )))
}

/// Propose that the warning on arrivals becomes an error, run it dry over
/// what stands, which breaks it once, and try to activate it.
fn tighten(composition: &Composition, caller: &Caller) -> Value {
    let governing = governing(composition, caller, "default");
    let proposed = wait(governing.propose(
        None,
        draft(
            task_types(),
            vec![
                json!({"kind": "guard", "name": "titled", "on_type": "task", "program": "has(self.title)"}),
                json!({"kind": "shape", "name": "no_loops", "edge_type": "depends_on", "acyclic": true}),
                json!({"kind": "shape", "name": "busy", "edge_type": "depends_on", "in": {"max": 1}}),
            ],
            json!({"rules": [{"layer": "prefix", "target": "law/", "history": "immutable"}]}),
        ),
        LIFETIME_SECONDS,
        Apply::OnActivation,
    ));
    let id = match &proposed {
        Ok(Changed::Proposed { changeset, .. }) => changeset.clone(),
        other => return json!({"unexpected": format!("{other:?}")}),
    };
    let ran = wait(governing.dry_run(&id))
        .map(|ran| json!({"checked": ran.found.checked, "refused": ran.found.violations.len()}));
    json!([
        changed(proposed),
        format!("{ran:?}"),
        changed(wait(governing.activate(&id)))
    ])
}

/// Take back `reader`'s reading of `prefix`: the node that keeps the grant
/// is deleted, as `access_grant` does.
fn revoke_reader(composition: &Composition, caller: &Caller, prefix: &str) -> Value {
    let wanted = reading(prefix);
    // The view is let go before the writer is waited on: the writer cannot
    // apply a group while a view of the tenant's state is held.
    let kept = {
        let view = wait(composition.states.view(&tenant())).unwrap();
        wait(all_kept_grants(view.as_ref())).unwrap()
    };
    let Some((item_id, _)) = kept.into_iter().find(|(_, grant)| *grant == wanted) else {
        return json!({"unexpected": "no grant to take back"});
    };
    let envelope = Envelope {
        kind: "item_delete".to_owned(),
        target: Target::Item { item_id },
        payload: json!({"form": "delete"}),
        based_on: None,
        attribution: attribution("owner", "tool:access_grant"),
    };
    answered(&wait(composition.driver.writer.govern(
        None,
        &one(envelope),
        caller,
    )))
}

/// The grants in force for `reader`, read back from what the log keeps.
fn reader_grants(composition: &Composition) -> Value {
    let reader = Caller {
        identity: Identity {
            tenant: tenant(),
            actor: Party {
                name: "reader".to_owned(),
                groups: std::collections::BTreeSet::new(),
            },
            kind: Kind::Human,
            on_behalf_of: None,
        },
        initial: Vec::new(),
    };
    let view = wait(composition.states.view(&tenant())).unwrap();
    json!(format!(
        "{:?}",
        wait(in_force(view.as_ref(), &reader)).unwrap()
    ))
}

/// Whether the reference answered a step as the history means it to, so
/// that the compositions agree on something other than a refusal.
fn intended(at: usize, answer: &Value) -> bool {
    let rejected = |rule: Value| answer["rejected"][0] == json!([answer["rejected"][0][0], rule]);
    match at {
        2 | 10 => answer[1]["activated"].is_string(),
        4 => rejected(json!("titled")),
        6 => rejected(json!("topology.acyclic")),
        7 => answer["warnings"]
            .as_array()
            .is_some_and(|warnings| warnings.len() == 1),
        9 => answer["rejected"][0][0] == "immutable_value",
        // Only `busy` moved, from a warning to an error: the trial judges
        // the three `depends_on` edges and not the tasks, whose guard held.
        12 => {
            answer[0]["class"] == "tightening"
                && answer[1] == "Ok(Object {\"checked\": Number(3), \"refused\": Number(1)})"
                && answer[2]["rejected"].is_string()
        }
        13 | 16 => answer
            .as_str()
            .is_some_and(|grants| grants.contains("notes/") && !grants.contains("drafts/")),
        _ => answer["applied"].is_u64(),
    }
}

/// What the compositions read once the history is in: the definition of
/// each domain and the types each serves.
fn reads(composition: &Composition) -> Vec<(String, Value)> {
    let tenant = tenant();
    let view = wait(composition.states.view(&tenant)).unwrap();
    let mut found = Vec::new();
    for domain in ["default", "research"] {
        let scope = everything_in(domain);
        let source = Source {
            tenant: &tenant,
            view: view.as_ref(),
            log: composition.log.as_ref(),
            keyring: composition.keyring.as_ref(),
            scope: &scope,
        };
        found.push((
            format!("types of {domain}"),
            said(wait(list_types(source.view, source.scope, None))),
        ));
        let covenant = wait(model::covenant(view.as_ref(), domain)).unwrap();
        found.push((
            format!("covenant of {domain}"),
            json!(covenant.map(|kept| (kept.version, kept.constraints, kept.policy))),
        ));
    }
    found
}

fn everything_in(domain: &str) -> ReadScope {
    ReadScope::initial(&owner(), domain)
}

#[test]
fn a_history_of_governance_answers_the_same_on_every_composition() {
    let compositions = [
        Composition::reference(),
        Composition::file(),
        Composition::sqlite(),
        Composition::mixed(),
    ];
    for at in 0..17 {
        let answers: Vec<Value> = compositions
            .iter()
            .map(|composition| step(composition, at))
            .collect();
        assert!(
            intended(at, &answers[0]),
            "step {at} on the reference: {}",
            answers[0]
        );
        for (composition, answer) in compositions.iter().zip(&answers).skip(1) {
            assert_eq!(
                answer, &answers[0],
                "step {at} on {} against {}",
                composition.name, compositions[0].name
            );
        }
    }
    let reference = reads(&compositions[0]);
    for composition in &compositions[1..] {
        assert_eq!(reads(composition), reference, "{}", composition.name);
        assert_eq!(
            log_of(composition),
            log_of(&compositions[0]),
            "the log of {}",
            composition.name
        );
    }
}
