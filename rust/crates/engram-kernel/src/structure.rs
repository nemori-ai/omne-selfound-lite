//! Nodes and edges: how a write of structure is judged.
//!
//! A node is addressed by its declared type and a key the caller chose; an
//! edge by its declared type and its two ends. An address names at most one
//! current item: writing it again writes that item's next version, and the
//! value given replaces the one it had. An edge's ends are items that are
//! current when the edge is judged, of the types the edge's declaration
//! admits; an item that is still an end of a current edge cannot be
//! deleted, so no current edge hangs.
//!
//! One element reports at most one refusal, in the order of the rows of the
//! totalization table: the type, the key, the fields, the ends, the claim,
//! and only then what the address holds.

use engram_contract::{ErrorCode, ItemId, Version};

use crate::constraint;
use crate::decide::{Attempt, Session, Settles, Wanted, bump, held_by_edges, misread};
use crate::kinds::Read;
use crate::schema::{BUILT_IN, reserved_name};
use crate::shape;
use crate::{
    Citation, Derivation, DerivationClaim, FieldType, FieldValue, ItemValue, ItemView, Ref, Schema,
    TypeDecl, TypeKind, Violation,
};

/// The most bytes a node's key may have.
pub const KEY_BYTES: usize = 256;

/// A node write as its kind read it.
#[derive(Clone, Debug)]
pub(crate) struct NodeWrite {
    pub node_type: String,
    pub key: String,
    /// The identifier the node takes if this write creates it.
    pub minted: ItemId,
    pub fields: Vec<(String, FieldValue)>,
    pub claim: Option<DerivationClaim>,
    /// The version of the node this write was worked out against, when it
    /// says: the write is refused unless that version is current.
    pub based_on: Option<Version>,
}

/// An edge write as its kind read it.
#[derive(Clone, Debug)]
pub(crate) struct EdgeWrite {
    pub edge_type: String,
    pub from: Ref,
    pub to: Ref,
    /// The identifier the edge takes if this write creates it.
    pub minted: ItemId,
    pub fields: Vec<(String, FieldValue)>,
    pub claim: Option<DerivationClaim>,
}

/// A deletion of an item named by its identifier.
#[derive(Clone, Debug)]
pub(crate) struct Drop {
    pub item_id: ItemId,
    pub based_on: Option<Version>,
}

fn refuse(code: ErrorCode, message: String) -> Violation {
    Violation {
        index: 0,
        code,
        path: None,
        message,
        details: Vec::new(),
        rule: None,
    }
}

fn with(mut violation: Violation, key: &str, value: String) -> Violation {
    violation.details.push((key.to_owned(), value));
    violation
}

/// The declared type of a name and kind, or the refusal that lists the
/// declared types of that kind.
fn declared<'a>(schema: &'a Schema, name: &str, kind: TypeKind) -> Result<&'a TypeDecl, Violation> {
    schema
        .find(name)
        .filter(|decl| decl.kind == kind)
        .ok_or_else(|| {
            let (what, tool) = match kind {
                TypeKind::Node => ("node", "nodes"),
                TypeKind::Edge => ("edge", "edges"),
            };
            let mut names: Vec<&str> = schema
                .types
                .iter()
                .filter(|decl| decl.kind == kind && !reserved_name(&decl.name))
                .map(|decl| decl.name.as_str())
                .collect();
            names.sort_unstable();
            with(
                refuse(
                    ErrorCode::TypeNotFound,
                    format!("`{name}` is not a declared {what} type; declare it before writing {tool} of it"),
                ),
                "declared",
                names.join(", "),
            )
        })
}

