//! The current state: a deterministic fold of the log.
//!
//! It is persisted as a snapshot to make startup cheap, but the log remains
//! the authority: a snapshot that is behind is caught up from the log, a
//! snapshot this program cannot use is discarded and folded again, and a
//! snapshot that is ahead of the log is refused rather than guessed about.
//!
//! The fold keeps two things per item: its current value, and one row per
//! version saying where in the log that version was committed. The values of
//! past versions are not kept here; they stay in the log, at those positions.

use std::collections::{BTreeMap, BTreeSet};

use engram_contract::{ItemId, OperationId, Path, Position, Receipt, Version};
use serde::{Deserialize, Serialize};

use crate::offset;
use crate::ports::{LoadError, LogStore, StateError, StateStore};
use crate::record::{
    AttributionRecord, LogRecord, RecordedDerivation, RecordedEffect, RecordedValue,
};

/// The snapshot format. 2 added the version list, 3 the provenance of each
/// current text and the index of who cites whom; a snapshot of any other
/// format is discarded and folded again from the log.
pub const STATE_FORMAT: u32 = 3;
const CATCH_UP_PAGE: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    Text,
    Media,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ItemRef {
    pub item_id: ItemId,
    pub version: Version,
    pub kind: ItemKind,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StoredItem {
    pub item_id: ItemId,
    pub path: Path,
    pub kind: ItemKind,
    pub version: Version,
    pub body: Option<String>,
    pub media: Option<StoredMedia>,
    /// The provenance of the current text, in commit order; empty for a text
    /// that is not derived and for media.
    #[serde(default)]
    pub derivations: Vec<RecordedDerivation>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StoredMedia {
    pub media_type: String,
    pub size: u64,
    pub digest: String,
    pub title: Option<String>,
}

/// How a version came to be.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    Created,
    Written,
    Moved,
    Deleted,
}

/// One version of an item: where it was committed, how the item changed,
/// the path it had then, and who asked. The value is in the log at
/// `position`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VersionRow {
    pub version: Version,
    pub position: Position,
    pub change: Change,
    pub path: Path,
    pub initiated_by: String,
    pub intent: String,
    pub occurred_at: String,
}

