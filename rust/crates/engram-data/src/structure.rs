//! Nodes and edges in current state: what is kept, and how it is read back.
//!
//! A node or an edge is kept under its identifier, like a text, in a family
//! of its own: its kind, the number of its declared type, its address (a
//! key, or two ends), its latest version, its fields by their numbers and
//! its provenance. Three more families answer the questions a write asks:
//! which node a type and a key name, which edge joins two items under a
//! type, and which edges end at an item. A deleted node or edge keeps its
//! entry as a tombstone and leaves the other three.

use std::collections::BTreeSet;

use engram_contract::{ItemId, Position, Version};
use engram_kernel::{FieldValue, ItemValue, ItemView, SYSTEM_DOMAIN, Schema};
use serde::{Deserialize, Serialize};

use crate::keys::{self, DEFAULT_DOMAIN, Way};
use crate::ports::{Direction, StateError, StateView};
use crate::record::{
    AttributionRecordActorKind, LogRecord, RecordedDerivation, RecordedEffect, RecordedFieldValue,
};
use crate::state::{self, Change};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StructKind {
    Node,
    Edge,
}

/// A node or an edge as current state keeps it, under its identifier. A
/// node has a key; an edge has its two ends. A tombstone keeps the kind,
/// the type and the address it had, and no fields.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StructEntry {
    pub kind: StructKind,
    /// The domain the node or edge is in. An entry kept before domains
    /// were kept has none: it is read as the system domain's when its type
    /// is a system type, and as the default domain's otherwise.
    #[serde(default)]
    pub domain: String,
    #[serde(rename = "type")]
    pub type_number: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<ItemId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<ItemId>,
    /// The latest version. Versions run from 1 to this without a gap.
    pub version: Version,
    pub deleted: bool,
    /// The schema version the latest value was judged against.
    pub schema_version: u64,
    pub fields: Vec<RecordedFieldValue>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub derivations: Vec<RecordedDerivation>,
}

/// One version of a node or an edge: where it was committed, how it
/// changed, and who asked. The value is in the log at `position`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StructRow {
    pub version: Version,
    pub position: Position,
    pub change: Change,
    pub initiated_by: String,
    pub intent: String,
    pub occurred_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_kind: Option<AttributionRecordActorKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_behalf_of: Option<String>,
}

impl StructRow {
    pub fn who(&self) -> state::Who<'_> {
        state::Who {
            initiated_by: &self.initiated_by,
            intent: &self.intent,
            occurred_at: &self.occurred_at,
            actor_kind: self.actor_kind,
            on_behalf_of: self.on_behalf_of.as_deref(),
        }
    }
}

fn decode<T: serde::de::DeserializeOwned>(family: &str, bytes: &[u8]) -> Result<T, StateError> {
    serde_json::from_slice(bytes)
        .map_err(|error| StateError::Corrupt(format!("a stored {family} does not decode: {error}")))
}

pub(crate) fn stored_id(family: &str, bytes: Vec<u8>) -> Result<ItemId, StateError> {
    String::from_utf8(bytes)
        .ok()
        .and_then(|text| ItemId::try_from(text).ok())
        .ok_or_else(|| StateError::Corrupt(format!("a stored {family} is not an item id")))
}

/// The entry of a node or an edge, current or tombstone.
pub async fn entry(
    view: &dyn StateView,
    item_id: &ItemId,
) -> Result<Option<StructEntry>, StateError> {
    match view.get(&keys::structure(item_id)).await? {
        Some(bytes) => {
            let mut entry: StructEntry = decode("node or edge", &bytes)?;
            if entry.domain.is_empty() {
                let system = Schema::system()
                    .types
                    .iter()
                    .any(|decl| decl.number == entry.type_number);
                if system {
                    SYSTEM_DOMAIN.clone_into(&mut entry.domain);
                } else {
                    DEFAULT_DOMAIN.clone_into(&mut entry.domain);
                }
            }
            Ok(Some(entry))
        }
        None => Ok(None),
    }
}

/// One version row of a node or an edge.
pub async fn row(
    view: &dyn StateView,
    item_id: &ItemId,
    version: &Version,
) -> Result<Option<StructRow>, StateError> {
    match view.get(&keys::version(item_id, version.get())).await? {
        Some(bytes) => decode("version row", &bytes).map(Some),
        None => Ok(None),
    }
}

