//! Which members of a record carry content, and whose key seals each.
//!
//! This table is the only place that says it. Sealing walks it over a record
//! and takes every member it reaches out into its owner's piece; opening
//! walks it over what stayed in the clear and puts each opened value back
//! where it was taken from; the writer asks the keyring for the keys of the
//! owners it reaches. A member that is not named here stays in the clear.
//!
//! Whether an entry has a member, and whose the member is, are read only
//! off what stays in the clear: how an envelope names its target, what an
//! effect does, the items of the receipt, whether an end of an edge is
//! named by identifier, whether the record has an operation id. So the two
//! walks reach the same members in the same order, and a piece need not
//! name them.
//!
//! An owner is the tenant, or one item. The members an envelope asks with
//! belong to the item the envelope settled on, which the receipt names: its
//! items follow the envelopes that are not type declarations, in order (an
//! envelope that names a path carries an identifier minted in case the path
//! is new, which is not the item an append or an edit changes). A type
//! declaration's members are the tenant's. The intent of an attribution
//! belongs with its envelope, at the same index. An effect's members belong
//! to the effect's item. The key of an edge's end named by key is the key
//! of the node at that end, which the record's effect for the edge names;
//! an edge the record has no effect for keeps it. The fingerprint belongs
//! to the tenant, and only a record asked under an operation id keeps one.

use std::collections::BTreeMap;

use engram_contract::ItemId;
use serde_json::{Map, Value};

use crate::ports::KeySubject;

/// Whose key seals a member.
#[derive(Clone, Copy)]
enum Owner {
    Tenant,
    /// The item the envelope at the same index settled on.
    Envelope,
    /// The item of the effect.
    Effect,
    /// The node at this end of the envelope's edge.
    End(End),
}

#[derive(Clone, Copy)]
enum End {
    From,
    To,
}

impl End {
    fn name(self) -> &'static str {
        match self {
            Self::From => "from",
            Self::To => "to",
        }
    }
}

/// Which entries have the member, read off what stays in the clear.
#[derive(Clone, Copy)]
enum Present {
    /// Every entry.
    Always,
    /// The record, when it was asked under an operation id.
    WithOperation,
    /// An envelope that names its target this way.
    By(&'static str),
    /// An envelope that names its edge's ends, and this one by key.
    EndByKey(End),
    /// An effect of one of these kinds.
    Op(&'static [&'static str]),
    /// An effect of one of these kinds, which leaves the member out when it
    /// holds nothing. Its piece keeps `null` there.
    OpUnlessEmpty(&'static [&'static str]),
}

/// One member that carries content: the list it sits in (none for a member
/// of the record itself), its path inside one entry of that list, which
/// entries have it, and its owner.
struct Sealed {
    list: Option<&'static str>,
    at: &'static [&'static str],
    present: Present,
    owner: Owner,
}

const PATHS: &[&str] = &["put_node", "delete_node"];
const STRUCTURES: &[&str] = &["put_keyed_node", "put_edge"];

const SEALED: [Sealed; 12] = [
    Sealed {
        list: None,
        at: &["fingerprint"],
        present: Present::WithOperation,
        owner: Owner::Tenant,
    },
    Sealed {
        list: Some("batch"),
        at: &["target", "path"],
        present: Present::By("path"),
        owner: Owner::Envelope,
    },
    Sealed {
        list: Some("batch"),
        at: &["target", "key"],
        present: Present::By("key"),
        owner: Owner::Envelope,
    },
    Sealed {
        list: Some("batch"),
        at: &["target", "from", "key"],
        present: Present::EndByKey(End::From),
        owner: Owner::End(End::From),
    },
    Sealed {
        list: Some("batch"),
        at: &["target", "to", "key"],
        present: Present::EndByKey(End::To),
        owner: Owner::End(End::To),
    },
    Sealed {
        list: Some("batch"),
        at: &["payload"],
        present: Present::Always,
        owner: Owner::Envelope,
    },
    Sealed {
        list: Some("attribution"),
        at: &["intent"],
        present: Present::Always,
        owner: Owner::Envelope,
    },
    Sealed {
        list: Some("effects"),
        at: &["path"],
        present: Present::Op(PATHS),
        owner: Owner::Effect,
    },
    Sealed {
        list: Some("effects"),
        at: &["key"],
        present: Present::Op(&["put_keyed_node"]),
        owner: Owner::Effect,
    },
    Sealed {
        list: Some("effects"),
        at: &["value"],
        present: Present::Op(&["put_node"]),
        owner: Owner::Effect,
    },
    Sealed {
        list: Some("effects"),
        at: &["fields"],
        present: Present::Op(STRUCTURES),
        owner: Owner::Effect,
    },
    Sealed {
        list: Some("effects"),
        at: &["derivations"],
        present: Present::OpUnlessEmpty(STRUCTURES),
        owner: Owner::Effect,
    },
];

