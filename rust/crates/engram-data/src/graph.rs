//! Reads of structure: the types of the domain as they stand, one node or
//! edge, and the nodes of a type.
//!
//! A type is kept under its number and its fields under theirs; a caller
//! sees names. This module is where what is kept becomes the shape a caller
//! reads: numbers turned back into names, and beside a type how many
//! current items have it. Every read here answers from one view of current
//! state; only an earlier version of a node or an edge is fetched from the
//! log. Walking along edges is in [`crate::walk`].

use engram_contract::{
    ErrorCode, Field, FieldDeclaration, FieldName, FieldType as WireFieldType, GraphItem,
    GraphItemKind, ItemId, NodeKey, NodeListResult, NodeReadResult, NodeRef, NodeSummary, Position,
    Timestamp, TypeDeclaration, TypeKind as WireTypeKind, TypeListResult, TypeName, Version,
};
use engram_kernel::{BUILT_IN, FieldType, Schema, TypeDecl, TypeKind, reserved_name};

use crate::lineage;
use crate::offset;
use crate::place;
use crate::ports::StateView;
use crate::read::{DEFAULT_LIMIT, MAX_LIMIT, ReadError, Source, not_reached, past_structure};
use crate::record::{RecordedFieldValue, RecordedType, kernel_type};
use crate::scope::ReadScope;
use crate::state::{self, ItemKind};
use crate::structure::{self, StructEntry, StructKind};

/// The most citations a node read shows; `sources_total` counts them all.
pub const SOURCES_PER_NODE: usize = 5;

fn kept_wrong(what: &str) -> ReadError {
    ReadError::new(
        ErrorCode::Maintenance,
        format!("current state holds {what} the contract does not admit"),
    )
}

fn type_name(name: &str) -> Result<TypeName, ReadError> {
    TypeName::try_from(name).map_err(|_| kept_wrong("a name"))
}

/// The name of the type a number stands for, built-in or declared.
pub(crate) fn type_name_of(schema: &Schema, number: u64) -> Result<TypeName, ReadError> {
    let name = BUILT_IN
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
        .ok_or_else(|| {
            ReadError::new(
                ErrorCode::Maintenance,
                format!("current state holds no type numbered {number}"),
            )
        })?;
    type_name(name)
}

/// A declared type as a caller reads it.
/// Describe one declared type with its current count, as the read face shows it.
///
/// # Errors
/// State metadata could not be converted into the contract shape.
pub fn describe_type(
    schema: &Schema,
    decl: &TypeDecl,
    count: u64,
) -> Result<TypeDeclaration, ReadError> {
    described(schema, decl, count)
}

/// Convert one live structure entry into its contract [`GraphItem`] shape.
///
/// # Errors
/// A type or field name was missing from `schema` or invalid.
pub fn graph_item_of(
    schema: &Schema,
    item_id: &ItemId,
    entry: &StructEntry,
) -> Result<GraphItem, ReadError> {
    graph_item(schema, item_id, entry)
}

fn described(schema: &Schema, decl: &TypeDecl, count: u64) -> Result<TypeDeclaration, ReadError> {
    let fields = decl
        .fields
        .iter()
        .map(|field| {
            Ok(FieldDeclaration {
                name: FieldName::try_from(field.name.as_str())
                    .map_err(|_| kept_wrong("a field name"))?,
                value: match field.value {
                    FieldType::Text => WireFieldType::Text,
                    FieldType::Integer => WireFieldType::Integer,
                    FieldType::Number => WireFieldType::Number,
                    FieldType::Boolean => WireFieldType::Boolean,
                    FieldType::Time => WireFieldType::Time,
                },
                required: Some(field.required),
            })
        })
        .collect::<Result<Vec<_>, ReadError>>()?;
    let ends = |numbers: &[u64]| {
        numbers
            .iter()
            .map(|number| type_name_of(schema, *number))
            .collect::<Result<Vec<_>, ReadError>>()
    };
    Ok(TypeDeclaration {
        kind: match decl.kind {
            TypeKind::Node => WireTypeKind::Node,
            TypeKind::Edge => WireTypeKind::Edge,
        },
        name: type_name(&decl.name)?,
        fields,
        from: ends(&decl.from)?,
        to: ends(&decl.to)?,
        count,
        builtin: false,
    })
}

