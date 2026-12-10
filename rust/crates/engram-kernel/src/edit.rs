//! Position arithmetic for range edits.
//!
//! Positions are bytes of a text's UTF-8 body. A [`Span`] is half open; a
//! span of no bytes is an insert point. Every version of a text carries the
//! changes it made as [`Hunk`]s, in the coordinates of the version before
//! it. Whether a change touched a span has one definition, [`carry`], and
//! everything that asks that question goes through it: placing an edit
//! written against an older version, locating a cited range, and carrying
//! provenance along.
//!
//! A change that lies wholly before a span, or wholly after it, did not
//! touch it; ends that only meet do not touch. At an insert point, a change
//! that ends there lies before it and one that starts there lies after it,
//! so two inserts at one point stay in the order they were committed in.

/// A half-open run of bytes, `start <= end`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub start: u64,
    pub end: u64,
}

impl Span {
    /// The span as indices into a body; `None` when it is reversed or does
    /// not fit this platform's addresses.
    pub fn bounds(self) -> Option<(usize, usize)> {
        let start = usize::try_from(self.start).ok()?;
        let end = usize::try_from(self.end).ok()?;
        (start <= end).then_some((start, end))
    }

    /// The part of `body` this span names: `None` when it reaches past the
    /// end or splits a character.
    pub fn slice(self, body: &str) -> Option<&str> {
        let (start, end) = self.bounds()?;
        body.get(start..end)
    }

    /// Whether the span names no byte: an insert point.
    pub fn is_point(self) -> bool {
        self.start == self.end
    }
}

/// What one version changed: `old` bytes at `start` of the version before
/// became `new` bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hunk {
    pub start: u64,
    pub old: u64,
    pub new: u64,
}

/// One replacement: the bytes of `span` become `text`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edit {
    pub span: Span,
    pub text: String,
}

/// The changes one version made, in the coordinates of the version before.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    pub version: u64,
    pub hunks: Vec<Hunk>,
}

/// Where a span is after one version's changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Carried {
    /// Nothing touched it: the same bytes, here.
    At(Span),
    /// A change overlapped it.
    Touched,
}

/// Carry a span across one version.
///
/// A hunk that ends at or before the span's start lies before it and moves
/// it; one that starts at or after its end lies after it; any other hunk
/// touched it.
pub fn carry(span: Span, hunks: &[Hunk]) -> Carried {
    let (mut added, mut removed) = (0u64, 0u64);
    for hunk in hunks {
        let hunk_end = hunk.start.saturating_add(hunk.old);
        if hunk_end <= span.start {
            added = added.saturating_add(hunk.new);
            removed = removed.saturating_add(hunk.old);
        } else if hunk.start < span.end {
            return Carried::Touched;
        }
    }
    // What lies before the span was removed from before it, so the sum
    // never falls below zero for hunks that do not overlap one another.
    let moved = |at: u64| at.saturating_add(added).checked_sub(removed);
    match (moved(span.start), moved(span.end)) {
        (Some(start), Some(end)) => Carried::At(Span { start, end }),
        _ => Carried::Touched,
    }
}

/// The one edit between an old body and a new one: what is left of both
/// after their common prefix and common suffix are cut off, the cuts backed
/// off to character boundaries. `None` when the bodies are equal.
pub fn trim(old: &str, new: &str) -> Option<Edit> {
    if old == new {
        return None;
    }
    let (old_bytes, new_bytes) = (old.as_bytes(), new.as_bytes());
    let limit = old_bytes.len().min(new_bytes.len());
    let mut prefix = old_bytes
        .iter()
        .zip(new_bytes)
        .take_while(|(a, b)| a == b)
        .count();
    while !old.is_char_boundary(prefix) {
        prefix -= 1;
    }
    let mut suffix = old_bytes
        .iter()
        .rev()
        .zip(new_bytes.iter().rev())
        .take(limit - prefix)
        .take_while(|(a, b)| a == b)
        .count();
    while !old.is_char_boundary(old_bytes.len() - suffix) {
        suffix -= 1;
    }
    // Equal bytes before a boundary of `old` end on a boundary of `new`
    // too, so both cuts hold in the new body.
    Some(Edit {
        span: Span {
            start: wire(prefix),
            end: wire(old_bytes.len() - suffix),
        },
        text: new.get(prefix..new_bytes.len() - suffix)?.to_owned(),
    })
}

/// Whether edits can be read against a body: each inside it and on
/// character boundaries, in order, not overlapping, and no two inserts at
/// one point.
pub fn well_formed(body: &str, edits: &[Edit]) -> bool {
    let mut last: Option<Span> = None;
    for edit in edits {
        if edit.span.slice(body).is_none() {
            return false;
        }
        if let Some(last) = last {
            let both_insert_here =
                edit.span.is_point() && last.is_point() && edit.span.start == last.start;
            if edit.span.start < last.end || both_insert_here {
                return false;
            }
        }
        last = Some(edit.span);
    }
    true
}

/// Place edits written against an older version on the current one, by
/// carrying each across every version in between, oldest first.
///
/// # Errors
///
/// The index of the first edit whose span a later version touched, and
/// that version.
pub fn rebase(edits: &[Edit], later: &[Step]) -> Result<Vec<Edit>, (usize, u64)> {
    edits
        .iter()
        .enumerate()
        .map(|(index, edit)| {
            let mut span = edit.span;
            for step in later {
                match carry(span, &step.hunks) {
                    Carried::At(carried) => span = carried,
                    Carried::Touched => return Err((index, step.version)),
                }
            }
            Ok(Edit {
                span,
                text: edit.text.clone(),
            })
        })
        .collect()
}

/// Apply placed edits to the body they were placed on: the new body, and
/// what the new version changed. Edits that are not well formed against
/// the body are left out: a caller checks with [`well_formed`] first.
pub fn splice(body: &str, placed: &[Edit]) -> (String, Vec<Hunk>) {
    let mut out = String::with_capacity(body.len());
    let mut hunks = Vec::with_capacity(placed.len());
    let mut cursor = 0;
    for edit in placed {
        let Some((start, end)) = edit.span.bounds() else {
            continue;
        };
        let Some(kept) = body.get(cursor..start) else {
            continue;
        };
        if !body.is_char_boundary(end) {
            continue;
        }
        out.push_str(kept);
        out.push_str(&edit.text);
        hunks.push(Hunk {
            start: edit.span.start,
            old: edit.span.end - edit.span.start,
            new: wire(edit.text.len()),
        });
        cursor = end;
    }
    out.push_str(body.get(cursor..).unwrap_or_default());
    (out, hunks)
}

fn wire(offset: usize) -> u64 {
    u64::try_from(offset).unwrap_or(u64::MAX)
}
