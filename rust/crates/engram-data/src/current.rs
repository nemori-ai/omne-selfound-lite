//! The current state: a deterministic fold of the log.
//!
//! It is persisted as a snapshot to make startup cheap, but the log remains
//! the authority: a snapshot that is behind is caught up from the log, and a
//! snapshot that is ahead of the log is refused rather than guessed about.

use std::collections::BTreeMap;

use engram_contract::{ItemId, OperationId, Path, Position, Receipt, Version};
use serde::{Deserialize, Serialize};

use crate::ports::{LoadError, LogStore, StateStore};
use crate::record::{LogRecord, RecordedEffect, RecordedValue};

pub const STATE_FORMAT: u32 = 1;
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
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StoredMedia {
    pub media_type: String,
    pub size: u64,
    pub digest: String,
    pub title: Option<String>,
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
    pub receipts: BTreeMap<OperationId, StoredReceipt>,
}

impl Default for CurrentState {
    fn default() -> Self {
        Self {
            format: STATE_FORMAT,
            watermark: Position::from(0u64),
            items_by_path: BTreeMap::new(),
            items: BTreeMap::new(),
            receipts: BTreeMap::new(),
        }
    }
}

impl CurrentState {
    /// Apply one committed record. The caller guarantees the record is the
    /// next position.
    pub fn apply(&mut self, record: &LogRecord) {
        for effect in &record.effects {
            match effect {
                RecordedEffect::PutNode {
                    item_id,
                    path,
                    version,
                    value,
                } => {
                    let (kind, body, media) = match value {
                        RecordedValue::Text { body } => (ItemKind::Text, Some(body.clone()), None),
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
                        ),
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

    pub fn item_at(&self, path: &Path) -> Option<(&ItemRef, &StoredItem)> {
        let reference = self.items_by_path.get(path)?;
        let item = self.items.get(&reference.item_id)?;
        Some((reference, item))
    }
}

/// Rebuild the tenant's current state from its snapshot and log.
pub fn load(
    tenant: &engram_contract::TenantId,
    log: &dyn LogStore,
    states: &dyn StateStore,
) -> Result<CurrentState, LoadError> {
    let head = log.repair_tail(tenant).map_err(LoadError::Log)?;
    let mut state = match states.load(tenant).map_err(LoadError::State)? {
        None => CurrentState::default(),
        Some(snapshot) => {
            if snapshot.format != STATE_FORMAT {
                return Err(LoadError::Maintenance(format!(
                    "state snapshot format {} is not {STATE_FORMAT}",
                    snapshot.format
                )));
            }
            snapshot
        }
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
            state.apply(&record);
            from += 1;
        }
    }
    states.save(tenant, &state).map_err(LoadError::State)?;
    Ok(state)
}
