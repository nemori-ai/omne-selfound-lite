//! The registry of mutation kinds.
//!
//! An envelope names its kind and carries its payload as data. This is the
//! one place where a name becomes behaviour: an entry says which payload a
//! kind takes and which function judges it. A new kind is a new entry here;
//! nothing outside the kernel changes.
//!
//! The payload shapes below are also the canonical spelling of a request.
//! Their field order is what a request's fingerprint has been computed over
//! since the first release, so it is frozen: reordering a field, or writing
//! an absent claim as `null`, would make every recorded operation id answer
//! `conflict` instead of `replayed`.

use engram_contract::{Digest, ErrorCode, ItemId, Path, Version};
use serde::{Deserialize, Serialize};

use crate::decide::{
    Attempt, Session, declare_type, delete_item, erase_item, move_item, put_value,
};
use crate::revise::{Asked, EditWrite, Locator, edit_text};
use crate::schema::Declaration;
use crate::structure::{Drop, EdgeWrite, NodeWrite, drop_item, put_edge, put_node};
use crate::{
    ByteSpan, CitationClaim, DerivationClaim, Envelope, FieldType, FieldValue, MutationKind,
    Payload, RangeUnit, Ref, Resolved, SourceRange, Target, TypeKind, Violation,
};

/// One registered kind: its name on the wire and in the log, and the
/// function that judges an envelope of it.
#[derive(Debug)]
pub(crate) struct Kind {
    pub name: &'static str,
    pub id: MutationKind,
    pub attempt: fn(&Session, &Read) -> Attempt,
}

/// An envelope whose kind was found and whose payload was read as that
/// kind's: a write to the item at a path, or a declaration of a type.
#[derive(Clone, Debug)]
pub(crate) enum Read {
    Item(Resolved),
    Type(Declaration),
    Node(NodeWrite),
    Edge(EdgeWrite),
    Drop(Drop),
    Edit(EditWrite),
    Erase(EraseWrite),
}

/// An erase that names its item by identifier.
#[derive(Clone, Debug)]
pub(crate) struct EraseWrite {
    pub item_id: ItemId,
}

/// Delete an item: the one at a path, or the node or edge an identifier
/// names.
fn delete(session: &Session, read: &Read) -> Attempt {
    match read {
        Read::Drop(_) => drop_item(session, read),
        Read::Item(_)
        | Read::Type(_)
        | Read::Node(_)
        | Read::Edge(_)
        | Read::Edit(_)
        | Read::Erase(_) => delete_item(session, read),
    }
}

pub(crate) static KINDS: [Kind; 10] = [
    Kind {
        name: "text_put",
        id: MutationKind::TextPut,
        attempt: put_value,
    },
    Kind {
        name: "text_append",
        id: MutationKind::TextAppend,
        attempt: put_value,
    },
    Kind {
        name: "media_put",
        id: MutationKind::MediaPut,
        attempt: put_value,
    },
    Kind {
        name: "item_move",
        id: MutationKind::ItemMove,
        attempt: move_item,
    },
    Kind {
        name: "item_delete",
        id: MutationKind::ItemDelete,
        attempt: delete,
    },
    Kind {
        name: "type_declare",
        id: MutationKind::TypeDeclare,
        attempt: declare_type,
    },
    Kind {
        name: "node_put",
        id: MutationKind::NodePut,
        attempt: put_node,
    },
    Kind {
        name: "edge_put",
        id: MutationKind::EdgePut,
        attempt: put_edge,
    },
    Kind {
        name: "text_edit",
        id: MutationKind::TextEdit,
        attempt: edit_text,
    },
    Kind {
        name: "item_erase",
        id: MutationKind::ItemErase,
        attempt: erase_item,
    },
];

/// The registered entry of a kind.
#[cfg(test)]
pub(crate) fn of(kind: MutationKind) -> Option<&'static Kind> {
    KINDS.iter().find(|entry| entry.id == kind)
}

/// The names an envelope may carry as its kind.
pub fn kind_names() -> impl Iterator<Item = &'static str> {
    KINDS.iter().map(|entry| entry.name)
}

