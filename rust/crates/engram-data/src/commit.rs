//! Deciding one batch: what it answers, and the record and writes it would
//! commit.
//!
//! Nothing here is durable and nothing here writes. The writer task settles
//! each batch of a group in turn, against the current state with the
//! group's earlier writes laid over it, and commits the group afterwards.
//! A verdict with no effects means the requested state already held: it is
//! answered as unchanged and leaves no record.

use std::collections::HashMap;

use engram_contract::{
    ErrorCode, ItemId, OperationId, Path, Position, Receipt, SubmitResult, TenantId, Version,
    Violation as WireViolation,
};
use engram_kernel::{
    ActiveModel, AtomicOp, Batch, ContentNeed, ItemValue, ItemView, Need, NodeValue, Step,
    Supplied, Verdict, content_needs, start,
};

use crate::fold::fold;
use crate::offset;
use crate::ports::{ContentError, ContentStore, LogError, LogStore, StateError, StateView, Write};
use crate::read::{ReadError, current_value, past_value, value_in};
use crate::record::{
    AttributionRecord, LogRecord, RecordedDerivation, RecordedEffect, RecordedValue,
    canonical_batch, fingerprint,
};
use crate::seal::read_opened;
use crate::state::{self, Change, VersionRow};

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

/// What one batch is settled against: the tenant's durable log and content,
/// and the model the kernel decides by.
pub(crate) struct Deciding<'a> {
    pub tenant: &'a TenantId,
    pub log: &'a dyn LogStore,
    /// The content role, when the composition has one.
    pub content: Option<&'a dyn ContentStore>,
    pub model: &'a ActiveModel,
}

/// What became of one batch before anything is written.
pub(crate) enum Settled {
    /// Answered from what is durable already: it stands whatever becomes of
    /// the group.
    Answered(SubmitResult),
    /// Decided against a state that includes the group's earlier writes: it
    /// is true only once those have landed.
    Decided(SubmitResult),
    /// Accepted with effects, ready to commit.
    Accepted(Accepted),
}

/// An accepted batch: its record, which carries the receipt, and the writes
/// the record folds into.
pub(crate) struct Accepted {
    pub record: LogRecord,
    pub writes: Vec<Write>,
}

