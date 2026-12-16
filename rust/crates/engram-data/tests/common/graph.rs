//! Structure in tests: envelopes for declarations, nodes and edges, written
//! by hand the way a tool face would build them, and a rig that already
//! holds a few declared types.

use engram_contract::{ErrorCode, ItemId, SubmitResult};
use engram_data::Answer;
use engram_data::record::RecordedSettled;
use engram_kernel::{Batch, Envelope, Ref, Target};
use serde_json::{Value, json};

use super::mem::{Rig, attribution, item_id, wait};

pub(crate) fn envelope(kind: &str, target: Target, payload: Value) -> Envelope {
    Envelope {
        kind: kind.to_owned(),
        target,
        payload,
        based_on: None,
        attribution: attribution("agent-a", "tool:graph_write"),
    }
}

pub(crate) fn declaration(name: &str, payload: Value) -> Envelope {
    envelope(
        "type_declare",
        Target::Type {
            name: name.to_owned(),
        },
        payload,
    )
}

/// A node write; `minted` is the identifier it takes if it creates the node.
pub(crate) fn node(node_type: &str, key: &str, fields: Value, minted: &str) -> Envelope {
    let mut payload = json!({"form": "node"});
    payload["fields"] = fields;
    envelope(
        "node_put",
        Target::Key {
            node_type: node_type.to_owned(),
            key: key.to_owned(),
            item_id: item_id(minted),
        },
        payload,
    )
}

pub(crate) fn keyed(node_type: &str, key: &str) -> Ref {
    Ref::Key {
        node_type: node_type.to_owned(),
        key: key.to_owned(),
    }
}

pub(crate) fn edge(edge_type: &str, from: Ref, to: Ref, minted: &str) -> Envelope {
    envelope(
        "edge_put",
        Target::Ends {
            edge_type: edge_type.to_owned(),
            from,
            to,
            item_id: item_id(minted),
        },
        json!({"form": "edge", "fields": []}),
    )
}

pub(crate) fn drop_item(item: &ItemId) -> Envelope {
    envelope(
        "item_delete",
        Target::Item {
            item_id: item.clone(),
        },
        json!({"form": "delete"}),
    )
}

/// The envelope with a claim that it was drawn from one version of an item.
pub(crate) fn drawn_from(mut envelope: Envelope, source: &ItemId, at: u64) -> Envelope {
    envelope.payload["derivation"] = json!({
        "kind": "extraction",
        "processor": "agent-a",
        "sources": [{"item_id": source, "version": at, "range": null, "at": null}]
    });
    envelope
}

pub(crate) fn display(value: &str) -> Value {
    json!([{"name": "display", "type": "text", "value": value}])
}

pub(crate) fn settle(rig: &Rig, envelopes: Vec<Envelope>) -> Answer {
    wait(rig.writer.settle(None, &Batch { envelopes }, &owner()))
}

/// A batch settled under an operation id.
pub(crate) fn settle_under(rig: &Rig, operation: &str, envelopes: Vec<Envelope>) -> Answer {
    let operation = engram_contract::OperationId::try_from(operation).expect("an operation id");
    wait(
        rig.writer
            .settle(Some(operation), &Batch { envelopes }, &owner()),
    )
}

/// The identifiers an accepted batch settled on, one per envelope.
pub(crate) fn accepted(rig: &Rig, envelopes: Vec<Envelope>) -> Vec<(ItemId, u64)> {
    match settle(rig, envelopes) {
        Answer::Applied { receipt, .. } => receipt
            .settled
            .iter()
            .map(|settled| match settled {
                RecordedSettled::Item { item_id, version } => (item_id.clone(), version.get()),
                RecordedSettled::Type { .. } => panic!("a write settles on an item"),
            })
            .collect(),
        other => panic!("{other:?}"),
    }
}

pub(crate) fn refused(rig: &Rig, envelopes: Vec<Envelope>) -> ErrorCode {
    match settle(rig, envelopes) {
        Answer::Rejected { violations } => violations[0].code,
        other => panic!("{other:?}"),
    }
}

/// Persons with a required name, components, `owns` from a person to a
/// component, and `knows` between persons or from a person to a text.
pub(crate) fn seeded() -> Rig {
    let rig = Rig::new();
    let types = [
        (
            "person",
            json!({"form": "type", "kind": "node", "fields": [
                {"name": "display", "value": "text", "required": true}
            ]}),
        ),
        ("component", json!({"form": "type", "kind": "node"})),
        (
            "owns",
            json!({"form": "type", "kind": "edge", "from": ["person"], "to": ["component"]}),
        ),
        (
            "knows",
            json!({"form": "type", "kind": "edge", "from": ["person"], "to": ["person", "text"]}),
        ),
    ];
    for (name, payload) in types {
        assert!(
            matches!(
                settle(&rig, vec![declaration(name, payload)]),
                Answer::Applied { .. }
            ),
            "the declaration of `{name}` is applied"
        );
    }
    rig
}

pub(crate) fn text_id(rig: &Rig, at: &str, body: &str) -> ItemId {
    match rig.write(at, body, None) {
        SubmitResult::Applied { receipt } => receipt.item_id,
        other => panic!("{other:?}"),
    }
}

/// The tenant's owner: every verb on the whole tenant.
fn owner() -> engram_data::authorize::Caller {
    engram_data::authorize::Caller::owner(
        engram_contract::TenantId::try_from("owner").expect("a tenant id"),
    )
}
