//! Where a range of one version of a text is in a later version.
//!
//! A range is carried across each version in between by what that version
//! changed, which current state keeps on the version's row. Whether a
//! change touched a range has one definition, the kernel's, and this module
//! only supplies the changes: so a range that was not touched holds the
//! same bytes where it is carried to. A call checks a bounded number of
//! versions; past the bound, or past a version whose row does not say what
//! it changed, the answer is that it was not checked, never a guess.

use engram_contract::{
    ByteRange, ErrorCode, ItemId, ItemLocateResult, LocateState, Position, TextReadResult, Version,
};
use engram_kernel::edit::{Carried, Hunk, Span, carry};

use crate::locate::Address;
use crate::ports::{StateError, StateView};
use crate::read::{ReadError, Source, not_reached, read_text_range};
use crate::state::{self, Change, ItemKind};

/// The most versions one location carries a range across.
pub const LOCATE_VERSIONS: u64 = 256;

/// The answer a read gives for an item that was erased: the position it was
/// erased at is part of it, and every read names it the same way.
pub fn erased_answer(item_id: &ItemId, mark: &state::ErasedMark) -> ReadError {
    ReadError::new(
        ErrorCode::Erased,
        format!(
            "item {} was erased at position {}",
            String::from(item_id.clone()),
            mark.at.0
        ),
    )
}

/// The answer a read gives for a version a reclaim removed: it names the
/// version and where history can be read from, and every read names it the
/// same way.
pub fn history_expired(item_id: &ItemId, version: &Version, through: &Position) -> ReadError {
    ReadError::new(
        ErrorCode::HistoryExpired,
        format!(
            "version {} of item {} was reclaimed: history through position {} is no longer \
             kept, and the earliest readable position is {}",
            version.get(),
            String::from(item_id.clone()),
            through.0,
            through.0 + 1
        ),
    )
}

/// What became of a range between two versions of a text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Whereabouts {
    /// No version in between touched it: the same bytes, here.
    At(Span),
    /// This version was the first to touch it.
    Changed(u64),
    /// Checked through this version, where it is at this span, and not
    /// further.
    Unchecked(u64, Span),
}

/// Carry `span` of version `from` to version `to` of a text, `from <= to`.
pub async fn whereabouts(
    view: &dyn StateView,
    item_id: &ItemId,
    from: u64,
    span: Span,
    to: u64,
) -> Result<Whereabouts, StateError> {
    let through = to.min(from.saturating_add(LOCATE_VERSIONS));
    let wanted = usize::try_from(through.saturating_sub(from)).unwrap_or(usize::MAX);
    let mut rows =
        state::versions_before(view, item_id, Some(through.saturating_add(1)), wanted).await?;
    rows.reverse();
    let mut span = span;
    let mut checked = from;
    for row in rows {
        let Some(changed) = row.changed else {
            return Ok(Whereabouts::Unchecked(checked, span));
        };
        let hunks: Vec<Hunk> = changed
            .into_iter()
            .map(|[start, old, new]| Hunk { start, old, new })
            .collect();
        match carry(span, &hunks) {
            Carried::At(carried) => span = carried,
            Carried::Touched => return Ok(Whereabouts::Changed(row.version.get())),
        }
        checked = row.version.get();
    }
    Ok(if checked < to {
        Whereabouts::Unchecked(checked, span)
    } else {
        Whereabouts::At(span)
    })
}

/// A closed byte range as the half-open span the arithmetic works on.
pub(crate) fn span_of(start: u64, end: u64) -> Span {
    Span {
        start,
        end: end.saturating_add(1),
    }
}

/// A span that names at least one byte, as a closed range.
pub(crate) fn closed(span: Span) -> Option<(u64, u64)> {
    (span.end > span.start).then(|| (span.start, span.end - 1))
}

fn version_of(number: u64) -> Option<Version> {
    std::num::NonZeroU64::new(number).map(Version::from)
}

/// Answer where `range` of `version` of a text is in `to_version`, or in
/// the item's latest version when none is named.
///
/// # Errors
///
/// The item is not a text; the range does not lie in the version it names,
/// or splits a character; `to_version` lies before `version`; or the store
/// cannot be read.
pub async fn item_locate(
    source: &Source<'_>,
    item_id: &ItemId,
    version: &Version,
    range: &ByteRange,
    to_version: Option<&Version>,
    at_least: Option<&Position>,
) -> Result<ItemLocateResult, ReadError> {
    let position = source.view.watermark();
    if let Some(requested) = not_reached(&position, at_least) {
        return Ok(ItemLocateResult::NotCaughtUp {
            requested,
            watermark: position,
        });
    }
    let not_found = |version: &Version| ItemLocateResult::NotFound {
        item_id: item_id.clone(),
        version: Some(version.clone()),
    };
    // An item the caller may not read is not there; an item that was erased
    // is answered as erased, by every read of its bytes.
    let entry = match state::item(source.view, item_id).await? {
        Some(entry) if source.scope.sees_item(entry.kind, &entry.path) => entry,
        Some(_) => {
            return Ok(ItemLocateResult::NotFound {
                item_id: item_id.clone(),
                version: None,
            });
        }
        None => {
            if let Some(mark) = state::erased(source.view, item_id).await?
                && mark.domain == source.scope.domain()
            {
                return Err(erased_answer(item_id, &mark));
            }
            return Ok(ItemLocateResult::NotFound {
                item_id: item_id.clone(),
                version: None,
            });
        }
    };
    if entry.kind != ItemKind::Text {
        return Err(ReadError::new(
            ErrorCode::WrongKind,
            "only a text has ranges to locate",
        ));
    }
    if to_version.is_some_and(|to| to.get() < version.get()) {
        return Err(ReadError::new(
            ErrorCode::InvalidRequest,
            "to_version lies before version: a range is located in a later version",
        ));
    }
    // The range has to name bytes of the version it was read in.
    let address = Address::Item {
        item_id: item_id.clone(),
        version: Some(version.clone()),
    };
    match read_text_range(source, &address, Some(range.start), Some(range.end), None).await? {
        TextReadResult::Served { .. } => {}
        _ => return Ok(not_found(version)),
    }
    let to = to_version.unwrap_or(&entry.version);
    let Some(target) = state::version_row(source.view, item_id, to).await? else {
        return Ok(not_found(to));
    };
    let served =
        |state, at: Option<&Version>, range: Option<Span>, by, through| ItemLocateResult::Served {
            state,
            version: at.cloned(),
            range: range
                .and_then(closed)
                .map(|(start, end)| ByteRange { start, end }),
            by_version: by,
            through_version: through,
            position: position.clone(),
        };
    if target.change == Change::Deleted {
        return Ok(served(LocateState::Deleted, None, None, None, None));
    }
    let span = span_of(range.start, range.end);
    Ok(
        match whereabouts(source.view, item_id, version.get(), span, to.get()).await? {
            Whereabouts::At(now) => served(LocateState::At, Some(to), Some(now), None, None),
            Whereabouts::Changed(by) => {
                served(LocateState::Changed, None, None, version_of(by), None)
            }
            Whereabouts::Unchecked(through, now) => served(
                LocateState::Unchecked,
                None,
                Some(now),
                None,
                version_of(through),
            ),
        },
    )
}