/// Every version an item ever had, version 1 first. An item's kind never
/// changes, so it is kept once.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ItemHistory {
    pub kind: ItemKind,
    pub rows: Vec<VersionRow>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StoredReceipt {
    pub fingerprint: String,
    pub receipt: Receipt,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CurrentState {
    pub format: u32,
    pub watermark: Position,
    pub items_by_path: BTreeMap<Path, ItemRef>,
    pub items: BTreeMap<ItemId, StoredItem>,
    /// The version list of every item that ever existed.
    pub history: BTreeMap<ItemId, ItemHistory>,
    pub receipts: BTreeMap<OperationId, StoredReceipt>,
    /// Source item to the current items whose provenance cites it, at any
    /// version. A fold of the log: it is the inverse of the current items'
    /// provenance, and a source with no citer has no key.
    #[serde(default)]
    pub derived_by: BTreeMap<ItemId, BTreeSet<ItemId>>,
}

impl Default for CurrentState {
    fn default() -> Self {
        Self {
            format: STATE_FORMAT,
            watermark: Position::from(0u64),
            items_by_path: BTreeMap::new(),
            items: BTreeMap::new(),
            history: BTreeMap::new(),
            receipts: BTreeMap::new(),
            derived_by: BTreeMap::new(),
        }
    }
}

impl CurrentState {
    /// Why this record cannot be the next one folded, if it cannot.
    ///
    /// Every effect must carry the version that follows the item's last row;
    /// anything else would leave a hole or a duplicate in the version list.
    /// A delete needs an item to delete, and nothing follows a tombstone:
    /// item ids are never reused. Records the commit path writes satisfy
    /// this by construction, so only the loader asks.
    pub fn refuses(&self, record: &LogRecord) -> Option<String> {
        // Per item touched by this record: versions so far, and whether the
        // last of them is a tombstone.
        let mut seen: BTreeMap<&ItemId, (u64, bool)> = BTreeMap::new();
        for effect in &record.effects {
            let (item_id, version, deletes) = match effect {
                RecordedEffect::PutNode {
                    item_id, version, ..
                } => (item_id, version, false),
                RecordedEffect::DeleteNode {
                    item_id, version, ..
                } => (item_id, version, true),
            };
            let (known, buried) = seen.entry(item_id).or_insert_with(|| {
                self.history.get(item_id).map_or((0, false), |history| {
                    let buried = history
                        .rows
                        .last()
                        .is_some_and(|row| row.change == Change::Deleted);
                    (offset::wire(history.rows.len()), buried)
                })
            });
            let position = record.position;
            if *buried {
                return Some(format!(
                    "record {position} changes an item after its tombstone"
                ));
            }
            if deletes && *known == 0 {
                return Some(format!(
                    "record {position} deletes an item that does not exist"
                ));
            }
            if version.get() != *known + 1 {
                return Some(format!(
                    "record {position} carries version {} of an item with {known} versions",
                    version.get()
                ));
            }
            *known += 1;
            *buried = deletes;
        }
        None
    }

    /// Apply one committed record. The caller guarantees the record is the
    /// next position.
    pub fn apply(&mut self, record: &LogRecord) {
        for (index, effect) in record.effects.iter().enumerate() {
            // The row of an effect names the envelope that caused it.
            let attribution = record
                .attribution
                .get(index)
                .or_else(|| record.attribution.last());
            match effect {
                RecordedEffect::PutNode {
                    item_id,
                    path,
                    version,
                    value,
                } => {
                    let (kind, change) = self.put_node(item_id, path, version, value);
                    self.history
                        .entry(item_id.clone())
                        .or_insert_with(|| ItemHistory {
                            kind,
                            rows: Vec::new(),
                        })
                        .rows
                        .push(version_row(record, attribution, version, change, path));
                }
                RecordedEffect::DeleteNode {
                    item_id,
                    path,
                    version,
                } => {
                    // A deleted item cites nothing; what cites it stays.
                    if let Some(gone) = self.items.remove(item_id) {
                        self.recite(item_id, &gone.derivations, &[]);
                    }
                    self.free_path(path, item_id);
                    if let Some(history) = self.history.get_mut(item_id) {
                        history.rows.push(version_row(
                            record,
                            attribution,
                            version,
                            Change::Deleted,
                            path,
                        ));
                    }
                }
            }
        }
        if let Some(operation) = &record.operation_id {
            self.receipts.insert(
                operation.clone(),
                StoredReceipt {
                    fingerprint: record.fingerprint.clone(),
                    receipt: record.receipt.clone(),
                },
            );
        }
        self.watermark = Position::from(record.position);
    }

    /// Make a put's node current at its path and say how the item changed:
    /// a new item is created, the same item at another path has moved (and
    /// frees the old one), anything else is written.
    fn put_node(
        &mut self,
        item_id: &ItemId,
        path: &Path,
        version: &Version,
        value: &RecordedValue,
    ) -> (ItemKind, Change) {
        let (kind, body, media, derivations) = stored_value(value);
        let before = self
            .items
            .get(item_id)
            .map_or_else(Vec::new, |item| item.derivations.clone());
        self.recite(item_id, &before, &derivations);
        let change = match self.items.get(item_id).map(|item| item.path.clone()) {
            Some(old) if &old != path => {
                self.free_path(&old, item_id);
                Change::Moved
            }
            _ if self.history.contains_key(item_id) => Change::Written,
            _ => Change::Created,
        };
        self.items.insert(
            item_id.clone(),
            StoredItem {
                item_id: item_id.clone(),
                path: path.clone(),
                kind,
                version: version.clone(),
                body,
                media,
                derivations,
            },
        );
        self.items_by_path.insert(
            path.clone(),
            ItemRef {
                item_id: item_id.clone(),
                version: version.clone(),
                kind,
            },
        );
        (kind, change)
    }

    /// Move `item` in the index of citers from the sources `before` cites to
    /// the sources `after` cites: first out of every old one, then into every
    /// new one, so an item that keeps citing a source stays under it.
    fn recite(
        &mut self,
        item: &ItemId,
        before: &[RecordedDerivation],
        after: &[RecordedDerivation],
    ) {
        for source in cited_sources(before) {
            if let Some(citers) = self.derived_by.get_mut(&source) {
                citers.remove(item);
                if citers.is_empty() {
                    self.derived_by.remove(&source);
                }
            }
        }
        for source in cited_sources(after) {
            self.derived_by
                .entry(source)
                .or_default()
                .insert(item.clone());
        }
    }

    /// Free a path, but only if it still names this item.
    fn free_path(&mut self, path: &Path, item_id: &ItemId) {
        if self
            .items_by_path
            .get(path)
            .is_some_and(|reference| &reference.item_id == item_id)
        {
            self.items_by_path.remove(path);
        }
    }

    pub fn item_at(&self, path: &Path) -> Option<(&ItemRef, &StoredItem)> {
        let reference = self.items_by_path.get(path)?;
        let item = self.items.get(&reference.item_id)?;
        Some((reference, item))
    }
}

/// Every item a set of provenance records cites.
fn cited_sources(derivations: &[RecordedDerivation]) -> BTreeSet<ItemId> {
    derivations
        .iter()
        .flat_map(|derivation| &derivation.citations)
        .map(|citation| citation.item_id.clone())
        .collect()
}

/// A stored value: kind, text body, media metadata, provenance.
type Stored = (
    ItemKind,
    Option<String>,
    Option<StoredMedia>,
    Vec<RecordedDerivation>,
);

/// A recorded value as the current state keeps it.
fn stored_value(value: &RecordedValue) -> Stored {
    match value {
        RecordedValue::Text { body, derivations } => (
            ItemKind::Text,
            Some(body.clone()),
            None,
            derivations.clone(),
        ),
        RecordedValue::Media {
            media_type,
            size,
            digest,
            title,
        } => (
            ItemKind::Media,
            None,
            Some(StoredMedia {
                media_type: media_type.clone(),
                size: *size,
                digest: digest.clone(),
                title: title.clone(),
            }),
            Vec::new(),
        ),
    }
}

fn version_row(
    record: &LogRecord,
    attribution: Option<&AttributionRecord>,
    version: &Version,
    change: Change,
    path: &Path,
) -> VersionRow {
    VersionRow {
        version: version.clone(),
        position: Position::from(record.position),
        change,
        path: path.clone(),
        initiated_by: attribution.map_or_else(String::new, |by| by.initiated_by.clone()),
        intent: attribution.map_or_else(String::new, |by| by.intent.clone()),
        occurred_at: attribution.map_or_else(String::new, |by| by.occurred_at.clone()),
    }
}

/// Rebuild the tenant's current state from its snapshot and log.
///
/// The snapshot is a cache. One this program cannot use, because it was
/// written in another format or does not parse, is discarded and the state
/// is folded again from position 1. Only a snapshot that claims to be ahead
/// of the log stops the load: that is a lost log tail, not a stale cache.
pub fn load(
    tenant: &engram_contract::TenantId,
    log: &dyn LogStore,
    states: &dyn StateStore,
) -> Result<CurrentState, LoadError> {
    let head = log.repair_tail(tenant).map_err(LoadError::Log)?;
    let mut state = match states.load(tenant) {
        Ok(Some(snapshot)) if snapshot.format == STATE_FORMAT => snapshot,
        Ok(_) | Err(StateError::Corrupt(_)) => CurrentState::default(),
        Err(error @ StateError::Io(_)) => return Err(LoadError::State(error)),
    };
    if state.watermark.0 > head.0 {
        return Err(LoadError::Maintenance(format!(
            "state watermark {} is ahead of the log head {}",
            state.watermark.0, head.0
        )));
    }
    let mut from = state.watermark.0 + 1;
    while from <= head.0 {
        let records = log
            .read(tenant, Position::from(from), CATCH_UP_PAGE)
            .map_err(LoadError::Log)?;
        if records.is_empty() {
            return Err(LoadError::Maintenance(format!(
                "the log has a hole at position {from}"
            )));
        }
        for record in records {
            if record.position != from {
                return Err(LoadError::Maintenance(format!(
                    "expected position {from}, found {}",
                    record.position
                )));
            }
            if !record.checksum_matches() {
                return Err(LoadError::Maintenance(format!(
                    "record {from} fails its checksum"
                )));
            }
            if let Some(reason) = state.refuses(&record) {
                return Err(LoadError::Maintenance(reason));
            }
            state.apply(&record);
            from += 1;
        }
    }
    states.save(tenant, &state).map_err(LoadError::State)?;
    Ok(state)
}
