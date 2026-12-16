//! The search face: admission, candidate review and a bounded page.
//!
//! Literal search scans the current state itself, so its hits are already
//! authoritative and need no review. Keyword search asks the side-band and
//! reviews every candidate against the current state. Both leave through the
//! same page shape.

use engram_contract::{
    ByteRange, Coverage, CoverageReadiness, ErrorCode, Origin, Path, Position, SearchHit,
    SearchResult, SearchResultMode, Snippet, TenantId,
};
use serde::{Deserialize, Serialize};

use crate::lineage;
use crate::offset;
use crate::passage::passages;
use crate::ports::{IndexError, KeywordQuery, StateView};
use crate::project::{Projector, Readiness, readiness};
use crate::read::{ReadError, not_reached};
use crate::scope::ReadScope;
use crate::state::{self, ItemKind, PathEntry, SCAN_PAGE};

/// The default page size when the caller does not name one.
pub const DEFAULT_LIMIT: u64 = 10;
/// The largest page size the face accepts.
pub const MAX_LIMIT: u64 = 50;
/// The largest query, in bytes.
pub const MAX_QUERY_BYTES: usize = 1_024;
/// The largest snippet, in bytes.
pub const MAX_SNIPPET_BYTES: usize = 600;
/// The most match ranges one hit carries.
pub const MAX_MATCH_RANGES: usize = 8;

/// One passage's matches: `(passage_start, passage_end, match_ranges)`.
type PassageMatches = (u64, u64, Vec<(u64, u64)>);

