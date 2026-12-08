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

use crate::current::{Change, CurrentState, ItemKind, VersionRow};
use crate::locate::{Address, Located, locate};
use crate::offset;
use crate::read::{DEFAULT_LIMIT, MAX_LIMIT, ReadError, Source, not_caught_up, past_value};
use crate::record::{
    RecordedCitation, RecordedDerivation, RecordedRange, RecordedSpan, RecordedUnit, RecordedValue,
};

/// The most citations a `derived` row shows; `cites_total` counts them all.
pub const CITES_PER_ROW: usize = 5;
/// The most citations a search hit carries; `total` counts them all.
pub const SOURCES_PER_HIT: usize = 5;

/// What happened to a source after the cited version: nothing or only moves
/// is current, a write is stale, a delete at the end is source deleted.
/// `None` for a citation admission never accepts: no such version, or the
/// version is a tombstone.
pub fn citation_state(cited: &Version, rows: &[VersionRow]) -> Option<CitationState> {
    let index = offset::index(cited.get().checked_sub(1)?)?;
    let row = rows.get(index)?;
    if row.version.get() != cited.get() || row.change == Change::Deleted {
        return None;
    }
    let later = &rows[index + 1..];
    Some(
        if later
            .last()
            .is_some_and(|last| last.change == Change::Deleted)
        {
            CitationState::SourceDeleted
        } else if later.iter().any(|row| row.change == Change::Written) {
            CitationState::Stale
        } else {
            CitationState::Current
        },
    )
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
pub fn item_lineage(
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
    let located = match find(source, address, direction, at_least)? {
        Ok(located) => located,
        Err(answer) => return Ok(answer),
    };
    let derivations = provenance_of(source, &located)?;

    let state = read_state(source)?;
    let rows = match direction {
        LineageDirection::Sources => Rows::Sources(source_rows(&state, &derivations)?),
        LineageDirection::Derived => Rows::Derived(derived_rows(&state, &located)?),
    };
    Ok(page(
        rows,
        after.as_ref(),
        limit,
        &located,
        origin(&derivations),
        direction,
        &state,
    ))
}

/// The version a lineage read is about, or the answer that ends the read
/// there: not caught up, not found, or (for `sources`) deleted.
fn find(
    source: &Source<'_>,
    address: &Address,
    direction: LineageDirection,
    at_least: Option<&Position>,
) -> Result<Result<Target, ItemLineageResult>, ReadError> {
    let state = read_state(source)?;
    if let Some(requested) = not_caught_up(&state, at_least) {
        return Ok(Err(ItemLineageResult::NotCaughtUp {
            requested,
            watermark: state.watermark.clone(),
        }));
    }
    Ok(match locate_for(&state, address) {
        Found::Absent => Err(not_found(address)),
        Found::Tombstone(tombstone) if direction == LineageDirection::Sources => {
            Err(ItemLineageResult::Deleted {
                item_id: tombstone.item_id,
                version: tombstone.version,
                path: tombstone.path,
                position: state.watermark.clone(),
            })
        }
        Found::Tombstone(tombstone) => Ok(tombstone.located),
        Found::Version(located) => Ok(located),
    })
}

/// The provenance of the located version. A past version's is in the log
/// and is fetched without holding the state lock: committed provenance never
/// changes.
fn provenance_of(
    source: &Source<'_>,
    located: &Target,
) -> Result<Vec<RecordedDerivation>, ReadError> {
    Ok(match &located.held {
        Held::Now(derivations) => derivations.clone(),
        Held::Nothing => Vec::new(),
        Held::At(row) => match past_value(source.log, source.tenant, &located.item_id, row)? {
            RecordedValue::Text { derivations, .. } => derivations,
            RecordedValue::Media { .. } => Vec::new(),
        },
    })
}

fn read_state<'a>(
    source: &'a Source<'_>,
) -> Result<std::sync::RwLockReadGuard<'a, CurrentState>, ReadError> {
    source
        .state
        .read()
        .map_err(|_| ReadError::new(ErrorCode::Internal, "the current state lock is poisoned"))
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

