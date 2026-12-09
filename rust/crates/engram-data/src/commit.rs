//! The commit coordinator: one tenant, one writer, one append per batch.
//!
//! Order is the design: take the writer lock, repair the tail, answer a
//! replay, open one view of current state, run the kernel against it, fold
//! the record into writes, append the record, apply the writes. The append
//! is the commit point: once it is durable the receipt is issued, and a
//! state that could not be brought up to it is a warning, not a failed
//! write. A verdict with no effects means the requested state already held:
//! it is answered as unchanged before anything is written.

use std::collections::HashMap;
use std::sync::Arc;

use engram_contract::{
    ItemId, OperationId, Path, Position, Receipt, SubmitResult, TenantId, Version,
    Violation as WireViolation, Warning, WarningCode,
};
use engram_kernel::{
    ActiveModel, AtomicOp, Batch, ItemValue, ItemView, Need, NodeValue, Step, Supplied, Verdict,
    start,
};

use crate::fold::{catch_up, fold};
use crate::ports::{
    ContentError, ContentStore, LogError, LogStore, StateError, StateStore, StateView, Write,
};
use crate::project::Projector;
use crate::read::{current_value, past_value};
use crate::record::{
    AttributionRecord, LogRecord, RecordedDerivation, RecordedEffect, RecordedValue,
    canonical_batch, fingerprint,
};
use crate::seal::{read_opened, seal};
use crate::state::{self, Change};

/// Mints the item ids the kernel refuses to invent.
pub trait IdSource: Send + Sync {
    fn item_id(&self) -> String;
}

#[derive(Debug, Default)]
pub struct UuidIds;

impl IdSource for UuidIds {
    fn item_id(&self) -> String {
        uuid::Uuid::new_v4().to_string()
    }
}

pub struct Committer {
    log: Arc<dyn LogStore>,
    states: Arc<dyn StateStore>,
    content: Arc<dyn ContentStore>,
    model: ActiveModel,
    ids: Arc<dyn IdSource>,
    projector: Option<Arc<Projector>>,
}

// The ports are trait objects with no Debug of their own.
impl std::fmt::Debug for Committer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Committer").finish_non_exhaustive()
    }
}

impl Committer {
    pub fn new(
        log: Arc<dyn LogStore>,
        states: Arc<dyn StateStore>,
        content: Arc<dyn ContentStore>,
        model: ActiveModel,
        ids: Arc<dyn IdSource>,
    ) -> Self {
        Self {
            log,
            states,
            content,
            model,
            ids,
            projector: None,
        }
    }

    /// Attach the keyword projector. Without one the write path is unchanged.
    pub fn set_projector(&mut self, projector: Arc<Projector>) {
        self.projector = Some(projector);
    }

    pub fn model(&self) -> &ActiveModel {
        &self.model
    }

    pub fn mint_item_id(&self) -> String {
        self.ids.item_id()
    }

    pub async fn submit(
        &self,
        tenant: &TenantId,
        operation: Option<OperationId>,
        batch: &Batch,
    ) -> SubmitResult {
        if batch.envelopes.is_empty() {
            return SubmitResult::NotServable {
                code: engram_contract::ErrorCode::InvalidRequest,
                message: "a batch carries at least one envelope".to_owned(),
            };
        }

        let request = fingerprint(&batch.envelopes);
        let guard = match self.log.write_lock(tenant).await {
            Ok(guard) => guard,
            Err(error) => {
                return SubmitResult::NotServable {
                    code: engram_contract::ErrorCode::Maintenance,
                    message: format!("cannot take the writer lock: {error:?}"),
                };
            }
        };

        let head = match self.log.repair_tail(tenant).await {
            Ok(head) => head,
            Err(error) => {
                return SubmitResult::NotServable {
                    code: engram_contract::ErrorCode::Maintenance,
                    message: format!("cannot repair the log tail: {error:?}"),
                };
            }
        };

        if let Some(operation) = &operation
            && let Some(answered) = self.answered_before(tenant, operation, &request).await
        {
            return answered;
        }

        if let Some(violation) = self.verify_content(tenant, batch).await {
            return SubmitResult::Rejected {
                violations: vec![violation],
            };
        }

        let decided = match self
            .decide_and_fold(tenant, batch, &head, operation, request)
            .await
        {
            Ok(decided) => decided,
            Err(answer) => return answer,
        };
        let Decided {
            record,
            writes,
            mut receipt,
        } = decided;
        let position = receipt.position.clone();

        if let Err(error) = self.log.append(tenant, head, &[seal(&record)]).await {
            return SubmitResult::NotServable {
                code: engram_contract::ErrorCode::Maintenance,
                message: format!("cannot append the record: {error:?}"),
            };
        }

        #[cfg(debug_assertions)]
        crate::crash::hold_at("after_append").await;

        // The record is durable: from here on a failure is a warning.
        if let Err(error) = self
            .states
            .apply(tenant, position.clone(), position.clone(), &writes)
            .await
        {
            receipt.warnings.push(Warning {
                code: WarningCode::try_from("state_behind").expect("the code is non-empty"),
                message: format!("the current state did not take the record: {error:?}"),
            });
        }
        if let Some(projector) = &self.projector
            && let Some(warning) = projector
                .after_commit(tenant, self.log.as_ref(), &position)
                .await
        {
            receipt.warnings.push(warning);
        }

        let _ = &guard;
        SubmitResult::Applied { receipt }
    }

