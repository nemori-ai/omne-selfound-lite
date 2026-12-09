//! Lineage: where a text came from, and what came from an item.
//!
//! A citation's state is never stored. It is computed, here and only here,
//! from the cited version and the source's version list: what happened to
//! the source after the version that was cited. Both directions of a lineage
//! read go through [`locate`] and the watermark gate like every other read,
//! and leave through one bounded page shape.

use std::cmp::Ordering;
use std::num::NonZeroU64;

use engram_contract::{
    ByteRange, CitationState, Cite, DerivedEntry, ErrorCode, HitSource, HitSources, ItemId,
    ItemLineageResult, LineageDirection, Origin, Position, SourceEntry, SourceEntrySourceKind,
    SourceRange, SourceRangeUnit, Version,
};

use crate::locate::{Address, Located, locate};
use crate::offset;
use crate::ports::StateView;
use crate::read::{DEFAULT_LIMIT, MAX_LIMIT, ReadError, Source, not_reached, past_value};
use crate::record::{
    RecordedCitation, RecordedDerivation, RecordedRange, RecordedSpan, RecordedUnit, RecordedValue,
};
use crate::state::{self, Change, ItemEntry, ItemKind, SCAN_PAGE, VersionRow};

/// The most citations a `derived` row shows; `cites_total` counts them all.
pub const CITES_PER_ROW: usize = 5;
/// The most citations a search hit carries; `total` counts them all.
pub const SOURCES_PER_HIT: usize = 5;

/// What happened to a source after the cited version: nothing or only moves
/// is current, a write is stale, a delete at the end is source deleted.
/// `cited` is the row of the cited version and `source` the source's entry.
/// `None` for a citation admission never accepts: no such version, or the
/// version is a tombstone.
pub fn citation_state(cited: Option<&VersionRow>, source: &ItemEntry) -> Option<CitationState> {
    let cited = cited?;
    if cited.change == Change::Deleted {
        return None;
    }
    Some(if source.deleted {
        CitationState::SourceDeleted
    } else if source.written.get() > cited.version.get() {
        CitationState::Stale
    } else {
        CitationState::Current
    })
}

/// A value with at least one provenance record is derived; any other value,
/// media included, is original.
pub fn origin(derivations: &[RecordedDerivation]) -> Origin {
    if derivations.is_empty() {
        Origin::Original
    } else {
        Origin::Derived
    }
}

/// How bad a state is: a deleted source outranks a rewritten one, which
/// outranks one unchanged.
fn severity(state: CitationState) -> u8 {
    match state {
        CitationState::Current => 0,
        CitationState::Stale => 1,
        CitationState::SourceDeleted => 2,
    }
}

/// Where a page resumes: after a row's place in the direction's order.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Place {
    /// A `sources` row: its ordinal in the version's flattened citations.
    Source(u64),
    /// A `derived` row: the citing item, then its record's index.
    Derived(ItemId, u64),
}

impl Place {
    fn encode(&self) -> String {
        match self {
            Self::Source(ordinal) => format!("s{ordinal}"),
            Self::Derived(item_id, record) => {
                format!("d{record}/{}", String::from(item_id.clone()))
            }
        }
    }

    /// A cursor this direction handed out, or `None`.
    fn decode(cursor: &str, direction: LineageDirection) -> Option<Self> {
        match direction {
            LineageDirection::Sources => cursor.strip_prefix('s')?.parse().ok().map(Self::Source),
            LineageDirection::Derived => {
                let (record, item_id) = cursor.strip_prefix('d')?.split_once('/')?;
                Some(Self::Derived(
                    ItemId::try_from(item_id).ok()?,
                    record.parse().ok()?,
                ))
            }
        }
    }
}

/// What the address located, as far as lineage needs it.
struct Target {
    item_id: ItemId,
    version: Version,
    /// The version's provenance, or where in the log to fetch it.
    held: Held,
    /// The version a `derived` read keeps citations of; all when `None`.
    cited: Option<u64>,
}

enum Held {
    Now(Vec<RecordedDerivation>),
    At(VersionRow),
    /// A tombstone: no value, no provenance.
    Nothing,
}

