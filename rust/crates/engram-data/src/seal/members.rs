//! Which members of a record carry content, and whose key seals each.
//!
//! This table is the only place that says it. Sealing takes the members it
//! names out of a record and seals them, owner by owner, into pieces;
//! opening puts them back where the pieces say they were; the writer asks
//! the keyring for the keys of the owners it lists. A member that is not
//! named here stays in the clear.
//!
//! An owner is the tenant, or one item. The members an envelope asks with
//! belong to the item the envelope settled on, which the receipt names: its
//! items follow the envelopes that are not type declarations, in order (an
//! envelope that names a path carries an identifier minted in case the path
//! is new, which is not the item an append or an edit changes). A type
//! declaration's members are the tenant's. The intent of an attribution
//! belongs with its envelope, at the same index. An effect's members belong
//! to the effect's item. The key of an edge's end named by key belongs to
//! the node of that key when the same record writes it, and to the edge
//! otherwise. The fingerprint belongs to the tenant.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::ports::KeySubject;
use crate::record::{LogRecord, RecordedEffect, RecordedRef, RecordedSettled, RecordedTarget};

/// Whose key seals a member.
#[derive(Clone, Copy)]
enum Owner {
    Tenant,
    /// The item the envelope at the same index targets.
    Envelope,
    /// The item of the effect.
    Effect,
    /// The node named by the key at this end of an edge.
    End(End),
}

#[derive(Clone, Copy)]
enum End {
    From,
    To,
}

/// One member that carries content: the list it sits in (none for a member
/// of the record itself), its path inside one entry of that list, and its
/// owner.
struct Sealed {
    list: Option<&'static str>,
    at: &'static [&'static str],
    owner: Owner,
}

const SEALED: [Sealed; 12] = [
    Sealed {
        list: None,
        at: &["fingerprint"],
        owner: Owner::Tenant,
    },
    Sealed {
        list: Some("batch"),
        at: &["target", "path"],
        owner: Owner::Envelope,
    },
    Sealed {
        list: Some("batch"),
        at: &["target", "key"],
        owner: Owner::Envelope,
    },
    Sealed {
        list: Some("batch"),
        at: &["target", "from", "key"],
        owner: Owner::End(End::From),
    },
    Sealed {
        list: Some("batch"),
        at: &["target", "to", "key"],
        owner: Owner::End(End::To),
    },
    Sealed {
        list: Some("batch"),
        at: &["payload"],
        owner: Owner::Envelope,
    },
    Sealed {
        list: Some("attribution"),
        at: &["intent"],
        owner: Owner::Envelope,
    },
    Sealed {
        list: Some("effects"),
        at: &["path"],
        owner: Owner::Effect,
    },
    Sealed {
        list: Some("effects"),
        at: &["key"],
        owner: Owner::Effect,
    },
    Sealed {
        list: Some("effects"),
        at: &["value"],
        owner: Owner::Effect,
    },
    Sealed {
        list: Some("effects"),
        at: &["fields"],
        owner: Owner::Effect,
    },
    Sealed {
        list: Some("effects"),
        at: &["derivations"],
        owner: Owner::Effect,
    },
];

/// The members of one owner, taken out of a record: each as a JSON pointer
/// into the record and its value, in the order of the table.
pub(super) type Taken = Vec<(String, Value)>;

/// A record split in two: the record with its content taken out, and the
/// content by owner.
pub(super) struct Split {
    /// The record as a JSON object, its content taken out.
    pub(super) skeleton: Value,
    pub(super) pieces: BTreeMap<String, (KeySubject, Taken)>,
}

/// Every owner whose key sealing `record` takes.
///
/// # Errors
/// As [`settled_items`].
pub(super) fn owners(record: &LogRecord) -> Result<Vec<KeySubject>, String> {
    let settled = settled_items(record)?;
    let mut found: BTreeMap<String, KeySubject> = BTreeMap::new();
    for sealed in &SEALED {
        for index in 0..entries(record, sealed.list) {
            let owner = owner_of(record, &settled, sealed.owner, index);
            found.entry(owner.name()).or_insert(owner);
        }
    }
    Ok(found.into_values().collect())
}

/// Take out of `record` every member the table names, by owner.
///
/// # Errors
/// As [`settled_items`].
pub(super) fn split(record: &LogRecord) -> Result<Split, String> {
    let settled = settled_items(record)?;
    let mut skeleton = serde_json::to_value(record).expect("a log record is serializable");
    let mut pieces: BTreeMap<String, (KeySubject, Taken)> = BTreeMap::new();
    for sealed in &SEALED {
        for index in 0..entries(record, sealed.list) {
            let mut path: Vec<String> = Vec::new();
            if let Some(list) = sealed.list {
                path.push(list.to_owned());
                path.push(index.to_string());
            }
            path.extend(sealed.at.iter().map(|step| (*step).to_owned()));
            let Some(value) = take(&mut skeleton, &path) else {
                continue;
            };
            let owner = owner_of(record, &settled, sealed.owner, index);
            pieces
                .entry(owner.name())
                .or_insert_with(|| (owner, Vec::new()))
                .1
                .push((pointer(&path), value));
        }
    }
    Ok(Split { skeleton, pieces })
}

