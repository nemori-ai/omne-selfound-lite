//! The projector: a side-band is a fold of the log.
//!
//! The projector reads the log from its own manifest watermark in batches
//! and writes each batch's content and its new watermark in one store
//! commit. A fingerprint mismatch, an unreadable index, or a watermark past
//! the log head resets the index and starts over. A failed advance is not a
//! failed write: the commit stands and the receipt carries `index_behind`.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use engram_contract::{Position, TenantId, Warning, WarningCode};

use crate::keyring::Keyring;
use crate::lineage;
use crate::offset;
use crate::passage::passages;
use crate::ports::{IndexError, IndexMark, IndexOp, KeywordIndex, LogStore, PassageDoc};
use crate::read::text_from;
use crate::record::{LogRecord, RecordedEffect, RecordedValue};
use crate::seal::{OpenedRecord, read_opened_for_index};

/// The prefix of the fingerprint the projector writes; the analysis id comes
/// from the backend.
const PASSAGE_RULE: &str = "passages-v4";
/// How many log records one index commit covers.
pub const PROJECT_BATCH: usize = 256;

pub struct Projector {
    index: Arc<dyn KeywordIndex>,
    fingerprint: String,
    failures: AtomicU32,
}

// The index is a trait object with no Debug of its own.
impl std::fmt::Debug for Projector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Projector")
            .field("fingerprint", &self.fingerprint)
            .field("failures", &self.failures)
            .finish_non_exhaustive()
    }
}

impl Projector {
    pub fn new(index: Arc<dyn KeywordIndex>) -> Self {
        let fingerprint = format!("{PASSAGE_RULE}:{}", index.analysis());
        Self {
            index,
            fingerprint,
            failures: AtomicU32::new(0),
        }
    }

    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// Consecutive failed advances. Search reads this to decide between
    /// stale and degraded.
    pub fn failures(&self) -> u32 {
        self.failures.load(Ordering::SeqCst)
    }

    pub async fn mark(&self, tenant: &TenantId) -> Result<Option<IndexMark>, IndexError> {
        self.index.mark(tenant).await
    }

    pub fn index(&self) -> &Arc<dyn KeywordIndex> {
        &self.index
    }

    /// Leave an empty index under this projector's fingerprint.
    pub async fn reset(&self, tenant: &TenantId) -> Result<(), IndexError> {
        self.index.reset(tenant, &self.fingerprint).await
    }

    /// Advance the index to `head`. Rebuilds it when the mark does not belong
    /// to this fingerprint, is ahead of the log, or cannot be read.
    pub async fn project(
        &self,
        tenant: &TenantId,
        log: &dyn LogStore,
        keyring: &Keyring,
        head: &Position,
    ) -> Result<(), IndexError> {
        let mut mark = self.index.mark(tenant).await?;
        let usable = mark
            .as_ref()
            .is_some_and(|mark| mark.fingerprint == self.fingerprint && mark.watermark.0 <= head.0);
        if !usable {
            self.index.reset(tenant, &self.fingerprint).await?;
            mark = None;
        }
        if let Some(mark) = &mark {
            self.index.retry_purge(tenant, mark).await?;
        }
        let mut from = mark.map_or(0, |mark| mark.watermark.0);
        while from < head.0 {
            let (records, last) =
                read_opened_for_index(log, tenant, Position::from(from), PROJECT_BATCH, keyring)
                    .await
                    .map_err(|error| IndexError::Io(format!("{error:?}")))?;
            if last == from {
                break;
            }
            let mut ops = Vec::new();
            for opened in &records {
                collect_ops(tenant, log, keyring, opened, &mut ops).await?;
            }
            // The backend carries forward how far erasures have been
            // cleared out of its own files; this mark says only how far the
            // records have been indexed.
            let mark = IndexMark {
                watermark: Position::from(last),
                fingerprint: self.fingerprint.clone(),
                purged: Position::from(0u64),
            };
            self.index.apply(tenant, &ops, &mark).await?;
            from = last;
        }
        Ok(())
    }

    /// Advance after a committed write. A failure becomes a warning and a
    /// counted strike; it never undoes the write.
    pub async fn after_commit(
        &self,
        tenant: &TenantId,
        log: &dyn LogStore,
        keyring: &Keyring,
        head: &Position,
    ) -> Option<Warning> {
        match self.project(tenant, log, keyring, head).await {
            Ok(()) => {
                self.failures.store(0, Ordering::SeqCst);
                None
            }
            Err(error) => {
                let failures = self.failures.fetch_add(1, Ordering::SeqCst) + 1;
                Some(Warning {
                    code: WarningCode::try_from("index_behind").expect("the code is non-empty"),
                    message: format!(
                        "the keyword index did not advance ({failures} in a row): {error:?}"
                    ),
                })
            }
        }
    }

    /// Advance after a committed write whose records the writer still holds
    /// open: the same fold as [`Projector::after_commit`], taking the group
    /// from them instead of reading and opening it back when the index
    /// stands exactly where the group begins.
    pub async fn after_records(
        &self,
        tenant: &TenantId,
        log: &dyn LogStore,
        keyring: &Keyring,
        records: &[LogRecord],
        head: &Position,
        through: &Position,
    ) -> Option<Warning> {
        match self
            .advance_records(tenant, log, keyring, records, head, through)
            .await
        {
            Ok(()) => {
                self.failures.store(0, Ordering::SeqCst);
                None
            }
            Err(error) => {
                let failures = self.failures.fetch_add(1, Ordering::SeqCst) + 1;
                Some(Warning {
                    code: WarningCode::try_from("index_behind").expect("the code is non-empty"),
                    message: format!(
                        "the keyword index did not advance ({failures} in a row): {error:?}"
                    ),
                })
            }
        }
    }

