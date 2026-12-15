//! Write authorization in the writer, in commit order.
//!
//! Guards C9, C7 and the write half of C5 and C6: the writer judges what a
//! batch would change against the caller's grants as they stand at the
//! batch's place in the commit order, so a write ordered after a revocation
//! is refused whether it lands in the same group or a later one; an agent
//! writes only where it and the party it acts for both may, and the record
//! says who acted, as what, and for whom; a write by identifier to an item
//! the caller cannot read is not found, one it can read but not write is
//! `no_grant`; a move needs write where the item leaves and where it goes;
//! sharing never gives more than the giver holds; a boundary stops grants
//! from above it. Judging only before the batch reaches the writer, or on
//! a view other than the one the batch is settled on, turns these red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test a failed unwrap is the failing assertion"
)]

mod common;

use common::mem::everything;

use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;

use common::mem::{Rig, all, attribution, path, wait};
use engram_access::{Boundary, Grant, Holder, Identity, Kind, Party, Scope, Verb};
use engram_contract::{ErrorCode, ItemId};
use engram_data::authorize::{
    Caller, boundary_key, boundary_payload, grant_key, grant_payload, may_write_media,
};
use engram_data::record::{AttributionRecordActorKind, RecordedSettled};
use engram_data::{Address, Answer, list_versions};
use engram_kernel::{BOUNDARY_TYPE, Batch, Envelope, GRANT_TYPE, Target};
use serde_json::json;

fn tenant() -> engram_contract::TenantId {
    common::mem::tenant()
}

fn party(name: &str, groups: &[&str]) -> Party {
    Party {
        name: name.to_owned(),
        groups: groups.iter().map(|group| (*group).to_owned()).collect(),
    }
}

fn prefix(at: &str) -> Scope {
    Scope::Prefix {
        domain: "default".to_owned(),
        prefix: at.to_owned(),
    }
}

/// A grant to a principal.
fn to(name: &str, scope: Scope, verb: Verb) -> Grant {
    Grant {
        holder: Holder::Principal(name.to_owned()),
        scope,
        verb,
    }
}

/// A person the deployment gives `initial`.
fn person(name: &str, groups: &[&str], initial: &[(Scope, Verb)]) -> Caller {
    Caller {
        identity: Identity {
            tenant: tenant(),
            actor: party(name, groups),
            kind: Kind::Human,
            on_behalf_of: None,
        },
        initial: initial
            .iter()
            .map(|(scope, verb)| to(name, scope.clone(), *verb))
            .collect(),
    }
}

fn owner() -> Caller {
    Caller::owner(tenant())
}

fn settled_item(answer: &Answer) -> ItemId {
    let settled = match answer {
        Answer::Applied { receipt, .. } => &receipt.settled,
        Answer::Unchanged { settled, .. } => settled,
        other => panic!("expected the batch to settle an item, got {other:?}"),
    };
    settled
        .iter()
        .find_map(|settled| match settled {
            RecordedSettled::Item { item_id, .. } => Some(item_id.clone()),
            RecordedSettled::Type { .. } => None,
        })
        .unwrap()
}

fn one(envelope: Envelope) -> Batch {
    Batch {
        envelopes: vec![envelope],
    }
}

fn keep(rig: &Rig, type_name: &str, key: String, payload: serde_json::Value) -> Envelope {
    Envelope {
        kind: "node_put".to_owned(),
        target: Target::Key {
            node_type: type_name.to_owned(),
            key,
            item_id: ItemId::try_from(rig.writer.mint_item_id()).unwrap(),
        },
        payload,
        based_on: None,
        attribution: attribution("granter", "tool:access_grant"),
    }
}

fn give(rig: &Rig, by: &Caller, grant: &Grant) -> Answer {
    let envelope = keep(rig, GRANT_TYPE, grant_key(grant), grant_payload(grant));
    wait(rig.writer.govern(None, &one(envelope), by))
}