fn built_in(name: &str, count: u64) -> Result<TypeDeclaration, ReadError> {
    Ok(TypeDeclaration {
        kind: WireTypeKind::Node,
        name: type_name(name)?,
        fields: Vec::new(),
        from: Vec::new(),
        to: Vec::new(),
        count,
        builtin: true,
    })
}

/// A type a declaration left standing, as a caller reads it now: its end
/// types by the names current state has for them, and its current count.
pub async fn type_as_it_stands(
    view: &dyn StateView,
    domain: &str,
    kept: &RecordedType,
) -> Result<TypeDeclaration, ReadError> {
    let schema = state::schema(view, domain).await?;
    let count = state::type_count(view, domain, kept.number).await?;
    described(&schema, &kernel_type(kept), count)
}

/// How many current text items and media items there are. Every path is
/// looked at once, a page of keys at a time.
async fn built_in_counts(view: &dyn StateView, scope: &ReadScope) -> Result<(u64, u64), ReadError> {
    let (mut texts, mut media) = (0u64, 0u64);
    let mut after = None;
    loop {
        let page = state::path_page(view, scope.domain(), "", after.as_ref()).await?;
        let last = page.len() < state::SCAN_PAGE;
        for (path, reference) in page {
            if scope.sees_item(reference.kind, &path) {
                match reference.kind {
                    ItemKind::Text => texts += 1,
                    ItemKind::Media => media += 1,
                }
            }
            after = Some(path);
        }
        if last {
            return Ok((texts, media));
        }
    }
}

/// The types of the domain as they stand: the two built-in ones, then the
/// declared ones in name order, each with its current count. The built-in
/// counts are of the items the caller sees; a declared type the caller
/// does not see is not listed.
pub async fn list_types(
    view: &dyn StateView,
    scope: &ReadScope,
    at_least: Option<&Position>,
) -> Result<TypeListResult, ReadError> {
    let position = view.watermark();
    if let Some(requested) = not_reached(&position, at_least) {
        return Ok(TypeListResult::NotCaughtUp {
            requested,
            watermark: position,
        });
    }
    let schema = state::schema(view, scope.domain()).await?;
    let (texts, media) = built_in_counts(view, scope).await?;
    let mut types = vec![built_in("text", texts)?, built_in("media", media)?];
    for decl in schema
        .types
        .iter()
        .filter(|decl| scope.sees_type(&decl.name))
    {
        let count = state::type_count(view, scope.domain(), decl.number).await?;
        types.push(described(&schema, decl, count)?);
    }
    Ok(TypeListResult::Served {
        types,
        schema_version: schema.version,
        position,
    })
}

/// The declared type of a name and kind, or the refusal that lists the
/// declared types of that kind.
pub(crate) fn declared<'a>(
    schema: &'a Schema,
    name: &str,
    kind: TypeKind,
) -> Result<&'a TypeDecl, ReadError> {
    schema
        .find(name)
        .filter(|decl| decl.kind == kind && !reserved_name(&decl.name))
        .ok_or_else(|| {
            let what = match kind {
                TypeKind::Node => "node",
                TypeKind::Edge => "edge",
            };
            let mut names: Vec<&str> = schema
                .types
                .iter()
                .filter(|decl| decl.kind == kind && !reserved_name(&decl.name))
                .map(|decl| decl.name.as_str())
                .collect();
            names.sort_unstable();
            let known = if names.is_empty() {
                format!("no {what} type is declared")
            } else {
                format!("the declared {what} types are: {}", names.join(", "))
            };
            ReadError::new(
                ErrorCode::TypeNotFound,
                format!("`{name}` is not a declared {what} type; {known}"),
            )
        })
}

