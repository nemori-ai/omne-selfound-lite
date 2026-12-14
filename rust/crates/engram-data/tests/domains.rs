//! A tenant's domains on the real commit path.
//!
//! Guards C13 at the data plane: the writer refuses a batch in a domain the
//! tenant does not have; once the domain is created, the same path in two
//! domains is two items, each kept in its own domain; a read in one domain
//! does not see the other's item by identifier; each domain's feed tells
//! its own changes, each naming its domain; and an entry current state kept
//! before domains were kept reads as in the domain it was in. Folding every
//! record into the default domain's keys, or reading an item without asking
//! which domain it is in, turns these red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test a failed unwrap is the failing assertion"
)]

mod common;

use common::mem::{Rig, attribution, path, tenant, wait};
use engram_access::{Grant, Holder, Scope, Verb};
use engram_contract::{ChangedKind, ChangesResult, ErrorCode, ItemId};
use engram_data::authorize::{Caller, grant_key, grant_payload};
use engram_data::changes::{Asked, changes};
use engram_data::locate::{Address, Located, locate};
use engram_data::scope::ReadScope;
use engram_data::{Answer, Source, keys, state, structure};
use engram_kernel::{Batch, DOMAIN_TYPE, Envelope, GRANT_TYPE, Target};
use serde_json::json;

fn owner() -> Caller {
    Caller::owner(tenant())
}

fn one(envelope: Envelope) -> Batch {
    Batch {
        envelopes: vec![envelope],
    }
}

fn create(rig: &Rig, name: &str) -> Answer {
    let envelope = Envelope {
        kind: "node_put".to_owned(),
        target: Target::Key {
            node_type: DOMAIN_TYPE.to_owned(),
            key: name.to_owned(),
            item_id: ItemId::try_from(rig.writer.mint_item_id()).unwrap(),
        },
        payload: json!({"form": "node", "fields": []}),
        based_on: None,
        attribution: attribution("owner", "tool:domain_create"),
    };
    wait(rig.writer.govern(None, &one(envelope), &owner()))
}

fn write_in(rig: &Rig, domain: &str, at: &str, body: &str) -> Answer {
    let envelope = rig.text(at, body, None);
    wait(rig.writer.settle_in(domain, None, &one(envelope), &owner()))
}

fn applied(answer: &Answer) {
    assert!(matches!(answer, Answer::Applied { .. }), "{answer:?}");
}

#[test]
fn the_same_path_in_two_domains_is_two_items() {
    let rig = Rig::new();
    match write_in(&rig, "research", "notes/a.md", "too early") {
        Answer::NotServable { code, .. } => assert_eq!(code, ErrorCode::DomainNotFound),
        other => panic!("a domain the tenant does not have is refused: {other:?}"),
    }
    applied(&create(&rig, "research"));
    applied(&write_in(&rig, "default", "notes/a.md", "tide in default"));
    applied(&write_in(
        &rig,
        "research",
        "notes/a.md",
        "tide in research",
    ));

    let view = rig.view();
    let view = view.as_ref();
    let at = |domain: &str| {
        wait(state::at_path(view, domain, &path("notes/a.md")))
            .unwrap()
            .unwrap()
            .item_id
    };
    let (here, there) = (at("default"), at("research"));
    assert_ne!(here, there);
    for (item_id, domain) in [(&here, "default"), (&there, "research")] {
        assert_eq!(
            wait(state::item(view, item_id)).unwrap().unwrap().domain,
            domain
        );
        assert_eq!(
            wait(state::body(view, item_id)).unwrap().unwrap(),
            format!("tide in {domain}")
        );
    }

    // By identifier, an item of another domain is not there.
    let by_id = |item_id: &ItemId| Address::Item {
        item_id: item_id.clone(),
        version: None,
    };
    assert!(matches!(
        wait(locate(view, "default", &by_id(&there))).unwrap(),
        Located::Absent
    ));
    assert!(matches!(
        wait(locate(view, "research", &by_id(&there))).unwrap(),
        Located::Live { .. }
    ));
    let in_default = ReadScope::initial(&owner(), "default");
    assert!(!wait(in_default.sees(view, &there)).unwrap());
    assert!(wait(in_default.sees(view, &here)).unwrap());

    // Each domain's feed: its own texts, each naming the domain.
    for (domain, item_id) in [("default", &here), ("research", &there)] {
        let scope = ReadScope::initial(&owner(), domain);
        let source = Source {
            tenant: &tenant(),
            view,
            log: rig.log.as_ref(),
            scope: &scope,
        };
        let asked = Asked {
            since: None,
            prefix: None,
            limit: Some(100),
        };
        let ChangesResult::Served { changes, .. } = wait(changes(&source, asked)).unwrap();
        let texts: Vec<_> = changes
            .iter()
            .filter(|change| change.kind == ChangedKind::Text)
            .map(|change| (change.item_id.clone(), change.domain.clone()))
            .collect();
        assert_eq!(
            texts,
            vec![(Some(item_id.clone()), domain.to_owned())],
            "{domain}"
        );
    }
}

#[test]
fn an_entry_kept_before_domains_reads_as_in_its_domain() {
    let rig = Rig::new();
    applied(&write_in(&rig, "default", "notes/a.md", "old"));
    let grant = Grant {
        holder: Holder::Principal("bob".to_owned()),
        scope: Scope::Tenant,
        verb: Verb::Read,
    };
    let key = grant_key(&grant);
    let kept = Envelope {
        kind: "node_put".to_owned(),
        target: Target::Key {
            node_type: GRANT_TYPE.to_owned(),
            key: key.clone(),
            item_id: ItemId::try_from(rig.writer.mint_item_id()).unwrap(),
        },
        payload: grant_payload(&grant),
        based_on: None,
        attribution: attribution("owner", "tool:access_grant"),
    };
    applied(&wait(rig.writer.govern(None, &one(kept), &owner())));

    let item = {
        let view = rig.view();
        wait(state::at_path(
            view.as_ref(),
            "default",
            &path("notes/a.md"),
        ))
        .unwrap()
        .unwrap()
        .item_id
    };
    let grant = {
        let view = rig.view();
        let number = engram_kernel::Schema::system()
            .find(GRANT_TYPE)
            .unwrap()
            .number;
        wait(structure::node_in(
            view.as_ref(),
            engram_kernel::SYSTEM_DOMAIN,
            number,
            &key,
        ))
        .unwrap()
        .unwrap()
    };
    // Take the domain out of both entries, as an older program kept them.
    let without_domain = |bytes: &[u8]| {
        let mut entry: serde_json::Value = serde_json::from_slice(bytes).unwrap();
        entry.as_object_mut().unwrap().remove("domain").unwrap();
        serde_json::to_vec(&entry).unwrap()
    };
    rig.states.rewrite(&keys::item(&item), without_domain);
    rig.states.rewrite(&keys::structure(&grant), without_domain);

    let view = rig.view();
    let view = view.as_ref();
    assert_eq!(
        wait(state::item(view, &item)).unwrap().unwrap().domain,
        "default"
    );
    assert_eq!(
        wait(structure::entry(view, &grant))
            .unwrap()
            .unwrap()
            .domain,
        "_system"
    );
}