    /// Decide the batch against one view of current state and, when it is
    /// accepted with effects, fold its record into writes against the same
    /// view. The view is dropped before this returns, so the apply that
    /// follows never waits on it. `Err` is the answer of a batch that writes
    /// nothing.
    async fn decide_and_fold(
        &self,
        tenant: &TenantId,
        batch: &Batch,
        head: &Position,
        operation: Option<OperationId>,
        request: String,
    ) -> Result<Decided, SubmitResult> {
        let view = self.caught_up_view(tenant, head).await?;
        let (effects, settled) = match self.decide(tenant, batch, view.as_ref()).await {
            Verdict::Accept {
                effects, settled, ..
            } => (effects, settled),
            Verdict::Reject { violations } => {
                return Err(SubmitResult::Rejected {
                    violations: violations.into_iter().map(on_the_wire).collect(),
                });
            }
        };
        // The receipt names the item the batch's first envelope settled on.
        let Some(first) = settled.into_iter().next() else {
            return Err(SubmitResult::NotServable {
                code: engram_contract::ErrorCode::Internal,
                message: "an accepted batch settled no envelope".to_owned(),
            });
        };
        if effects.is_empty() {
            // Already in the target state: no record, and the operation id
            // stays off the books.
            return Err(SubmitResult::Unchanged {
                item_id: first.item_id,
                version: first.version,
                position: head.clone(),
            });
        }
        let receipt = Receipt {
            position: Position::from(head.0 + 1),
            operation_id: operation,
            item_id: first.item_id,
            version: first.version,
            warnings: Vec::new(),
        };
        let record = record_of(request, batch, &effects, &receipt);
        let writes =
            fold(view.as_ref(), &record)
                .await
                .map_err(|error| SubmitResult::NotServable {
                    code: engram_contract::ErrorCode::Internal,
                    message: format!("an accepted batch does not fold: {error:?}"),
                })?;
        Ok(Decided {
            record,
            writes,
            receipt,
        })
    }

    /// A view of current state that stands at the log head. A state left
    /// behind by a failed apply is redone from the log first; while that
    /// cannot be done, a write is refused as not caught up.
    async fn caught_up_view(
        &self,
        tenant: &TenantId,
        head: &Position,
    ) -> Result<Box<dyn StateView>, SubmitResult> {
        let unreadable = |error: StateError| SubmitResult::NotServable {
            code: engram_contract::ErrorCode::Maintenance,
            message: format!("the current state cannot be read: {error:?}"),
        };
        let view = self.states.view(tenant).await.map_err(unreadable)?;
        if view.watermark().0 == head.0 {
            return Ok(view);
        }
        drop(view);
        let behind = |detail: String| SubmitResult::NotServable {
            code: engram_contract::ErrorCode::NotCaughtUp,
            message: format!(
                "the current state is behind the log head {}: {detail}",
                head.0
            ),
        };
        catch_up(tenant, self.log.as_ref(), self.states.as_ref())
            .await
            .map_err(|error| behind(format!("{error:?}")))?;
        let view = self.states.view(tenant).await.map_err(unreadable)?;
        if view.watermark().0 == head.0 {
            Ok(view)
        } else {
            Err(behind(format!("it stands at {}", view.watermark().0)))
        }
    }

    /// The kernel's verdict on a batch, every need answered from committed
    /// state: the current state, and the log for older versions.
    async fn decide(&self, tenant: &TenantId, batch: &Batch, view: &dyn StateView) -> Verdict {
        let committed = Committed {
            view,
            log: self.log.as_ref(),
            tenant,
        };
        let mut session = start(&self.model, batch);
        let mut reply = session.step(Supplied::Missing);
        loop {
            match reply {
                Step::Need(needs) => {
                    let supplied = match needs.first() {
                        Some(Need::ItemByPath { path, .. }) => committed.at_path(path).await,
                        Some(Need::ItemVersion { item_id, version }) => {
                            committed.at_version(item_id, version).await
                        }
                        None => Supplied::Missing,
                    };
                    reply = session.step(supplied);
                }
                Step::Done(verdict) => return verdict,
            }
        }
    }