/// A literal request, after the wire shape has been parsed.
#[derive(Debug)]
pub struct LiteralQuery {
    pub text: String,
    pub prefix: Option<Path>,
    /// Only texts of this origin.
    pub origin: Option<Origin>,
    pub cursor: Option<String>,
    pub limit: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct Cursor {
    path: String,
    start: u64,
}

fn encode_cursor(path: &Path, start: u64) -> String {
    serde_json::to_string(&Cursor {
        path: path.to_string(),
        start,
    })
    .expect("a cursor is serializable")
}

fn decode_cursor(raw: &str) -> Result<(String, u64), ReadError> {
    let cursor: Cursor = serde_json::from_str(raw).map_err(|error| {
        ReadError::new(ErrorCode::InvalidRequest, format!("bad cursor: {error}"))
    })?;
    Ok((cursor.path, cursor.start))
}

/// Run a literal search over the current state.
///
/// Admission order is position, query, limit, cursor. A page is taken from
/// the ordered hits; `total` counts every matching passage, not the rest.
pub async fn search_literal(
    view: &dyn StateView,
    scope: &ReadScope,
    query: &LiteralQuery,
    at_least: Option<&Position>,
) -> Result<SearchResult, ReadError> {
    let position = view.watermark();
    if let Some(requested) = not_reached(&position, at_least) {
        return Ok(SearchResult::NotCaughtUp {
            requested,
            watermark: position,
        });
    }
    if query.text.is_empty() {
        return Err(ReadError::new(
            ErrorCode::InvalidRequest,
            "a search query must not be empty",
        ));
    }
    if query.text.len() > MAX_QUERY_BYTES {
        return Err(ReadError::new(
            ErrorCode::QueryTooLarge,
            format!(
                "the query is {} bytes; the limit is {MAX_QUERY_BYTES}",
                query.text.len()
            ),
        ));
    }
    if query.limit == 0 || query.limit > MAX_LIMIT {
        return Err(ReadError::new(
            ErrorCode::LimitTooLarge,
            format!(
                "the limit is {}; it must be between 1 and {MAX_LIMIT}",
                query.limit
            ),
        ));
    }
    let after = match &query.cursor {
        Some(raw) => Some(decode_cursor(raw)?),
        None => None,
    };
    let prefix = query
        .prefix
        .as_ref()
        .map_or_default(|prefix| prefix.to_string());

    let mut hits = Vec::new();
    // Only the parts of the prefix the caller's grants reach are scanned,
    // in path order.
    for reached in scope.scan(&prefix) {
        let mut scanned: Option<Path> = None;
        loop {
            let page = state::path_page(view, scope.domain(), &reached, scanned.as_ref()).await?;
            let last = page.len() < SCAN_PAGE;
            for (path, reference) in page {
                scanned = Some(path.clone());
                // The filters come before counting, so `total` is of this
                // origin and of what the caller sees.
                let wanted = reference.kind == ItemKind::Text
                    && query
                        .origin
                        .is_none_or(|origin| origin == origin_of(&reference))
                    && scope.sees_item(reference.kind, &path);
                if !wanted {
                    continue;
                }
                let Some(body) = state::body(view, &reference.item_id).await? else {
                    continue;
                };
                collect_hits(&path, &reference, &body, &query.text, &mut hits);
            }
            if last {
                break;
            }
        }
    }
    let total = offset::wire(hits.len());
    if let Some((after_path, after_start)) = &after {
        hits.retain(|hit| {
            let path = hit.path.to_string();
            path.as_str() > after_path.as_str()
                || (path.as_str() == after_path.as_str() && hit.range.start > *after_start)
        });
    }
    let partial = offset::wire(hits.len()) > query.limit;
    hits.truncate(offset::bound(query.limit));
    let hits = with_sources(view, scope, hits).await?;
    let next = partial
        .then(|| {
            hits.last()
                .map(|hit| encode_cursor(&hit.path, hit.range.start))
        })
        .flatten();

    Ok(SearchResult::Served {
        mode: SearchResultMode::Literal,
        hits,
        total,
        partial,
        next,
        position: position.clone(),
        coverage: Coverage {
            head: position,
            readiness: CoverageReadiness::Ready,
        },
    })
}

/// The origin a path entry says its item's current value has.
fn origin_of(reference: &PathEntry) -> Origin {
    if reference.derived {
        Origin::Derived
    } else {
        Origin::Original
    }
}

fn collect_hits(
    path: &Path,
    reference: &PathEntry,
    body: &str,
    text: &str,
    hits: &mut Vec<SearchHit>,
) {
    let passages = passages(body);
    // Group matches by the passage their start byte falls in.
    let mut grouped: Vec<PassageMatches> = Vec::new();
    let mut cursor = 0usize;
    while let Some(index) = body[cursor..].find(text) {
        let start = cursor + index;
        let end = start + text.len();
        let found = (offset::wire(start), offset::wire(end - 1));
        if let Some(passage) = passages
            .iter()
            .find(|passage| passage.start <= found.0 && found.0 <= passage.end)
        {
            match grouped.last_mut() {
                Some((key_start, _, matches)) if *key_start == passage.start => {
                    matches.push(found);
                }
                _ => grouped.push((passage.start, passage.end, vec![found])),
            }
        }
        cursor = end;
        if cursor >= body.len() {
            break;
        }
    }
    for (start, end, matches) in grouped {
        let first = matches[0];
        let (snippet_text, snippet_range) = snippet(body, start, end, first);
        hits.push(SearchHit {
            item_id: reference.item_id.clone(),
            path: path.clone(),
            version: reference.version.clone(),
            range: ByteRange { start, end },
            snippet: Snippet {
                text: snippet_text,
                range: snippet_range,
            },
            match_ranges: matches
                .iter()
                .take(MAX_MATCH_RANGES)
                .map(|(start, end)| ByteRange {
                    start: *start,
                    end: *end,
                })
                .collect(),
            score: None,
            derived_from: None,
        });
    }
}

/// Hits as served: each on a derived text carries the citations that meet
/// its range. Both search modes finish their page here.
async fn with_sources(
    view: &dyn StateView,
    scope: &ReadScope,
    hits: Vec<SearchHit>,
) -> Result<Vec<SearchHit>, ReadError> {
    let mut served = Vec::with_capacity(hits.len());
    for mut hit in hits {
        let item = state::item(view, &hit.item_id).await?.ok_or_else(|| {
            ReadError::new(
                ErrorCode::Maintenance,
                "a hit names an item the current state does not hold",
            )
        })?;
        hit.derived_from = lineage::hit_sources(
            view,
            scope,
            &item.derivations,
            hit.range.start,
            hit.range.end,
        )
        .await?;
        served.push(hit);
    }
    Ok(served)
}

/// A window of at most [`MAX_SNIPPET_BYTES`] around the first match, clamped
/// to the passage and cut on character boundaries.
fn snippet(
    body: &str,
    passage_start: u64,
    passage_end: u64,
    first: (u64, u64),
) -> (String, ByteRange) {
    let [start, end, center] = [passage_start, passage_end, first.0].map(|offset| {
        offset::index(offset).expect("a passage and its matches lie inside the body")
    });
    let mut window_start = center.saturating_sub(MAX_SNIPPET_BYTES / 2).max(start);
    let mut window_end = (window_start + MAX_SNIPPET_BYTES - 1).min(end);
    window_start = window_end.saturating_sub(MAX_SNIPPET_BYTES - 1).max(start);
    while window_start < window_end && !body.is_char_boundary(window_start) {
        window_start += 1;
    }
    while window_end > window_start && !body.is_char_boundary(window_end + 1) {
        window_end -= 1;
    }
    (
        body[window_start..=window_end].to_owned(),
        ByteRange {
            start: offset::wire(window_start),
            end: offset::wire(window_end),
        },
    )
}

/// A keyword request, after the wire shape has been parsed.
#[derive(Debug)]
pub struct KeywordRequest {
    pub text: String,
    pub all_terms: bool,
    pub prefix: Option<Path>,
    /// Only passages of this origin; the index filters and counts them.
    pub origin: Option<Origin>,
    pub cursor: Option<String>,
    pub limit: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct OffsetCursor {
    offset: u64,
}

fn encode_offset(offset: u64) -> String {
    serde_json::to_string(&OffsetCursor { offset }).expect("a cursor is serializable")
}

fn decode_offset(raw: &str) -> Result<u64, ReadError> {
    let cursor: OffsetCursor = serde_json::from_str(raw).map_err(|error| {
        ReadError::new(ErrorCode::InvalidRequest, format!("bad cursor: {error}"))
    })?;
    Ok(cursor.offset)
}

/// Run a keyword search through the side-band.
///
/// Admission order is request, readiness, position, execution. Candidates
/// are reviewed against current state before they become hits; a page that
/// is short after review is back-filled, at most [`MAX_BACKFILL_ROUNDS`]
/// times. `total` is the index's match count at its watermark.
pub async fn search_keyword(
    view: &dyn StateView,
    scope: &ReadScope,
    projector: &Projector,
    tenant: &TenantId,
    query: &KeywordRequest,
    at_least: Option<&Position>,
) -> Result<SearchResult, ReadError> {
    admit(&query.text, query.limit)?;
    let head = view.watermark();
    let readiness = readiness(projector, &head, tenant)
        .await
        .map_err(|error| match error {
            IndexError::Corrupt(detail) => ReadError::new(ErrorCode::Degraded, detail),
            other => ReadError::new(
                ErrorCode::Degraded,
                format!("the keyword index is unusable: {other:?}"),
            ),
        })?;
    // A keyword result reflects the index watermark, not the materialized
    // head: that is what makes "stale" observable and `at_least` honest.
    let indexed_through = projector
        .mark(tenant)
        .await
        .map_err(|error| ReadError::new(ErrorCode::Degraded, format!("{error:?}")))?
        .map_or_else(|| Position::from(0u64), |mark| mark.watermark);
    if let Some(requested) = not_reached(&indexed_through, at_least) {
        return Ok(SearchResult::NotCaughtUp {
            requested,
            watermark: indexed_through,
        });
    }
    let mut offset = match &query.cursor {
        Some(raw) => decode_offset(raw)?,
        None => 0,
    };
    let mut hits: Vec<SearchHit> = Vec::new();
    let mut total = 0u64;
    let want = query.limit.saturating_mul(2);
    for round in 0..MAX_BACKFILL_ROUNDS {
        let page = projector
            .index()
            .search(
                tenant,
                &KeywordQuery {
                    domain: scope.domain().to_owned(),
                    text: query.text.clone(),
                    all_terms: query.all_terms,
                    prefix: query.prefix.clone(),
                    seen: scope.seen(ItemKind::Text),
                    origin: query.origin,
                    offset,
                    limit: want,
                },
            )
            .await
            .map_err(|error| match error {
                IndexError::NoTerms => ReadError::new(
                    ErrorCode::InvalidRequest,
                    "the query carries no indexable terms",
                ),
                other => ReadError::new(
                    ErrorCode::Degraded,
                    format!("the keyword index failed: {other:?}"),
                ),
            })?;
        total = page.total;
        let mut consumed = 0u64;
        for candidate in &page.candidates {
            consumed += 1;
            if let Some(hit) = review(view, scope, projector, query, candidate).await? {
                hits.push(hit);
                if offset::wire(hits.len()) == query.limit {
                    break;
                }
            }
        }
        // The cursor advances past every candidate this page examined, not
        // past the whole fetched window: a page that stopped at the limit
        // must not skip the candidates it never looked at.
        offset += consumed;
        let exhausted = consumed < want || offset >= total;
        if offset::wire(hits.len()) == query.limit || exhausted || round + 1 == MAX_BACKFILL_ROUNDS
        {
            break;
        }
    }
    let hits = with_sources(view, scope, hits).await?;
    let partial = offset < total;
    let next = partial.then(|| encode_offset(offset));
    Ok(SearchResult::Served {
        mode: SearchResultMode::Keyword,
        hits,
        total,
        partial,
        next,
        position: indexed_through,
        coverage: Coverage {
            head,
            readiness: CoverageReadiness::from(match readiness {
                Readiness::Ready => Readiness::Ready,
                Readiness::Stale => Readiness::Stale,
            }),
        },
    })
}

/// The most rounds one page may spend back-filling.
pub const MAX_BACKFILL_ROUNDS: usize = 4;

fn admit(text: &str, limit: u64) -> Result<(), ReadError> {
    if text.is_empty() {
        return Err(ReadError::new(
            ErrorCode::InvalidRequest,
            "a search query must not be empty",
        ));
    }
    if text.len() > MAX_QUERY_BYTES {
        return Err(ReadError::new(
            ErrorCode::QueryTooLarge,
            format!(
                "the query is {} bytes; the limit is {MAX_QUERY_BYTES}",
                text.len()
            ),
        ));
    }
    if limit == 0 || limit > MAX_LIMIT {
        return Err(ReadError::new(
            ErrorCode::LimitTooLarge,
            format!("the limit is {limit}; it must be between 1 and {MAX_LIMIT}"),
        ));
    }
    Ok(())
}

/// Review one candidate against current state. A stale version, a non-text
/// item, or a range that no longer fits is dropped silently: the candidate
/// page is not authority.
async fn review(
    view: &dyn StateView,
    scope: &ReadScope,
    projector: &Projector,
    query: &KeywordRequest,
    candidate: &crate::ports::Candidate,
) -> Result<Option<SearchHit>, ReadError> {
    let Some(item) = state::item(view, &candidate.item_id).await? else {
        return Ok(None);
    };
    // The index's path may be older than the item's: the caller sees the
    // item where it is now.
    if item.deleted
        || item.kind != ItemKind::Text
        || item.version != candidate.version
        || !scope.sees_item(item.kind, &item.path)
    {
        return Ok(None);
    }
    let Some(body) = state::body(view, &candidate.item_id).await? else {
        return Ok(None);
    };
    let body = body.as_str();
    let Some(passage) = offset::closed_slice(body, candidate.start, candidate.end) else {
        return Ok(None);
    };
    let spans: Vec<(u64, u64)> = projector
        .index()
        .spans(&query.text, passage)
        .into_iter()
        .map(|(span_start, span_end)| (span_start + candidate.start, span_end + candidate.start))
        .collect();
    let first = spans
        .first()
        .copied()
        .unwrap_or((candidate.start, candidate.end));
    let (snippet_text, snippet_range) = snippet(body, candidate.start, candidate.end, first);
    Ok(Some(SearchHit {
        item_id: candidate.item_id.clone(),
        path: item.path.clone(),
        version: item.version.clone(),
        range: ByteRange {
            start: candidate.start,
            end: candidate.end,
        },
        snippet: Snippet {
            text: snippet_text,
            range: snippet_range,
        },
        match_ranges: spans
            .iter()
            .take(MAX_MATCH_RANGES)
            .map(|(start, end)| ByteRange {
                start: *start,
                end: *end,
            })
            .collect(),
        score: Some(f64::from(candidate.score)),
        derived_from: None,
    }))
}
