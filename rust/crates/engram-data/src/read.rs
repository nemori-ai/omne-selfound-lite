//! The read face.
//!
//! Admission order is grant (at the boundary), watermark, address, kind.
//! Every read of one item takes an [`Address`] and goes through [`locate`];
//! the value of a past version is then fetched from the log at the position
//! its row names, and checked before it is served. Every collection leaves
//! through a bounded shape: total and partial are always present, and a
//! limit above the ceiling is refused, never truncated.

use engram_contract::{
    ErrorCode, ItemHistoryResult, ItemHistoryResultKind, ItemId, ItemListResult, ItemSummary,
    ItemSummaryKind, Origin, Path, Position, TenantId, TextItem, TextReadResult,
    TextReadResultActual, Version, VersionEntry, VersionEntryActorKind, VersionEntryChange,
};

use crate::keyring::Keyring;
use crate::lineage;
use crate::locate::{Address, Located, locate};
use crate::offset;
use crate::place;
use crate::ports::{LogStore, StateError, StateView};
use crate::record::{AttributionRecordActorKind, LogRecord, RecordedDerivation, RecordedValue};
use crate::revision::{Replay, Replayed, held};
use crate::scope::ReadScope;
use crate::seal::read_opened;
use crate::state::{self, Change, ItemEntry, ItemKind, PathEntry, SCAN_PAGE, VersionRow, Who};
use crate::structure::{self, StructEntry, StructKind, StructRow};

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

/// A current state that cannot be read is a store failure, never an absent
/// item.
impl From<StateError> for ReadError {
    fn from(error: StateError) -> Self {
        maintenance(format!("the current state cannot be read: {error:?}"))
    }
}

/// What a read of one item reads from: one view of the tenant's current
/// state, and its log for the values of past versions. Everything a read
/// takes from current state comes through this one view, so it is the state
/// at one watermark; that watermark is the position the read reports.
pub struct Source<'a> {
    pub tenant: &'a TenantId,
    pub view: &'a dyn StateView,
    pub log: &'a dyn LogStore,
    /// The keys the log's records are opened with.
    pub keyring: &'a Keyring,
    /// What the read may see.
    pub scope: &'a ReadScope,
}

// The view and the log are trait objects with no Debug of their own.
impl std::fmt::Debug for Source<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Source")
            .field("tenant", self.tenant)
            .finish_non_exhaustive()
    }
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

/// The value an item holds now: its entry, and for a text the body kept
/// beside it.
pub(crate) async fn current_value(
    view: &dyn StateView,
    item_id: &ItemId,
    entry: &ItemEntry,
) -> Result<RecordedValue, ReadError> {
    match entry.kind {
        ItemKind::Text => Ok(RecordedValue::Text {
            body: state::body(view, item_id)
                .await?
                .ok_or_else(|| maintenance("a text item has no stored body"))?,
            derivations: entry.derivations.clone(),
            changed: Vec::new(),
            continued: None,
        }),
        ItemKind::Media => {
            let media = entry
                .media
                .as_ref()
                .ok_or_else(|| maintenance("a media item carries no media metadata"))?;
            Ok(RecordedValue::Media {
                media_type: media.media_type.clone(),
                size: media.size,
                digest: media.digest.clone(),
                title: media.title.clone(),
                blob: None,
            })
        }
    }
}

