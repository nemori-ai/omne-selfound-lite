//! Range edits: how a change to parts of a text is judged.
//!
//! An edit names the item by its identifier and the version it was written
//! against. Each of its replacements is read against that version, then
//! placed on the current one by carrying it across every version in
//! between. If one of those versions touched what a replacement names, the
//! whole request is refused; nothing is applied in part. An accepted edit
//! removes only what it named.
//!
//! One request reports at most one refusal, in the order of the rows of the
//! totalization table: the item, the base version, the changes since it,
//! each replacement's place, the claim, a conflict, and only then the size
//! of what the edit would leave.

use engram_contract::{ErrorCode, ItemId, Path, Version};

use crate::decide::{Attempt, Session, Settles, Wanted, bump, misread};
use crate::edit::{Edit, Hunk, Span, Step, rebase, splice, well_formed};
use crate::kinds::Read;
use crate::{ByteSpan, Citation, Derivation, DerivationClaim, ItemValue, Violation};

/// An edit as its kind read it.
#[derive(Clone, Debug)]
pub(crate) struct EditWrite {
    pub item_id: ItemId,
    pub based_on: Option<Version>,
    pub edits: Vec<Asked>,
    pub claim: Option<DerivationClaim>,
}

/// One replacement as the caller named it.
#[derive(Clone, Debug)]
pub(crate) struct Asked {
    pub at: Locator,
    pub text: String,
}

/// How a replacement names what it replaces, in the base version.
#[derive(Clone, Debug)]
pub(crate) enum Locator {
    /// The one place this text occurs.
    Text(String),
    /// A byte range, both ends inclusive.
    Range { start: u64, end: u64 },
    /// The point before this byte.
    Before(u64),
}

/// A refusal of an edit of the item at `path`, when the path is known.
fn refuse(path: Option<&Path>, code: ErrorCode, message: String) -> Violation {
    Violation {
        index: 0,
        code,
        path: path.cloned(),
        message,
        details: Vec::new(),
        rule: None,
    }
}

fn with(mut violation: Violation, key: &str, value: String) -> Violation {
    violation.details.push((key.to_owned(), value));
    violation
}

/// Where each occurrence of `needle` starts in `body`, overlapping ones
/// included: `aa` occurs twice in `aaa`.
fn occurrences(body: &str, needle: &str) -> Vec<usize> {
    body.char_indices()
        .map(|(at, _)| at)
        .filter(|at| body[*at..].starts_with(needle))
        .collect()
}

/// The span a replacement names in the base body, or the refusal that says
/// why it names none. `index` is the replacement's place in the request.
fn located(base: &str, asked: &Asked, index: usize) -> Result<Span, (ErrorCode, String, String)> {
    match &asked.at {
        Locator::Text(old) => {
            let found = occurrences(base, old);
            match found[..] {
                [at] => Ok(Span {
                    start: wire(at),
                    end: wire(at + old.len()),
                }),
                [] => Err((
                    ErrorCode::TextNotFound,
                    format!("edit {index}: the text to replace does not occur in the base version"),
                    "0".to_owned(),
                )),
                _ => Err((
                    ErrorCode::TextAmbiguous,
                    format!(
                        "edit {index}: the text to replace occurs {} times in the base version; \
                         name it with more of its surroundings, or by a range",
                        found.len()
                    ),
                    found.len().to_string(),
                )),
            }
        }
        Locator::Range { start, end } => match end.checked_add(1) {
            Some(past) if start <= end => Ok(Span {
                start: *start,
                end: past,
            }),
            _ => Err((
                ErrorCode::RangeInvalid,
                format!("edit {index}: the range {start}..={end} is not a range"),
                String::new(),
            )),
        },
        Locator::Before(at) => Ok(Span {
            start: *at,
            end: *at,
        }),
    }
}

/// What is left of a span after one version's changes: the run from its
/// first surviving byte to its last. Bytes put in between survivors are
/// inside it; bytes put in at its edges are not. `None` when no byte of it
/// survives.
fn remains(span: Span, hunks: &[Hunk]) -> Option<Span> {
    let removed = |at: u64| {
        hunks
            .iter()
            .find(|hunk| hunk.start <= at && at < hunk.start.saturating_add(hunk.old))
    };
    let mut first = span.start;
    while let Some(hunk) = removed(first) {
        first = hunk.start.saturating_add(hunk.old);
    }
    if first >= span.end {
        return None;
    }
    let mut last = span.end - 1;
    while let Some(hunk) = removed(last) {
        last = hunk.start.checked_sub(1)?;
    }
    // Where a surviving byte is now: moved by every change that ends at or
    // before it.
    let now = |at: u64| {
        let (mut added, mut taken) = (0u64, 0u64);
        for hunk in hunks {
            if hunk.start.saturating_add(hunk.old) <= at {
                added = added.saturating_add(hunk.new);
                taken = taken.saturating_add(hunk.old);
            }
        }
        at.saturating_add(added).checked_sub(taken)
    };
    Some(Span {
        start: now(first)?,
        end: now(last)?.checked_add(1)?,
    })
}