/// Read the lineage of the item at `address`.
///
/// `sources` lists the citations of the located version's provenance, each
/// with its state; `derived` lists, per current record that cites the item
/// (at the address's version when one is given), the citing item and the
/// record's aggregate state. Both pages are bounded by `limit` and resume
/// after `cursor`.
pub async fn item_lineage(
    source: &Source<'_>,
    address: &Address,
    direction: LineageDirection,
    cursor: Option<&str>,
    limit: Option<u64>,
    at_least: Option<&Position>,
) -> Result<ItemLineageResult, ReadError> {
    let limit = limit.unwrap_or(DEFAULT_LIMIT);
    if limit == 0 || limit > MAX_LIMIT {
        return Err(ReadError::new(
            ErrorCode::LimitTooLarge,
            format!("the limit is {limit}; it must be between 1 and {MAX_LIMIT}"),
        ));
    }
    let after = cursor
        .map(|cursor| {
            Place::decode(cursor, direction).ok_or_else(|| {
                ReadError::new(
                    ErrorCode::InvalidRequest,
                    "the cursor does not resume this read",
                )
            })
        })
        .transpose()?;
    let located = match find(source, address, direction, at_least).await? {
        Ok(located) => located,
        Err(answer) => return Ok(answer),
    };
    let derivations = provenance_of(source, &located).await?;

    let rows = match direction {
        LineageDirection::Sources => Rows::Sources(source_rows(source.view, &derivations).await?),
        LineageDirection::Derived => Rows::Derived(derived_rows(source.view, &located).await?),
    };
    Ok(page(
        rows,
        after.as_ref(),
        limit,
        &located,
        origin(&derivations),
        direction,
        source.view.watermark(),
    ))
}

/// The version a lineage read is about, or the answer that ends the read
/// there: not caught up, not found, or (for `sources`) deleted.
async fn find(
    source: &Source<'_>,
    address: &Address,
    direction: LineageDirection,
    at_least: Option<&Position>,
) -> Result<Result<Target, ItemLineageResult>, ReadError> {
    let position = source.view.watermark();
    if let Some(requested) = not_reached(&position, at_least) {
        return Ok(Err(ItemLineageResult::NotCaughtUp {
            requested,
            watermark: position,
        }));
    }
    Ok(match locate_for(source.view, address).await? {
        Found::Absent => Err(not_found(address)),
        Found::Tombstone(tombstone) if direction == LineageDirection::Sources => {
            Err(ItemLineageResult::Deleted {
                item_id: tombstone.item_id,
                version: tombstone.version,
                path: tombstone.path,
                position,
            })
        }
        Found::Tombstone(tombstone) => Ok(tombstone.located),
        Found::Version(located) => Ok(located),
    })
}

/// The provenance of the located version. A past version's is in the log:
/// committed provenance never changes.
async fn provenance_of(
    source: &Source<'_>,
    located: &Target,
) -> Result<Vec<RecordedDerivation>, ReadError> {
    Ok(match &located.held {
        Held::Now(derivations) => derivations.clone(),
        Held::Nothing => Vec::new(),
        Held::At(row) => {
            match past_value(source.log, source.tenant, &located.item_id, row).await? {
                RecordedValue::Text { derivations, .. } => derivations,
                RecordedValue::Media { .. } => Vec::new(),
            }
        }
    })
}

struct Tombstoned {
    item_id: ItemId,
    version: Version,
    path: engram_contract::Path,
    located: Target,
}

enum Found {
    Absent,
    Tombstone(Tombstoned),
    Version(Target),
}

async fn locate_for(view: &dyn StateView, address: &Address) -> Result<Found, ReadError> {
    let cited = match address {
        Address::Item { version, .. } => version.as_ref().map(|version| version.get()),
        Address::Path(_) => None,
    };
    Ok(match locate(view, address).await? {
        Located::Absent => Found::Absent,
        Located::Tombstone { item_id, row, .. } => Found::Tombstone(Tombstoned {
            item_id: item_id.clone(),
            version: row.version.clone(),
            path: row.path,
            located: Target {
                item_id,
                version: row.version,
                held: Held::Nothing,
                cited,
            },
        }),
        Located::Live { item_id, entry } => Found::Version(Target {
            item_id,
            version: entry.version,
            held: Held::Now(entry.derivations),
            cited,
        }),
        Located::Past { item_id, row, .. } => Found::Version(Target {
            item_id,
            version: row.version.clone(),
            held: Held::At(row),
            cited,
        }),
    })
}