fn bound(rig: &Rig, by: &Caller, at: &str) -> Answer {
    let boundary = Boundary {
        domain: "default".to_owned(),
        prefix: at.to_owned(),
    };
    let envelope = keep(
        rig,
        BOUNDARY_TYPE,
        boundary_key(&boundary),
        boundary_payload(&boundary),
    );
    wait(rig.writer.govern(None, &one(envelope), by))
}

fn removal(item_id: ItemId) -> Envelope {
    Envelope {
        kind: "item_delete".to_owned(),
        target: Target::Item { item_id },
        payload: json!({"form": "delete"}),
        based_on: None,
        attribution: attribution("granter", "tool:access_grant"),
    }
}

fn take_back(rig: &Rig, by: &Caller, item_id: ItemId) -> Answer {
    wait(rig.writer.govern(None, &one(removal(item_id)), by))
}

fn write(rig: &Rig, by: &Caller, at: &str) -> Answer {
    wait(
        rig.writer
            .settle(None, &one(rig.text(at, "body", None)), by),
    )
}

fn applied(answer: &Answer) -> u64 {
    match answer {
        Answer::Applied { receipt, .. } => receipt.position.0,
        other => panic!("expected applied, got {other:?}"),
    }
}

fn no_grant(answer: &Answer) -> &str {
    match answer {
        Answer::NoGrant { message } => message,
        other => panic!("expected no_grant, got {other:?}"),
    }
}

#[test]
fn a_write_after_the_revocation_in_commit_order_is_refused() {
    let rig = Rig::new();
    let owner = owner();
    let bob = person("bob", &[], &[]);
    let granted = give(&rig, &owner, &to("bob", prefix("notes/"), Verb::Write));
    applied(&granted);
    let grant = settled_item(&granted);
    applied(&write(&rig, &bob, "notes/a.md"));

    // One group: a write queued before the revocation lands, the one
    // queued after it is refused.
    let before = rig.text("notes/b.md", "body", None);
    let after = rig.text("notes/c.md", "body", None);
    let (before, revoke, after) = (one(before), one(removal(grant)), one(after));
    let queued: Vec<Pin<Box<dyn Future<Output = Answer> + '_>>> = vec![
        Box::pin(rig.writer.settle(None, &before, &bob)),
        Box::pin(rig.writer.govern(None, &revoke, &owner)),
        Box::pin(rig.writer.settle(None, &after, &bob)),
    ];
    let answers = wait(all(queued));
    let landed = applied(&answers[0]);
    let revoked = applied(&answers[1]);
    assert!(landed < revoked, "the earlier write is earlier in the log");
    assert!(no_grant(&answers[2]).contains("`bob`"), "{:?}", answers[2]);

    // A later group: refused as well.
    let refused = write(&rig, &bob, "notes/d.md");
    assert!(no_grant(&refused).contains("notes/d.md"));
    // A refusal says where the caller may act instead: here nowhere.
    assert!(
        no_grant(&refused).contains("it may `write` nowhere in `default`"),
        "{refused:?}"
    );
}