fn locate_for(state: &CurrentState, address: &Address) -> Found {
    let cited = match address {
        Address::Item { version, .. } => version.as_ref().map(|version| version.get()),
        Address::Path(_) => None,
    };
    match locate(state, address) {
        Located::Absent => Found::Absent,
        Located::Tombstone { item_id, row, .. } => Found::Tombstone(Tombstoned {
            item_id: item_id.clone(),
            version: row.version.clone(),
            path: row.path.clone(),
            located: Target {
                item_id: item_id.clone(),
                version: row.version.clone(),
                held: Held::Nothing,
                cited,
            },
        }),
        Located::Live(item) => Found::Version(Target {
            item_id: item.item_id.clone(),
            version: item.version.clone(),
            held: Held::Now(item.derivations.clone()),
            cited,
        }),
        Located::Past { item_id, row, .. } => Found::Version(Target {
            item_id: item_id.clone(),
            version: row.version.clone(),
            held: Held::At(row.clone()),
            cited,
        }),
    }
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
fn source_rows(
    state: &CurrentState,
    derivations: &[RecordedDerivation],
) -> Result<Vec<(Place, SourceEntry)>, ReadError> {
    let mut rows = Vec::new();
    for record in derivations {
        for citation in &record.citations {
            let place = Place::Source(offset::wire(rows.len()));
            rows.push((place, source_entry(state, record, citation)?));
        }
    }
    Ok(rows)
}

fn source_entry(
    state: &CurrentState,
    record: &RecordedDerivation,
    citation: &RecordedCitation,
) -> Result<SourceEntry, ReadError> {
    let history = state
        .history
        .get(&citation.item_id)
        .ok_or_else(|| unreachable_citation(citation))?;
    let cited_state = state_of(state, citation)?;
    let latest = history
        .rows
        .last()
        .ok_or_else(|| unreachable_citation(citation))?;
    Ok(SourceEntry {
        kind: record.kind.clone(),
        processor: record.processor.clone(),
        span: record.span.map(byte_range),
        item_id: citation.item_id.clone(),
        version: citation.version.clone(),
        range: citation.range.map(source_range),
        at: citation.at.map(byte_range),
        state: cited_state,
        source_kind: match history.kind {
            ItemKind::Text => SourceEntrySourceKind::Text,
            ItemKind::Media => SourceEntrySourceKind::Media,
        },
        source_path: state
            .items
            .get(&citation.item_id)
            .map(|item| item.path.clone()),
        latest_version: latest.version.clone(),
    })
}

/// The state of a stored citation, from its source's version list.
pub(crate) fn state_of(
    state: &CurrentState,
    citation: &RecordedCitation,
) -> Result<CitationState, ReadError> {
    let rows = state
        .history
        .get(&citation.item_id)
        .map_or(&[][..], |history| history.rows.as_slice());
    citation_state(&citation.version, rows).ok_or_else(|| unreachable_citation(citation))
}

/// The citations of a text's provenance that govern any byte of the closed
/// range `[start, end]`, at most [`SOURCES_PER_HIT`] with their total. A
/// citation governs its `at`, or without one the span of its record. `None`
/// for a text that is not derived.
pub(crate) fn hit_sources(
    state: &CurrentState,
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
    let sources = meeting
        .iter()
        .take(SOURCES_PER_HIT)
        .map(|citation| {
            Ok(HitSource {
                item_id: citation.item_id.clone(),
                version: citation.version.clone(),
                range: citation.range.map(source_range),
                state: state_of(state, citation)?,
            })
        })
        .collect::<Result<Vec<_>, ReadError>>()?;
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
fn derived_rows(
    state: &CurrentState,
    located: &Target,
) -> Result<Vec<(Place, DerivedEntry)>, ReadError> {
    let Some(citers) = state.derived_by.get(&located.item_id) else {
        return Ok(Vec::new());
    };
    let mut rows = Vec::new();
    for citer in citers {
        let item = state.items.get(citer).ok_or_else(|| {
            ReadError::new(
                ErrorCode::Maintenance,
                format!(
                    "item {} cites but is not current",
                    String::from(citer.clone())
                ),
            )
        })?;
        for (index, record) in item.derivations.iter().enumerate() {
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
                continue;
            };
            let mut worst = CitationState::Current;
            for citation in &matching {
                let cited = state_of(state, citation)?;
                if severity(cited).cmp(&severity(worst)) == Ordering::Greater {
                    worst = cited;
                }
            }
            rows.push((
                Place::Derived(citer.clone(), offset::wire(index)),
                DerivedEntry {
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
                },
            ));
        }
    }
    Ok(rows)
}

/// The rows after `after`, at most `limit` of them, as one served page.
fn page(
    rows: Rows,
    after: Option<&Place>,
    limit: u64,
    located: &Target,
    origin: Origin,
    direction: LineageDirection,
    state: &CurrentState,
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
        position: state.watermark.clone(),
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