/// A node's or an edge's version rows below `before`, newest first, at most
/// `limit`.
pub async fn rows_before(
    view: &dyn StateView,
    item_id: &ItemId,
    before: Option<u64>,
    limit: usize,
) -> Result<Vec<StructRow>, StateError> {
    view.scan(
        &keys::versions(item_id, before),
        Direction::Descending,
        limit,
    )
    .await?
    .iter()
    .map(|(_, bytes)| decode("version row", bytes))
    .collect()
}

/// The current node a type and a key name in one domain.
pub async fn node_in(
    view: &dyn StateView,
    domain: &str,
    type_number: u64,
    key: &str,
) -> Result<Option<ItemId>, StateError> {
    match view.get(&keys::node_key(domain, type_number, key)).await? {
        Some(bytes) => stored_id("node key", bytes).map(Some),
        None => Ok(None),
    }
}

/// One page of a type's current nodes in one domain, in key order: the
/// keys that start with `prefix`, after the key `after`, at most `limit`
/// of them.
pub async fn node_page_in(
    view: &dyn StateView,
    domain: &str,
    type_number: u64,
    prefix: &str,
    after: Option<&str>,
    limit: usize,
) -> Result<Vec<(String, ItemId)>, StateError> {
    view.scan(
        &keys::node_keys(domain, type_number, prefix, after),
        Direction::Ascending,
        limit,
    )
    .await?
    .into_iter()
    .map(|(key, value)| {
        let node_key = keys::node_key_of(domain, type_number, &key)
            .ok_or_else(|| StateError::Corrupt("a node key does not parse".to_owned()))?;
        Ok((node_key, stored_id("node key", value)?))
    })
    .collect()
}

/// One edge as it stands at an item.
#[derive(Clone, Debug)]
pub struct Adjacent {
    pub type_number: u64,
    /// The item at the edge's other end.
    pub peer: ItemId,
    pub edge: ItemId,
}

/// The first `limit` edges that stand at an item one way, of one type when
/// given, in the order of their type and of the item at their other end.
pub async fn edges_at(
    view: &dyn StateView,
    item: &ItemId,
    way: Way,
    type_number: Option<u64>,
    limit: usize,
) -> Result<Vec<Adjacent>, StateError> {
    view.scan(
        &keys::adjacent_at(item, way, type_number),
        Direction::Ascending,
        limit,
    )
    .await?
    .into_iter()
    .map(|(entry, _)| {
        let (type_number, peer, edge) = keys::adjacent_parts(item, way, &entry)
            .ok_or_else(|| StateError::Corrupt("an adjacency key does not parse".to_owned()))?;
        Ok(Adjacent {
            type_number,
            peer,
            edge,
        })
    })
    .collect()
}

/// The current edge of a type of one domain between two items.
pub async fn edge_at(
    view: &dyn StateView,
    domain: &str,
    type_number: u64,
    from: &ItemId,
    to: &ItemId,
) -> Result<Option<ItemId>, StateError> {
    match view.get(&keys::ends(domain, type_number, from, to)).await? {
        Some(bytes) => stored_id("edge by its ends", bytes).map(Some),
        None => Ok(None),
    }
}

/// How many current edges end at an item. An edge from an item to itself
/// is one edge, though it stands at the item in both directions.
pub async fn edge_count(view: &dyn StateView, item_id: &ItemId) -> Result<u64, StateError> {
    let edges: BTreeSet<Vec<u8>> = state::scan_all(view, keys::adjacency(item_id))
        .await?
        .into_iter()
        .map(|(key, _)| keys::adjacent_edge(&key).to_vec())
        .collect();
    Ok(u64::try_from(edges.len()).unwrap_or(u64::MAX))
}

/// Field values as a record and current state keep them.
pub fn recorded_fields(fields: &[(u64, FieldValue)]) -> Vec<RecordedFieldValue> {
    fields
        .iter()
        .map(|(field, value)| {
            let field = *field;
            match value {
                FieldValue::Text(value) => RecordedFieldValue::Text {
                    field,
                    value: value.clone(),
                },
                FieldValue::Integer(value) => RecordedFieldValue::Integer {
                    field,
                    value: *value,
                },
                FieldValue::Number(value) => RecordedFieldValue::Number {
                    field,
                    value: *value,
                },
                FieldValue::Boolean(value) => RecordedFieldValue::Boolean {
                    field,
                    value: *value,
                },
                FieldValue::Time(value) => RecordedFieldValue::Time {
                    field,
                    value: value.clone(),
                },
            }
        })
        .collect()
}

