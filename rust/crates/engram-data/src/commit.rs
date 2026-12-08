//! The commit coordinator: one tenant, one writer, one append per batch.
//!
//! Order is the design: take the writer lock, repair the tail, answer a
//! replay, run the kernel, append the record, materialize, snapshot. A
//! snapshot that fails does not undo the commit; the receipt carries a
//! warning instead. A verdict with no effects means the requested state
//! already held: it is answered as unchanged before anything is written.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use engram_contract::{
    OperationId, Position, Receipt, SubmitResult, TenantId, Violation as WireViolation, Warning,
    WarningCode,
};
use engram_kernel::{
    ActiveModel, AtomicOp, Batch, ItemValue, ItemView, Need, NodeValue, Step, Supplied, Verdict,
    start,
};

use crate::current::CurrentState;
use crate::ports::{ContentError, ContentStore, LogStore, StateStore};
use crate::project::Projector;
use crate::record::{
    AttributionRecord, LogRecord, RecordedEffect, RecordedValue, canonical_batch, fingerprint,
};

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

    pub fn submit(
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
        let guard = match self.log.write_lock(tenant) {
            Ok(guard) => guard,
            Err(error) => {
                return SubmitResult::NotServable {
                    code: engram_contract::ErrorCode::Maintenance,
                    message: format!("cannot take the writer lock: {error:?}"),
                };
            }
        };

        let head = match self.log.repair_tail(tenant) {
            Ok(head) => head,
            Err(error) => {
                return SubmitResult::NotServable {
                    code: engram_contract::ErrorCode::Maintenance,
                    message: format!("cannot repair the log tail: {error:?}"),
                };
            }
        };

        if let Some(operation) = &operation
            && let Some(answered) = self.answered_before(tenant, operation, &request)
        {
            return answered;
        }

        if let Some(violation) = self.verify_content(tenant, batch) {
            return SubmitResult::Rejected {
                violations: vec![violation],
            };
        }

        let Ok(state) = self.state.read() else {
            return SubmitResult::NotServable {
                code: engram_contract::ErrorCode::Internal,
                message: "the current state lock is poisoned".to_owned(),
            };
        };
        let verdict = decide(&self.model, batch, &state);
        drop(state);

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

        let record = sealed_record(request, batch, &effects, &receipt);

        if let Err(error) = self.log.append(tenant, head, &record) {
            return SubmitResult::NotServable {
                code: engram_contract::ErrorCode::Maintenance,
                message: format!("cannot append the record: {error:?}"),
            };
        }

        {
            let Ok(mut state) = self.state.write() else {
                return SubmitResult::NotServable {
                    code: engram_contract::ErrorCode::Internal,
                    message: "the current state lock is poisoned".to_owned(),
                };
            };
            state.apply(&record);
        }

        receipt.warnings = self.derive_after_commit(tenant, &position);

        let _ = &guard;
        SubmitResult::Applied { receipt }
    }

    /// What an operation id that is already on the books answers: the recorded
    /// receipt for the same request, a conflict for another. `None` when the
    /// id is new.
    fn answered_before(
        &self,
        tenant: &TenantId,
        operation: &OperationId,
        request: &str,
    ) -> Option<SubmitResult> {
        match self.log.receipt(tenant, operation) {
            Ok(Some((recorded, receipt))) => {
                if recorded == request {
                    return Some(SubmitResult::Replayed { receipt });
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

    /// Bring the derived stores up to a record that is already durable: save
    /// the snapshot and advance the index. A failure is a warning on the
    /// receipt, never a failed write.
    fn derive_after_commit(&self, tenant: &TenantId, position: &Position) -> Vec<Warning> {
        let mut warnings = Vec::new();
        if let Err(error) = self.states.save(tenant, &self.snapshot()) {
            warnings.push(Warning {
                code: WarningCode::try_from("snapshot_stale").expect("the code is non-empty"),
                message: format!("the current state was not saved: {error:?}"),
            });
        }
        if let Some(projector) = &self.projector
            && let Some(warning) = projector.after_commit(tenant, self.log.as_ref(), position)
        {
            warnings.push(warning);
        }
        warnings
    }

    /// Media bytes must already be stored and must match their digest before
    /// the decision runs.
    fn verify_content(&self, tenant: &TenantId, batch: &Batch) -> Option<WireViolation> {
        for envelope in &batch.envelopes {
            let engram_kernel::Payload::Media { digest, size, .. } = &envelope.payload else {
                continue;
            };
            let violation = |code, message: &str| WireViolation {
                code,
                message: message.to_owned(),
                path: Some(envelope.path.clone()),
            };
            match self.content.size(tenant, digest) {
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
            match self.content.verify(tenant, digest) {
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

    fn snapshot(&self) -> CurrentState {
        match self.state.read() {
            Ok(state) => state.clone(),
            Err(_) => CurrentState::default(),
        }
    }
}

/// The log record of an accepted batch, with its checksum filled in. The
/// receipt inside it is the one issued before any warning could be known.
fn sealed_record(
    request: String,
    batch: &Batch,
    effects: &[AtomicOp],
    receipt: &Receipt,
) -> LogRecord {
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

fn decide(model: &ActiveModel, batch: &Batch, state: &CurrentState) -> Verdict {
    let mut session = start(model, batch);
    let mut reply = session.step(Supplied::Missing);
    loop {
        match reply {
            Step::Need(needs) => {
                let supplied = match needs.first() {
                    Some(need) => supply(state, need),
                    None => Supplied::Missing,
                };
                reply = session.step(supplied);
            }
            Step::Done(verdict) => return verdict,
        }
    }
}

fn supply(state: &CurrentState, need: &Need) -> Supplied {
    match need {
        Need::ItemByPath { path, .. } => match state.item_at(path) {
            None => Supplied::Item(None),
            Some((reference, item)) => Supplied::Item(Some(ItemView {
                item_id: reference.item_id.clone(),
                version: reference.version.clone(),
                value: match item.kind {
                    crate::current::ItemKind::Text => ItemValue::Text {
                        body: item.body.clone().unwrap_or_default(),
                        derivations: Vec::new(),
                    },
                    crate::current::ItemKind::Media => match media_value(item) {
                        Some(value) => value,
                        None => return Supplied::Missing,
                    },
                },
            })),
        },
        // No committed version is supplied yet, so a write that cites one is
        // refused rather than committed without its provenance.
        Need::ItemVersion { .. } => Supplied::Missing,
    }
}

/// A stored media item as the kernel sees it, metadata included. A stored
/// item that cannot be read back as media is not guessed at.
fn media_value(item: &crate::current::StoredItem) -> Option<ItemValue> {
    let media = item.media.as_ref()?;
    Some(ItemValue::Media {
        media_type: media.media_type.clone(),
        size: media.size,
        digest: engram_contract::Digest::try_from(media.digest.clone()).ok()?,
        title: media.title.clone(),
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
                NodeValue::Text {
                    body,
                    derivations: _,
                } => RecordedValue::Text { body: body.clone() },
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