/// Whether a text is an RFC 3339 timestamp: a date, `T`, a time with
/// optional fractions of a second, and `Z` or an offset.
pub(crate) fn is_timestamp(text: &str) -> bool {
    fn number(bytes: &[u8]) -> Option<u32> {
        bytes.iter().try_fold(0u32, |value, byte| {
            byte.is_ascii_digit()
                .then(|| value * 10 + u32::from(byte - b'0'))
        })
    }
    let bytes = text.as_bytes();
    if bytes.len() < 20 || !bytes.is_ascii() {
        return false;
    }
    let (date, rest) = bytes.split_at(10);
    let shaped = date[4] == b'-' && date[7] == b'-' && matches!(rest[0], b'T' | b't');
    let (Some(year), Some(month), Some(day)) =
        (number(&date[..4]), number(&date[5..7]), number(&date[8..]))
    else {
        return false;
    };
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    let time = &rest[1..];
    // Twenty bytes or more leave at least nine for the time and its zone.
    if !shaped || day == 0 || day > days || time[2] != b':' || time[5] != b':' {
        return false;
    }
    let (Some(hour), Some(minute), Some(second)) =
        (number(&time[..2]), number(&time[3..5]), number(&time[6..8]))
    else {
        return false;
    };
    if hour > 23 || minute > 59 || second > 60 {
        return false;
    }
    let mut zone = &time[8..];
    if let Some(fraction) = zone.strip_prefix(b".") {
        let digits = fraction
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if digits == 0 {
            return false;
        }
        zone = &fraction[digits..];
    }
    match zone {
        [b'Z' | b'z'] => true,
        [b'+' | b'-', offset @ ..] if offset.len() == 5 && offset[2] == b':' => {
            matches!(
                (number(&offset[..2]), number(&offset[3..])),
                (Some(hours), Some(minutes)) if hours <= 23 && minutes <= 59
            )
        }
        _ => false,
    }
}

fn type_word(value: FieldType) -> &'static str {
    match value {
        FieldType::Text => "text",
        FieldType::Integer => "integer",
        FieldType::Number => "number",
        FieldType::Boolean => "boolean",
        FieldType::Time => "time",
    }
}

