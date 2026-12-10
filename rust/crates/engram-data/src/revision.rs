//! Text versions in the log: whole, or as the parts they changed.
//!
//! A record keeps a version of a text in one of two ways. A keyframe holds
//! the whole body. A patch holds the parts of the version before that it
//! replaced, and says where that version's record is. Both fold to the same
//! value. Which one a version gets is decided here, by one rule, when its
//! record is built: an item's first version is a keyframe, and so is a
//! version that would otherwise stand too many records, or too many patched
//! bytes, behind its keyframe. So a small change to a large text adds a
//! small record, a text rewritten whole costs what it always did, and
//! reading any version back reads a bounded number of records.
//!
//! Reading one back is [`Replay`]: it is handed records and says which one
//! it needs next. It does no reading of its own, so the commit path, the
//! reads and a backend's own copies all use the same one.

use engram_contract::{ItemId, Version};
use engram_kernel::edit::{Edit, Hunk, Span, splice, well_formed};

use crate::offset;
use crate::record::{
    LogRecord, RecordedDerivation, RecordedEdit, RecordedEffect, RecordedHunk, RecordedValue,
};

/// The most records a read of one text version takes from the log: its
/// keyframe and the patches after it, the version's own record included.
pub const RECORDS_PER_VERSION: u64 = 64;

/// How many versions back from the current one an edit may be written
/// against: the versions whose changes are carried across to place it.
pub const EDIT_WINDOW: u64 = 256;

/// What a text has gathered since its keyframe: how many of its versions
/// the log keeps as patches, and how many bytes those put in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Gathered {
    pub patches: u64,
    pub bytes: u64,
}

impl Gathered {
    /// Whether the next version is recorded whole: `adding` is how many
    /// bytes it puts in and `body` the size it leaves.
    pub fn keyframe_due(self, adding: u64, body: u64) -> bool {
        // The keyframe, the patches so far and this one.
        self.patches.saturating_add(2) > RECORDS_PER_VERSION
            || self.bytes.saturating_add(adding) >= body
    }

    /// With one more patch, which puts in `adding` bytes.
    #[must_use]
    pub fn and(self, adding: u64) -> Self {
        Self {
            patches: self.patches.saturating_add(1),
            bytes: self.bytes.saturating_add(adding),
        }
    }
}

impl From<&Edit> for RecordedEdit {
    fn from(edit: &Edit) -> Self {
        Self {
            start: edit.span.start,
            old_len: edit.span.end.saturating_sub(edit.span.start),
            text: edit.text.clone(),
        }
    }
}

impl RecordedEdit {
    fn to_kernel(&self) -> Edit {
        Edit {
            span: Span {
                start: self.start,
                end: self.start.saturating_add(self.old_len),
            },
            text: self.text.clone(),
        }
    }

    /// How many bytes the replaced part became.
    pub fn new_len(&self) -> u64 {
        offset::wire(self.text.len())
    }
}

/// What a patch's parts changed, without the text they put in.
pub fn hunks_of(edits: &[RecordedEdit]) -> Vec<RecordedHunk> {
    edits
        .iter()
        .map(|edit| RecordedHunk {
            start: edit.start,
            old_len: edit.old_len,
            new_len: edit.new_len(),
        })
        .collect()
}

/// How many bytes a patch puts in: what counts toward the next keyframe.
pub fn added_by(edits: &[RecordedEdit]) -> u64 {
    edits
        .iter()
        .fold(0, |sum, edit| sum.saturating_add(edit.new_len()))
}

impl From<&RecordedHunk> for Hunk {
    fn from(hunk: &RecordedHunk) -> Self {
        Self {
            start: hunk.start,
            old: hunk.old_len,
            new: hunk.new_len,
        }
    }
}

/// The body a patch leaves when its parts are replaced in `before`; `None`
/// when the parts cannot be read against that body, which a patch built
/// from it never is.
pub fn patched(before: &str, edits: &[RecordedEdit]) -> Option<String> {
    let edits: Vec<Edit> = edits.iter().map(RecordedEdit::to_kernel).collect();
    well_formed(before, &edits).then(|| splice(before, &edits).0)
}

/// What `record` gave one item at one version, when it wrote that version
/// at a path.
pub fn held<'a>(
    record: &'a LogRecord,
    item_id: &ItemId,
    version: u64,
) -> Option<&'a RecordedValue> {
    record.effects.iter().find_map(|effect| match effect {
        RecordedEffect::PutNode {
            item_id: id,
            version: at,
            value,
            ..
        } if id == item_id && at.get() == version => Some(value),
        _ => None,
    })
}

/// What a [`Replay`] says after it was handed a record.
#[derive(Debug, PartialEq, Eq)]
pub enum Replayed {
    /// The version before is in the record at this position: hand that one
    /// over next.
    Before(u64),
    /// The version asked for: its body and its provenance.
    Whole {
        body: String,
        derivations: Vec<RecordedDerivation>,
    },
}

/// One text version being read back from the log.
///
/// It starts at the record that holds the version and walks back, patch by
/// patch, to the keyframe; then it replaces the patches' parts in the
/// keyframe's body, oldest first. Each step back is to a record at or
/// before the one in hand and to the version before, so the walk ends.
#[derive(Debug)]
pub struct Replay {
    item_id: ItemId,
    /// The version the next record handed over has to hold.
    version: u64,
    /// The patches walked over so far, newest first.
    newer: Vec<Vec<RecordedEdit>>,
    /// The provenance of the version asked for: the first value seen has it.
    derivations: Option<Vec<RecordedDerivation>>,
}

impl Replay {
    pub fn of(item_id: &ItemId, version: &Version) -> Self {
        Self {
            item_id: item_id.clone(),
            version: version.get(),
            newer: Vec::new(),
            derivations: None,
        }
    }

    /// Take the record that holds the version the replay stands at.
    ///
    /// # Errors
    ///
    /// Why the record does not lead to the text: it does not hold that
    /// version as a text, its patch points past itself or before the first
    /// version, or a patch does not fit the body it is laid on.
    pub fn take(&mut self, record: &LogRecord) -> Result<Replayed, String> {
        loop {
            let at = record.position;
            let version = self.version;
            match held(record, &self.item_id, version) {
                Some(RecordedValue::Text {
                    body, derivations, ..
                }) => {
                    let mut body = body.clone();
                    for edits in self.newer.drain(..).rev() {
                        body = patched(&body, &edits).ok_or_else(|| {
                            format!(
                                "a patch after version {version} of the item does not fit the \
                                 text it changes"
                            )
                        })?;
                    }
                    return Ok(Replayed::Whole {
                        body,
                        derivations: self
                            .derivations
                            .take()
                            .unwrap_or_else(|| derivations.clone()),
                    });
                }
                Some(RecordedValue::TextPatch {
                    base,
                    edits,
                    derivations,
                }) => {
                    if base.get() > at || version <= 1 {
                        return Err(format!(
                            "record {at} patches version {version} of the item from a version \
                             that cannot be before it"
                        ));
                    }
                    self.derivations.get_or_insert_with(|| derivations.clone());
                    self.newer.push(edits.clone());
                    self.version = version - 1;
                    if base.get() != at {
                        return Ok(Replayed::Before(base.get()));
                    }
                }
                Some(RecordedValue::Media { .. }) | None => {
                    return Err(format!(
                        "record {at} does not carry version {version} of the item as a text"
                    ));
                }
            }
        }
    }
}