#[test]
fn an_agent_writes_only_where_it_and_the_party_it_acts_for_both_may() {
    let rig = Rig::new();
    let owner = owner();
    applied(&give(
        &rig,
        &owner,
        &to("bob", prefix("notes/"), Verb::Write),
    ));
    let agent = Caller {
        identity: Identity {
            tenant: tenant(),
            actor: party("helper", &[]),
            kind: Kind::Agent,
            on_behalf_of: Some(party("bob", &[])),
        },
        initial: vec![to("helper", Scope::Tenant, Verb::Write)],
    };
    applied(&write(&rig, &agent, "notes/x.md"));
    let refused = write(&rig, &agent, "plans/y.md");
    assert!(
        no_grant(&refused).contains("the party the caller acts for, `bob`"),
        "{refused:?}"
    );
    // ... and where the agent may write for bob instead.
    assert!(
        no_grant(&refused).ends_with("; it may `write` under `default:notes/`"),
        "{refused:?}"
    );

    // The other way round: the represented party may, the agent may not.
    let narrow = Caller {
        initial: vec![to("helper", prefix("notes/"), Verb::Write)],
        ..agent
    };
    applied(&give(&rig, &owner, &to("bob", Scope::Tenant, Verb::Write)));
    let refused = write(&rig, &narrow, "plans/y.md");
    assert!(
        no_grant(&refused).contains("the caller `helper`"),
        "{refused:?}"
    );
    assert!(
        no_grant(&refused).ends_with("; it may `write` under `default:notes/`"),
        "{refused:?}"
    );

    // The record and the history say who acted, as what, and for whom.
    let records = rig.log.records();
    let record = records
        .iter()
        .find(|record| {
            record
                .attribution
                .iter()
                .any(|by| by.initiated_by == "agent-a")
                && record.effects.len() == 1
                && record.domain == "default"
        })
        .unwrap();
    let by = &record.attribution[0];
    assert_eq!(by.actor_kind, Some(AttributionRecordActorKind::Agent));
    assert_eq!(by.on_behalf_of.as_deref(), Some("bob"));
    let history = wait(list_versions(
        rig.view().as_ref(),
        everything(),
        &Address::Path(path("notes/x.md")),
        None,
        None,
        None,
    ))
    .unwrap();
    let entry = &serde_json::to_value(&history).unwrap()["entries"][0];
    assert_eq!(entry["actor_kind"], "agent");
    assert_eq!(entry["on_behalf_of"], "bob");
}

#[test]
fn a_write_by_identifier_is_not_found_unless_the_caller_can_read_it() {
    let rig = Rig::new();
    let owner = owner();
    let written = write(&rig, &owner, "notes/a.md");
    let item = settled_item(&written);
    let edit = |by: &Caller| {
        let envelope =
            common::mem::Driver::edit_envelope(&item, 1, json!([{"before": 0, "new_text": "x"}]));
        wait(rig.writer.settle(None, &one(envelope), by))
    };

    let stranger = person("carol", &[], &[]);
    match edit(&stranger) {
        Answer::Rejected { violations } => {
            assert_eq!(violations.len(), 1);
            assert_eq!(violations[0].code, ErrorCode::NotFound);
        }
        other => panic!("expected not_found, got {other:?}"),
    }
    let reader = person("dave", &[], &[(prefix("notes/"), Verb::Read)]);
    assert!(no_grant(&edit(&reader)).contains("`write`"));
}

fn of_kind(name: &str) -> Scope {
    Scope::Type {
        domain: "default".to_owned(),
        name: name.to_owned(),
    }
}

#[test]
fn a_grant_on_a_kind_reaches_items_of_that_kind_by_identifier() {
    let rig = Rig::new();
    let owner = owner();
    let item = settled_item(&write(&rig, &owner, "notes/a.md"));
    let edit = |by: &Caller| {
        let envelope =
            common::mem::Driver::edit_envelope(&item, 1, json!([{"before": 0, "new_text": "x"}]));
        wait(rig.writer.settle(None, &one(envelope), by))
    };
    let texts = person(
        "erin",
        &[],
        &[
            (of_kind("text"), Verb::Read),
            (of_kind("text"), Verb::Write),
        ],
    );
    applied(&edit(&texts));
    // A new text is written under the text type's grant too.
    applied(&write(&rig, &texts, "notes/b.md"));
    let media = person(
        "finn",
        &[],
        &[
            (of_kind("media"), Verb::Read),
            (of_kind("media"), Verb::Write),
        ],
    );
    match edit(&media) {
        Answer::Rejected { violations } => assert_eq!(violations[0].code, ErrorCode::NotFound),
        other => panic!("a media grant does not reach a text: {other:?}"),
    }
    assert!(no_grant(&write(&rig, &media, "notes/c.md")).contains("notes/c.md"));
    // A text found already as asked is still a text: a move onto its own
    // path changes nothing, and the media grant does not make it the
    // caller's.
    let stay = rig.envelope(
        engram_conformance::writes::MutationKind::ItemMove,
        "notes/a.md",
        engram_conformance::writes::Payload::Move {
            to: path("notes/a.md"),
        },
        None,
        "tool:item_move",
    );
    assert!(
        no_grant(&wait(rig.writer.settle(None, &one(stay.clone()), &media))).contains("notes/a.md")
    );
    match wait(rig.writer.settle(None, &one(stay), &texts)) {
        Answer::Unchanged { .. } => {}
        other => panic!("a move onto its own path is unchanged, got {other:?}"),
    }
}

