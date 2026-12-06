//! The read face.
//!
//! Admission order is grant (at the boundary), watermark, item, kind. Every
//! collection leaves through a bounded shape: total and partial are always
//! present, and a limit above the ceiling is refused, never truncated.

use engram_contract::{
    ErrorCode, ItemListResult, ItemSummary, ItemSummaryKind, Path, Position, TextItem,
    TextReadResult, TextReadResultActual,
};

use crate::current::{CurrentState, ItemKind};

/// The default page size when the caller does not name one.
pub const DEFAULT_LIMIT: u64 = 50;
/// The largest page size the face accepts.
pub const MAX_LIMIT: u64 = 200;

#[derive(Debug)]
pub struct ReadError {
    pub code: ErrorCode,
    pub message: String,
}

impl ReadError {
    fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

fn not_caught_up(state: &CurrentState, at_least: Option<&Position>) -> Option<Position> {
    let requested = at_least?;
    (requested.0 > state.watermark.0).then(|| requested.clone())
}

pub fn read_text(
    state: &CurrentState,
    path: &Path,
    at_least: Option<&Position>,
) -> Result<TextReadResult, ReadError> {
    if let Some(requested) = not_caught_up(state, at_least) {
        return Ok(TextReadResult::NotCaughtUp {
            requested,
            watermark: state.watermark.clone(),
        });
    }
    match state.item_at(path) {
        None => Ok(TextReadResult::NotFound { path: path.clone() }),
        Some((_, item)) => match item.kind {
            ItemKind::Media => Ok(TextReadResult::WrongKind {
                actual: TextReadResultActual::Media,
            }),
            ItemKind::Text => Ok(TextReadResult::Served {
                item: TextItem {
                    body: item.body.clone().unwrap_or_default(),
                    item_id: item.item_id.clone(),
                    path: item.path.clone(),
                    version: item.version.clone(),
                },
                position: state.watermark.clone(),
            }),
        },
    }
}

pub fn list_items(
    state: &CurrentState,
    prefix: &str,
    kind: Option<ItemKind>,
    cursor: Option<&Path>,
    limit: Option<u64>,
    at_least: Option<&Position>,
) -> Result<ItemListResult, ReadError> {
    if let Some(requested) = not_caught_up(state, at_least) {
        return Ok(ItemListResult::NotCaughtUp {
            requested,
            watermark: state.watermark.clone(),
        });
    }
    let limit = limit.unwrap_or(DEFAULT_LIMIT);
    if limit == 0 || limit > MAX_LIMIT {
        return Err(ReadError::new(
            ErrorCode::LimitTooLarge,
            format!("the limit is {limit}; it must be between 1 and {MAX_LIMIT}"),
        ));
    }
    let after = cursor.map(|cursor| String::from(cursor.clone()));

    let mut items = Vec::new();
    let mut total = 0u64;
    let mut next: Option<Path> = None;
    let mut partial = false;

    for (path, reference) in &state.items_by_path {
        let text = path.to_string();
        if !text.starts_with(prefix) {
            continue;
        }
        if let Some(filter) = kind
            && reference.kind != filter
        {
            continue;
        }
        total += 1;
        if let Some(after) = &after
            && &text <= after
        {
            continue;
        }
        if items.len() as u64 == limit {
            partial = true;
            continue;
        }
        items.push(ItemSummary {
            item_id: reference.item_id.clone(),
            kind: match reference.kind {
                ItemKind::Text => ItemSummaryKind::Text,
                ItemKind::Media => ItemSummaryKind::Media,
            },
            path: path.clone(),
            version: reference.version.clone(),
        });
        next = Some(path.clone());
    }
    if !partial {
        next = None;
    }

    Ok(ItemListResult::Served {
        items,
        total,
        partial,
        next,
        position: state.watermark.clone(),
    })
}
