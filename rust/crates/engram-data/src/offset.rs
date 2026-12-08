//! Offsets live in two widths: `usize` in memory and `u64` on the wire.
//!
//! Every crossing goes through one of these functions, so a width that does
//! not fit has one named outcome instead of a silent truncation. The storage
//! and index backends cross the same line and use the same two conversions.

/// An in-memory length or offset as a wire offset.
pub fn wire(offset: usize) -> u64 {
    u64::try_from(offset).expect("usize is at most 64 bits wide on every supported target")
}

/// A wire offset as an in-memory index, when this target can address it.
pub(crate) fn index(offset: u64) -> Option<usize> {
    usize::try_from(offset).ok()
}

/// A wire count as an in-memory bound. A count this target cannot address
/// bounds nothing, so it saturates.
pub fn bound(count: u64) -> usize {
    usize::try_from(count).unwrap_or(usize::MAX)
}

/// The byte-closed range `[start, end]` of `body`: `None` when it is empty,
/// reaches outside the body, or does not lie on character boundaries.
pub(crate) fn closed_slice(body: &str, start: u64, end: u64) -> Option<&str> {
    if start > end {
        return None;
    }
    body.get(index(start)?..=index(end)?)
}
