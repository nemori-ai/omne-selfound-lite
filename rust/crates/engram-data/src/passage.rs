//! The passage rule: the address unit of text retrieval.
//!
//! A passage is a byte-closed interval `[start, end]` on character
//! boundaries. Passages are ordered, non-overlapping, and never cross a
//! blank line. One longer than [`MAX_PASSAGE_BYTES`] is split at a line
//! boundary, or inside a single long line at the last character boundary
//! under the bound.

use crate::offset;

/// The largest number of bytes one passage may span, inclusive.
pub const MAX_PASSAGE_BYTES: usize = 2_048;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Passage {
    pub start: u64,
    pub end: u64,
}

/// Split a body into passages. An empty or all-blank body has none.
pub fn passages(body: &str) -> Vec<Passage> {
    let mut found = Vec::new();
    for (start, end) in paragraphs(body) {
        split_block(body, start, end, &mut found);
    }
    found
}

/// Half-open `[start, end)` ranges of non-blank line runs.
fn paragraphs(body: &str) -> Vec<(usize, usize)> {
    let mut runs = Vec::new();
    let mut open: Option<(usize, usize)> = None;
    let mut offset = 0usize;
    for line in body.split('\n') {
        let start = offset;
        let end = start + line.len();
        offset = end + 1;
        if line.trim().is_empty() {
            if let Some(run) = open.take() {
                runs.push(run);
            }
            continue;
        }
        match &mut open {
            Some((_, run_end)) => *run_end = end,
            None => open = Some((start, end)),
        }
    }
    if let Some(run) = open {
        runs.push(run);
    }
    runs
}

fn split_block(body: &str, mut start: usize, end: usize, found: &mut Vec<Passage>) {
    while start < end {
        let limit = (start + MAX_PASSAGE_BYTES).min(end);
        if limit == end {
            found.push(Passage {
                start: offset::wire(start),
                end: offset::wire(end - 1),
            });
            return;
        }
        let mut cut = limit;
        while cut > start && !body.is_char_boundary(cut) {
            cut -= 1;
        }
        // A line boundary wins over an arbitrary character boundary.
        if let Some(index) = body[start..cut].rfind('\n') {
            cut = start + index;
        }
        if cut <= start {
            cut = limit;
            while cut > start && !body.is_char_boundary(cut) {
                cut -= 1;
            }
        }
        found.push(Passage {
            start: offset::wire(start),
            end: offset::wire(cut - 1),
        });
        start = cut;
        if start < end && body.as_bytes()[start] == b'\n' {
            start += 1;
        }
    }
}