    /// What an operation id that is already on the books answers: the recorded
    /// receipt for the same request, a conflict for another. `None` when the
    /// id is new.
    async fn answered_before(
        &self,
        tenant: &TenantId,
        operation: &OperationId,
        request: &str,
    ) -> Option<SubmitResult> {
        match self.recorded(tenant, operation).await {
            Ok(Some(record)) => {
                if record.fingerprint == request {
                    return Some(SubmitResult::Replayed {
                        receipt: record.receipt,
                    });
                }
                let mut details = HashMap::new();
                details.insert("operation_id".to_owned(), operation.to_string());
                Some(SubmitResult::Conflict {
                    code: engram_contract::ErrorCode::InvalidRequest,
                    message: "the operation id already names another request".to_owned(),
                    details,
                })
            }
            Ok(None) => None,
            Err(error) => Some(SubmitResult::NotServable {
                code: engram_contract::ErrorCode::Maintenance,
                message: format!("cannot read receipts: {error:?}"),
            }),
        }
    }

    /// The record an operation id is on the books under: the log says where
    /// it sits, and the record there must carry this id.
    async fn recorded(
        &self,
        tenant: &TenantId,
        operation: &OperationId,
    ) -> Result<Option<LogRecord>, LogError> {
        let Some(position) = self.log.position_of(tenant, operation).await? else {
            return Ok(None);
        };
        let at = position.0;
        let record = read_opened(self.log.as_ref(), tenant, position, 1)
            .await?
            .into_iter()
            .next()
            .filter(|record| record.operation_id.as_ref() == Some(operation))
            .ok_or_else(|| {
                LogError::Maintenance(format!(
                    "the record at {at} does not carry the operation id it is indexed under"
                ))
            })?;
        Ok(Some(record))
    }

    /// Media bytes must already be stored and must match their digest before
    /// the decision runs.
    async fn verify_content(&self, tenant: &TenantId, batch: &Batch) -> Option<WireViolation> {
        for envelope in &batch.envelopes {
            let engram_kernel::Payload::Media { digest, size, .. } = &envelope.payload else {
                continue;
            };
            let violation = |code, message: &str| WireViolation {
                code,
                message: message.to_owned(),
                path: Some(envelope.path.clone()),
            };
            match self.content.size(tenant, digest).await {
                Ok(None) => {
                    return Some(violation(
                        engram_contract::ErrorCode::ContentMissing,
                        "the digest has no bytes",
                    ));
                }
                Ok(Some(stored)) if stored != *size => {
                    return Some(violation(
                        engram_contract::ErrorCode::ContentCorrupt,
                        "the stored size differs from the declared size",
                    ));
                }
                Ok(Some(_)) => {}
                Err(error) => return Some(io_violation(envelope, &error)),
            }
            match self.content.verify(tenant, digest).await {
                Ok(()) => {}
                Err(ContentError::Corrupt(detail)) => {
                    return Some(violation(
                        engram_contract::ErrorCode::ContentCorrupt,
                        &detail,
                    ));
                }
                Err(error) => return Some(io_violation(envelope, &error)),
            }
        }
        None
    }
}

/// The log record of an accepted batch, with its checksum filled in. The
/// receipt inside it is the one issued before any warning could be known.
fn record_of(request: String, batch: &Batch, effects: &[AtomicOp], receipt: &Receipt) -> LogRecord {
    let mut record = LogRecord {
        position: receipt.position.0,
        operation_id: receipt.operation_id.clone(),
        fingerprint: request,
        batch: canonical_batch(&batch.envelopes),
        attribution: batch
            .envelopes
            .iter()
            .map(|envelope| AttributionRecord {
                initiated_by: envelope.attribution.initiated_by.clone(),
                intent: envelope.attribution.intent.clone(),
                occurred_at: envelope.attribution.occurred_at.clone(),
                parent_tx: envelope.attribution.parent_tx.clone(),
            })
            .collect(),
        effects: effects.iter().map(recorded_effect).collect(),
        receipt: receipt.clone(),
        checksum: String::new(),
    };
    record.checksum = record.computed_checksum();
    record
}

/// A kernel violation in the shape a caller receives.
fn on_the_wire(violation: engram_kernel::Violation) -> WireViolation {
    WireViolation {
        code: violation.code,
        message: violation.message,
        path: Some(violation.path),
    }
}