/// Watermark, then address. A past value is fetched later, from the log:
/// the log is append-only and the record at a row's position does not change.
async fn admit(
    source: &Source<'_>,
    address: &Address,
    at_least: Option<&Position>,
) -> Result<Admitted, ReadError> {
    let position = source.view.watermark();
    if let Some(requested) = not_reached(&position, at_least) {
        return Ok(Admitted::NotCaughtUp {
            requested,
            watermark: position,
        });
    }
    let by_item = matches!(address, Address::Item { .. });
    if let Address::Path(path) = address {
        source.scope.admit_path(path)?;
    }
    let located = locate(source.view, source.scope.domain(), address).await?;
    if let Some((kind, path)) = seen_at(source.view, &located).await?
        && !source.scope.sees_item(kind, &path)
    {
        // Named by identifier, an item the caller may not read is not
        // there; named by path, the path is refused.
        if by_item {
            return Ok(Admitted::Absent);
        }
        source.scope.admit_item(kind, &path)?;
    }
    let target = match located {
        Located::Absent => return Ok(Admitted::Absent),
        Located::Erased { item_id, mark } => {
            return Err(place::erased_answer(&item_id, &mark));
        }
        Located::Reclaimed {
            item_id,
            version,
            through,
        } => {
            return Err(place::history_expired(&item_id, &version, &through));
        }
        Located::Tombstone { item_id, row, kind } => {
            return Ok(Admitted::Tombstone(Tombstone {
                item_id,
                version: row.version,
                path: row.path,
                kind,
                position,
            }));
        }
        Located::Live { item_id, entry } => Target {
            held: Held::Now(current_value(source.view, &item_id, &entry).await?),
            item_id,
            path: entry.path,
            latest: by_item.then(|| entry.version.clone()),
            version: entry.version,
            kind: entry.kind,
            deleted: false,
            position,
        },
        Located::Past {
            item_id,
            row,
            kind,
            latest,
            deleted,
        } => Target {
            item_id,
            path: row.path.clone(),
            version: row.version.clone(),
            kind,
            held: Held::At(row),
            latest: Some(latest),
            deleted,
            position,
        },
    };
    Ok(Admitted::Found(Box::new(target)))
}

/// The kind and the path an item located for a read is judged at: where
/// it is now, or where it was when it was deleted.
async fn seen_at(
    view: &dyn StateView,
    located: &Located,
) -> Result<Option<(ItemKind, Path)>, ReadError> {
    Ok(match located {
        Located::Absent | Located::Erased { .. } => None,
        // A reclaimed version is judged where the item is now.
        Located::Reclaimed { item_id, .. } => state::item(view, item_id)
            .await?
            .map(|entry| (entry.kind, entry.path)),
        Located::Tombstone { row, kind, .. } => Some((*kind, row.path.clone())),
        Located::Live { entry, .. } => Some((entry.kind, entry.path.clone())),
        // An item whose entry is missing is judged where this version was,
        // never let through unjudged.
        Located::Past {
            item_id, kind, row, ..
        } => Some(
            state::item(view, item_id)
                .await?
                .map_or_else(|| (*kind, row.path.clone()), |entry| (*kind, entry.path)),
        ),
    })
}

/// The record at one position of the log.
async fn record_at(
    log: &dyn LogStore,
    keyring: &Keyring,
    tenant: &TenantId,
    at: u64,
) -> Result<LogRecord, ReadError> {
    read_opened(log, tenant, Position::from(at), 1, keyring)
        .await
        .map_err(|error| maintenance(format!("cannot read the log at {at}: {error:?}")))?
        .into_iter()
        .next()
        .map(|opened| opened.record)
        .ok_or_else(|| maintenance(format!("the log has no record at {at}")))
}

/// The value of a past version, from the log.
///
/// The row says at which position the version was committed. The record
/// there must sit at that position, match its checksum and carry this
/// item's node at this version; anything else is refused by name. A read
/// never answers with an empty value or with another version's value. A
/// text the record keeps as a patch is read back whole, from its keyframe.
pub async fn past_value(
    log: &dyn LogStore,
    keyring: &Keyring,
    tenant: &TenantId,
    item_id: &ItemId,
    row: &VersionRow,
) -> Result<RecordedValue, ReadError> {
    past_value_among(&[], log, keyring, tenant, item_id, row).await
}

/// [`past_value`] for a reader that holds records the log does not have
/// yet: a record of `waiting` is read where it waits.
pub(crate) async fn past_value_among(
    waiting: &[LogRecord],
    log: &dyn LogStore,
    keyring: &Keyring,
    tenant: &TenantId,
    item_id: &ItemId,
    row: &VersionRow,
) -> Result<RecordedValue, ReadError> {
    let first = record_among(waiting, log, keyring, tenant, row.position.0).await?;
    if let Some(media @ RecordedValue::Media { .. }) = held(&first, item_id, row.version.get()) {
        return Ok(media.clone());
    }
    let (body, derivations) =
        text_from(waiting, log, keyring, tenant, first, item_id, &row.version).await?;
    Ok(RecordedValue::Text {
        body,
        derivations,
        changed: Vec::new(),
        continued: None,
    })
}