#[test]
fn an_edge_end_named_by_identifier_must_be_readable() {
    let rig = common::graph::seeded();
    let note = common::graph::text_id(&rig, "notes/a.md", "Ada owns billing.");
    let persons = common::graph::accepted(
        &rig,
        vec![
            common::graph::node("person", "ada", common::graph::display("ada"), "n-ada"),
            common::graph::node("person", "bob", common::graph::display("bob"), "n-bob"),
        ],
    );
    let (ada, bob) = (persons[0].0.clone(), persons[1].0.clone());
    let dee = person(
        "dee",
        &[],
        &[
            (of_kind("knows"), Verb::Write),
            (of_kind("person"), Verb::Read),
        ],
    );
    let link = |to: ItemId, minted: &str| {
        let envelope = common::graph::edge(
            "knows",
            engram_kernel::Ref::Item(ada.clone()),
            engram_kernel::Ref::Item(to),
            minted,
        );
        wait(rig.writer.settle(None, &one(envelope), &dee))
    };
    applied(&link(bob, "e-ada-bob"));
    match link(note, "e-ada-note") {
        Answer::Rejected { violations } => assert_eq!(violations[0].code, ErrorCode::NotFound),
        other => panic!("an end dee cannot read is not there: {other:?}"),
    }
}

#[test]
fn only_a_caller_who_may_write_some_media_may_upload_bytes() {
    let rig = Rig::new();
    let view = rig.view();
    let may = |caller: &Caller| wait(may_write_media(view.as_ref(), caller)).unwrap();
    assert!(may(&person(
        "gus",
        &[],
        &[(prefix("pictures/"), Verb::Write)]
    )));
    assert!(may(&person("gil", &[], &[(of_kind("media"), Verb::Write)])));
    assert!(!may(&person("hal", &[], &[(of_kind("text"), Verb::Write)])));
    assert!(!may(&person("ida", &[], &[(Scope::Tenant, Verb::Read)])));
}

#[test]
fn a_move_needs_write_where_the_item_leaves_and_where_it_goes() {
    let rig = Rig::new();
    let owner = owner();
    applied(&write(&rig, &owner, "notes/a.md"));
    applied(&write(&rig, &owner, "plans/b.md"));
    let bob = person("bob", &[], &[(prefix("notes/"), Verb::Write)]);
    let moving = |from: &str, to_path: &str| {
        let envelope = rig.envelope(
            engram_conformance::writes::MutationKind::ItemMove,
            from,
            engram_conformance::writes::Payload::Move { to: path(to_path) },
            None,
            "tool:item_move",
        );
        wait(rig.writer.settle(None, &one(envelope), &bob))
    };
    assert!(no_grant(&moving("notes/a.md", "plans/a.md")).contains("plans/a.md"));
    assert!(no_grant(&moving("plans/b.md", "notes/b.md")).contains("plans/b.md"));
    applied(&moving("notes/a.md", "notes/c.md"));
}