    async fn advance_records(
        &self,
        tenant: &TenantId,
        log: &dyn LogStore,
        keyring: &Keyring,
        records: &[LogRecord],
        head: &Position,
        through: &Position,
    ) -> Result<(), IndexError> {
        let current = match self.index.mark(tenant).await? {
            Some(mark) => mark.fingerprint == self.fingerprint && mark.watermark.0 == head.0,
            None => false,
        };
        if !current {
            return self.project(tenant, log, keyring, through).await;
        }
        let mut ops = Vec::new();
        for record in records {
            let as_written = OpenedRecord::whole(record.clone());
            collect_ops(tenant, log, keyring, &as_written, &mut ops).await?;
        }
        let mark = IndexMark {
            watermark: through.clone(),
            fingerprint: self.fingerprint.clone(),
            purged: Position::from(0u64),
        };
        self.index.apply(tenant, &ops, &mark).await
    }
}

/// What one record changes in the index. A text version the record keeps
/// as a patch is read back whole first: passages are cut from the body.
///
/// A passage names the place of its effect in the record as written, which
/// `opened` knows even when it left effects out: so a passage says the
/// same thing whether the record came from the writer or from the log.
async fn collect_ops(
    tenant: &TenantId,
    log: &dyn LogStore,
    keyring: &Keyring,
    opened: &OpenedRecord,
    ops: &mut Vec<IndexOp>,
) -> Result<(), IndexError> {
    let record = &opened.record;
    debug_assert_eq!(
        opened.effect_indices.len(),
        record.effects.len(),
        "every effect kept in the record names its place in the record as written"
    );
    let written_at = Position::from(record.position);
    for (kept, effect) in record.effects.iter().enumerate() {
        let effect_index = opened.effect_indices.get(kept).copied().unwrap_or(kept);
        let (item_id, path, version, value) = match effect {
            RecordedEffect::PutNode {
                item_id,
                path,
                version,
                value,
                ..
            } => (item_id, path, version, value),
            // A deleted item has no passages: replacing them with none
            // drops every one it had. An erased one asks for more than a
            // deletion: the backend clears its own files of it.
            RecordedEffect::DeleteNode { item_id, .. } => {
                ops.push(IndexOp::ReplaceItem {
                    item_id: item_id.clone(),
                    passages: Vec::new(),
                });
                continue;
            }
            RecordedEffect::Erase { item_id, .. } => {
                ops.push(IndexOp::EraseItem {
                    item_id: item_id.clone(),
                });
                continue;
            }
            // A declaration, a node and an edge have no text to find.
            RecordedEffect::PutType { .. }
            | RecordedEffect::PutKeyedNode { .. }
            | RecordedEffect::PutEdge { .. }
            | RecordedEffect::DeleteStructure { .. } => continue,
        };
        let whole;
        let (body, derivations) = match value {
            RecordedValue::Text {
                body, derivations, ..
            } => (body, derivations),
            RecordedValue::TextPatch { .. } => {
                whole = text_from(&[], log, keyring, tenant, record.clone(), item_id, version)
                    .await
                    .map_err(|error| IndexError::Io(error.message))?;
                (&whole.0, &whole.1)
            }
            RecordedValue::Media { .. } => continue,
        };
        let origin = lineage::origin(derivations);
        let passages = passages(body)
            .into_iter()
            .map(|passage| PassageDoc {
                domain: record.domain.clone(),
                path: path.clone(),
                version: version.clone(),
                start: passage.start,
                end: passage.end,
                text: offset::closed_slice(body, passage.start, passage.end)
                    .expect("a passage lies inside the body it was cut from")
                    .to_owned(),
                origin,
                written_at: written_at.clone(),
                effect_index: offset::wire(effect_index),
            })
            .collect();
        ops.push(IndexOp::ReplaceItem {
            item_id: item_id.clone(),
            passages,
        });
    }
    Ok(())
}

/// The readiness a keyword search reports: the index has caught up, or a
/// projection attempt failed and matches may be missing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Readiness {
    Ready,
    Stale,
}

impl From<Readiness> for engram_contract::CoverageReadiness {
    fn from(readiness: Readiness) -> Self {
        match readiness {
            Readiness::Ready => engram_contract::CoverageReadiness::Ready,
            Readiness::Stale => engram_contract::CoverageReadiness::Stale,
        }
    }
}

/// The admission decision for a keyword search, before any candidate is
/// read: whether the index has folded the log through `head`, the watermark
/// of the current state the search will review candidates against.
pub async fn readiness(
    projector: &Projector,
    head: &Position,
    tenant: &TenantId,
) -> Result<Readiness, IndexError> {
    if projector.failures() >= 3 {
        return Err(IndexError::Corrupt(
            "the keyword index is degraded after repeated failures".to_owned(),
        ));
    }
    let caught_up = match projector.mark(tenant).await? {
        Some(mark) => mark.watermark.0 >= head.0 && projector.failures() == 0,
        None => head.0 == 0 && projector.failures() == 0,
    };
    Ok(if caught_up {
        Readiness::Ready
    } else {
        Readiness::Stale
    })
}