/// One member a record has sealed: where it sits.
pub(super) struct Slot {
    steps: Vec<String>,
    /// Whether the record may leave the member out, which its piece keeps
    /// as `null`.
    may_be_absent: bool,
}

impl Slot {
    /// Where the member sits, as a JSON pointer into the record.
    pub(super) fn pointer(&self) -> String {
        self.steps.iter().fold(String::new(), |mut text, step| {
            text.push('/');
            text.push_str(step);
            text
        })
    }
}

/// The members of one owner, in the order the table walks them.
pub(super) struct Piece {
    pub(super) owner: KeySubject,
    pub(super) slots: Vec<Slot>,
}

impl Piece {
    /// The members' pointers, which the piece's associated data binds.
    pub(super) fn pointers(&self) -> Vec<String> {
        self.slots.iter().map(Slot::pointer).collect()
    }
}

/// Every piece `record` has, by its owner's name: what sealing fills and
/// opening reads, in that order. `record` may be whole or have its content
/// taken out; only what stays in the clear is read.
///
/// # Errors
/// A receipt that names fewer items than there are envelopes to settle:
/// the record could not say whose its content is.
pub(super) fn pieces(record: &Value) -> Result<BTreeMap<String, Piece>, String> {
    let settled = settled_items(record)?;
    let mut pieces: BTreeMap<String, Piece> = BTreeMap::new();
    for sealed in &SEALED {
        let entries = match sealed.list {
            None => std::slice::from_ref(record),
            Some(list) => array(record.get(list)),
        };
        for (index, entry) in entries.iter().enumerate() {
            if !sealed.present.has(record, entry) {
                continue;
            }
            let mut steps: Vec<String> = Vec::new();
            if let Some(list) = sealed.list {
                steps.push(list.to_owned());
                steps.push(index.to_string());
            }
            steps.extend(sealed.at.iter().map(|step| (*step).to_owned()));
            let owner = owner_of(record, &settled, sealed.owner, index);
            pieces
                .entry(owner.name())
                .or_insert_with(|| Piece {
                    owner,
                    slots: Vec::new(),
                })
                .slots
                .push(Slot {
                    steps,
                    may_be_absent: matches!(sealed.present, Present::OpUnlessEmpty(_)),
                });
        }
    }
    Ok(pieces)
}

/// Take the member at `slot` out of `record`: its value, or `null` for one
/// the record may leave out and did.
///
/// # Errors
/// A member the table says the record has, and it has not.
pub(super) fn take(record: &mut Value, slot: &Slot) -> Result<Value, String> {
    let (last, parents) = slot.steps.split_last().expect("a slot has a step");
    let parents: Vec<&str> = parents.iter().map(String::as_str).collect();
    let taken = walk(record, &parents)
        .and_then(Value::as_object_mut)
        .and_then(|parent| parent.remove(last));
    match taken {
        Some(value) => Ok(value),
        None if slot.may_be_absent => Ok(Value::Null),
        None => Err(format!("the record has no `{}`", slot.pointer())),
    }
}

/// Put `value` back where `slot` took it from; a `null` the record may
/// leave out stays out.
///
/// # Errors
/// A place the record does not have, or one that is not empty.
pub(super) fn put_back(record: &mut Value, slot: &Slot, value: Value) -> Result<(), String> {
    if value.is_null() && slot.may_be_absent {
        return Ok(());
    }
    let (last, parents) = slot.steps.split_last().expect("a slot has a step");
    let parents: Vec<&str> = parents.iter().map(String::as_str).collect();
    let pointer = slot.pointer();
    let parent: &mut Map<String, Value> = walk(record, &parents)
        .and_then(Value::as_object_mut)
        .ok_or_else(|| format!("`{pointer}` names a place the record does not have"))?;
    if parent.contains_key(last) {
        return Err(format!("`{pointer}` is already in the clear"));
    }
    parent.insert(last.clone(), value);
    Ok(())
}