/// The fields of a node or an edge as its declared type admits them, under
/// the fields' numbers and in the order of those numbers: no field the type
/// does not declare, each value of its declared type, every required field
/// there. The one check both kinds of structure share.
fn conform(
    decl: &TypeDecl,
    given: &[(String, FieldValue)],
) -> Result<Vec<(u64, FieldValue)>, Violation> {
    let mut fields = Vec::with_capacity(given.len());
    for (index, (name, _)) in given.iter().enumerate() {
        if given[..index].iter().any(|(earlier, _)| earlier == name) {
            return Err(refuse(
                ErrorCode::InvalidRequest,
                format!("the field `{name}` is given twice"),
            ));
        }
    }
    let names = || {
        decl.fields
            .iter()
            .map(|field| field.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    for (name, _) in given {
        if !decl.fields.iter().any(|field| &field.name == name) {
            return Err(with(
                refuse(
                    ErrorCode::FieldUndeclared,
                    format!("`{}` declares no field `{name}`", decl.name),
                ),
                "declared",
                names(),
            ));
        }
    }
    for (name, value) in given {
        let Some(field) = decl.fields.iter().find(|field| &field.name == name) else {
            continue;
        };
        let fits = match (field.value, value) {
            (FieldType::Text, FieldValue::Text(_))
            | (FieldType::Integer, FieldValue::Integer(_))
            | (FieldType::Number, FieldValue::Number(_))
            | (FieldType::Boolean, FieldValue::Boolean(_)) => true,
            (FieldType::Time, FieldValue::Time(moment)) => is_timestamp(moment),
            _ => false,
        };
        if !fits {
            let expected = type_word(field.value);
            return Err(with(
                refuse(
                    ErrorCode::FieldType,
                    format!("the field `{name}` is declared as {expected}"),
                ),
                "expected",
                expected.to_owned(),
            ));
        }
        fields.push((field.number, value.clone()));
    }
    let missing: Vec<&str> = decl
        .fields
        .iter()
        .filter(|field| field.required && !given.iter().any(|(name, _)| name == &field.name))
        .map(|field| field.name.as_str())
        .collect();
    if !missing.is_empty() {
        return Err(with(
            refuse(
                ErrorCode::FieldMissing,
                format!("`{}` requires {}", decl.name, missing.join(", ")),
            ),
            "missing",
            missing.join(", "),
        ));
    }
    fields.sort_by_key(|(number, _)| *number);
    Ok(fields)
}

/// The provenance a node or an edge carries after this write: one record
/// when a claim was made, none otherwise. The count, then that no citation
/// names a part of a body there is none of, then each source as for a
/// derived text.
fn provenance(
    session: &Session,
    claim: Option<&DerivationClaim>,
) -> Result<Result<Vec<Derivation>, Violation>, Wanted> {
    let Some(claim) = claim else {
        return Ok(Ok(Vec::new()));
    };
    let limit = session.model().limits.sources_per_item;
    let total = claim.sources.len();
    if u64::try_from(total).map_or(true, |total| total > limit) {
        return Ok(Err(refuse(
            ErrorCode::TooManySources,
            format!("the item would cite {total} sources; the limit is {limit}"),
        )));
    }
    if claim.sources.iter().any(|source| source.at.is_some()) {
        return Ok(Err(refuse(
            ErrorCode::InvalidRequest,
            "a node or an edge has no body: a citation cannot say which part it supports with `at`"
                .to_owned(),
        )));
    }
    if let Err((code, message)) = session.ground(claim)? {
        return Ok(Err(refuse(code, message)));
    }
    Ok(Ok(vec![Derivation {
        kind: claim.kind.clone(),
        processor: claim.processor.clone(),
        span: None,
        citations: claim
            .sources
            .iter()
            .map(|source| Citation {
                item_id: source.item_id.clone(),
                version: source.version.clone(),
                range: source.range,
                at: None,
            })
            .collect(),
    }]))
}

/// What a write of `value` at an address comes to, given what the address
/// holds now.
fn written(
    current: Option<&ItemView>,
    value: ItemValue,
    minted: &ItemId,
    schema_version: u64,
    findings: Vec<Violation>,
) -> Settles {
    match current {
        Some(view) if view.value == value => Settles::Unchanged {
            item_id: view.item_id.clone(),
            version: view.version.clone(),
        },
        Some(view) => Settles::PutStruct {
            item_id: view.item_id.clone(),
            version: bump(&view.version),
            schema_version,
            value,
            findings,
        },
        None => Settles::PutStruct {
            item_id: minted.clone(),
            version: Version::from(std::num::NonZeroU64::MIN),
            schema_version,
            value,
            findings,
        },
    }
}

/// Write the node a declared type and a key name.
pub(crate) fn put_node(session: &Session, read: &Read) -> Attempt {
    let Read::Node(write) = read else {
        return Ok(Err(misread()));
    };
    let schema = session.schema()?;
    let decl = match declared(schema, &write.node_type, TypeKind::Node) {
        Ok(decl) => decl,
        Err(refused) => return Ok(Err(refused)),
    };
    if write.key.is_empty() || write.key.len() > KEY_BYTES || write.key.contains('\0') {
        return Ok(Err(refuse(
            ErrorCode::InvalidRequest,
            format!("a key is 1 to {KEY_BYTES} bytes and holds no zero byte"),
        )));
    }
    let fields = match conform(decl, &write.fields) {
        Ok(fields) => fields,
        Err(refused) => return Ok(Err(refused)),
    };
    let derivations = match provenance(session, write.claim.as_ref())? {
        Ok(derivations) => derivations,
        Err(refused) => return Ok(Err(refused)),
    };
    let current = session.known_key(decl.number, &write.key)?;
    if let Some(base) = &write.based_on {
        let standing = current.map(|view| view.version.get());
        if standing != Some(base.get()) {
            let now = standing.map_or_else(
                || "no current node has this key".to_owned(),
                |version| format!("the current version is {version}"),
            );
            return Ok(Err(refuse(
                ErrorCode::VersionConflict,
                format!("based on version {}; {now}", base.get()),
            )));
        }
    }
    let findings = session.covenant().judge(decl, &fields, None);
    let value = ItemValue::Node {
        type_number: decl.number,
        key: write.key.clone(),
        fields,
        derivations,
    };
    if current.is_some_and(|view| view.value != value)
        && let Some(kept) = crate::decide::kept_unchanged(session, &decl.name)
    {
        return Ok(Err(kept));
    }
    Ok(Ok(written(
        current,
        value,
        &write.minted,
        schema.version,
        findings,
    )))
}

/// The name of the node type a number stands for, for a refusal.
fn type_name(schema: &Schema, number: u64) -> &str {
    BUILT_IN
        .iter()
        .find(|(_, built_in)| *built_in == number)
        .map(|(name, _)| *name)
        .or_else(|| {
            schema
                .types
                .iter()
                .find(|decl| decl.number == number)
                .map(|decl| decl.name.as_str())
        })
        .unwrap_or("?")
}

/// The current item an end names and the number of its node type, or the
/// refusal that says which end names nothing. An edge is an item, but it
/// has no node type: number 0, which no declaration admits.
fn end(
    session: &Session,
    schema: &Schema,
    named: &Ref,
    which: &str,
) -> Result<Result<(ItemId, u64, ItemValue), Violation>, Wanted> {
    let nothing = || {
        with(
            refuse(
                ErrorCode::EndpointNotFound,
                format!("the `{which}` end names no current item"),
            ),
            "end",
            which.to_owned(),
        )
    };
    Ok(match named {
        Ref::Item(item_id) => match session.known_id(item_id)? {
            None => Err(nothing()),
            Some(view) => Ok((
                view.item_id.clone(),
                match &view.value {
                    ItemValue::Text { .. } => 1,
                    ItemValue::Media { .. } => 2,
                    ItemValue::Node { type_number, .. } => *type_number,
                    ItemValue::Edge { .. } => 0,
                },
                view.value.clone(),
            )),
        },
        Ref::Key { node_type, key } => {
            let Some(decl) = schema
                .find(node_type)
                .filter(|decl| decl.kind == TypeKind::Node)
            else {
                return Ok(Err(nothing()));
            };
            match session.known_key(decl.number, key)? {
                None => Err(nothing()),
                Some(view) => Ok((view.item_id.clone(), decl.number, view.value.clone())),
            }
        }
    })
}

/// The fields of an edge's end as a guard reads them: a node's by name;
/// a text or a media item has none a guard can read.
///
/// # Errors
/// A field of the node that a guard cannot hold, such as a time before the
/// first year its clock knows.
fn end_fields(schema: &Schema, value: &ItemValue) -> Result<constraint::Fields, String> {
    let ItemValue::Node {
        type_number,
        fields,
        ..
    } = value
    else {
        return Ok(constraint::Fields::new());
    };
    schema
        .types
        .iter()
        .find(|decl| decl.number == *type_number)
        .map_or_else(
            || Ok(constraint::Fields::new()),
            |decl| constraint::fields_of(decl, fields).map_err(|error| error.to_string()),
        )
}

/// Write the edge of a declared type between two ends.
pub(crate) fn put_edge(session: &Session, read: &Read) -> Attempt {
    let Read::Edge(write) = read else {
        return Ok(Err(misread()));
    };
    let schema = session.schema()?;
    let decl = match declared(schema, &write.edge_type, TypeKind::Edge) {
        Ok(decl) => decl,
        Err(refused) => return Ok(Err(refused)),
    };
    let fields = match conform(decl, &write.fields) {
        Ok(fields) => fields,
        Err(refused) => return Ok(Err(refused)),
    };
    let (from, from_type, from_value) = match end(session, schema, &write.from, "from")? {
        Ok(found) => found,
        Err(refused) => return Ok(Err(refused)),
    };
    let (to, to_type, to_value) = match end(session, schema, &write.to, "to")? {
        Ok(found) => found,
        Err(refused) => return Ok(Err(refused)),
    };
    for (which, held, admitted) in [("from", from_type, &decl.from), ("to", to_type, &decl.to)] {
        if !admitted.contains(&held) {
            let names: Vec<&str> = admitted
                .iter()
                .map(|number| type_name(schema, *number))
                .collect();
            let refused = refuse(
                ErrorCode::EndpointType,
                format!(
                    "the `{which}` end of `{}` must be one of: {}",
                    decl.name,
                    names.join(", ")
                ),
            );
            return Ok(Err(with(
                with(refused, "end", which.to_owned()),
                "admitted",
                names.join(", "),
            )));
        }
    }
    let derivations = match provenance(session, write.claim.as_ref())? {
        Ok(derivations) => derivations,
        Err(refused) => return Ok(Err(refused)),
    };
    let current = session.known_ends(decl.number, &from, &to)?;
    let covenant = session.covenant();
    let mut findings = if covenant.guards(&decl.name) {
        match end_fields(schema, &from_value)
            .and_then(|from_fields| Ok((from_fields, end_fields(schema, &to_value)?)))
        {
            Ok((from_fields, to_fields)) => {
                covenant.judge(decl, &fields, Some((&from_fields, &to_fields)))
            }
            Err(error) => covenant.unread(decl, &format!("an end does not read: {error}")),
        }
    } else {
        Vec::new()
    };
    // Another version of an edge that stands leaves the graph's shape as
    // it was; only a new edge is judged by it.
    if current.is_none() {
        findings.extend(shape::on_put(session, decl, &from, &to)?);
    }
    let value = ItemValue::Edge {
        type_number: decl.number,
        from,
        to,
        fields,
        derivations,
    };
    if current.is_some_and(|view| view.value != value)
        && let Some(kept) = crate::decide::kept_unchanged(session, &decl.name)
    {
        return Ok(Err(kept));
    }
    Ok(Ok(written(
        current,
        value,
        &write.minted,
        schema.version,
        findings,
    )))
}

/// Delete the node or the edge an identifier names, leaving its tombstone.
pub(crate) fn drop_item(session: &Session, read: &Read) -> Attempt {
    let Read::Drop(drop) = read else {
        return Ok(Err(misread()));
    };
    let Some(view) = session.known_id(&drop.item_id)? else {
        return Ok(Err(refuse(
            ErrorCode::NotFound,
            "the identifier names no current item".to_owned(),
        )));
    };
    if matches!(view.value, ItemValue::Text { .. } | ItemValue::Media { .. }) {
        return Ok(Err(refuse(
            ErrorCode::InvalidRequest,
            "a text or a media item is deleted by its path".to_owned(),
        )));
    }
    if let Some(base) = &drop.based_on
        && base.get() != view.version.get()
    {
        return Ok(Err(refuse(
            ErrorCode::VersionConflict,
            format!(
                "based on version {}; the current version is {}",
                base.get(),
                view.version.get()
            ),
        )));
    }
    let type_number = match &view.value {
        ItemValue::Node { type_number, .. } | ItemValue::Edge { type_number, .. } => *type_number,
        ItemValue::Text { .. } | ItemValue::Media { .. } => 0,
    };
    let schema = session.schema()?;
    if let Some(decl) = schema.types.iter().find(|decl| decl.number == type_number)
        && let Some(kept) = crate::decide::kept_unchanged(session, &decl.name)
    {
        return Ok(Err(kept));
    }
    let findings = match &view.value {
        ItemValue::Node {
            type_number, key, ..
        } => {
            let edges = session.edge_count(&view.item_id)?;
            if edges > 0 {
                return Ok(Err(held_by_edges(None, edges)));
            }
            shape::on_drop_node(session, *type_number, key)
        }
        ItemValue::Edge {
            type_number,
            from,
            to,
            ..
        } => match schema.types.iter().find(|decl| decl.number == *type_number) {
            Some(decl) => shape::on_drop_edge(session, decl, &view.item_id, from, to)?,
            None => Vec::new(),
        },
        ItemValue::Text { .. } | ItemValue::Media { .. } => Vec::new(),
    };
    Ok(Ok(Settles::DropStruct {
        item_id: view.item_id.clone(),
        version: bump(&view.version),
        value: view.value.clone(),
        findings,
    }))
}

#[cfg(test)]
mod tests {
    use super::is_timestamp;

    /// Each accepted text stands at an edge of what RFC 3339 admits, and
    /// each refused one breaks exactly one of its rules.
    #[test]
    fn a_timestamp_is_a_date_a_time_and_a_zone() {
        for accepted in [
            "2026-01-02T03:04:05Z",
            "2026-01-02t03:04:05z",
            "2026-01-31T00:00:00Z",
            "2026-04-30T23:59:59Z",
            "2026-12-31T23:59:60Z",
            "2023-02-28T03:04:05Z",
            "2024-02-29T03:04:05Z",
            "2000-02-29T03:04:05Z",
            "2026-01-02T03:04:05.5Z",
            "2026-01-02T03:04:05.123456789+00:00",
            "2026-01-02T03:04:05+23:59",
            "2026-01-02T03:04:05-08:00",
        ] {
            assert!(is_timestamp(accepted), "{accepted} is a timestamp");
        }
        for refused in [
            "",
            "2026-01-02",
            "2026-01-02T03:04:05",
            "2026x01-02T03:04:05Z",
            "2026-01x02T03:04:05Z",
            "2026-01-02 03:04:05Z",
            "2o26-01-02T03:04:05Z",
            "2026-00-02T03:04:05Z",
            "2026-13-02T03:04:05Z",
            "2026-01-00T03:04:05Z",
            "2026-01-32T03:04:05Z",
            "2026-04-31T03:04:05Z",
            "2023-02-29T03:04:05Z",
            "1900-02-29T03:04:05Z",
            "2100-02-29T03:04:05Z",
            "2024-02-30T03:04:05Z",
            "2026-01-02T03x04:05Z",
            "2026-01-02T03:04x05Z",
            "2026-01-02T24:04:05Z",
            "2026-01-02T03:60:05Z",
            "2026-01-02T03:04:61Z",
            "2026-01-02T0a:04:05Z",
            "2026-01-02T03:04:05.Z",
            "2026-01-02T03:04:05.5",
            "2026-01-02T03:04:05ZZ",
            "2026-01-02T03:04:05+0100",
            "2026-01-02T03:04:05+01x00",
            "2026-01-02T03:04:05+24:00",
            "2026-01-02T03:04:05+01:60",
            "2026-01-02T03:04:05*01:00",
            "2026-01-02T03:04:05+01:00Z",
            "２０２６-01-02T03:04:05Z",
        ] {
            assert!(!is_timestamp(refused), "{refused} is not a timestamp");
        }
    }
}