impl Deciding<'_> {
    /// Settle one batch. `state` is the current state with the writes of
    /// `pending` laid over it; `pending` are the group's records so far,
    /// which are not in the log yet. The batch's record, if it gets one,
    /// takes the position after them.
    pub(crate) async fn settle(
        &self,
        operation: Option<OperationId>,
        batch: &Batch,
        state: &dyn StateView,
        pending: &[LogRecord],
    ) -> Settled {
        let request = match fingerprint(&batch.envelopes) {
            Ok(request) => request,
            Err(unreadable) => {
                return Settled::Answered(SubmitResult::Rejected {
                    violations: vec![on_the_wire(unreadable)],
                });
            }
        };
        if let Some(operation) = &operation {
            if let Some(answered) = self.answered_before(operation, &request).await {
                return Settled::Answered(answered);
            }
            if let Some(earlier) = pending
                .iter()
                .find(|record| record.operation_id.as_ref() == Some(operation))
            {
                return Settled::Decided(same_or_conflict(operation, &request, earlier));
            }
        }
        if let Some(violation) = self.verify_content(batch).await {
            return Settled::Answered(SubmitResult::Rejected {
                violations: vec![violation],
            });
        }

        let (effects, settled) = match self.decide(batch, state, pending).await {
            Verdict::Accept {
                effects, settled, ..
            } => (effects, settled),
            Verdict::Reject { violations } => {
                return Settled::Decided(SubmitResult::Rejected {
                    violations: violations.into_iter().map(on_the_wire).collect(),
                });
            }
        };
        // The receipt names the item the batch's first envelope settled on.
        let Some(first) = settled.into_iter().next() else {
            return Settled::Answered(SubmitResult::NotServable {
                code: ErrorCode::Internal,
                message: "an accepted batch settled no envelope".to_owned(),
            });
        };
        // Where the state this batch was decided against stands.
        let stands_at = state.watermark().0 + offset::wire(pending.len());
        if effects.is_empty() {
            // Already in the target state: no record, and the operation id
            // stays off the books.
            return Settled::Decided(SubmitResult::Unchanged {
                item_id: first.item_id,
                version: first.version,
                position: Position::from(stands_at),
            });
        }
        let receipt = Receipt {
            position: Position::from(stands_at + 1),
            operation_id: operation,
            item_id: first.item_id,
            version: first.version,
            warnings: Vec::new(),
        };
        let record = record_of(self.model, request, batch, &effects, &receipt);
        match fold(state, &record).await {
            Ok(writes) => Settled::Accepted(Accepted { record, writes }),
            Err(error) => Settled::Answered(SubmitResult::NotServable {
                code: ErrorCode::Internal,
                message: format!("an accepted batch does not fold: {error:?}"),
            }),
        }
    }

    /// The kernel's verdict on a batch, every need answered from committed
    /// state: the current state, and the log for older versions.
    async fn decide(&self, batch: &Batch, state: &dyn StateView, pending: &[LogRecord]) -> Verdict {
        let committed = Committed {
            view: state,
            log: self.log,
            tenant: self.tenant,
            pending,
        };
        let mut session = start(self.model, batch);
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

    /// What an operation id that is already in the log answers: the
    /// recorded receipt for the same request, a conflict for another. `None`
    /// when the log does not know the id.
    async fn answered_before(
        &self,
        operation: &OperationId,
        request: &str,
    ) -> Option<SubmitResult> {
        match self.recorded(operation).await {
            Ok(Some(record)) => Some(same_or_conflict(operation, request, &record)),
            Ok(None) => None,
            Err(error) => Some(SubmitResult::NotServable {
                code: ErrorCode::Maintenance,
                message: format!("cannot read receipts: {error:?}"),
            }),
        }
    }

    /// The record an operation id is on the books under: the log says where
    /// it sits, and the record there must carry this id.
    async fn recorded(&self, operation: &OperationId) -> Result<Option<LogRecord>, LogError> {
        let Some(position) = self.log.position_of(self.tenant, operation).await? else {
            return Ok(None);
        };
        let at = position.0;
        let record = read_opened(self.log, self.tenant, position, 1)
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
    async fn verify_content(&self, batch: &Batch) -> Option<WireViolation> {
        let tenant = self.tenant;
        let needed = batch.envelopes.iter().flat_map(|envelope| {
            content_needs(envelope)
                .into_iter()
                .map(move |need| (envelope, need))
        });
        for (envelope, ContentNeed { digest, size }) in needed {
            let (digest, size) = (&digest, &size);
            let violation =
                |code, message: &str| violation_at(envelope.path(), code, message.to_owned());
            let Some(content) = self.content else {
                return Some(violation(
                    ErrorCode::Unsupported,
                    "this deployment has no content role, so it takes no media",
                ));
            };
            match content.size(tenant, digest).await {
                Ok(None) => {
                    return Some(violation(
                        ErrorCode::ContentMissing,
                        "the digest has no bytes",
                    ));
                }
                Ok(Some(stored)) if stored != *size => {
                    return Some(violation(
                        ErrorCode::ContentCorrupt,
                        "the stored size differs from the declared size",
                    ));
                }
                Ok(Some(_)) => {}
                Err(error) => return Some(io_violation(envelope, &error)),
            }
            match content.verify(tenant, digest).await {
                Ok(()) => {}
                Err(ContentError::Corrupt(detail)) => {
                    return Some(violation(ErrorCode::ContentCorrupt, &detail));
                }
                Err(error) => return Some(io_violation(envelope, &error)),
            }
        }
        None
    }
}

/// The log record of an accepted batch. The receipt inside it is the one
/// issued before any warning could be known.
fn record_of(
    model: &ActiveModel,
    request: String,
    batch: &Batch,
    effects: &[AtomicOp],
    receipt: &Receipt,
) -> LogRecord {
    LogRecord {
        position: receipt.position.0,
        operation_id: receipt.operation_id.clone(),
        fingerprint: request,
        domain: model.domain.clone(),
        schema_version: 0,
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
    }
}

/// A kernel violation in the shape a caller receives.
fn on_the_wire(violation: engram_kernel::Violation) -> WireViolation {
    violation_at(&violation.path, violation.code, violation.message)
}

fn io_violation(envelope: &engram_kernel::Envelope, error: &ContentError) -> WireViolation {
    violation_at(
        envelope.path(),
        ErrorCode::Maintenance,
        format!("the content store failed: {error:?}"),
    )
}

/// A violation about the item at one path, with nothing more to say.
fn violation_at(path: &engram_contract::Path, code: ErrorCode, message: String) -> WireViolation {
    WireViolation {
        code,
        message,
        path: Some(path.clone()),
        element: None,
        details: std::collections::HashMap::new(),
    }
}

/// The answer to an operation id that `record` already carries: its receipt
/// when the request is the same one, a conflict when it is another.
fn same_or_conflict(operation: &OperationId, request: &str, record: &LogRecord) -> SubmitResult {
    if record.fingerprint == request {
        return SubmitResult::Replayed {
            receipt: record.receipt.clone(),
        };
    }
    let mut details = HashMap::new();
    details.insert("operation_id".to_owned(), operation.to_string());
    SubmitResult::Conflict {
        code: ErrorCode::InvalidRequest,
        message: "the operation id already names another request".to_owned(),
        details,
    }
}

/// What the kernel asks about, answered from the state a batch is decided
/// against: one view for paths and current versions; for older versions the
/// record that wrote them, among the group's pending records or in the log.
struct Committed<'a> {
    view: &'a dyn StateView,
    log: &'a dyn LogStore,
    tenant: &'a TenantId,
    pending: &'a [LogRecord],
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
            None => self.past_value(item_id, &row).await,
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

impl Committed<'_> {
    /// The value of a version that is no longer the current one: in the
    /// record at the position its row names. A record of this group is not
    /// in the log yet and is read where it waits.
    async fn past_value(
        &self,
        item_id: &ItemId,
        row: &VersionRow,
    ) -> Result<RecordedValue, ReadError> {
        match self
            .pending
            .iter()
            .find(|record| record.position == row.position.0)
        {
            Some(record) => value_in(record, item_id, row),
            None => past_value(self.log, self.tenant, item_id, row).await,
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
