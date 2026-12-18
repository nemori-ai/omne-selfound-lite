//! Lineage: where a value came from, and what came from an item.
//!
//! A citation's state is never stored. It is computed, here and only here,
//! from the cited version and the source's version list: what happened to
//! the source after the version that was cited. Both directions of a lineage
//! read go through [`locate`] and the watermark gate like every other read,
//! and leave through one bounded page shape.
//!
//! A text, a media item, a node and an edge carry the same provenance and
//! are cited the same way. What differs is where current state keeps them,
//! so each question this module asks of an item is asked of both families.

use std::cmp::Ordering;
use std::num::NonZeroU64;

use engram_contract::{
    ByteRange, CitationState, Cite, DerivedEntry, ErrorCode, HitSource, HitSources, ItemId,
    ItemLineageResult, LineageDirection, NodeKey, Origin, Path, Position, SourceEntry,
    SourceEntrySourceKind, SourceRange, SourceRangeUnit, TypeName, Version,
};
use engram_kernel::Schema;

use crate::graph::type_name_of;
use crate::locate::{Address, Located, locate};
use crate::offset;
use crate::place::{Whereabouts, closed, erased_answer, span_of, whereabouts};
use crate::ports::StateView;
use crate::read::{
    DEFAULT_LIMIT, MAX_LIMIT, ReadError, Source, not_reached, past_derivations, past_structure,
};
use crate::record::{
    RecordedCitation, RecordedDerivation, RecordedRange, RecordedSpan, RecordedUnit,
};
use crate::scope::ReadScope;
use crate::state::{self, Change, ItemEntry, ItemKind, SCAN_PAGE, VersionRow};
use crate::structure::{self, StructEntry, StructKind, StructRow};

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
    let written = (!source.deleted).then_some(&source.written);
    standing(cited.change, &cited.version, written)
}