/// The fields of a kept node or edge under the names their type declares.
fn named_fields(schema: &Schema, entry: &StructEntry) -> Result<Vec<Field>, ReadError> {
    let decl = schema
        .types
        .iter()
        .find(|decl| decl.number == entry.type_number)
        .ok_or_else(|| kept_wrong("a node or an edge of a type that is not declared"))?;
    entry
        .fields
        .iter()
        .map(|kept| {
            let number = match kept {
                RecordedFieldValue::Text { field, .. }
                | RecordedFieldValue::Integer { field, .. }
                | RecordedFieldValue::Number { field, .. }
                | RecordedFieldValue::Boolean { field, .. }
                | RecordedFieldValue::Time { field, .. } => *field,
            };
            let name = decl
                .fields
                .iter()
                .find(|field| field.number == number)
                .and_then(|field| FieldName::try_from(field.name.as_str()).ok())
                .ok_or_else(|| kept_wrong("a field its type does not declare"))?;
            Ok(match kept {
                RecordedFieldValue::Text { value, .. } => Field::Text {
                    name,
                    value: value.clone(),
                },
                RecordedFieldValue::Integer { value, .. } => Field::Integer {
                    name,
                    value: *value,
                },
                RecordedFieldValue::Number { value, .. } => Field::Number {
                    name,
                    value: *value,
                },
                RecordedFieldValue::Boolean { value, .. } => Field::Boolean {
                    name,
                    value: *value,
                },
                RecordedFieldValue::Time { value, .. } => Field::Time {
                    name,
                    value: Timestamp::try_from(value.as_str())
                        .map_err(|_| kept_wrong("a time that is not a timestamp"))?,
                },
            })
        })
        .collect()
}

/// One version of a node or an edge as a caller reads it.
fn graph_item(
    schema: &Schema,
    item_id: &ItemId,
    entry: &StructEntry,
) -> Result<GraphItem, ReadError> {
    let key = entry
        .key
        .as_deref()
        .map(NodeKey::try_from)
        .transpose()
        .map_err(|_| kept_wrong("a key"))?;
    Ok(GraphItem {
        item_id: item_id.clone(),
        kind: kind_of(entry),
        type_: type_name_of(schema, entry.type_number)?,
        key,
        from: entry.from.clone(),
        to: entry.to.clone(),
        version: entry.version.clone(),
        schema_version: entry.schema_version,
        fields: named_fields(schema, entry)?,
    })
}

fn kind_of(entry: &StructEntry) -> GraphItemKind {
    match entry.kind {
        StructKind::Node => GraphItemKind::Node,
        StructKind::Edge => GraphItemKind::Edge,
    }
}

/// Where an identifier's item stands now, for a read addressed by it.
struct Standing {
    latest: Version,
    deleted: bool,
}