fn remaining(span: ByteSpan, hunks: &[Hunk]) -> Option<ByteSpan> {
    let left = remains(
        Span {
            start: span.start(),
            end: span.end().checked_add(1)?,
        },
        hunks,
    )?;
    ByteSpan::new(left.start, left.end.checked_sub(1)?)
}

/// The provenance a text keeps across a change. A record keeps what is
/// left of the part it covers and is dropped when none of it is left; a
/// citation whose own part is gone is dropped, and a record left without
/// citations goes with it.
fn carried(derivations: &[Derivation], hunks: &[Hunk]) -> Vec<Derivation> {
    derivations
        .iter()
        .filter_map(|record| {
            let span = match record.span {
                Some(span) => Some(remaining(span, hunks)?),
                None => None,
            };
            let citations: Vec<Citation> = record
                .citations
                .iter()
                .filter_map(|citation| match citation.at {
                    None => Some(citation.clone()),
                    Some(at) => Some(Citation {
                        at: Some(remaining(at, hunks)?),
                        ..citation.clone()
                    }),
                })
                .collect();
            (!citations.is_empty() || record.citations.is_empty()).then(|| Derivation {
                kind: record.kind.clone(),
                processor: record.processor.clone(),
                span,
                citations,
            })
        })
        .collect()
}

/// The part of an edit's own text a citation supports: which replacement,
/// and where in its text. `None` for a citation that names no part.
type Part = Option<(usize, ByteSpan)>;

/// Which replacement's text a citation's `at` lies in, and where in it.
/// What an edit wrote is the texts of its replacements, one after another
/// in request order; `at` is a part of that, and has to lie in one
/// replacement's text, on character boundaries.
fn part_of(at: ByteSpan, edits: &[Asked]) -> Option<(usize, ByteSpan)> {
    let mut offset = 0u64;
    for (index, asked) in edits.iter().enumerate() {
        let length = wire(asked.text.len());
        if at.start() >= offset && at.end() < offset.saturating_add(length) {
            let own = ByteSpan::new(at.start() - offset, at.end() - offset)?;
            return own.slice(&asked.text).map(|_| (index, own));
        }
        offset = offset.saturating_add(length);
    }
    None
}

/// For each source of a claim, the part of this edit's text it supports,
/// when it names one; the refusal when a part named is no part of it.
fn parts_of(claim: &DerivationClaim, edits: &[Asked]) -> Result<Vec<Part>, String> {
    claim
        .sources
        .iter()
        .map(|source| match source.at {
            None => Ok(None),
            Some(at) => part_of(at, edits).map(Some).ok_or_else(|| {
                format!(
                    "at {}..={} does not lie on the text of one replacement of this call",
                    at.start(),
                    at.end()
                )
            }),
        })
        .collect()
}

/// The record a claim adds for this edit, once its replacements have
/// landed. It covers the run from the first text the edit wrote to the
/// last; an edit that wrote nothing covers nothing.
fn recorded(claim: &DerivationClaim, parts: &[Part], landed: &[Span]) -> Derivation {
    let citations = claim
        .sources
        .iter()
        .zip(parts)
        .map(|(source, part)| Citation {
            item_id: source.item_id.clone(),
            version: source.version.clone(),
            range: source.range,
            at: part.and_then(|(edit, own)| {
                let start = landed.get(edit)?.start;
                ByteSpan::new(
                    start.saturating_add(own.start()),
                    start.saturating_add(own.end()),
                )
            }),
        })
        .collect();
    let written: Vec<&Span> = landed.iter().filter(|span| !span.is_point()).collect();
    let span = match (
        written.iter().map(|span| span.start).min(),
        written.iter().map(|span| span.end).max(),
    ) {
        (Some(first), Some(past)) => ByteSpan::new(first, past - 1),
        _ => None,
    };
    Derivation {
        kind: claim.kind.clone(),
        processor: claim.processor.clone(),
        span,
        citations,
    }
}