async fn record_among(
    waiting: &[LogRecord],
    log: &dyn LogStore,
    keyring: &Keyring,
    tenant: &TenantId,
    at: u64,
) -> Result<LogRecord, ReadError> {
    match waiting.iter().find(|record| record.position == at) {
        Some(record) => Ok(record.clone()),
        None => record_at(log, keyring, tenant, at).await,
    }
}

/// One version of a text, whole, starting from the record that holds it:
/// the keyframe before it and the patches between are read as they are
/// asked for.
pub(crate) async fn text_from(
    waiting: &[LogRecord],
    log: &dyn LogStore,
    keyring: &Keyring,
    tenant: &TenantId,
    first: LogRecord,
    item_id: &ItemId,
    version: &Version,
) -> Result<(String, Vec<RecordedDerivation>), ReadError> {
    let mut replay = Replay::of(item_id, version);
    let mut record = first;
    loop {
        match replay.take(&record).map_err(maintenance)? {
            Replayed::Whole { body, derivations } => return Ok((body, derivations)),
            Replayed::Before(at) => {
                record = record_among(waiting, log, keyring, tenant, at).await?;
            }
        }
    }
}

/// The provenance of a past version of a text. Every record of a text
/// version carries it, so this reads the one record the row names.
pub(crate) async fn past_derivations(
    log: &dyn LogStore,
    keyring: &Keyring,
    tenant: &TenantId,
    item_id: &ItemId,
    row: &VersionRow,
) -> Result<Vec<RecordedDerivation>, ReadError> {
    let record = record_at(log, keyring, tenant, row.position.0).await?;
    match held(&record, item_id, row.version.get()) {
        Some(
            RecordedValue::Text { derivations, .. } | RecordedValue::TextPatch { derivations, .. },
        ) => Ok(derivations.clone()),
        Some(RecordedValue::Media { .. }) => Ok(Vec::new()),
        None => Err(maintenance(format!(
            "record {} does not carry version {} of the item",
            record.position,
            row.version.get()
        ))),
    }
}

/// A past version of a node or an edge, from the log at the position its
/// row names. The same refusals as [`past_value`]: a log that has no such
/// record, or a record that does not carry this version.
pub async fn past_structure(
    log: &dyn LogStore,
    keyring: &Keyring,
    tenant: &TenantId,
    item_id: &ItemId,
    row: &StructRow,
) -> Result<StructEntry, ReadError> {
    let at = row.position.0;
    let record = read_opened(log, tenant, row.position.clone(), 1, keyring)
        .await
        .map_err(|error| maintenance(format!("cannot read the log at {at}: {error:?}")))?
        .into_iter()
        .next()
        .map(|opened| opened.record)
        .ok_or_else(|| maintenance(format!("the log has no record at {at}")))?;
    structure::entry_in(&record, item_id, &row.version).ok_or_else(|| {
        maintenance(format!(
            "the record at {at} does not carry version {} of item {}",
            row.version.get(),
            String::from(item_id.clone())
        ))
    })
}

async fn value_of(source: &Source<'_>, target: &Target) -> Result<RecordedValue, ReadError> {
    match &target.held {
        Held::Now(value) => Ok(value.clone()),
        Held::At(row) => {
            past_value(
                source.log,
                source.keyring,
                source.tenant,
                &target.item_id,
                row,
            )
            .await
        }
    }
}

/// What a `not_found` reply echoes: the address as the caller spelled it.
fn echo(address: &Address) -> (Option<Path>, Option<ItemId>, Option<Version>) {
    match address {
        Address::Path(path) => (Some(path.clone()), None, None),
        Address::Item { item_id, version } => (None, Some(item_id.clone()), version.clone()),
    }
}

pub async fn read_text(
    source: &Source<'_>,
    address: &Address,
    at_least: Option<&Position>,
) -> Result<TextReadResult, ReadError> {
    read_text_range(source, address, None, None, at_least).await
}

