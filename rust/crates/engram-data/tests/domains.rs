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
use engram_kernel::{Batch, DOMAIN_TYPE, Envelope, GRANT_TYPE, Ref, Target};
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
            keyring: rig.keyring.as_ref(),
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
    // A node of a type the domain declared, kept the same way.
    declare_task(&rig, "default");
    let task = task_in(&rig, "default", "t");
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
    rig.states.rewrite(&keys::structure(&task), without_domain);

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
    assert_eq!(
        wait(structure::entry(view, &task)).unwrap().unwrap().domain,
        "default",
        "a node of a declared type is the default domain's"
    );
}

/// C21: an edge end named by identifier in another domain is refused by
/// name when the caller reads it there, and is not there when it does not.
#[test]
fn an_edge_end_in_another_domain_is_named_when_it_is_read_there() {
    let rig = Rig::new();
    applied(&create(&rig, "research"));
    let here = settled(&write_in(&rig, "default", "notes/a.md", "here"));
    let there = settled(&write_in(&rig, "research", "notes/b.md", "there"));
    let declare = Envelope {
        kind: "type_declare".to_owned(),
        target: Target::Type {
            name: "cites".to_owned(),
        },
        payload: json!({"form": "type", "kind": "edge", "fields": [], "from": ["text"], "to": ["text"]}),
        based_on: None,
        attribution: attribution("owner", "tool:type_define"),
    };
    applied(&wait(rig.writer.settle_in(
        "default",
        None,
        &one(declare),
        &owner(),
    )));
    let edge = || Envelope {
        kind: "edge_put".to_owned(),
        target: Target::Ends {
            edge_type: "cites".to_owned(),
            from: Ref::Item(here.clone()),
            to: Ref::Item(there.clone()),
            item_id: ItemId::try_from(rig.writer.mint_item_id()).unwrap(),
        },
        payload: json!({"form": "edge", "fields": []}),
        based_on: None,
        attribution: attribution("owner", "tool:graph_write"),
    };
    match wait(
        rig.writer
            .settle_in("default", None, &one(edge()), &owner()),
    ) {
        Answer::NotServable { code, message } => {
            assert_eq!(code, ErrorCode::InvalidRequest);
            assert!(message.contains("`research`"), "{message}");
        }
        other => panic!("an end in another domain is named: {other:?}"),
    }
    // Who writes in default but reads nothing in research is not told.
    let bob = Caller {
        identity: engram_access::Identity {
            tenant: tenant(),
            actor: engram_access::Party {
                name: "bob".to_owned(),
                groups: std::collections::BTreeSet::new(),
            },
            kind: engram_access::Kind::Human,
            on_behalf_of: None,
        },
        initial: [Verb::Read, Verb::Write]
            .into_iter()
            .map(|verb| Grant {
                holder: Holder::Principal("bob".to_owned()),
                scope: Scope::Domain("default".to_owned()),
                verb,
            })
            .collect(),
    };
    match wait(rig.writer.settle_in("default", None, &one(edge()), &bob)) {
        Answer::Rejected { violations } => assert_eq!(violations[0].code, ErrorCode::NotFound),
        other => panic!("an end the caller does not read is not there: {other:?}"),
    }
}