/// Where each replacement's text is in the body the placed edits leave.
/// `placed` is in body order; a replacement already in place has its place
/// too.
fn landing(placed: &[Edit], changing: &[bool]) -> Vec<Span> {
    let (mut added, mut taken) = (0u64, 0u64);
    placed
        .iter()
        .zip(changing)
        .map(|(edit, changes)| {
            let start = edit.span.start.saturating_add(added).saturating_sub(taken);
            let length = wire(edit.text.len());
            if *changes {
                added = added.saturating_add(length);
                taken = taken.saturating_add(edit.span.end - edit.span.start);
            }
            Span {
                start,
                end: start.saturating_add(length),
            }
        })
        .collect()
}

/// The text an edit is about, as far as the first rows of the table need
/// it: where it is, what it holds now, what the version the edit names
/// held, and what each version in between changed.
struct Ground<'a> {
    path: &'a Path,
    current: &'a Version,
    body: &'a str,
    derivations: &'a [Derivation],
    base: &'a str,
    later: Vec<Step>,
}

/// Find the item, the version the edit was written against and the changes
/// since: the rows of the table up to the base version's text.
fn ground<'a>(
    session: &'a Session,
    write: &EditWrite,
) -> Result<Result<Ground<'a>, Violation>, Wanted> {
    let Some(based_on) = &write.based_on else {
        return Ok(Err(refuse(
            None,
            ErrorCode::InvalidRequest,
            "an edit names the version it was written against: without one its ranges have no \
             coordinates"
                .to_owned(),
        )));
    };
    let Some(current) = session.known_id(&write.item_id)? else {
        if let Some(mark) = session.erased_mark(&write.item_id)? {
            return Ok(Err(refuse(
                None,
                ErrorCode::Erased,
                format!(
                    "item {} was erased at position {}",
                    String::from(write.item_id.clone()),
                    mark.at
                ),
            )));
        }
        // Deleted, or never there: a version it had tells the two apart.
        let existed = session.committed(&write.item_id, based_on)?.is_some();
        return Ok(Err(refuse(
            None,
            ErrorCode::NotFound,
            if existed {
                "the item was deleted".to_owned()
            } else {
                "no item has this identifier".to_owned()
            },
        )));
    };
    let ItemValue::Text { body, derivations } = &current.value else {
        return Ok(Err(refuse(
            current.path.as_ref(),
            ErrorCode::WrongKind,
            "only a text item has parts to edit".to_owned(),
        )));
    };
    let Some(path) = current.path.as_ref() else {
        return Ok(Err(refuse(
            None,
            ErrorCode::Internal,
            "the host gave a text without its path".to_owned(),
        )));
    };
    if let Some(kept) = crate::decide::kept_as_is(session, current, path) {
        return Ok(Err(kept));
    }
    if based_on.get() > current.version.get() {
        return Ok(Err(refuse(
            Some(path),
            ErrorCode::NotFound,
            format!(
                "the item has no version {}; its latest is {}",
                based_on.get(),
                current.version.get()
            ),
        )));
    }
    let Some(later) = session.steps_since(&write.item_id, based_on)? else {
        return Ok(Err(with(
            refuse(
                Some(path),
                ErrorCode::BaseTooOld,
                format!(
                    "version {} lies further back than edits can be placed from; read the \
                     current version and write the edit against it",
                    based_on.get()
                ),
            ),
            "current_version",
            current.version.get().to_string(),
        )));
    };
    let base = if based_on.get() == current.version.get() {
        body.as_str()
    } else {
        match session
            .committed(&write.item_id, based_on)?
            .map(|view| &view.value)
        {
            Some(ItemValue::Text { body, .. }) => body.as_str(),
            _ => {
                return Ok(Err(refuse(
                    Some(path),
                    ErrorCode::NotFound,
                    format!("version {} of the item has no text", based_on.get()),
                )));
            }
        }
    };
    Ok(Ok(Ground {
        path,
        current: &current.version,
        body,
        derivations,
        base,
        later,
    }))
}

/// The replacements of a request in body order, each with its place in the
/// request: where each lies in the base version, and that together they
/// can be read against it.
fn arranged(ground: &Ground<'_>, edits: &[Asked]) -> Result<(Vec<usize>, Vec<Edit>), Violation> {
    let mut order = Vec::with_capacity(edits.len());
    for (index, asked) in edits.iter().enumerate() {
        match located(ground.base, asked, index) {
            Ok(span) => order.push((span, index)),
            Err((code, message, occurrences)) => {
                let mut refusal = with(
                    refuse(Some(ground.path), code, message),
                    "edit",
                    index.to_string(),
                );
                if code == ErrorCode::TextAmbiguous {
                    refusal = with(refusal, "occurrences", occurrences);
                }
                return Err(refusal);
            }
        }
    }
    order.sort_by_key(|(span, index)| (span.start, span.end, *index));
    let in_order: Vec<Edit> = order
        .iter()
        .map(|(span, index)| Edit {
            span: *span,
            text: edits[*index].text.clone(),
        })
        .collect();
    if !well_formed(ground.base, &in_order) {
        return Err(refuse(
            Some(ground.path),
            ErrorCode::RangeInvalid,
            "every edit lies inside the base version on character boundaries, no two edits \
             overlap, and at most one inserts at any point"
                .to_owned(),
        ));
    }
    Ok((
        order.into_iter().map(|(_, index)| index).collect(),
        in_order,
    ))
}

