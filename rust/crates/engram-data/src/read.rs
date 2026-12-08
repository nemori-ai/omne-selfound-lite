//! The read face.
//!
//! Admission order is grant (at the boundary), watermark, address, kind.
//! Every read of one item takes an [`Address`] and goes through [`locate`];
//! the value of a past version is then fetched from the log at the position
//! its row names, and checked before it is served. Every collection leaves
//! through a bounded shape: total and partial are always present, and a
//! limit above the ceiling is refused, never truncated.

use std::sync::RwLock;

use engram_contract::{
    ErrorCode, ItemHistoryResult, ItemHistoryResultKind, ItemId, ItemListResult, ItemSummary,
    ItemSummaryKind, Origin, Path, Position, TenantId, TextItem, TextReadResult,
    TextReadResultActual, Version, VersionEntry, VersionEntryChange,
};

use crate::current::{Change, CurrentState, ItemKind, StoredItem, VersionRow};
use crate::lineage;
use crate::locate::{Address, Located, locate};
use crate::offset;
use crate::ports::LogStore;
use crate::record::{RecordedEffect, RecordedValue};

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

/// What a read of one item reads from: the tenant's current state, and its
/// log for the values of past versions.
pub struct Source<'a> {
    pub tenant: &'a TenantId,
    pub state: &'a RwLock<CurrentState>,
    pub log: &'a dyn LogStore,
}

// The log is a trait object with no Debug of its own.
impl std::fmt::Debug for Source<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Source")
            .field("tenant", self.tenant)
            .finish_non_exhaustive()
    }
}

/// The position a read asked for, when the state has not reached it yet.
pub(crate) fn not_caught_up(state: &CurrentState, at_least: Option<&Position>) -> Option<Position> {
    not_reached(&state.watermark, at_least)
}

/// The position a read asked for, when `watermark` has not reached it yet.
/// Every read's position gate is this one comparison.
pub(crate) fn not_reached(watermark: &Position, at_least: Option<&Position>) -> Option<Position> {
    let requested = at_least?;
    (requested.0 > watermark.0).then(|| requested.clone())
}

fn maintenance(message: impl Into<String>) -> ReadError {
    ReadError::new(ErrorCode::Maintenance, message)
}

/// Where the value of an admitted version is.
enum Held {
    Now(RecordedValue),
    At(VersionRow),
}

/// One version of one item, admitted for reading.
struct Target {
    item_id: ItemId,
    path: Path,
    version: Version,
    kind: ItemKind,
    held: Held,
    /// The item's latest version, when the address named the item rather
    /// than a path. Only then does the reply say how far the item moved on.
    latest: Option<Version>,
    /// Whether the item's latest version is a tombstone.
    deleted: bool,
    position: Position,
}

impl Target {
    /// `latest_version` and `deleted` travel together, and only for reads
    /// addressed by item id.
    fn progress(&self) -> (Option<Version>, Option<bool>) {
        (
            self.latest.clone(),
            self.latest.as_ref().map(|_| self.deleted),
        )
    }
}

/// The version a deletion left, as a read answers it.
struct Tombstone {
    item_id: ItemId,
    version: Version,
    path: Path,
    kind: ItemKind,
    position: Position,
}

enum Admitted {
    NotCaughtUp {
        requested: Position,
        watermark: Position,
    },
    Absent,
    Tombstone(Tombstone),
    Found(Box<Target>),
}

pub(crate) fn current_value(item: &StoredItem) -> Result<RecordedValue, ReadError> {
    match item.kind {
        ItemKind::Text => Ok(RecordedValue::Text {
            body: item.body.clone().unwrap_or_default(),
            derivations: item.derivations.clone(),
        }),
        ItemKind::Media => {
            let media = item
                .media
                .as_ref()
                .ok_or_else(|| maintenance("a media item carries no media metadata"))?;
            Ok(RecordedValue::Media {
                media_type: media.media_type.clone(),
                size: media.size,
                digest: media.digest.clone(),
                title: media.title.clone(),
            })
        }
    }
}