/// Kept field values as the kernel compares them.
pub fn kernel_fields(fields: &[RecordedFieldValue]) -> Vec<(u64, FieldValue)> {
    fields
        .iter()
        .map(|kept| match kept {
            RecordedFieldValue::Text { field, value } => (*field, FieldValue::Text(value.clone())),
            RecordedFieldValue::Integer { field, value } => (*field, FieldValue::Integer(*value)),
            RecordedFieldValue::Number { field, value } => (*field, FieldValue::Number(*value)),
            RecordedFieldValue::Boolean { field, value } => (*field, FieldValue::Boolean(*value)),
            RecordedFieldValue::Time { field, value } => (*field, FieldValue::Time(value.clone())),
        })
        .collect()
}

/// A kept node or edge as the kernel judges against it. `None` for an entry
/// that does not hold together: a node without its key, an edge without an
/// end, or provenance with a reversed interval.
pub fn kernel_value(entry: &StructEntry) -> Option<ItemValue> {
    let derivations = entry
        .derivations
        .iter()
        .map(RecordedDerivation::to_kernel)
        .collect::<Option<Vec<_>>>()?;
    let fields = kernel_fields(&entry.fields);
    Some(match entry.kind {
        StructKind::Node => ItemValue::Node {
            type_number: entry.type_number,
            key: entry.key.clone()?,
            fields,
            derivations,
        },
        StructKind::Edge => ItemValue::Edge {
            type_number: entry.type_number,
            from: entry.from.clone()?,
            to: entry.to.clone()?,
            fields,
            derivations,
        },
    })
}

/// A current node or edge as the kernel sees it; `None` for a tombstone
/// and for an entry that does not hold together.
pub fn view_of(item_id: &ItemId, entry: &StructEntry) -> Option<ItemView> {
    (!entry.deleted).then_some(())?;
    Some(ItemView {
        item_id: item_id.clone(),
        path: None,
        version: entry.version.clone(),
        value: kernel_value(entry)?,
    })
}

/// The node or the edge an effect of a record judged in `domain` writes,
/// as current state keeps it; `None` for an effect that writes neither.
pub fn entry_of<'a>(effect: &'a RecordedEffect, domain: &str) -> Option<(&'a ItemId, StructEntry)> {
    match effect {
        RecordedEffect::PutKeyedNode {
            item_id,
            type_,
            key,
            version,
            schema_version,
            fields,
            derivations,
            ..
        } => Some((
            item_id,
            StructEntry {
                domain: domain.to_owned(),
                kind: StructKind::Node,
                type_number: *type_,
                key: Some(key.clone()),
                from: None,
                to: None,
                version: version.clone(),
                deleted: false,
                schema_version: *schema_version,
                fields: fields.clone(),
                derivations: derivations.clone(),
            },
        )),
        RecordedEffect::PutEdge {
            item_id,
            type_,
            from,
            to,
            version,
            schema_version,
            fields,
            derivations,
            ..
        } => Some((
            item_id,
            StructEntry {
                domain: domain.to_owned(),
                kind: StructKind::Edge,
                type_number: *type_,
                key: None,
                from: Some(from.clone()),
                to: Some(to.clone()),
                version: version.clone(),
                deleted: false,
                schema_version: *schema_version,
                fields: fields.clone(),
                derivations: derivations.clone(),
            },
        )),
        RecordedEffect::PutNode { .. }
        | RecordedEffect::DeleteNode { .. }
        | RecordedEffect::PutType { .. }
        | RecordedEffect::DeleteStructure { .. }
        | RecordedEffect::Erase { .. } => None,
    }
}

/// The entry a record's effect gave a node or an edge at one version.
pub fn entry_in(record: &LogRecord, item_id: &ItemId, version: &Version) -> Option<StructEntry> {
    record
        .effects
        .iter()
        .filter_map(|effect| entry_of(effect, &record.domain))
        .find(|(id, entry)| *id == item_id && entry.version.get() == version.get())
        .map(|(_, entry)| entry)
}