#[test]
fn sharing_gives_no_more_than_the_giver_holds() {
    let rig = Rig::new();
    let bob = person(
        "bob",
        &[],
        &[
            (prefix("notes/"), Verb::Share),
            (prefix("notes/"), Verb::Read),
        ],
    );
    let refused = give(&rig, &bob, &to("carol", prefix("notes/"), Verb::Write));
    assert!(no_grant(&refused).contains("`write`"), "{refused:?}");
    let refused = give(&rig, &bob, &to("carol", prefix("plans/"), Verb::Read));
    assert!(no_grant(&refused).contains("`share`"), "{refused:?}");

    let read = to("carol", prefix("notes/x/"), Verb::Read);
    let granted = give(&rig, &bob, &read);
    applied(&granted);
    match give(&rig, &bob, &read) {
        Answer::Unchanged { .. } => {}
        other => panic!("giving a grant that stands is unchanged, got {other:?}"),
    }
    let carol = person("carol", &[], &[]);
    assert!(no_grant(&take_back(&rig, &carol, settled_item(&granted))).contains("`carol`"));
    // Someone who reads nothing there is refused all the same, not told the
    // grant is not there.
    let dave = person("dave", &[], &[]);
    assert!(no_grant(&take_back(&rig, &dave, settled_item(&granted))).contains("`dave`"));
    applied(&take_back(&rig, &bob, settled_item(&granted)));
}

#[test]
fn a_boundary_stops_the_grants_given_above_it() {
    let rig = Rig::new();
    let owner = owner();
    let carol = person("carol", &[], &[(Scope::Tenant, Verb::Write)]);
    let set = bound(&rig, &owner, "secret/");
    applied(&set);
    let refused = write(&rig, &carol, "secret/x.md");
    assert!(no_grant(&refused).contains("secret/x.md"));
    // Her grant reaches every path; the boundary is why she may not, so the
    // refusal does not offer anywhere else.
    assert!(
        !no_grant(&refused).contains("it may `write`"),
        "{refused:?}"
    );
    applied(&write(&rig, &carol, "open/x.md"));
    applied(&take_back(&rig, &owner, settled_item(&set)));
    applied(&write(&rig, &carol, "secret/x.md"));
}

#[test]
fn a_grant_to_a_group_reaches_its_members() {
    let rig = Rig::new();
    let owner = owner();
    let to_team = Grant {
        holder: Holder::Group("team".to_owned()),
        scope: prefix("notes/"),
        verb: Verb::Write,
    };
    applied(&give(&rig, &owner, &to_team));
    applied(&write(&rig, &person("dave", &["team"], &[]), "notes/a.md"));
    let outsider = person("erin", &["others"], &[]);
    assert!(no_grant(&write(&rig, &outsider, "notes/b.md")).contains("`erin`"));
    assert_eq!(
        BTreeSet::from(["team".to_owned()]),
        party("dave", &["team"]).groups
    );
}

#[test]
fn every_grant_and_every_boundary_is_kept_apart() {
    let rig = Rig::new();
    let owner = owner();
    let notes = to("bob", prefix("notes/"), Verb::Write);
    let plans = to("bob", prefix("plans/"), Verb::Write);
    let first = give(&rig, &owner, &notes);
    applied(&first);
    applied(&give(&rig, &owner, &plans));
    let bob = person("bob", &[], &[]);
    applied(&write(&rig, &bob, "notes/a.md"));
    applied(&write(&rig, &bob, "plans/b.md"));
    applied(&take_back(&rig, &owner, settled_item(&first)));
    assert!(no_grant(&write(&rig, &bob, "notes/c.md")).contains("notes/c.md"));
    applied(&write(&rig, &bob, "plans/d.md"));

    let carol = person("carol", &[], &[(Scope::Tenant, Verb::Write)]);
    applied(&bound(&rig, &owner, "secret/"));
    applied(&bound(&rig, &owner, "private/"));
    assert!(no_grant(&write(&rig, &carol, "secret/x.md")).contains("secret/x.md"));
    assert!(no_grant(&write(&rig, &carol, "private/x.md")).contains("private/x.md"));
}