/// Watermark, then address. The state lock is released before this returns,
/// so fetching a past value never holds it: the log is append-only and the
/// record at a row's position does not change.
fn admit(
    source: &Source<'_>,
    address: &Address,
    at_least: Option<&Position>,
) -> Result<Admitted, ReadError> {
    let state = source
        .state
        .read()
        .map_err(|_| ReadError::new(ErrorCode::Internal, "the current state lock is poisoned"))?;
    if let Some(requested) = not_caught_up(&state, at_least) {
        return Ok(Admitted::NotCaughtUp {
            requested,
            watermark: state.watermark.clone(),
        });
    }
    let by_item = matches!(address, Address::Item { .. });
    let target = match locate(&state, address) {
        Located::Absent => return Ok(Admitted::Absent),
        Located::Tombstone { item_id, row, kind } => {
            return Ok(Admitted::Tombstone(Tombstone {
                item_id: item_id.clone(),
                version: row.version.clone(),
                path: row.path.clone(),
                kind,
                position: state.watermark.clone(),
            }));
        }
        Located::Live(item) => Target {
            item_id: item.item_id.clone(),
            path: item.path.clone(),
            version: item.version.clone(),
            kind: item.kind,
            held: Held::Now(current_value(item)?),
            latest: by_item.then(|| item.version.clone()),
            deleted: false,
            position: state.watermark.clone(),
        },
        Located::Past {
            item_id,
            row,
            kind,
            latest,
            deleted,
        } => Target {
            item_id: item_id.clone(),
            path: row.path.clone(),
            version: row.version.clone(),
            kind,
            held: Held::At(row.clone()),
            latest: Some(latest),
            deleted,
            position: state.watermark.clone(),
        },
    };
    Ok(Admitted::Found(Box::new(target)))
}

/// The value of a past version, from the log.
///
/// The row says at which position the version was committed. The record
/// there must sit at that position, match its checksum and carry this
/// item's node at this version; anything else is refused by name. A read
/// never answers with an empty value or with another version's value.
pub fn past_value(
    log: &dyn LogStore,
    tenant: &TenantId,
    item_id: &ItemId,
    row: &VersionRow,
) -> Result<RecordedValue, ReadError> {
    let at = row.position.0;
    let record = log
        .read(tenant, row.position.clone(), 1)
        .map_err(|error| maintenance(format!("cannot read the log at {at}: {error:?}")))?
        .into_iter()
        .next()
        .ok_or_else(|| maintenance(format!("the log has no record at {at}")))?;
    if record.position != at {
        return Err(maintenance(format!(
            "expected the record at {at}, found {}",
            record.position
        )));
    }
    if !record.checksum_matches() {
        return Err(maintenance(format!("record {at} fails its checksum")));
    }
    record
        .effects
        .into_iter()
        .find_map(|effect| match effect {
            RecordedEffect::PutNode {
                item_id: id,
                version,
                value,
                ..
            } if &id == item_id && version.get() == row.version.get() => Some(value),
            _ => None,
        })
        .ok_or_else(|| {
            maintenance(format!(
                "record {at} does not carry version {} of the item",
                row.version.get()
            ))
        })
}

fn value_of(source: &Source<'_>, target: &Target) -> Result<RecordedValue, ReadError> {
    match &target.held {
        Held::Now(value) => Ok(value.clone()),
        Held::At(row) => past_value(source.log, source.tenant, &target.item_id, row),
    }
}

/// What a `not_found` reply echoes: the address as the caller spelled it.
fn echo(address: &Address) -> (Option<Path>, Option<ItemId>, Option<Version>) {
    match address {
        Address::Path(path) => (Some(path.clone()), None, None),
        Address::Item { item_id, version } => (None, Some(item_id.clone()), version.clone()),
    }
}