fn not_found(address: &Address) -> ItemLineageResult {
    match address {
        Address::Path(path) => ItemLineageResult::NotFound {
            path: Some(path.clone()),
            item_id: None,
            version: None,
        },
        Address::Item { item_id, version } => ItemLineageResult::NotFound {
            path: None,
            item_id: Some(item_id.clone()),
            version: version.clone(),
        },
    }
}

enum Rows {
    Sources(Vec<(Place, SourceEntry)>),
    Derived(Vec<(Place, DerivedEntry)>),
}

/// The located version's citations in record order, each with its state.
async fn source_rows(
    view: &dyn StateView,
    derivations: &[RecordedDerivation],
) -> Result<Vec<(Place, SourceEntry)>, ReadError> {
    let mut rows = Vec::new();
    for record in derivations {
        for citation in &record.citations {
            let place = Place::Source(offset::wire(rows.len()));
            rows.push((place, source_entry(view, record, citation).await?));
        }
    }
    Ok(rows)
}

async fn source_entry(
    view: &dyn StateView,
    record: &RecordedDerivation,
    citation: &RecordedCitation,
) -> Result<SourceEntry, ReadError> {
    let (cited_state, source) = cited(view, citation).await?;
    Ok(SourceEntry {
        kind: record.kind.clone(),
        processor: record.processor.clone(),
        span: record.span.map(byte_range),
        item_id: citation.item_id.clone(),
        version: citation.version.clone(),
        range: citation.range.map(source_range),
        at: citation.at.map(byte_range),
        state: cited_state,
        source_kind: match source.kind {
            ItemKind::Text => SourceEntrySourceKind::Text,
            ItemKind::Media => SourceEntrySourceKind::Media,
        },
        source_path: (!source.deleted).then_some(source.path),
        latest_version: source.version,
    })
}

/// The state of a stored citation, with its source's entry: from the row of
/// the cited version and what the source's entry says happened since.
async fn cited(
    view: &dyn StateView,
    citation: &RecordedCitation,
) -> Result<(CitationState, ItemEntry), ReadError> {
    let source = state::item(view, &citation.item_id)
        .await?
        .ok_or_else(|| unreachable_citation(citation))?;
    let row = state::version_row(view, &citation.item_id, &citation.version).await?;
    let cited_state =
        citation_state(row.as_ref(), &source).ok_or_else(|| unreachable_citation(citation))?;
    Ok((cited_state, source))
}

/// The state of a stored citation.
pub(crate) async fn state_of(
    view: &dyn StateView,
    citation: &RecordedCitation,
) -> Result<CitationState, ReadError> {
    Ok(cited(view, citation).await?.0)
}

/// The citations of a text's provenance that govern any byte of the closed
/// range `[start, end]`, at most [`SOURCES_PER_HIT`] with their total. A
/// citation governs its `at`, or without one the span of its record. `None`
/// for a text that is not derived.
pub(crate) async fn hit_sources(
    view: &dyn StateView,
    derivations: &[RecordedDerivation],
    start: u64,
    end: u64,
) -> Result<Option<HitSources>, ReadError> {
    if derivations.is_empty() {
        return Ok(None);
    }
    let meeting: Vec<&RecordedCitation> = derivations
        .iter()
        .flat_map(|record| {
            record.citations.iter().filter(move |citation| {
                citation
                    .at
                    .or(record.span)
                    .is_some_and(|governed| governed.start <= end && start <= governed.end)
            })
        })
        .collect();
    let mut sources = Vec::new();
    for citation in meeting.iter().take(SOURCES_PER_HIT) {
        sources.push(HitSource {
            item_id: citation.item_id.clone(),
            version: citation.version.clone(),
            range: citation.range.map(source_range),
            state: state_of(view, citation).await?,
        });
    }
    Ok(Some(HitSources {
        total: offset::wire(meeting.len()),
        sources,
    }))
}

/// Admission grounds every citation in a committed version and history only
/// grows, so a citation without a state means the state is damaged.
fn unreachable_citation(citation: &RecordedCitation) -> ReadError {
    ReadError::new(
        ErrorCode::Maintenance,
        format!(
            "a stored citation of item {} at version {} has no state",
            String::from(citation.item_id.clone()),
            citation.version.get()
        ),
    )
}

