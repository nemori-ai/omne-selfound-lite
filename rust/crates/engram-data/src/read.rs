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
    pub(crate) fn new(code: ErrorCode, message: impl Into<String>) -> Self {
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
    read_text_range(state, path, None, None, at_least)
}

/// Read the text at a path, optionally narrowed to a byte-closed range.
///
/// Both ends are inclusive. Supplying one end without the other, start after
/// end, an end at or past the body size, or an end inside a character is
/// refused with `range_invalid`.
pub fn read_text_range(
    state: &CurrentState,
    path: &Path,
    start: Option<u64>,
    end: Option<u64>,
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
            ItemKind::Text => {
                let body = item.body.clone().unwrap_or_default();
                let size = body.len() as u64;
                let (slice, range) = match (start, end) {
                    (None, None) => (body, None),
                    (Some(start), Some(end)) => {
                        if start > end {
                            return Err(ReadError::new(
                                ErrorCode::RangeInvalid,
                                format!("start {start} is after end {end}"),
                            ));
                        }
                        if end >= size {
                            return Err(ReadError::new(
                                ErrorCode::RangeInvalid,
                                format!("end {end} is at or past the size {size}"),
                            ));
                        }
                        if !body.is_char_boundary(start as usize)
                            || !body.is_char_boundary(end as usize + 1)
                        {
                            return Err(ReadError::new(
                                ErrorCode::RangeInvalid,
                                "the range does not fall on character boundaries",
                            ));
                        }
                        (
                            body[start as usize..=end as usize].to_owned(),
                            Some(engram_contract::ByteRange { start, end }),
                        )
                    }
                    _ => {
                        return Err(ReadError::new(
                            ErrorCode::InvalidRequest,
                            "start and end must be supplied together",
                        ));
                    }
                };
                Ok(TextReadResult::Served {
                    item: TextItem {
                        body: slice,
                        item_id: item.item_id.clone(),
                        path: item.path.clone(),
                        version: item.version.clone(),
                    },
                    range,
                    size: Some(size),
                    position: state.watermark.clone(),
                })
            }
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

/// The media metadata read. Admission is watermark, item, kind.
pub fn stat_media(
    state: &CurrentState,
    path: &Path,
    at_least: Option<&Position>,
) -> Result<engram_contract::MediaStatResult, ReadError> {
    use engram_contract::{MediaItem, MediaItemMediaType, MediaStatResult, MediaStatResultActual};
    if let Some(requested) = not_caught_up(state, at_least) {
        return Ok(MediaStatResult::NotCaughtUp {
            requested,
            watermark: state.watermark.clone(),
        });
    }
    match state.item_at(path) {
        None => Ok(MediaStatResult::NotFound { path: path.clone() }),
        Some((_, item)) => match item.kind {
            ItemKind::Text => Ok(MediaStatResult::WrongKind {
                actual: MediaStatResultActual::Text,
            }),
            ItemKind::Media => {
                let media = item.media.as_ref().ok_or_else(|| {
                    ReadError::new(
                        ErrorCode::Maintenance,
                        "a media item carries no media metadata",
                    )
                })?;
                Ok(MediaStatResult::Served {
                    item: MediaItem {
                        digest: engram_contract::Digest::try_from(media.digest.clone()).map_err(
                            |error| ReadError::new(ErrorCode::Maintenance, error.to_string()),
                        )?,
                        item_id: item.item_id.clone(),
                        media_type: MediaItemMediaType::try_from(media.media_type.clone())
                            .map_err(|error| {
                                ReadError::new(ErrorCode::Maintenance, error.to_string())
                            })?,
                        path: item.path.clone(),
                        size: media.size,
                        title: media.title.clone(),
                        version: item.version.clone(),
                    },
                    position: state.watermark.clone(),
                })
            }
        },
    }
}

/// Resolve a byte range to a content URL. The bytes never travel through
/// this face.
pub fn read_media_range(
    state: &CurrentState,
    path: &Path,
    start: u64,
    end: u64,
    at_least: Option<&Position>,
    content_base: &str,
    max_range_bytes: u64,
) -> Result<engram_contract::MediaRangeResult, ReadError> {
    use engram_contract::{
        MediaRangeResult, MediaRangeResultActual, MediaRangeResultMediaType, MediaRangeResultUrl,
    };
    if let Some(requested) = not_caught_up(state, at_least) {
        return Ok(MediaRangeResult::NotCaughtUp {
            requested,
            watermark: state.watermark.clone(),
        });
    }
    let (_, item) = match state.item_at(path) {
        None => return Ok(MediaRangeResult::NotFound { path: path.clone() }),
        Some(found) => found,
    };
    if item.kind == ItemKind::Text {
        return Ok(MediaRangeResult::WrongKind {
            actual: MediaRangeResultActual::Text,
        });
    }
    let media = item.media.as_ref().ok_or_else(|| {
        ReadError::new(
            ErrorCode::Maintenance,
            "a media item carries no media metadata",
        )
    })?;
    if start > end {
        return Err(ReadError::new(
            ErrorCode::RangeInvalid,
            format!("start {start} is after end {end}"),
        ));
    }
    if end >= media.size {
        return Err(ReadError::new(
            ErrorCode::RangeInvalid,
            format!("end {end} is at or past the size {}", media.size),
        ));
    }
    let length = end - start + 1;
    if length > max_range_bytes {
        return Err(ReadError::new(
            ErrorCode::RangeTooLarge,
            format!("the range is {length} bytes; the limit is {max_range_bytes}"),
        ));
    }
    Ok(MediaRangeResult::Served {
        url: MediaRangeResultUrl::try_from(format!("{content_base}/content/{}", media.digest))
            .map_err(|error| ReadError::new(ErrorCode::Internal, error.to_string()))?,
        start,
        end,
        size: media.size,
        digest: engram_contract::Digest::try_from(media.digest.clone())
            .map_err(|error| ReadError::new(ErrorCode::Maintenance, error.to_string()))?,
        media_type: MediaRangeResultMediaType::try_from(media.media_type.clone())
            .map_err(|error| ReadError::new(ErrorCode::Maintenance, error.to_string()))?,
        position: state.watermark.clone(),
    })
}