/// Read the text at an address, optionally narrowed to a byte-closed range.
///
/// Both ends are inclusive. Supplying one end without the other, start after
/// end, an end at or past the body size, or an end inside a character is
/// refused with `range_invalid`.
pub async fn read_text_range(
    source: &Source<'_>,
    address: &Address,
    start: Option<u64>,
    end: Option<u64>,
    at_least: Option<&Position>,
) -> Result<TextReadResult, ReadError> {
    let target = match admit(source, address, at_least).await? {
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
    let RecordedValue::Text {
        body, derivations, ..
    } = value_of(source, &target).await?
    else {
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

fn summary(path: Path, reference: PathEntry) -> ItemSummary {
    ItemSummary {
        item_id: reference.item_id,
        kind: match reference.kind {
            ItemKind::Text => ItemSummaryKind::Text,
            ItemKind::Media => ItemSummaryKind::Media,
        },
        path,
        version: reference.version,
        origin: if reference.derived {
            Origin::Derived
        } else {
            Origin::Original
        },
    }
}

pub async fn list_items(
    view: &dyn StateView,
    scope: &ReadScope,
    prefix: &str,
    kind: Option<ItemKind>,
    cursor: Option<&Path>,
    limit: Option<u64>,
    at_least: Option<&Position>,
) -> Result<ItemListResult, ReadError> {
    let position = view.watermark();
    if let Some(requested) = not_reached(&position, at_least) {
        return Ok(ItemListResult::NotCaughtUp {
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

    let mut items = Vec::new();
    let mut total = 0u64;
    let mut partial = false;
    // `total` counts every item under the prefix that the caller sees, so
    // the scan walks them all, a page of keys at a time, over the parts of
    // the prefix the caller's grants reach, in path order.
    for scanned in scope.scan(prefix) {
        let mut after: Option<Path> = None;
        loop {
            let page = state::path_page(view, scope.domain(), &scanned, after.as_ref()).await?;
            let last = page.len() < SCAN_PAGE;
            for (path, reference) in page {
                after = Some(path.clone());
                if kind.is_some_and(|filter| reference.kind != filter)
                    || !scope.sees_item(reference.kind, &path)
                {
                    continue;
                }
                total += 1;
                if cursor.is_some_and(|cursor| &path <= cursor) {
                    continue;
                }
                if offset::wire(items.len()) == limit {
                    partial = true;
                    continue;
                }
                items.push(summary(path, reference));
            }
            if last {
                break;
            }
        }
    }
    let next = partial
        .then(|| items.last().map(|item| item.path.clone()))
        .flatten();

    Ok(ItemListResult::Served {
        items,
        total,
        partial,
        next,
        position,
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
async fn admit_media(
    source: &Source<'_>,
    address: &Address,
    at_least: Option<&Position>,
) -> Result<MediaAdmitted, ReadError> {
    let target = match admit(source, address, at_least).await? {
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
        blob: _,
    } = value_of(source, &target).await?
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
pub async fn stat_media(
    source: &Source<'_>,
    address: &Address,
    at_least: Option<&Position>,
) -> Result<engram_contract::MediaStatResult, ReadError> {
    use engram_contract::{MediaItem, MediaItemMediaType, MediaStatResult, MediaStatResultActual};
    let found = match admit_media(source, address, at_least).await? {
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
pub async fn read_media_range(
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
    let found = match admit_media(source, address, at_least).await? {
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
pub async fn list_versions(
    view: &dyn StateView,
    scope: &ReadScope,
    address: &Address,
    cursor: Option<&Version>,
    limit: Option<u64>,
    at_least: Option<&Position>,
) -> Result<ItemHistoryResult, ReadError> {
    let position = view.watermark();
    if let Some(requested) = not_reached(&position, at_least) {
        return Ok(ItemHistoryResult::NotCaughtUp {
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
    if let Address::Item { item_id, .. } = address
        && let Some(mark) = state::erased(view, item_id).await?
        && mark.domain == scope.domain()
    {
        return Err(place::erased_answer(item_id, &mark));
    }
    let item_id = match address {
        Address::Path(path) => {
            scope.admit_path(path)?;
            let found = state::at_path(view, scope.domain(), path).await?;
            if let Some(reference) = &found {
                scope.admit_item(reference.kind, path)?;
            }
            found.map(|reference| reference.item_id)
        }
        // An item the caller may not read is not there.
        Address::Item { item_id, .. } => scope.sees(view, item_id).await?.then(|| item_id.clone()),
    };
    // One row more than the page shows whether older versions remain.
    let page = offset::bound(limit);
    let before = cursor.map(|cursor| cursor.get());
    let more = page.saturating_add(1);
    let listed = match item_id {
        Some(item_id) => listed(view, item_id, before, more).await?,
        None => None,
    };
    let Some(mut listed) = listed else {
        let (path, item_id, _) = echo(address);
        return Ok(ItemHistoryResult::NotFound { path, item_id });
    };
    let partial = listed.entries.len() > page;
    listed.entries.truncate(page);
    let next = partial
        .then(|| listed.entries.last().map(|entry| entry.version.clone()))
        .flatten();

    Ok(ItemHistoryResult::Served {
        item_id: listed.item_id,
        kind: listed.kind,
        entries: listed.entries,
        // Versions run from 1 to the latest without a gap.
        total: listed.latest.get(),
        partial,
        next,
        latest_version: listed.latest,
        deleted: listed.deleted,
        position,
    })
}

/// An item's version list as it is kept, whichever family keeps the item.
struct Listed {
    item_id: ItemId,
    kind: ItemHistoryResultKind,
    latest: Version,
    deleted: bool,
    /// Rows below the cursor, newest first.
    entries: Vec<VersionEntry>,
}

/// At most `limit` versions of an item below `before`, newest first; `None`
/// when no text, media item, node or edge has the identifier.
async fn listed(
    view: &dyn StateView,
    item_id: ItemId,
    before: Option<u64>,
    limit: usize,
) -> Result<Option<Listed>, ReadError> {
    if let Some(item) = state::item(view, &item_id).await? {
        let rows = state::versions_before(view, &item_id, before, limit).await?;
        return Ok(Some(Listed {
            kind: match item.kind {
                ItemKind::Text => ItemHistoryResultKind::Text,
                ItemKind::Media => ItemHistoryResultKind::Media,
            },
            latest: item.version,
            deleted: item.deleted,
            entries: rows
                .iter()
                .map(|row| VersionEntry {
                    path: Some(row.path.clone()),
                    ..entry(&row.version, &row.position, row.change, row.who())
                })
                .collect(),
            item_id,
        }));
    }
    let Some(kept) = structure::entry(view, &item_id).await? else {
        return Ok(None);
    };
    let rows = structure::rows_before(view, &item_id, before, limit).await?;
    Ok(Some(Listed {
        kind: match kept.kind {
            StructKind::Node => ItemHistoryResultKind::Node,
            StructKind::Edge => ItemHistoryResultKind::Edge,
        },
        latest: kept.version,
        deleted: kept.deleted,
        entries: rows
            .iter()
            .map(|row| entry(&row.version, &row.position, row.change, row.who()))
            .collect(),
        item_id,
    }))
}

/// One version as a caller reads it, without a path.
fn entry(version: &Version, position: &Position, change: Change, who: Who<'_>) -> VersionEntry {
    VersionEntry {
        version: version.clone(),
        position: position.clone(),
        change: match change {
            Change::Created => VersionEntryChange::Created,
            Change::Written => VersionEntryChange::Written,
            Change::Moved => VersionEntryChange::Moved,
            Change::Deleted => VersionEntryChange::Deleted,
        },
        path: None,
        initiated_by: who.initiated_by.to_owned(),
        intent: who.intent.to_owned(),
        occurred_at: who.occurred_at.to_owned(),
        // A version recorded before kinds were kept answers as it did.
        actor_kind: who.actor_kind.map(|kind| match kind {
            AttributionRecordActorKind::Human => VersionEntryActorKind::Human,
            AttributionRecordActorKind::Agent => VersionEntryActorKind::Agent,
            AttributionRecordActorKind::Service => VersionEntryActorKind::Service,
            AttributionRecordActorKind::Operator => VersionEntryActorKind::Operator,
        }),
        on_behalf_of: who.on_behalf_of.map(str::to_owned),
    }
}