/// The item each envelope settled on, by the envelope's index; `None` for a
/// type declaration. The receipt lists the items first, one for each
/// envelope that is not a type declaration, in the envelopes' order.
///
/// # Errors
/// A receipt that names fewer items than there are such envelopes: the
/// record could not say whose its content is, and is not sealed.
fn settled_items(record: &LogRecord) -> Result<Vec<Option<KeySubject>>, String> {
    let mut items = record
        .receipt
        .settled
        .iter()
        .filter_map(|settled| match settled {
            RecordedSettled::Item { item_id, .. } => Some(item_id),
            RecordedSettled::Type { .. } => None,
        });
    let owners = record
        .batch
        .iter()
        .map(|envelope| match envelope.target {
            RecordedTarget::Type { .. } => Ok(None),
            _ => items
                .next()
                .map(|item| Some(KeySubject::Item(item.clone())))
                .ok_or_else(|| {
                    format!(
                        "record {} has more envelopes than items it settled on",
                        record.position
                    )
                }),
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(owners)
}

/// Put `value` back at `at` in `record`.
///
/// # Errors
/// Why it cannot go there: the pointer is not one the table makes, it
/// names a place the record does not have, or something already stands
/// there.
pub(super) fn put_back(record: &mut Value, at: &str, value: Value) -> Result<(), String> {
    let steps: Vec<&str> = at
        .strip_prefix('/')
        .ok_or_else(|| format!("`{at}` is not a member's pointer"))?
        .split('/')
        .collect();
    let named = SEALED.iter().any(|sealed| match sealed.list {
        None => steps == sealed.at,
        Some(list) => {
            steps.len() == sealed.at.len() + 2
                && steps[0] == list
                && steps[1].parse::<usize>().is_ok()
                && steps[2..] == *sealed.at
        }
    });
    if !named {
        return Err(format!("`{at}` is not a member that is sealed"));
    }
    let (last, parents) = steps.split_last().expect("a pointer has a step");
    let parent = walk(record, parents)
        .and_then(Value::as_object_mut)
        .ok_or_else(|| format!("`{at}` names a place the record does not have"))?;
    if parent.contains_key(*last) {
        return Err(format!("`{at}` is already in the clear"));
    }
    parent.insert((*last).to_owned(), value);
    Ok(())
}

/// How many entries of `list` the table walks; one for the record itself.
fn entries(record: &LogRecord, list: Option<&str>) -> usize {
    match list {
        None => 1,
        Some("batch") => record.batch.len(),
        Some("attribution") => record.attribution.len(),
        Some("effects") => record.effects.len(),
        Some(other) => unreachable!("the table names no list `{other}`"),
    }
}

fn owner_of(
    record: &LogRecord,
    settled: &[Option<KeySubject>],
    owner: Owner,
    index: usize,
) -> KeySubject {
    let envelope = |index: usize| {
        settled
            .get(index)
            .cloned()
            .flatten()
            .unwrap_or(KeySubject::Tenant)
    };
    match owner {
        Owner::Tenant => KeySubject::Tenant,
        Owner::Envelope => envelope(index),
        Owner::Effect => match record.effects.get(index) {
            Some(
                RecordedEffect::PutNode { item_id, .. }
                | RecordedEffect::DeleteNode { item_id, .. }
                | RecordedEffect::PutKeyedNode { item_id, .. }
                | RecordedEffect::PutEdge { item_id, .. }
                | RecordedEffect::DeleteStructure { item_id, .. },
            ) => KeySubject::Item(item_id.clone()),
            Some(RecordedEffect::PutType { .. }) | None => KeySubject::Tenant,
        },
        Owner::End(end) => {
            let named = match record.batch.get(index).map(|envelope| &envelope.target) {
                Some(RecordedTarget::Ends { from, to, .. }) => match (end, from, to) {
                    (End::From, RecordedRef::KeyRef(by), _)
                    | (End::To, _, RecordedRef::KeyRef(by)) => Some(by),
                    _ => None,
                },
                _ => None,
            };
            named
                .and_then(|by| {
                    record.batch.iter().position(|envelope| {
                        matches!(&envelope.target, RecordedTarget::Key { type_, key, .. }
                            if *type_ == by.type_ && *key == by.key)
                    })
                })
                .map_or_else(|| envelope(index), envelope)
        }
    }
}

/// Remove the member at `path` from `record`, when it is there.
fn take(record: &mut Value, path: &[String]) -> Option<Value> {
    let (last, parents) = path.split_last()?;
    let parents: Vec<&str> = parents.iter().map(String::as_str).collect();
    walk(record, &parents)?.as_object_mut()?.remove(last)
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

fn pointer(path: &[String]) -> String {
    path.iter().fold(String::new(), |mut text, step| {
        text.push('/');
        text.push_str(step);
        text
    })
}