pub fn read_text(
    source: &Source<'_>,
    address: &Address,
    at_least: Option<&Position>,
) -> Result<TextReadResult, ReadError> {
    read_text_range(source, address, None, None, at_least)
}

/// Read the text at an address, optionally narrowed to a byte-closed range.
///
/// Both ends are inclusive. Supplying one end without the other, start after
/// end, an end at or past the body size, or an end inside a character is
/// refused with `range_invalid`.
pub fn read_text_range(
    source: &Source<'_>,
    address: &Address,
    start: Option<u64>,
    end: Option<u64>,
    at_least: Option<&Position>,
) -> Result<TextReadResult, ReadError> {
    let target = match admit(source, address, at_least)? {
        Admitted::NotCaughtUp {
            requested,
            watermark,
        } => {
            return Ok(TextReadResult::NotCaughtUp {
                requested,
                watermark,
            });
        }
        Admitted::Absent => {
            let (path, item_id, version) = echo(address);
            return Ok(TextReadResult::NotFound {
                path,
                item_id,
                version,
            });
        }
        // An item's kind never changes, so it is judged before the version.
        Admitted::Tombstone(tombstone) if tombstone.kind == ItemKind::Media => {
            return Ok(TextReadResult::WrongKind {
                actual: TextReadResultActual::Media,
            });
        }
        Admitted::Tombstone(tombstone) => {
            return Ok(TextReadResult::Deleted {
                item_id: tombstone.item_id,
                version: tombstone.version,
                path: tombstone.path,
                position: tombstone.position,
            });
        }
        Admitted::Found(target) => target,
    };
    if target.kind == ItemKind::Media {
        return Ok(TextReadResult::WrongKind {
            actual: TextReadResultActual::Media,
        });
    }
    let RecordedValue::Text { body, derivations } = value_of(source, &target)? else {
        return Err(maintenance("a text version holds no text"));
    };
    let size = offset::wire(body.len());
    let (slice, range) = match (start, end) {
        (None, None) => (body, None),
        (Some(start), Some(end)) => {
            validate_range(start, end, size)?;
            // The bounds were checked above, so a miss here is a boundary.
            let Some(slice) = offset::closed_slice(&body, start, end) else {
                return Err(ReadError::new(
                    ErrorCode::RangeInvalid,
                    "the range does not fall on character boundaries",
                ));
            };
            (
                slice.to_owned(),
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
    let (latest_version, deleted) = target.progress();
    Ok(TextReadResult::Served {
        item: TextItem {
            body: slice,
            item_id: target.item_id,
            path: target.path,
            version: target.version,
        },
        range,
        size: Some(size),
        deleted,
        latest_version,
        // No write records provenance yet, so every value is original.
        origin: lineage::origin(&derivations),
        sources_total: offset::wire(
            derivations
                .iter()
                .map(|derivation| derivation.citations.len())
                .sum(),
        ),
        position: target.position,
    })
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
        if offset::wire(items.len()) == limit {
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
            origin: state
                .items
                .get(&reference.item_id)
                .map_or(Origin::Original, |item| lineage::origin(&item.derivations)),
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

/// A byte-closed range must be ordered and inside the body. Both callers
/// share this one rule, so text and media refuse the same shapes.
fn validate_range(start: u64, end: u64, size: u64) -> Result<(), ReadError> {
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
    Ok(())
}

/// The media a version holds, once kind and value are settled.
struct MediaVersion {
    target: Target,
    media_type: String,
    size: u64,
    digest: engram_contract::Digest,
    title: Option<String>,
}

enum MediaAdmitted {
    NotCaughtUp {
        requested: Position,
        watermark: Position,
    },
    Absent,
    Text,
    Tombstone(Tombstone),
    Found(Box<MediaVersion>),
}

/// The admission both media reads share: watermark, address, kind, value.
fn admit_media(
    source: &Source<'_>,
    address: &Address,
    at_least: Option<&Position>,
) -> Result<MediaAdmitted, ReadError> {
    let target = match admit(source, address, at_least)? {
        Admitted::NotCaughtUp {
            requested,
            watermark,
        } => {
            return Ok(MediaAdmitted::NotCaughtUp {
                requested,
                watermark,
            });
        }
        Admitted::Absent => return Ok(MediaAdmitted::Absent),
        Admitted::Tombstone(tombstone) if tombstone.kind == ItemKind::Text => {
            return Ok(MediaAdmitted::Text);
        }
        Admitted::Tombstone(tombstone) => return Ok(MediaAdmitted::Tombstone(tombstone)),
        Admitted::Found(target) => *target,
    };
    if target.kind == ItemKind::Text {
        return Ok(MediaAdmitted::Text);
    }
    let RecordedValue::Media {
        media_type,
        size,
        digest,
        title,
    } = value_of(source, &target)?
    else {
        return Err(maintenance("a media version holds no media metadata"));
    };
    Ok(MediaAdmitted::Found(Box::new(MediaVersion {
        target,
        media_type,
        size,
        digest: engram_contract::Digest::try_from(digest)
            .map_err(|error| maintenance(error.to_string()))?,
        title,
    })))
}

/// The media metadata read. Admission is watermark, address, kind.
pub fn stat_media(
    source: &Source<'_>,
    address: &Address,
    at_least: Option<&Position>,
) -> Result<engram_contract::MediaStatResult, ReadError> {
    use engram_contract::{MediaItem, MediaItemMediaType, MediaStatResult, MediaStatResultActual};
    let found = match admit_media(source, address, at_least)? {
        MediaAdmitted::NotCaughtUp {
            requested,
            watermark,
        } => {
            return Ok(MediaStatResult::NotCaughtUp {
                requested,
                watermark,
            });
        }
        MediaAdmitted::Absent => {
            let (path, item_id, version) = echo(address);
            return Ok(MediaStatResult::NotFound {
                path,
                item_id,
                version,
            });
        }
        MediaAdmitted::Text => {
            return Ok(MediaStatResult::WrongKind {
                actual: MediaStatResultActual::Text,
            });
        }
        MediaAdmitted::Tombstone(tombstone) => {
            return Ok(MediaStatResult::Deleted {
                item_id: tombstone.item_id,
                version: tombstone.version,
                path: tombstone.path,
                position: tombstone.position,
            });
        }
        MediaAdmitted::Found(found) => *found,
    };
    let (latest_version, deleted) = found.target.progress();
    Ok(MediaStatResult::Served {
        item: MediaItem {
            digest: found.digest,
            item_id: found.target.item_id,
            media_type: MediaItemMediaType::try_from(found.media_type)
                .map_err(|error| maintenance(error.to_string()))?,
            path: found.target.path,
            size: found.size,
            title: found.title,
            version: found.target.version,
        },
        deleted,
        latest_version,
        position: found.target.position,
    })
}

/// Resolve a byte range to a content URL. The bytes never travel through
/// this face.
pub fn read_media_range(
    source: &Source<'_>,
    address: &Address,
    start: u64,
    end: u64,
    at_least: Option<&Position>,
    content_base: &str,
    max_range_bytes: u64,
) -> Result<engram_contract::MediaRangeResult, ReadError> {
    use engram_contract::{
        MediaRangeResult, MediaRangeResultActual, MediaRangeResultMediaType, MediaRangeResultUrl,
    };
    let found = match admit_media(source, address, at_least)? {
        MediaAdmitted::NotCaughtUp {
            requested,
            watermark,
        } => {
            return Ok(MediaRangeResult::NotCaughtUp {
                requested,
                watermark,
            });
        }
        MediaAdmitted::Absent => {
            let (path, item_id, version) = echo(address);
            return Ok(MediaRangeResult::NotFound {
                path,
                item_id,
                version,
            });
        }
        MediaAdmitted::Text => {
            return Ok(MediaRangeResult::WrongKind {
                actual: MediaRangeResultActual::Text,
            });
        }
        MediaAdmitted::Tombstone(tombstone) => {
            return Ok(MediaRangeResult::Deleted {
                item_id: tombstone.item_id,
                version: tombstone.version,
                path: tombstone.path,
                position: tombstone.position,
            });
        }
        MediaAdmitted::Found(found) => *found,
    };
    let (latest_version, deleted) = found.target.progress();
    validate_range(start, end, found.size)?;
    let length = end - start + 1;
    if length > max_range_bytes {
        return Err(ReadError::new(
            ErrorCode::RangeTooLarge,
            format!("the range is {length} bytes; the limit is {max_range_bytes}"),
        ));
    }
    Ok(MediaRangeResult::Served {
        url: MediaRangeResultUrl::try_from(format!(
            "{content_base}/content/{}",
            found.digest.as_str()
        ))
        .map_err(|error| ReadError::new(ErrorCode::Internal, error.to_string()))?,
        start,
        end,
        size: found.size,
        digest: found.digest,
        media_type: MediaRangeResultMediaType::try_from(found.media_type)
            .map_err(|error| maintenance(error.to_string()))?,
        deleted,
        latest_version,
        position: found.target.position,
    })
}

/// List the versions of one item, newest first.
///
/// The cursor is a version number: a page holds the versions older than it.
/// Committed versions never change, so pages neither skip nor repeat a
/// version however many are written between two calls. `total` counts every
/// version the item has now.
pub fn list_versions(
    state: &CurrentState,
    address: &Address,
    cursor: Option<&Version>,
    limit: Option<u64>,
    at_least: Option<&Position>,
) -> Result<ItemHistoryResult, ReadError> {
    if let Some(requested) = not_caught_up(state, at_least) {
        return Ok(ItemHistoryResult::NotCaughtUp {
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
    let item_id = match address {
        Address::Path(path) => state
            .item_at(path)
            .map(|(reference, _)| reference.item_id.clone()),
        Address::Item { item_id, .. } => Some(item_id.clone()),
    };
    let found = item_id.and_then(|item_id| {
        let history = state.history.get(&item_id)?;
        let last = history.rows.last()?;
        Some((item_id, history, last))
    });
    let Some((item_id, history, last)) = found else {
        let (path, item_id, _) = echo(address);
        return Ok(ItemHistoryResult::NotFound { path, item_id });
    };

    let before = cursor.map_or(u64::MAX, |cursor| cursor.get());
    let mut older = history
        .rows
        .iter()
        .rev()
        .filter(|row| row.version.get() < before);
    let entries: Vec<VersionEntry> = older
        .by_ref()
        .take(offset::bound(limit))
        .map(entry)
        .collect();
    let partial = older.next().is_some();
    let next = partial
        .then(|| entries.last().map(|entry| entry.version.clone()))
        .flatten();

    Ok(ItemHistoryResult::Served {
        item_id,
        kind: match history.kind {
            ItemKind::Text => ItemHistoryResultKind::Text,
            ItemKind::Media => ItemHistoryResultKind::Media,
        },
        entries,
        total: offset::wire(history.rows.len()),
        partial,
        next,
        latest_version: last.version.clone(),
        deleted: last.change == Change::Deleted,
        position: state.watermark.clone(),
    })
}

fn entry(row: &VersionRow) -> VersionEntry {
    VersionEntry {
        version: row.version.clone(),
        position: row.position.clone(),
        change: match row.change {
            Change::Created => VersionEntryChange::Created,
            Change::Written => VersionEntryChange::Written,
            Change::Moved => VersionEntryChange::Moved,
            Change::Deleted => VersionEntryChange::Deleted,
        },
        path: row.path.clone(),
        initiated_by: row.initiated_by.clone(),
        intent: row.intent.clone(),
        occurred_at: row.occurred_at.clone(),
    }
}