/// One row per current record that cites the located item, at the cited
/// version when the address named one, in (citing item, record) order.
async fn derived_rows(
    view: &dyn StateView,
    located: &Target,
) -> Result<Vec<(Place, DerivedEntry)>, ReadError> {
    let mut rows = Vec::new();
    let mut after: Option<ItemId> = None;
    loop {
        let citers = state::citer_page(view, &located.item_id, after.as_ref()).await?;
        let last = citers.len() < SCAN_PAGE;
        for citer in citers {
            let item = state::item(view, &citer)
                .await?
                .filter(|item| !item.deleted)
                .ok_or_else(|| {
                    ReadError::new(
                        ErrorCode::Maintenance,
                        format!(
                            "item {} cites but is not current",
                            String::from(citer.clone())
                        ),
                    )
                })?;
            for (index, record) in item.derivations.iter().enumerate() {
                if let Some(row) = derived_row(view, located, &citer, &item, record).await? {
                    rows.push((Place::Derived(citer.clone(), offset::wire(index)), row));
                }
            }
            after = Some(citer);
        }
        if last {
            return Ok(rows);
        }
    }
}

/// The row of one provenance record of a citing item, when it cites the
/// located item at all: its citations of that item and their worst state.
async fn derived_row(
    view: &dyn StateView,
    located: &Target,
    citer: &ItemId,
    item: &ItemEntry,
    record: &RecordedDerivation,
) -> Result<Option<DerivedEntry>, ReadError> {
    let matching: Vec<&RecordedCitation> = record
        .citations
        .iter()
        .filter(|citation| {
            citation.item_id == located.item_id
                && located
                    .cited
                    .is_none_or(|wanted| citation.version.get() == wanted)
        })
        .collect();
    let Some(total) = NonZeroU64::new(offset::wire(matching.len())) else {
        return Ok(None);
    };
    let mut worst = CitationState::Current;
    for citation in &matching {
        let found = state_of(view, citation).await?;
        if severity(found).cmp(&severity(worst)) == Ordering::Greater {
            worst = found;
        }
    }
    Ok(Some(DerivedEntry {
        item_id: citer.clone(),
        path: item.path.clone(),
        version: item.version.clone(),
        kind: record.kind.clone(),
        processor: record.processor.clone(),
        cites: matching
            .iter()
            .take(CITES_PER_ROW)
            .map(|citation| Cite {
                version: citation.version.clone(),
                range: citation.range.map(source_range),
            })
            .collect(),
        cites_total: total,
        state: worst,
    }))
}

/// The rows after `after`, at most `limit` of them, as one served page.
fn page(
    rows: Rows,
    after: Option<&Place>,
    limit: u64,
    located: &Target,
    origin: Origin,
    direction: LineageDirection,
    position: Position,
) -> ItemLineageResult {
    fn cut<T>(
        rows: Vec<(Place, T)>,
        after: Option<&Place>,
        limit: u64,
    ) -> (Vec<T>, u64, Option<Place>) {
        let total = offset::wire(rows.len());
        let mut rest = rows
            .into_iter()
            .filter(|(place, _)| after.is_none_or(|after| place > after))
            .peekable();
        let mut kept = Vec::new();
        let mut last = None;
        while offset::wire(kept.len()) < limit {
            let Some((place, row)) = rest.next() else {
                break;
            };
            kept.push(row);
            last = Some(place);
        }
        let next = rest.peek().is_some().then_some(last).flatten();
        (kept, total, next)
    }
    let (sources, derived, total, next) = match rows {
        Rows::Sources(rows) => {
            let (kept, total, next) = cut(rows, after, limit);
            (Some(kept), None, total, next)
        }
        Rows::Derived(rows) => {
            let (kept, total, next) = cut(rows, after, limit);
            (None, Some(kept), total, next)
        }
    };
    ItemLineageResult::Served {
        item_id: located.item_id.clone(),
        version: located.version.clone(),
        origin,
        direction,
        sources,
        derived,
        total,
        partial: next.is_some(),
        next: next.as_ref().map(Place::encode),
        position,
    }
}

fn byte_range(span: RecordedSpan) -> ByteRange {
    ByteRange {
        start: span.start,
        end: span.end,
    }
}

pub(crate) fn source_range(range: RecordedRange) -> SourceRange {
    SourceRange {
        unit: match range.unit {
            RecordedUnit::Bytes => SourceRangeUnit::Bytes,
            RecordedUnit::Ms => SourceRangeUnit::Ms,
            RecordedUnit::Pages => SourceRangeUnit::Pages,
        },
        start: range.start,
        end: range.end,
    }
}