/// The one rule behind every citation state. `written` is the latest
/// version that gave the source a value, or `None` once it is deleted.
fn standing(
    cited: Change,
    cited_version: &Version,
    written: Option<&Version>,
) -> Option<CitationState> {
    if cited == Change::Deleted {
        return None;
    }
    Some(match written {
        None => CitationState::SourceDeleted,
        Some(written) if written.get() > cited_version.get() => CitationState::Stale,
        Some(_) => CitationState::Current,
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
        CitationState::LostGrounding => 3,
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
    /// A past version of a node or an edge.
    Kept(StructRow),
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
        LineageDirection::Sources => {
            Rows::Sources(source_rows(source.view, source.scope, &derivations).await?)
        }
        LineageDirection::Derived => {
            Rows::Derived(derived_rows(source.view, source.scope, &located).await?)
        }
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
    if let Address::Path(path) = address {
        source.scope.admit_path(path)?;
    }
    let found = locate_for(source.view, source.scope.domain(), address).await?;
    let item_id = match &found {
        Found::Absent => None,
        Found::Tombstone(tombstone) => Some(&tombstone.item_id),
        Found::Version(located) => Some(&located.item_id),
    };
    if let Some(item_id) = item_id
        && !source.scope.sees(source.view, item_id).await?
    {
        // By identifier, an item the caller may not read is not there; by
        // path, the item at the path is refused.
        if let (Address::Path(path), Some(entry)) =
            (address, state::item(source.view, item_id).await?)
        {
            source.scope.admit_item(entry.kind, path)?;
        }
        return Ok(Err(not_found(address)));
    }
    Ok(match found {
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
            past_derivations(
                source.log,
                source.keyring,
                source.tenant,
                &located.item_id,
                row,
            )
            .await?
        }
        Held::Kept(row) => {
            past_structure(
                source.log,
                source.keyring,
                source.tenant,
                &located.item_id,
                row,
            )
            .await?
            .derivations
        }
    })
}

struct Tombstoned {
    item_id: ItemId,
    version: Version,
    /// The path a text or a media item had; a node or an edge has none.
    path: Option<Path>,
    located: Target,
}

enum Found {
    Absent,
    Tombstone(Tombstoned),
    Version(Target),
}

async fn locate_for(
    view: &dyn StateView,
    domain: &str,
    address: &Address,
) -> Result<Found, ReadError> {
    let cited = match address {
        Address::Item { version, .. } => version.as_ref().map(|version| version.get()),
        Address::Path(_) => None,
    };
    Ok(match locate(view, domain, address).await? {
        Located::Absent => match address {
            Address::Item { item_id, version } => {
                locate_structure(view, domain, item_id, version.as_ref(), cited).await?
            }
            Address::Path(_) => Found::Absent,
        },
        Located::Erased { item_id, mark } => {
            return Err(erased_answer(&item_id, &mark));
        }
        Located::Reclaimed {
            item_id,
            version,
            through,
        } => {
            return Err(crate::place::history_expired(&item_id, &version, &through));
        }
        Located::Tombstone { item_id, row, .. } => Found::Tombstone(Tombstoned {
            item_id: item_id.clone(),
            version: row.version.clone(),
            path: Some(row.path),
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

/// The node or the edge an identifier names, at the version asked for or
/// its latest. A deleted one is never written again, so only its latest
/// version can be a tombstone.
async fn locate_structure(
    view: &dyn StateView,
    domain: &str,
    item_id: &ItemId,
    version: Option<&Version>,
    cited: Option<u64>,
) -> Result<Found, ReadError> {
    let Some(entry) = structure::entry(view, item_id)
        .await?
        .filter(|entry| entry.domain == domain)
    else {
        return Ok(Found::Absent);
    };
    let wanted = version.unwrap_or(&entry.version).clone();
    let target = |held| Target {
        item_id: item_id.clone(),
        version: wanted.clone(),
        held,
        cited,
    };
    if wanted.get() != entry.version.get() {
        return Ok(match structure::row(view, item_id, &wanted).await? {
            Some(row) => Found::Version(target(Held::Kept(row))),
            None => Found::Absent,
        });
    }
    Ok(if entry.deleted {
        Found::Tombstone(Tombstoned {
            item_id: item_id.clone(),
            version: wanted.clone(),
            path: None,
            located: target(Held::Nothing),
        })
    } else {
        Found::Version(target(Held::Now(entry.derivations)))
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
/// The sources a version cites that the caller sees. A source keeps its
/// place among all the citations, so a cursor means the same to every
/// reader.
async fn source_rows(
    view: &dyn StateView,
    scope: &ReadScope,
    derivations: &[RecordedDerivation],
) -> Result<Vec<(Place, SourceEntry)>, ReadError> {
    let mut rows = Vec::new();
    let mut place = 0u64;
    for record in derivations {
        for citation in &record.citations {
            let at = Place::Source(place);
            place += 1;
            if scope.sees(view, &citation.item_id).await? {
                rows.push((at, source_entry(view, record, citation).await?));
            }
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
    let source_kind = match source.kind {
        SourceKind::Item(ItemKind::Text) => SourceEntrySourceKind::Text,
        SourceKind::Item(ItemKind::Media) => SourceEntrySourceKind::Media,
        SourceKind::Structure(StructKind::Node) => SourceEntrySourceKind::Node,
        SourceKind::Structure(StructKind::Edge) => SourceEntrySourceKind::Edge,
    };
    Ok(SourceEntry {
        kind: record.kind.clone(),
        processor: record.processor.clone(),
        span: record.span.map(byte_range),
        item_id: citation.item_id.clone(),
        version: citation.version.clone(),
        range: citation.range.map(source_range),
        range_now: source.range_now.map(source_range),
        at: citation.at.map(byte_range),
        state: cited_state,
        source_kind,
        source_path: source.path,
        latest_version: source.latest,
    })
}

enum SourceKind {
    Item(ItemKind),
    Structure(StructKind),
}

/// A cited source as a `sources` row shows it.
struct CitedSource {
    kind: SourceKind,
    /// Where a text or a media item is now. A deleted one has no path, and
    /// neither has a node or an edge.
    path: Option<Path>,
    latest: Version,
    /// Where the cited range is in the source's latest version, when the
    /// citation names bytes of a text and nothing has touched them.
    range_now: Option<RecordedRange>,
}

/// The state of a citation of a byte range of a text whose source was
/// written again since: current, with where the range is now, when no
/// version in between touched the range; stale when one did, and when
/// there are more versions in between than one read checks.
async fn by_range(
    view: &dyn StateView,
    citation: &RecordedCitation,
    range: RecordedRange,
    latest: &Version,
) -> Result<(CitationState, Option<RecordedRange>), ReadError> {
    let span = span_of(range.start, range.end);
    let found = whereabouts(
        view,
        &citation.item_id,
        citation.version.get(),
        span,
        latest.get(),
    )
    .await?;
    Ok(match found {
        Whereabouts::At(now) => (
            CitationState::Current,
            closed(now).map(|(start, end)| RecordedRange {
                unit: RecordedUnit::Bytes,
                start,
                end,
            }),
        ),
        Whereabouts::Changed(_) | Whereabouts::Unchecked(..) => (CitationState::Stale, None),
    })
}

/// The state of a stored citation, with its source as it is now: from the
/// row of the cited version and what the source's entry says happened
/// since. Every version of a node or an edge but its deletion gives it a
/// value, so its latest version is the latest one written.
async fn cited(
    view: &dyn StateView,
    citation: &RecordedCitation,
) -> Result<(CitationState, CitedSource), ReadError> {
    let found = if let Some(source) = state::item(view, &citation.item_id).await? {
        let row = state::version_row(view, &citation.item_id, &citation.version).await?;
        let mut judged = citation_state(row.as_ref(), &source).map(|state| (state, None));
        // A citation of bytes of a text is about those bytes: a write that
        // left them alone leaves the citation current.
        let bytes = citation
            .range
            .filter(|range| range.unit == RecordedUnit::Bytes && source.kind == ItemKind::Text);
        if let (Some((state, _)), Some(range)) = (judged, bytes) {
            judged = Some(match state {
                CitationState::Stale => by_range(view, citation, range, &source.version).await?,
                CitationState::Current => (state, Some(range)),
                CitationState::SourceDeleted | CitationState::LostGrounding => (state, None),
            });
        }
        judged.map(|(cited_state, range_now)| {
            (
                cited_state,
                CitedSource {
                    kind: SourceKind::Item(source.kind),
                    path: (!source.deleted).then_some(source.path),
                    latest: source.version,
                    range_now,
                },
            )
        })
    } else if let Some(source) = structure::entry(view, &citation.item_id).await? {
        structure::row(view, &citation.item_id, &citation.version)
            .await?
            .and_then(|row| {
                let written = (!source.deleted).then_some(&source.version);
                standing(row.change, &row.version, written)
            })
            .map(|cited_state| {
                (
                    cited_state,
                    CitedSource {
                        kind: SourceKind::Structure(source.kind),
                        path: None,
                        latest: source.version,
                        range_now: None,
                    },
                )
            })
    } else if let Some(mark) = state::erased(view, &citation.item_id).await? {
        Some((
            CitationState::LostGrounding,
            CitedSource {
                kind: match mark.kind {
                    state::ErasedKind::Text => SourceKind::Item(ItemKind::Text),
                    state::ErasedKind::Media => SourceKind::Item(ItemKind::Media),
                    state::ErasedKind::Node => SourceKind::Structure(StructKind::Node),
                    state::ErasedKind::Edge => SourceKind::Structure(StructKind::Edge),
                },
                path: None,
                latest: mark.version,
                range_now: None,
            },
        ))
    } else {
        None
    };
    found.ok_or_else(|| unreachable_citation(citation))
}

/// How many sources a value's provenance cites, and the first `most` of
/// them as `sources` rows.
pub(crate) async fn first_sources(
    view: &dyn StateView,
    scope: &ReadScope,
    derivations: &[RecordedDerivation],
    most: usize,
) -> Result<(u64, Vec<SourceEntry>), ReadError> {
    // Only the sources the caller sees are listed and counted.
    let mut total = 0usize;
    let mut first = Vec::new();
    for record in derivations {
        for citation in &record.citations {
            if !scope.sees(view, &citation.item_id).await? {
                continue;
            }
            total += 1;
            if first.len() < most {
                first.push(source_entry(view, record, citation).await?);
            }
        }
    }
    Ok((offset::wire(total), first))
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
    scope: &ReadScope,
    derivations: &[RecordedDerivation],
    start: u64,
    end: u64,
) -> Result<Option<HitSources>, ReadError> {
    if derivations.is_empty() {
        return Ok(None);
    }
    let mut meeting: Vec<&RecordedCitation> = Vec::new();
    for record in derivations {
        for citation in &record.citations {
            let governs = citation
                .at
                .or(record.span)
                .is_some_and(|governed| governed.start <= end && start <= governed.end);
            // Only the sources the caller sees are named and counted.
            if governs && scope.sees(view, &citation.item_id).await? {
                meeting.push(citation);
            }
        }
    }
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
    scope: &ReadScope,
    located: &Target,
) -> Result<Vec<(Place, DerivedEntry)>, ReadError> {
    let mut rows = Vec::new();
    let mut after: Option<ItemId> = None;
    // The domain's types, read once and only if a node or an edge cites.
    let mut schema: Option<Schema> = None;
    loop {
        let citers = state::citer_page(view, &located.item_id, after.as_ref()).await?;
        let last = citers.len() < SCAN_PAGE;
        for item_id in citers {
            after = Some(item_id.clone());
            // Only what the caller sees was derived, as far as it can tell.
            if !scope.sees(view, &item_id).await? {
                continue;
            }
            let citer = citer(view, scope.domain(), &mut schema, &item_id).await?;
            for (index, record) in citer.derivations.iter().enumerate() {
                if let Some(row) = derived_row(view, located, &citer, record).await? {
                    rows.push((Place::Derived(item_id.clone(), offset::wire(index)), row));
                }
            }
        }
        if last {
            return Ok(rows);
        }
    }
}

/// A current item that cites, as a `derived` row shows it: a text by its
/// path, a node by its type and key, an edge by its type.
struct Citer {
    item_id: ItemId,
    version: Version,
    path: Option<Path>,
    type_name: Option<TypeName>,
    key: Option<NodeKey>,
    derivations: Vec<RecordedDerivation>,
}

/// The current item behind an entry of the index of citers. The index
/// holds only current items, so anything else means the state is damaged.
async fn citer(
    view: &dyn StateView,
    domain: &str,
    schema: &mut Option<Schema>,
    item_id: &ItemId,
) -> Result<Citer, ReadError> {
    let damaged = |what: &str| {
        ReadError::new(
            ErrorCode::Maintenance,
            format!("item {} cites but {what}", String::from(item_id.clone())),
        )
    };
    if let Some(item) = state::item(view, item_id).await? {
        if item.deleted {
            return Err(damaged("is not current"));
        }
        return Ok(Citer {
            item_id: item_id.clone(),
            version: item.version,
            path: Some(item.path),
            type_name: None,
            key: None,
            derivations: item.derivations,
        });
    }
    let entry: StructEntry = structure::entry(view, item_id)
        .await?
        .filter(|entry| !entry.deleted)
        .ok_or_else(|| damaged("is not current"))?;
    let types = match schema {
        Some(types) => types,
        None => schema.insert(state::schema(view, domain).await?),
    };
    let key = entry
        .key
        .as_deref()
        .map(NodeKey::try_from)
        .transpose()
        .map_err(|_| damaged("holds a key the contract does not admit"))?;
    Ok(Citer {
        item_id: item_id.clone(),
        version: entry.version,
        path: None,
        type_name: Some(type_name_of(types, entry.type_number)?),
        key,
        derivations: entry.derivations,
    })
}

/// The row of one provenance record of a citing item, when it cites the
/// located item at all: its citations of that item and their worst state.
async fn derived_row(
    view: &dyn StateView,
    located: &Target,
    citer: &Citer,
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
        item_id: citer.item_id.clone(),
        path: citer.path.clone(),
        type_: citer.type_name.clone(),
        key: citer.key.clone(),
        version: citer.version.clone(),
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