fn io_violation(envelope: &engram_kernel::Envelope, error: &ContentError) -> WireViolation {
    WireViolation {
        code: engram_contract::ErrorCode::Maintenance,
        message: format!("the content store failed: {error:?}"),
        path: Some(envelope.path.clone()),
    }
}

/// An accepted batch, ready to commit: its record, the writes the record
/// folds into, and the receipt the record carries.
struct Decided {
    record: LogRecord,
    writes: Vec<Write>,
    receipt: Receipt,
}

/// What the kernel asks about, answered from committed state: one view of
/// the current state for paths and current versions, the log for older
/// versions.
struct Committed<'a> {
    view: &'a dyn StateView,
    log: &'a dyn LogStore,
    tenant: &'a TenantId,
}

impl Committed<'_> {
    /// The current item at a path.
    async fn at_path(&self, path: &Path) -> Supplied {
        let reference = match state::at_path(self.view, path).await {
            Ok(Some(reference)) => reference,
            Ok(None) => return Supplied::Item(None),
            Err(error) => return unreadable(&error),
        };
        let entry = match state::item(self.view, &reference.item_id).await {
            Ok(Some(entry)) => entry,
            Ok(None) => return Supplied::Missing,
            Err(error) => return unreadable(&error),
        };
        let value = current_value(self.view, &reference.item_id, &entry).await;
        match value.ok().as_ref().and_then(kernel_value) {
            Some(value) => Supplied::Item(Some(ItemView {
                item_id: reference.item_id,
                version: reference.version,
                value,
            })),
            None => Supplied::Missing,
        }
    }

    /// The committed value of an item at one version. No such item, no such
    /// version and a tombstone are all "no value". The current version comes
    /// from the current state; an older one from the log at the position its
    /// row names, and a log that cannot produce it is a store failure.
    async fn at_version(&self, item_id: &ItemId, version: &Version) -> Supplied {
        let row = match state::version_row(self.view, item_id, version).await {
            Ok(Some(row)) if row.change != Change::Deleted => row,
            Ok(_) => return Supplied::Item(None),
            Err(error) => return unreadable(&error),
        };
        let current = match state::item(self.view, item_id).await {
            Ok(entry) => entry.filter(|entry| entry.version.get() == version.get()),
            Err(error) => return unreadable(&error),
        };
        let value = match &current {
            Some(entry) => current_value(self.view, item_id, entry).await,
            None => past_value(self.log, self.tenant, item_id, &row).await,
        };
        match value {
            Ok(value) => match kernel_value(&value) {
                Some(value) => Supplied::Item(Some(ItemView {
                    item_id: item_id.clone(),
                    version: version.clone(),
                    value,
                })),
                None => Supplied::Unreadable(format!(
                    "version {} of item {} does not read back as a value",
                    version.get(),
                    String::from(item_id.clone())
                )),
            },
            Err(error) => Supplied::Unreadable(error.message),
        }
    }
}

fn unreadable(error: &StateError) -> Supplied {
    Supplied::Unreadable(format!("the current state cannot be read: {error:?}"))
}

/// A recorded value as the kernel sees it. A value that does not read back,
/// a digest or an interval that does not parse, is not guessed at.
fn kernel_value(value: &RecordedValue) -> Option<ItemValue> {
    Some(match value {
        RecordedValue::Text { body, derivations } => ItemValue::Text {
            body: body.clone(),
            derivations: derivations
                .iter()
                .map(RecordedDerivation::to_kernel)
                .collect::<Option<Vec<_>>>()?,
        },
        RecordedValue::Media {
            media_type,
            size,
            digest,
            title,
        } => ItemValue::Media {
            media_type: media_type.clone(),
            size: *size,
            digest: engram_contract::Digest::try_from(digest.clone()).ok()?,
            title: title.clone(),
        },
    })
}

fn recorded_effect(effect: &AtomicOp) -> RecordedEffect {
    match effect {
        AtomicOp::DeleteNode {
            item_id,
            path,
            version,
        } => RecordedEffect::DeleteNode {
            item_id: item_id.clone(),
            path: path.clone(),
            version: version.clone(),
        },
        AtomicOp::PutNode(node) => RecordedEffect::PutNode {
            item_id: node.item_id.clone(),
            path: node.path.clone(),
            version: node.version.clone(),
            value: match &node.value {
                NodeValue::Text { body, derivations } => RecordedValue::Text {
                    body: body.clone(),
                    derivations: derivations.iter().map(RecordedDerivation::from).collect(),
                },
                NodeValue::Media {
                    media_type,
                    size,
                    digest,
                    title,
                } => RecordedValue::Media {
                    media_type: media_type.clone(),
                    size: *size,
                    digest: digest.to_string(),
                    title: title.clone(),
                },
            },
        },
    }
}
