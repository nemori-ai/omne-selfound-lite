//! The commit coordinator: one tenant, one writer, one append per batch.
//!
//! Order is the design: take the writer lock, repair the tail, answer a
//! replay, run the kernel, append the record, materialize, snapshot. A
//! snapshot that fails does not undo the commit; the receipt carries a
//! warning instead. A verdict with no effects means the requested state
//! already held: it is answered as unchanged before anything is written.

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

use crate::current::{Change, CurrentState};
use crate::ports::{ContentError, ContentStore, LogError, LogStore, StateStore};
use crate::project::Projector;
use crate::read::{current_value, past_value};
use crate::record::{
    AttributionRecord, LogRecord, RecordedDerivation, RecordedEffect, RecordedValue,
    canonical_batch, fingerprint,
};
use crate::seal::{read_opened, seal};
use tokio::sync::RwLock;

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
    state: Arc<RwLock<CurrentState>>,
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
        state: Arc<RwLock<CurrentState>>,
        ids: Arc<dyn IdSource>,
    ) -> Self {
        Self {
            log,
            states,
            content,
            model,
            state,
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

        let verdict = {
            let state = self.state.read().await;
            self.decide(tenant, batch, &state).await
        };

        let (effects, settled, violations) = match verdict {
            Verdict::Accept {
                effects, settled, ..
            } => (effects, settled, Vec::new()),
            Verdict::Reject { violations } => (Vec::new(), Vec::new(), violations),
        };
        if !violations.is_empty() {
            return SubmitResult::Rejected {
                violations: violations.into_iter().map(on_the_wire).collect(),
            };
        }

        // The receipt names the item the batch's first envelope settled on.
        let Some(first) = settled.into_iter().next() else {
            return SubmitResult::NotServable {
                code: engram_contract::ErrorCode::Internal,
                message: "an accepted batch settled no envelope".to_owned(),
            };
        };
        if effects.is_empty() {
            // Already in the target state: no record, no snapshot, and the
            // operation id stays off the books.
            return SubmitResult::Unchanged {
                item_id: first.item_id,
                version: first.version,
                position: head,
            };
        }
        let position = Position::from(head.0 + 1);
        let mut receipt = Receipt {
            position: position.clone(),
            operation_id: operation,
            item_id: first.item_id,
            version: first.version,
            warnings: Vec::new(),
        };

        let record = record_of(request, batch, &effects, &receipt);

        if let Err(error) = self.log.append(tenant, head, &[seal(&record)]).await {
            return SubmitResult::NotServable {
                code: engram_contract::ErrorCode::Maintenance,
                message: format!("cannot append the record: {error:?}"),
            };
        }

        self.state.write().await.apply(&record);

        receipt.warnings = self.derive_after_commit(tenant, &position).await;

        let _ = &guard;
        SubmitResult::Applied { receipt }
    }

    /// The kernel's verdict on a batch, every need answered from committed
    /// state: the current state, and the log for older versions.
    async fn decide(&self, tenant: &TenantId, batch: &Batch, state: &CurrentState) -> Verdict {
        let committed = Committed {
            state,
            log: self.log.as_ref(),
            tenant,
        };
        let mut session = start(&self.model, batch);
        let mut reply = session.step(Supplied::Missing);
        loop {
            match reply {
                Step::Need(needs) => {
                    let supplied = match needs.first() {
                        Some(Need::ItemByPath { path, .. }) => committed.at_path(path),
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

    /// Bring the derived stores up to a record that is already durable: save
    /// the snapshot and advance the index. A failure is a warning on the
    /// receipt, never a failed write.
    async fn derive_after_commit(&self, tenant: &TenantId, position: &Position) -> Vec<Warning> {
        let mut warnings = Vec::new();
        let snapshot = self.state.read().await.clone();
        if let Err(error) = self.states.save(tenant, &snapshot).await {
            warnings.push(Warning {
                code: WarningCode::try_from("snapshot_stale").expect("the code is non-empty"),
                message: format!("the current state was not saved: {error:?}"),
            });
        }
        if let Some(projector) = &self.projector
            && let Some(warning) = projector
                .after_commit(tenant, self.log.as_ref(), position)
                .await
        {
            warnings.push(warning);
        }
        warnings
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

/// What the kernel asks about, answered from committed state: the current
/// state for paths and current versions, the log for older versions.
struct Committed<'a> {
    state: &'a CurrentState,
    log: &'a dyn LogStore,
    tenant: &'a TenantId,
}

impl Committed<'_> {
    /// The current item at a path.
    fn at_path(&self, path: &Path) -> Supplied {
        let Some((reference, item)) = self.state.item_at(path) else {
            return Supplied::Item(None);
        };
        match current_value(item).ok().as_ref().and_then(kernel_value) {
            Some(value) => Supplied::Item(Some(ItemView {
                item_id: reference.item_id.clone(),
                version: reference.version.clone(),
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
        let row = self.state.history.get(item_id).and_then(|history| {
            history
                .rows
                .iter()
                .find(|row| row.version.get() == version.get())
        });
        let Some(row) = row else {
            return Supplied::Item(None);
        };
        if row.change == Change::Deleted {
            return Supplied::Item(None);
        }
        let value = match self.state.items.get(item_id) {
            Some(item) if item.version.get() == version.get() => current_value(item),
            _ => past_value(self.log, self.tenant, item_id, row).await,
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