/// Read one node or edge: a node by its type and key, or a node or an edge
/// by its identifier, at `version` when one is given.
///
/// A version is read by identifier. A type that is not a declared node type
/// is refused by name; an address nothing current stands at is not found;
/// an identifier whose item was deleted answers with the version the
/// deletion left, and its earlier versions still read.
pub async fn read_node(
    source: &Source<'_>,
    node: &NodeRef,
    version: Option<&Version>,
    at_least: Option<&Position>,
) -> Result<NodeReadResult, ReadError> {
    let view = source.view;
    let position = view.watermark();
    if let Some(requested) = not_reached(&position, at_least) {
        return Ok(NodeReadResult::NotCaughtUp {
            requested,
            watermark: position,
        });
    }
    let schema = state::schema(view, source.scope.domain()).await?;
    let not_found = || NodeReadResult::NotFound { node: node.clone() };
    let (item_id, entry, standing) = match node {
        NodeRef::KeyRef(by_key) => {
            if version.is_some() {
                return Err(ReadError::new(
                    ErrorCode::InvalidRequest,
                    "a version is read by identifier: name the node as {id} to read one",
                ));
            }
            source.scope.admit_type(&by_key.type_)?;
            let decl = declared(&schema, &by_key.type_, TypeKind::Node)?;
            let Some(item_id) =
                structure::node_in(view, source.scope.domain(), decl.number, &by_key.key).await?
            else {
                return Ok(not_found());
            };
            let entry = structure::entry(view, &item_id)
                .await?
                .filter(|entry| !entry.deleted)
                .ok_or_else(|| kept_wrong("a key that leads to no current node"))?;
            (item_id, entry, None)
        }
        NodeRef::ItemRef(by_id) => {
            // A node or an edge the caller may not read is not there.
            let Some(latest) = structure::entry(view, &by_id.id).await? else {
                if let Some(mark) = state::erased(view, &by_id.id).await?
                    && mark.domain == source.scope.domain()
                {
                    return Err(place::erased_answer(&by_id.id, &mark));
                }
                return Ok(not_found());
            };
            if !source.scope.sees(view, &by_id.id).await? {
                return Ok(not_found());
            }
            let standing = Standing {
                latest: latest.version.clone(),
                deleted: latest.deleted,
            };
            let wanted = version.unwrap_or(&latest.version);
            let entry = if wanted.get() == latest.version.get() {
                if latest.deleted {
                    return Ok(NodeReadResult::Deleted {
                        item_id: by_id.id.clone(),
                        kind: kind_of(&latest),
                        version: latest.version,
                        position,
                    });
                }
                latest
            } else {
                // Versions run from 1 to the latest: a version past the
                // latest has no row, and one before it has none only when a
                // reclaim removed it.
                let Some(row) = structure::row(view, &by_id.id, wanted).await? else {
                    if wanted.get() < latest.version.get()
                        && let Some(through) = state::earliest(view).await?
                    {
                        return Err(crate::place::history_expired(&by_id.id, wanted, &through));
                    }
                    return Ok(not_found());
                };
                past_structure(source.log, source.keyring, source.tenant, &by_id.id, &row).await?
            };
            (by_id.id.clone(), entry, Some(standing))
        }
    };
    let (sources_total, sources) =
        lineage::first_sources(view, source.scope, &entry.derivations, SOURCES_PER_NODE).await?;
    Ok(NodeReadResult::Served {
        item: graph_item(&schema, &item_id, &entry)?,
        latest_version: standing.as_ref().map(|standing| standing.latest.clone()),
        deleted: standing.map(|standing| standing.deleted),
        sources_total,
        sources,
        position,
    })
}

/// List the current nodes of a declared node type in key order: the keys
/// that start with `prefix`, after the key `cursor`, at most `limit`.
/// `total` counts every current node of the type.
pub async fn list_nodes(
    view: &dyn StateView,
    scope: &ReadScope,
    type_name: &str,
    prefix: Option<&str>,
    cursor: Option<&str>,
    limit: Option<u64>,
    at_least: Option<&Position>,
) -> Result<NodeListResult, ReadError> {
    let position = view.watermark();
    if let Some(requested) = not_reached(&position, at_least) {
        return Ok(NodeListResult::NotCaughtUp {
            requested,
            watermark: position,
        });
    }
    let limit = limit.unwrap_or(DEFAULT_LIMIT);
    if limit == 0 || limit > MAX_LIMIT {
        return Err(ReadError::new(
            ErrorCode::LimitTooLarge,
            format!("the limit is {limit}; it must be between 1 and {MAX_LIMIT}"),
        ));
    }
    scope.admit_type(type_name)?;
    let schema = state::schema(view, scope.domain()).await?;
    let decl = declared(&schema, type_name, TypeKind::Node)?;

    // One row more than the page shows whether more nodes remain.
    let page = offset::bound(limit);
    let mut rows = structure::node_page_in(
        view,
        scope.domain(),
        decl.number,
        prefix.unwrap_or(""),
        cursor,
        page.saturating_add(1),
    )
    .await?;
    let partial = rows.len() > page;
    rows.truncate(page);
    let mut nodes = Vec::with_capacity(rows.len());
    for (key, item_id) in rows {
        let entry = structure::entry(view, &item_id)
            .await?
            .filter(|entry| !entry.deleted)
            .ok_or_else(|| kept_wrong("a key that leads to no current node"))?;
        nodes.push(NodeSummary {
            item_id,
            key: NodeKey::try_from(key).map_err(|_| kept_wrong("a key"))?,
            version: entry.version,
        });
    }
    let next = partial
        .then(|| nodes.last().map(|node| node.key.clone()))
        .flatten();
    Ok(NodeListResult::Served {
        nodes,
        total: state::type_count(view, scope.domain(), decl.number).await?,
        partial,
        next,
        position,
    })
}