/// The same for an end that is a node: a node of another domain the
/// caller reads there is named by its domain. Taking it for a system node
/// and answering `not_found` turns this red.
#[test]
fn a_node_end_in_another_domain_is_named_when_it_is_read_there() {
    let rig = Rig::new();
    applied(&create(&rig, "research"));
    let declare = |name: &str, payload: serde_json::Value| Envelope {
        kind: "type_declare".to_owned(),
        target: Target::Type {
            name: name.to_owned(),
        },
        payload,
        based_on: None,
        attribution: attribution("owner", "tool:type_define"),
    };
    let node_type = json!({"form": "type", "kind": "node", "fields": []});
    applied(&wait(rig.writer.settle_in(
        "research",
        None,
        &one(declare("task", node_type.clone())),
        &owner(),
    )));
    applied(&wait(rig.writer.settle_in(
        "default",
        None,
        &one(declare("task", node_type)),
        &owner(),
    )));
    applied(&wait(rig.writer.settle_in(
        "default",
        None,
        &one(declare(
            "depends_on",
            json!({"form": "type", "kind": "edge", "fields": [], "from": ["task"], "to": ["task"]}),
        )),
        &owner(),
    )));
    let task = |key: &str| Envelope {
        kind: "node_put".to_owned(),
        target: Target::Key {
            node_type: "task".to_owned(),
            key: key.to_owned(),
            item_id: ItemId::try_from(rig.writer.mint_item_id()).unwrap(),
        },
        payload: json!({"form": "node", "fields": []}),
        based_on: None,
        attribution: attribution("owner", "tool:graph_write"),
    };
    let here = settled(&wait(rig.writer.settle_in(
        "default",
        None,
        &one(task("here")),
        &owner(),
    )));
    let there = settled(&wait(rig.writer.settle_in(
        "research",
        None,
        &one(task("there")),
        &owner(),
    )));
    let edge = Envelope {
        kind: "edge_put".to_owned(),
        target: Target::Ends {
            edge_type: "depends_on".to_owned(),
            from: Ref::Item(here),
            to: Ref::Item(there),
            item_id: ItemId::try_from(rig.writer.mint_item_id()).unwrap(),
        },
        payload: json!({"form": "edge", "fields": []}),
        based_on: None,
        attribution: attribution("owner", "tool:graph_write"),
    };
    match wait(rig.writer.settle_in("default", None, &one(edge), &owner())) {
        Answer::NotServable { code, message } => {
            assert_eq!(code, ErrorCode::InvalidRequest);
            assert!(message.contains("`research`"), "{message}");
        }
        other => panic!("a node end in another domain is named: {other:?}"),
    }
}

/// A domain's name is lowercase letters, digits and hyphens, starts with a
/// letter or a digit, and is at most the limit long; a name that starts
/// with `_` is the system's and is never well formed.
#[test]
fn a_domain_name_has_its_shape_or_is_refused() {
    use engram_data::domain::{NAME_LIMIT, well_formed};
    for name in ["research", "r2-d2", "9lives", &"a".repeat(NAME_LIMIT)] {
        assert!(well_formed(name), "{name}");
    }
    for name in [
        "",
        "_system",
        "-lead",
        "Research",
        "two words",
        "dots.in",
        "tab\t",
        &"a".repeat(NAME_LIMIT + 1),
    ] {
        assert!(!well_formed(name), "{name:?}");
    }
}

/// A walk starts only from an item that stands in the domain it reads: a
/// text of another domain, or a deleted one, is not there. Taking a deleted
/// text, or one elsewhere, for a start turns this red.
#[test]
fn a_walk_starts_only_from_an_item_that_stands_in_its_domain() {
    use engram_contract::{GraphWalkResult, ItemRef, NodeRef};
    use engram_data::walk::{Walk, walk};
    let rig = Rig::new();
    applied(&create(&rig, "research"));
    let here = settled(&write_in(&rig, "default", "notes/a.md", "here"));
    let gone = settled(&write_in(&rig, "default", "notes/gone.md", "gone"));
    let there = settled(&write_in(&rig, "research", "notes/b.md", "there"));
    applied(&wait(rig.writer.settle_in(
        "default",
        None,
        &one(rig.delete_envelope("notes/gone.md", None)),
        &owner(),
    )));
    let view = rig.view();
    let scope = ReadScope::initial(&owner(), "default");
    let walked = |item: &ItemId| {
        let from = NodeRef::ItemRef(ItemRef { id: item.clone() });
        wait(walk(
            view.as_ref(),
            &scope,
            Walk {
                from: &from,
                edge_types: &[],
                direction: None,
                depth: None,
                limit: None,
            },
            None,
        ))
        .unwrap()
    };
    assert!(
        matches!(walked(&here), GraphWalkResult::Served { .. }),
        "a text that stands here"
    );
    for (item, what) in [
        (&gone, "a deleted text"),
        (&there, "a text of another domain"),
    ] {
        assert!(
            matches!(walked(item), GraphWalkResult::NotFound { .. }),
            "{what}"
        );
    }
}

/// Declare the node type `task` in `domain`.
fn declare_task(rig: &Rig, domain: &str) {
    let declare = Envelope {
        kind: "type_declare".to_owned(),
        target: Target::Type {
            name: "task".to_owned(),
        },
        payload: json!({"form": "type", "kind": "node", "fields": []}),
        based_on: None,
        attribution: attribution("owner", "tool:type_define"),
    };
    applied(&wait(rig.writer.settle_in(
        domain,
        None,
        &one(declare),
        &owner(),
    )));
}