/// A payload as data. The variant order and the field order are the
/// canonical spelling of a request.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "form", rename_all = "snake_case", deny_unknown_fields)]
enum Form {
    Text {
        body: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        derivation: Option<Claim>,
        /// The item the writer says the path holds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item: Option<ItemId>,
    },
    TextAppend {
        addition: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        derivation: Option<Claim>,
    },
    Media {
        media_type: String,
        size: u64,
        digest: Digest,
        title: Option<String>,
    },
    Move {
        to: Path,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item: Option<ItemId>,
    },
    Delete {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item: Option<ItemId>,
    },
    Type {
        kind: Kindness,
        #[serde(default)]
        fields: Vec<FieldForm>,
        #[serde(default)]
        from: Vec<String>,
        #[serde(default)]
        to: Vec<String>,
    },
    Node {
        #[serde(default)]
        fields: Vec<Given>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        derivation: Option<Claim>,
    },
    Edge {
        #[serde(default)]
        fields: Vec<Given>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        derivation: Option<Claim>,
    },
    TextEdit {
        edits: Vec<EditForm>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        derivation: Option<Claim>,
    },
    Erase,
}

/// One edit as it is given: what it replaces, named in one of three ways,
/// and the text it puts there.
#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum EditForm {
    ByText { old_text: String, new_text: String },
    ByRange { range: Closed, new_text: String },
    AtPoint { before: u64, new_text: String },
}

/// A byte range with both ends inclusive.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Closed {
    start: u64,
    end: u64,
}

fn asked(edits: Vec<EditForm>) -> Vec<Asked> {
    edits
        .into_iter()
        .map(|edit| match edit {
            EditForm::ByText { old_text, new_text } => Asked {
                at: Locator::Text(old_text),
                text: new_text,
            },
            EditForm::ByRange { range, new_text } => Asked {
                at: Locator::Range {
                    start: range.start,
                    end: range.end,
                },
                text: new_text,
            },
            EditForm::AtPoint { before, new_text } => Asked {
                at: Locator::Before(before),
                text: new_text,
            },
        })
        .collect()
}

/// One field of a node or an edge as it is given: its name, the value type
/// it claims and the value.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Given {
    Text { name: String, value: String },
    Integer { name: String, value: i64 },
    Number { name: String, value: f64 },
    Boolean { name: String, value: bool },
    Time { name: String, value: String },
}