#[test]
fn a_kept_grant_on_a_domain_or_a_type_reaches_what_it_names() {
    let rig = Rig::new();
    let owner = owner();
    let declare = Envelope {
        kind: "type_declare".to_owned(),
        target: Target::Type {
            name: "task".to_owned(),
        },
        payload: json!({"form": "type", "kind": "node", "fields": []}),
        based_on: None,
        attribution: attribution("owner", "tool:type_define"),
    };
    assert!(matches!(
        wait(rig.writer.settle(None, &one(declare), &owner)),
        Answer::Applied { .. }
    ));
    let task = |key: &str| Envelope {
        kind: "node_put".to_owned(),
        target: Target::Key {
            node_type: "task".to_owned(),
            key: key.to_owned(),
            item_id: ItemId::try_from(rig.writer.mint_item_id()).unwrap(),
        },
        payload: json!({"form": "node", "fields": []}),
        based_on: None,
        attribution: attribution("bob", "tool:graph_write"),
    };
    let bob = person("bob", &[], &[]);
    assert!(no_grant(&wait(rig.writer.settle(None, &one(task("t1")), &bob))).contains("task"));
    let on_tasks = Scope::Type {
        domain: "default".to_owned(),
        name: "task".to_owned(),
    };
    applied(&give(&rig, &owner, &to("bob", on_tasks, Verb::Write)));
    applied(&wait(rig.writer.settle(None, &one(task("t1")), &bob)));
    assert!(no_grant(&write(&rig, &bob, "notes/a.md")).contains("notes/a.md"));

    let on_domain = Scope::Domain("default".to_owned());
    applied(&give(&rig, &owner, &to("bob", on_domain, Verb::Write)));
    applied(&write(&rig, &bob, "notes/a.md"));
}

#[test]
fn a_refused_batch_says_no_more_than_the_caller_may_read() {
    let rig = Rig::new();
    let owner = owner();
    let text = settled_item(&write(&rig, &owner, "plans/a.md"));
    let stranger = person("carol", &[], &[]);

    // By identifier: the kernel would say what kind of item it is; the
    // stranger hears only that nothing is there.
    let deleting = Envelope {
        kind: "item_delete".to_owned(),
        target: Target::Item { item_id: text },
        payload: json!({"form": "delete"}),
        based_on: None,
        attribution: attribution("carol", "tool:item_delete"),
    };
    match wait(rig.writer.settle(None, &one(deleting), &stranger)) {
        Answer::Rejected { violations } => assert_eq!(violations[0].code, ErrorCode::NotFound),
        other => panic!("expected not_found, got {other:?}"),
    }

    // By path, against a version that is not the current one: the kernel
    // would say which version is; the stranger is refused first.
    let stale = rig.text("plans/a.md", "again", Some(7));
    assert!(
        no_grant(&wait(rig.writer.settle(None, &one(stale), &stranger))).contains("plans/a.md")
    );

    // A grant's node is no general write's, not even the owner's.
    let grant = settled_item(&give(
        &rig,
        &owner,
        &to("bob", prefix("notes/"), Verb::Read),
    ));
    let erasing = Envelope {
        kind: "item_delete".to_owned(),
        target: Target::Item { item_id: grant },
        payload: json!({"form": "delete"}),
        based_on: None,
        attribution: attribution("owner", "tool:item_delete"),
    };
    match wait(rig.writer.settle(None, &one(erasing), &owner)) {
        Answer::Rejected { violations } => assert_eq!(violations[0].code, ErrorCode::NotFound),
        other => panic!("expected not_found, got {other:?}"),
    }
}

#[test]
fn whether_bytes_are_stored_is_not_said_before_the_target_is_judged() {
    let rig = Rig::new();
    let stranger = person("carol", &[], &[]);
    let registering = rig.envelope(
        engram_conformance::writes::MutationKind::MediaPut,
        "plans/scan.png",
        engram_conformance::writes::Payload::Media {
            media_type: "image/png".to_owned(),
            size: 3,
            digest: engram_contract::Digest::try_from(format!("sha256:{}", "0".repeat(64)))
                .unwrap(),
            title: None,
        },
        None,
        "tool:media_write",
    );
    let answer = wait(rig.writer.settle(None, &one(registering), &stranger));
    assert!(no_grant(&answer).contains("plans/scan.png"));
}