/// Every owner whose key sealing `record` takes.
///
/// # Errors
/// As [`pieces`].
pub(super) fn owners(record: &Value) -> Result<Vec<KeySubject>, String> {
    Ok(pieces(record)?
        .into_values()
        .map(|piece| piece.owner)
        .collect())
}

impl Present {
    /// Whether `entry` of `record` has the member.
    fn has(self, record: &Value, entry: &Value) -> bool {
        match self {
            Present::Always => true,
            Present::WithOperation => record.get("operation_id").is_some_and(|id| !id.is_null()),
            Present::By(by) => text(entry.get("target"), "by") == Some(by),
            Present::EndByKey(end) => entry.get("target").is_some_and(|target| {
                text(Some(target), "by") == Some("ends")
                    && target
                        .get(end.name())
                        .is_some_and(|named| named.get("id").is_none())
            }),
            Present::Op(ops) | Present::OpUnlessEmpty(ops) => {
                text(Some(entry), "op").is_some_and(|op| ops.contains(&op))
            }
        }
    }
}

/// The item each envelope settled on, by the envelope's index; `None` for a
/// type declaration. The receipt lists the items first, one for each
/// envelope that is not a type declaration, in the envelopes' order.
///
/// # Errors
/// A receipt that names fewer items than there are such envelopes.
pub(super) fn settled_items(record: &Value) -> Result<Vec<Option<ItemId>>, String> {
    let mut items = array(
        record
            .get("receipt")
            .and_then(|receipt| receipt.get("settled")),
    )
    .iter()
    .filter(|settled| settled.get("as").and_then(Value::as_str) == Some("item"))
    .map(|settled| item_of(settled, "item_id"));
    array(record.get("batch"))
        .iter()
        .map(|envelope| {
            let by = envelope
                .get("target")
                .and_then(|target| target.get("by"))
                .and_then(Value::as_str);
            if by == Some("type") {
                return Ok(None);
            }
            items.next().flatten().map(Some).ok_or_else(|| {
                format!(
                    "record {} has more envelopes than items it settled on",
                    record.get("position").unwrap_or(&Value::Null)
                )
            })
        })
        .collect()
}

fn owner_of(record: &Value, settled: &[Option<ItemId>], owner: Owner, index: usize) -> KeySubject {
    let subject = |item: Option<ItemId>| item.map_or(KeySubject::Tenant, KeySubject::Item);
    let envelope = |index: usize| settled.get(index).cloned().flatten();
    match owner {
        Owner::Tenant => KeySubject::Tenant,
        Owner::Envelope => subject(envelope(index)),
        Owner::Effect => subject(
            record
                .get("effects")
                .and_then(|effects| effects.get(index))
                .and_then(|effect| item_of(effect, "item_id")),
        ),
        Owner::End(end) => {
            let edge = envelope(index);
            let node = edge.as_ref().and_then(|edge| {
                array(record.get("effects"))
                    .iter()
                    .find(|effect| {
                        effect.get("op").and_then(Value::as_str) == Some("put_edge")
                            && item_of(effect, "item_id").as_ref() == Some(edge)
                    })
                    .and_then(|effect| item_of(effect, end.name()))
            });
            subject(node.or(edge))
        }
    }
}

/// The string member `name` of `value`, when it has one.
fn text<'value>(value: Option<&'value Value>, name: &str) -> Option<&'value str> {
    value?.get(name)?.as_str()
}

/// The item identifier a member of `value` names.
fn item_of(value: &Value, name: &str) -> Option<ItemId> {
    value
        .get(name)
        .and_then(Value::as_str)
        .and_then(|id| ItemId::try_from(id).ok())
}

/// The entries of a list member; none when it is not one.
fn array(value: Option<&Value>) -> &[Value] {
    value.and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

/// The value `steps` lead to from `root`: a member's name in an object, an
/// index in a list.
fn walk<'record>(root: &'record mut Value, steps: &[&str]) -> Option<&'record mut Value> {
    steps.iter().try_fold(root, |here, step| match here {
        Value::Object(map) => map.get_mut(*step),
        Value::Array(list) => list.get_mut(step.parse::<usize>().ok()?),
        _ => None,
    })
}