fn given(fields: Vec<Given>) -> Vec<(String, FieldValue)> {
    fields
        .into_iter()
        .map(|field| match field {
            Given::Text { name, value } => (name, FieldValue::Text(value)),
            Given::Integer { name, value } => (name, FieldValue::Integer(value)),
            Given::Number { name, value } => (name, FieldValue::Number(value)),
            Given::Boolean { name, value } => (name, FieldValue::Boolean(value)),
            Given::Time { name, value } => (name, FieldValue::Time(value)),
        })
        .collect()
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kindness {
    Node,
    Edge,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FieldForm {
    name: String,
    value: ValueForm,
    #[serde(default)]
    required: bool,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ValueForm {
    Text,
    Integer,
    Number,
    Boolean,
    Time,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Claim {
    kind: String,
    processor: String,
    sources: Vec<Cited>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cited {
    item_id: ItemId,
    version: Version,
    range: Option<Ranged>,
    at: Option<Spanned>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Spanned {
    start: u64,
    end: u64,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ranged {
    unit: Unit,
    start: u64,
    end: u64,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Unit {
    Bytes,
    Ms,
    Pages,
}

/// A request as its fingerprint spells it: what was asked, and nothing the
/// server minted.
#[derive(Serialize)]
struct Request<'a> {
    kind: &'a str,
    path: &'a Path,
    payload: &'a Form,
    based_on: &'a Option<Version>,
}

/// A declaration as its fingerprint spells it.
#[derive(Serialize)]
struct TypeRequest<'a> {
    kind: &'a str,
    #[serde(rename = "type")]
    name: &'a str,
    payload: &'a Form,
}

/// An end of an edge as a fingerprint spells it.
#[derive(Serialize)]
#[serde(untagged)]
enum EndRequest<'a> {
    Item {
        id: &'a ItemId,
    },
    Key {
        #[serde(rename = "type")]
        node_type: &'a str,
        key: &'a str,
    },
}

impl<'a> From<&'a Ref> for EndRequest<'a> {
    fn from(end: &'a Ref) -> Self {
        match end {
            Ref::Item(id) => Self::Item { id },
            Ref::Key { node_type, key } => Self::Key { node_type, key },
        }
    }
}

/// A write of structure, or a deletion by identifier, as its fingerprint
/// spells it. The minted identifier is not part of what was asked.
#[derive(Serialize)]
#[serde(untagged)]
enum StructRequest<'a> {
    Node {
        kind: &'a str,
        #[serde(rename = "type")]
        node_type: &'a str,
        key: &'a str,
        payload: &'a Form,
        // Absent unless the write names one, so the requests that never did
        // keep the fingerprint they always had.
        #[serde(skip_serializing_if = "Option::is_none")]
        based_on: &'a Option<Version>,
    },
    Edge {
        kind: &'a str,
        #[serde(rename = "type")]
        edge_type: &'a str,
        from: EndRequest<'a>,
        to: EndRequest<'a>,
        payload: &'a Form,
    },
    Item {
        kind: &'a str,
        item: &'a ItemId,
        payload: &'a Form,
        based_on: &'a Option<Version>,
    },
}

/// Content an envelope depends on: bytes that must already be stored under
/// this digest, at this size, for the write to be judged at all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContentNeed {
    pub digest: Digest,
    pub size: u64,
}

fn refusal(envelope: &Envelope, message: String) -> Violation {
    Violation {
        index: 0,
        code: ErrorCode::InvalidRequest,
        path: envelope.path().cloned(),
        message,
        details: Vec::new(),
        rule: None,
    }
}

/// Look the envelope's kind up and read its payload as that kind's form.
fn read(envelope: &Envelope) -> Result<(&'static Kind, Form), Violation> {
    let Some(entry) = KINDS.iter().find(|entry| entry.name == envelope.kind) else {
        let known: Vec<&str> = kind_names().collect();
        return Err(refusal(
            envelope,
            format!(
                "`{}` is not a mutation kind; the kinds are {}",
                envelope.kind,
                known.join(", ")
            ),
        ));
    };
    let form: Form = serde_json::from_value(envelope.payload.clone()).map_err(|error| {
        refusal(
            envelope,
            format!("the payload of `{}` does not read: {error}", entry.name),
        )
    })?;
    if entry.id == MutationKind::ItemErase && matches!(envelope.target, Target::Type { .. }) {
        return Err(Violation {
            index: 0,
            code: ErrorCode::NotFound,
            path: None,
            message: "the address holds no item".to_owned(),
            details: Vec::new(),
            rule: None,
        });
    }
    let fits = match (entry.id, &form) {
        (MutationKind::TextPut, Form::Text { .. })
        | (MutationKind::TextAppend, Form::TextAppend { .. })
        | (MutationKind::MediaPut, Form::Media { .. })
        | (MutationKind::ItemMove, Form::Move { .. }) => {
            matches!(envelope.target, Target::Path { .. })
        }
        (MutationKind::ItemDelete, Form::Delete { .. }) => {
            matches!(envelope.target, Target::Path { .. } | Target::Item { .. })
        }
        (MutationKind::TypeDeclare, Form::Type { .. }) => {
            matches!(envelope.target, Target::Type { .. })
        }
        (MutationKind::NodePut, Form::Node { .. }) => {
            matches!(envelope.target, Target::Key { .. })
        }
        (MutationKind::EdgePut, Form::Edge { .. }) => {
            matches!(envelope.target, Target::Ends { .. })
        }
        (MutationKind::TextEdit, Form::TextEdit { .. }) => {
            matches!(envelope.target, Target::Item { .. })
        }
        (MutationKind::ItemErase, Form::Erase) => {
            matches!(envelope.target, Target::Path { .. } | Target::Item { .. })
        }
        _ => false,
    };
    if !fits {
        return Err(refusal(
            envelope,
            format!(
                "the payload's form or the target is not the one `{}` takes",
                entry.name
            ),
        ));
    }
    Ok((entry, form))
}

/// A claim as the session judges it. An interval that runs backwards is
/// refused here: no accepted write records one.
fn claimed(
    envelope: &Envelope,
    claim: Option<Claim>,
) -> Result<Option<DerivationClaim>, Violation> {
    let Some(claim) = claim else {
        return Ok(None);
    };
    let reversed = || refusal(envelope, "an interval's start is after its end".to_owned());
    let mut sources = Vec::with_capacity(claim.sources.len());
    for cited in claim.sources {
        let range = match cited.range {
            Some(range) => Some(
                SourceRange::new(
                    match range.unit {
                        Unit::Bytes => RangeUnit::Bytes,
                        Unit::Ms => RangeUnit::Ms,
                        Unit::Pages => RangeUnit::Pages,
                    },
                    range.start,
                    range.end,
                )
                .ok_or_else(reversed)?,
            ),
            None => None,
        };
        let at = match cited.at {
            Some(at) => Some(ByteSpan::new(at.start, at.end).ok_or_else(reversed)?),
            None => None,
        };
        sources.push(CitationClaim {
            item_id: cited.item_id,
            version: cited.version,
            range,
            at,
        });
    }
    Ok(Some(DerivationClaim {
        kind: claim.kind,
        processor: claim.processor,
        sources,
    }))
}

/// A declaration as the session judges it.
fn declared(
    name: &str,
    kind: Kindness,
    fields: Vec<FieldForm>,
    from: Vec<String>,
    to: Vec<String>,
) -> Declaration {
    Declaration {
        name: name.to_owned(),
        kind: match kind {
            Kindness::Node => TypeKind::Node,
            Kindness::Edge => TypeKind::Edge,
        },
        fields: fields
            .into_iter()
            .map(|field| {
                let value = match field.value {
                    ValueForm::Text => FieldType::Text,
                    ValueForm::Integer => FieldType::Integer,
                    ValueForm::Number => FieldType::Number,
                    ValueForm::Boolean => FieldType::Boolean,
                    ValueForm::Time => FieldType::Time,
                };
                (field.name, value, field.required)
            })
            .collect(),
        from,
        to,
    }
}

/// The payload of a kind that writes the item at a path.
fn payload(envelope: &Envelope, form: Form) -> Result<Payload, Violation> {
    Ok(match form {
        Form::Text {
            body, derivation, ..
        } => Payload::Text {
            body,
            derivation: claimed(envelope, derivation)?,
        },
        Form::TextAppend {
            addition,
            derivation,
        } => Payload::TextAppend {
            addition,
            derivation: claimed(envelope, derivation)?,
        },
        Form::Media {
            media_type,
            size,
            digest,
            title,
        } => Payload::Media {
            media_type,
            size,
            digest,
            title,
        },
        Form::Move { to, .. } => Payload::Move { to },
        Form::Delete { .. } => Payload::Delete,
        Form::Erase => Payload::Erase,
        Form::Node { .. } | Form::Edge { .. } | Form::Type { .. } | Form::TextEdit { .. } => {
            return Err(refusal(
                envelope,
                "this kind does not target a path".to_owned(),
            ));
        }
    })
}

/// The envelope as the session judges it: its kind found, its payload read.
/// A form goes with one shape of target; a deletion goes with two, a path
/// or an identifier.
pub(crate) fn resolve(envelope: &Envelope) -> Result<(&'static Kind, Read), Violation> {
    let (entry, form) = read(envelope)?;
    let read = match (form, &envelope.target) {
        (Form::Erase, Target::Item { item_id }) => Read::Erase(EraseWrite {
            item_id: item_id.clone(),
        }),
        (Form::Delete { item }, Target::Item { item_id }) => {
            if item.is_some_and(|named| &named != item_id) {
                return Err(refusal(
                    envelope,
                    "the deletion names one item to delete and another it was based on".to_owned(),
                ));
            }
            Read::Drop(Drop {
                item_id: item_id.clone(),
                based_on: envelope.based_on.clone(),
            })
        }
        (
            Form::Node { fields, derivation },
            Target::Key {
                node_type,
                key,
                item_id,
            },
        ) => Read::Node(NodeWrite {
            node_type: node_type.clone(),
            key: key.clone(),
            minted: item_id.clone(),
            fields: given(fields),
            claim: claimed(envelope, derivation)?,
            based_on: envelope.based_on.clone(),
        }),
        (Form::Node { .. }, _) => {
            return Err(refusal(envelope, "a node write targets a key".to_owned()));
        }
        (
            Form::Edge { fields, derivation },
            Target::Ends {
                edge_type,
                from,
                to,
                item_id,
            },
        ) => Read::Edge(EdgeWrite {
            edge_type: edge_type.clone(),
            from: from.clone(),
            to: to.clone(),
            minted: item_id.clone(),
            fields: given(fields),
            claim: claimed(envelope, derivation)?,
        }),
        (Form::Edge { .. }, _) => {
            return Err(refusal(
                envelope,
                "an edge write targets two ends".to_owned(),
            ));
        }
        (
            Form::Type {
                kind,
                fields,
                from,
                to,
            },
            Target::Type { name },
        ) => Read::Type(declared(name, kind, fields, from, to)),
        (Form::Type { .. }, _) => {
            return Err(refusal(envelope, "a declaration targets a type".to_owned()));
        }
        (Form::TextEdit { edits, derivation }, Target::Item { item_id }) => Read::Edit(EditWrite {
            item_id: item_id.clone(),
            based_on: envelope.based_on.clone(),
            edits: asked(edits),
            claim: claimed(envelope, derivation)?,
        }),
        (Form::TextEdit { .. }, _) => {
            return Err(refusal(
                envelope,
                "a text edit targets an item by its identifier".to_owned(),
            ));
        }
        (form, Target::Path { path, item_id }) => Read::Item(Resolved {
            kind: entry.id,
            item_id: item_id.clone(),
            path: path.clone(),
            expects: match &form {
                Form::Text { item, .. } | Form::Move { item, .. } | Form::Delete { item } => {
                    item.clone()
                }
                _ => None,
            },
            payload: payload(envelope, form)?,
            based_on: envelope.based_on.clone(),
            attribution: envelope.attribution.clone(),
        }),
        (_, _) => return Err(refusal(envelope, "this kind targets a path".to_owned())),
    };
    Ok((entry, read))
}

/// The request an envelope makes, in the spelling its fingerprint is taken
/// over. Two envelopes asking for the same thing spell the same bytes,
/// whoever asked and whichever identifier the server minted.
pub fn canonical_request(envelope: &Envelope) -> Result<String, Violation> {
    let (entry, form) = read(envelope)?;
    let spelled = match &envelope.target {
        Target::Path { path, .. } => serde_json::to_string(&Request {
            kind: entry.name,
            path,
            payload: &form,
            based_on: &envelope.based_on,
        }),
        Target::Type { name } => serde_json::to_string(&TypeRequest {
            kind: entry.name,
            name,
            payload: &form,
        }),
        Target::Key { node_type, key, .. } => serde_json::to_string(&StructRequest::Node {
            kind: entry.name,
            node_type,
            key,
            payload: &form,
            based_on: &envelope.based_on,
        }),
        Target::Ends {
            edge_type,
            from,
            to,
            ..
        } => serde_json::to_string(&StructRequest::Edge {
            kind: entry.name,
            edge_type,
            from: from.into(),
            to: to.into(),
            payload: &form,
        }),
        Target::Item { item_id } => serde_json::to_string(&StructRequest::Item {
            kind: entry.name,
            item: item_id,
            payload: &form,
            based_on: &envelope.based_on,
        }),
    };
    spelled.map_err(|error| refusal(envelope, format!("the request does not serialize: {error}")))
}

/// The stored content this envelope cannot be judged without. An envelope
/// that does not read needs none: the session refuses it by name.
pub fn content_needs(envelope: &Envelope) -> Vec<ContentNeed> {
    match read(envelope) {
        Ok((_, Form::Media { digest, size, .. })) => vec![ContentNeed { digest, size }],
        Ok(_) | Err(_) => Vec::new(),
    }
}