/// Whether a claim may stand on this edit: the item's citations stay
/// within the limit, each part named is a part of what the edit wrote, and
/// every source holds. Gives the parts back for the record.
fn supported(
    session: &Session,
    ground: &Ground<'_>,
    write: &EditWrite,
) -> Result<Result<Vec<Part>, Violation>, Wanted> {
    let Some(claim) = &write.claim else {
        return Ok(Ok(Vec::new()));
    };
    let refused = |code, message| Ok(Err(refuse(Some(ground.path), code, message)));
    let limit = session.model().limits.sources_per_item;
    let total = ground
        .derivations
        .iter()
        .map(|record| record.citations.len())
        .sum::<usize>()
        .saturating_add(claim.sources.len());
    if u64::try_from(total).map_or(true, |total| total > limit) {
        return refused(
            ErrorCode::TooManySources,
            format!("the item would cite {total} sources; the limit is {limit}"),
        );
    }
    let parts = match parts_of(claim, &write.edits) {
        Ok(parts) => parts,
        Err(message) => return refused(ErrorCode::RangeInvalid, message),
    };
    if let Err((code, message)) = session.ground(claim)? {
        return refused(code, message);
    }
    Ok(Ok(parts))
}

/// Change parts of the text an identifier names.
pub(crate) fn edit_text(session: &Session, read: &Read) -> Attempt {
    let Read::Edit(write) = read else {
        return Ok(Err(misread()));
    };
    let ground = match ground(session, write)? {
        Ok(ground) => ground,
        Err(refused) => return Ok(Err(refused)),
    };
    let (order, in_order) = match arranged(&ground, &write.edits) {
        Ok(arranged) => arranged,
        Err(refused) => return Ok(Err(refused)),
    };
    let parts = match supported(session, &ground, write)? {
        Ok(parts) => parts,
        Err(refused) => return Ok(Err(refused)),
    };
    let refused = |code, message| Ok(Err(refuse(Some(ground.path), code, message)));

    let placed = match rebase(&in_order, &ground.later) {
        Ok(placed) => placed,
        Err((at, by_version)) => {
            // `in_order` and `order` are one list seen two ways.
            let index = order.get(at).copied().unwrap_or(at);
            let conflict = refuse(
                Some(ground.path),
                ErrorCode::EditConflict,
                format!(
                    "edit {index}: version {by_version} changed the part it names; read the \
                     current version and write the edit against it"
                ),
            );
            return Ok(Err(with(
                with(conflict, "edit", index.to_string()),
                "by_version",
                by_version.to_string(),
            )));
        }
    };
    let changing: Vec<bool> = placed
        .iter()
        .map(|edit| edit.span.slice(ground.body) != Some(edit.text.as_str()))
        .collect();
    if !changing.contains(&true) {
        return Ok(Ok(Settles::Unchanged {
            item_id: write.item_id.clone(),
            version: ground.current.clone(),
        }));
    }
    let applied: Vec<Edit> = placed
        .iter()
        .zip(&changing)
        .filter(|(_, changes)| **changes)
        .map(|(edit, _)| edit.clone())
        .collect();
    let (body, hunks) = splice(ground.body, &applied);
    let limit = session.model().limits.text_body_bytes;
    if u64::try_from(body.len()).map_or(true, |size| size > limit) {
        return refused(
            ErrorCode::BodyTooLarge,
            format!(
                "the edit would leave {} bytes; the limit is {limit}",
                body.len()
            ),
        );
    }

    // Where each replacement landed, back in the order the request gave.
    let mut landed = vec![Span { start: 0, end: 0 }; write.edits.len()];
    for (index, span) in order.iter().zip(landing(&placed, &changing)) {
        landed[*index] = span;
    }
    let mut derivations = carried(ground.derivations, &hunks);
    if let Some(claim) = &write.claim {
        derivations.push(recorded(claim, &parts, &landed));
    }
    Ok(Ok(Settles::Edit {
        item_id: write.item_id.clone(),
        path: ground.path.clone(),
        version: bump(ground.current),
        placed: applied,
        landed,
        body,
        derivations,
    }))
}

fn wire(offset: usize) -> u64 {
    u64::try_from(offset).unwrap_or(u64::MAX)
}
