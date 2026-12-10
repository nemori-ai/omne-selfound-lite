//! Reads of structure: the types of the domain as they stand.
//!
//! A type is kept under its number and its fields under theirs; a caller
//! sees names. This module is where a kept type becomes the shape a caller
//! reads: field numbers dropped, end types by name, and beside it how many
//! current items have the type.

use engram_contract::{
    ErrorCode, FieldDeclaration, FieldName, FieldType as WireFieldType, Position, TypeDeclaration,
    TypeKind as WireTypeKind, TypeListResult, TypeName,
};
use engram_kernel::{BUILT_IN, FieldType, Schema, TypeDecl, TypeKind};

use crate::ports::StateView;
use crate::read::{ReadError, not_reached};
use crate::record::{RecordedType, kernel_type};
use crate::state::{self, ItemKind};

fn kept_wrong(what: &str) -> ReadError {
    ReadError::new(
        ErrorCode::Maintenance,
        format!("a declared type holds {what} the contract does not admit"),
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
    kept: &RecordedType,
) -> Result<TypeDeclaration, ReadError> {
    let schema = state::schema(view).await?;
    let count = state::type_count(view, kept.number).await?;
    described(&schema, &kernel_type(kept), count)
}

/// How many current text items and media items there are. Every path is
/// looked at once, a page of keys at a time.
async fn built_in_counts(view: &dyn StateView) -> Result<(u64, u64), ReadError> {
    let (mut texts, mut media) = (0u64, 0u64);
    let mut after = None;
    loop {
        let page = state::path_page(view, "", after.as_ref()).await?;
        let last = page.len() < state::SCAN_PAGE;
        for (path, reference) in page {
            match reference.kind {
                ItemKind::Text => texts += 1,
                ItemKind::Media => media += 1,
            }
            after = Some(path);
        }
        if last {
            return Ok((texts, media));
        }
    }
}

/// The types of the domain as they stand: the two built-in ones, then the
/// declared ones in name order, each with its current count.
pub async fn list_types(
    view: &dyn StateView,
    at_least: Option<&Position>,
) -> Result<TypeListResult, ReadError> {
    let position = view.watermark();
    if let Some(requested) = not_reached(&position, at_least) {
        return Ok(TypeListResult::NotCaughtUp {
            requested,
            watermark: position,
        });
    }
    let schema = state::schema(view).await?;
    let (texts, media) = built_in_counts(view).await?;
    let mut types = vec![built_in("text", texts)?, built_in("media", media)?];
    for decl in &schema.types {
        let count = state::type_count(view, decl.number).await?;
        types.push(described(&schema, decl, count)?);
    }
    Ok(TypeListResult::Served {
        types,
        schema_version: schema.version,
        position,
    })
}
