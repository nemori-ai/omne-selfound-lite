//! The search face: admission, candidate review and a bounded page.
//!
//! Literal search scans the current state directly; its hits are already
//! authoritative, so no review step is needed. Keyword search arrives in the
//! next slice and reuses the same page shape.

use engram_contract::{
    ByteRange, Coverage, CoverageReadiness, ErrorCode, Path, Position, SearchHit, SearchResult,
    SearchResultMode, Snippet,
};
use serde::{Deserialize, Serialize};

use crate::current::{CurrentState, ItemKind};
use crate::passage::passages;
use crate::read::ReadError;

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
pub struct LiteralQuery {
    pub text: String,
    pub prefix: Option<Path>,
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
pub fn search_literal(
    state: &CurrentState,
    query: &LiteralQuery,
    at_least: Option<&Position>,
) -> Result<SearchResult, ReadError> {
    if let Some(requested) = at_least
        && requested.0 > state.watermark.0
    {
        return Ok(SearchResult::NotCaughtUp {
            requested: requested.clone(),
            watermark: state.watermark.clone(),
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
        .map(|prefix| prefix.to_string())
        .unwrap_or_default();

    let mut hits = Vec::new();
    for (path, reference) in &state.items_by_path {
        if reference.kind != ItemKind::Text || !path.starts_with(&prefix) {
            continue;
        }
        let Some(item) = state.items.get(&reference.item_id) else {
            continue;
        };
        let body = item.body.as_deref().unwrap_or_default();
        collect_hits(path, reference, body, &query.text, &mut hits);
    }
    let total = hits.len() as u64;
    if let Some((after_path, after_start)) = &after {
        hits.retain(|hit| {
            let path = hit.path.to_string();
            path.as_str() > after_path.as_str()
                || (path.as_str() == after_path.as_str() && hit.range.start > *after_start)
        });
    }
    let partial = hits.len() as u64 > query.limit;
    hits.truncate(query.limit as usize);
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
        position: state.watermark.clone(),
        coverage: Coverage {
            head: state.watermark.clone(),
            readiness: CoverageReadiness::Ready,
        },
    })
}

fn collect_hits(
    path: &Path,
    reference: &crate::current::ItemRef,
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
        if let Some(passage) = passages
            .iter()
            .find(|passage| passage.start as usize <= start && start <= passage.end as usize)
        {
            match grouped.last_mut() {
                Some((key_start, _, matches)) if *key_start == passage.start => {
                    matches.push((start as u64, (end - 1) as u64));
                }
                _ => grouped.push((
                    passage.start,
                    passage.end,
                    vec![(start as u64, (end - 1) as u64)],
                )),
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
        });
    }
}

/// A window of at most [`MAX_SNIPPET_BYTES`] around the first match, clamped
/// to the passage and cut on character boundaries.
fn snippet(
    body: &str,
    passage_start: u64,
    passage_end: u64,
    first: (u64, u64),
) -> (String, ByteRange) {
    let start = passage_start as usize;
    let end = passage_end as usize;
    let center = first.0 as usize;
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
            start: window_start as u64,
            end: window_end as u64,
        },
    )
}