/// Write the `task` keyed `key` in `domain`, and give its identifier.
fn task_in(rig: &Rig, domain: &str, key: &str) -> ItemId {
    let put = Envelope {
        kind: "node_put".to_owned(),
        target: Target::Key {
            node_type: "task".to_owned(),
            key: key.to_owned(),
            item_id: ItemId::try_from(rig.writer.mint_item_id()).unwrap(),
        },
        payload: json!({"form": "node", "fields": []}),
        based_on: None,
        attribution: attribution("owner", "tool:graph_write"),
    };
    settled(&wait(rig.writer.settle_in(
        domain,
        None,
        &one(put),
        &owner(),
    )))
}

fn settled(answer: &Answer) -> ItemId {
    match answer {
        Answer::Applied { receipt, .. } => match &receipt.settled[0] {
            engram_data::record::RecordedSettled::Item { item_id, .. } => item_id.clone(),
            other @ engram_data::record::RecordedSettled::Type { .. } => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
}

/// An erased mark belongs to the domain it was made in: another domain reads
/// the identifier as absent, and the same domain answers it as erased.
#[test]
fn an_erased_item_is_erased_only_in_its_own_domain() {
    use engram_contract::{Position, Version};
    use engram_data::graph::read_node;
    use engram_data::ports::{StateStore, Write};
    use engram_data::state::ErasedMark;
    use std::num::NonZeroU64;

    let rig = Rig::new();
    applied(&create(&rig, "research"));
    let text = rig.text("notes/a.md", "gone in research", None);
    applied(&wait(rig.writer.settle_in(
        "research",
        None,
        &one(text),
        &owner(),
    )));
    let id = {
        let view = rig.view();
        wait(state::at_path(
            view.as_ref(),
            "research",
            &path("notes/a.md"),
        ))
        .unwrap()
        .unwrap()
        .item_id
    };
    let mark = ErasedMark {
        at: Position::from(2u64),
        version: Version::from(NonZeroU64::new(1).unwrap()),
        kind: state::ErasedKind::Text,
        domain: "research".to_owned(),
    };
    wait(rig.states.apply(
        &tenant(),
        Position::from(3u64),
        Position::from(3u64),
        &[
            Write::Delete(keys::item(&id)),
            Write::Delete(keys::body(&id)),
            Write::Delete(keys::structure(&id)),
            Write::Put(keys::erased(&id), serde_json::to_vec(&mark).unwrap()),
        ],
    ))
    .unwrap();

    let view = rig.view();
    let by_id = |item_id: &ItemId| Address::Item {
        item_id: item_id.clone(),
        version: None,
    };
    assert!(matches!(
        wait(locate(view.as_ref(), "default", &by_id(&id))).unwrap(),
        Located::Absent
    ));
    assert!(matches!(
        wait(locate(view.as_ref(), "research", &by_id(&id))).unwrap(),
        Located::Erased { .. }
    ));

    let default_scope = ReadScope::initial(&owner(), "default");
    let research_scope = ReadScope::initial(&owner(), "research");
    let tenant = tenant();
    let default_source = Source {
        tenant: &tenant,
        view: view.as_ref(),
        log: rig.log.as_ref(),
        keyring: rig.keyring.as_ref(),
        scope: &default_scope,
    };
    let research_source = Source {
        tenant: &tenant,
        view: view.as_ref(),
        log: rig.log.as_ref(),
        keyring: rig.keyring.as_ref(),
        scope: &research_scope,
    };
    let node = engram_contract::NodeRef::ItemRef(engram_contract::ItemRef { id });
    let absent = wait(read_node(&default_source, &node, None, None)).unwrap();
    assert!(
        matches!(absent, engram_contract::NodeReadResult::NotFound { .. }),
        "{absent:?}"
    );
    let erased = wait(read_node(&research_source, &node, None, None)).unwrap_err();
    assert_eq!(erased.code, ErrorCode::Erased);
}

#[test]
fn domain_list_returns_default_and_every_created_domain_in_order() {
    let rig = Rig::new();
    let initial = wait(engram_data::domain::list(rig.view().as_ref())).unwrap();
    assert_eq!(initial, vec!["default".to_owned()]);

    applied(&create(&rig, "zebra"));
    applied(&create(&rig, "alpha"));
    let listed = wait(engram_data::domain::list(rig.view().as_ref())).unwrap();
    assert_eq!(
        listed,
        vec!["alpha".to_owned(), "default".to_owned(), "zebra".to_owned()]
    );
}
