//! Deciding one batch: what it answers, and the record and writes it would
//! commit.
//!
//! Nothing here is durable and nothing here writes. The writer task settles
//! each batch of a group in turn, against the current state with the
//! group's earlier writes laid over it, and commits the group afterwards.
//! A verdict with no effects means the requested state already held: it is
//! answered as unchanged and leaves no record.

use std::collections::HashMap;

use engram_access::Kind;
use engram_contract::{
    ElementRef, ElementRefList, ErrorCode, ItemId, OperationId, Path, Position, Receipt,
    SubmitResult, TenantId, Version, Violation as WireViolation, ViolationAggregationKey,
    ViolationRule, ViolationSeverity,
};
use engram_kernel::constraint::Severity;
use engram_kernel::{
    ActiveModel, AtomicOp, Batch, ContentNeed, EraseKind, EraseView, ItemValue, ItemView, Need,
    NodeValue, SYSTEM_DOMAIN, Schema, Step, Supplied, TypeStanding, Verdict, content_needs, start,
    start_governed,
};

use crate::authorize::{self, Caller};
use crate::bucket::Rejection;
use crate::fold::fold;
use crate::keyring::Keyring;
use crate::model;
use crate::offset;
use crate::ports::{ContentError, ContentStore, LogError, LogStore, StateError, StateView, Write};
use crate::read::{ReadError, current_value, past_structure, past_value_among};
use crate::record::{
    AttributionRecord, AttributionRecordActorKind, LogRecord, RecordedDerivation, RecordedEdit,
    RecordedEffect, RecordedEffectKind, RecordedReceipt, RecordedSettled, RecordedValue,
    canonical_batch, fingerprint, recorded_type,
};
use crate::revision::{EDIT_WINDOW, Gathered, added_by, hunks_of};
use crate::scope::ReadScope;
use crate::seal::read_opened;
use crate::state::{self, Change, ItemKind, VersionRow};
use crate::structure::{self, StructKind};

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
    /// The keys the log's records are opened with.
    pub keyring: &'a Keyring,
    /// The content role, when the composition has one.
    pub content: Option<&'a dyn ContentStore>,
    pub model: &'a ActiveModel,
    /// Whether the batch changes the definition of the model's domain: the
    /// only kind of batch that writes the domain's covenant and changesets.
    pub governing: bool,
}

/// One batch to settle: who asks for it, under which operation id.
pub(crate) struct Asked<'a> {
    pub operation: Option<OperationId>,
    pub batch: &'a Batch,
    pub caller: &'a Caller,
}

/// What a write request comes to, whatever it writes. Each tool reads its
/// own result off this one: an item write its receipt, a declaration the
/// type it left standing.
#[derive(Clone, Debug)]
pub enum Answer {
    /// Accepted and in the log. `landed` says, for each range edit of the
    /// batch in the order asked, where its replacements are in the version
    /// it made. It is told once, with this answer, and is not in the log.
    Applied {
        receipt: RecordedReceipt,
        landed: Vec<Landed>,
    },
    /// The same request under the same operation id, answered before.
    Replayed {
        receipt: RecordedReceipt,
    },
    /// Everything it asks for already stood; nothing was appended.
    Unchanged {
        settled: Vec<RecordedSettled>,
        position: Position,
    },
    Rejected {
        violations: Vec<WireViolation>,
    },
    Conflict {
        code: ErrorCode,
        message: String,
        details: HashMap<String, String>,
    },
    NotServable {
        code: ErrorCode,
        message: String,
    },
    /// The caller's grants do not reach what the batch would change; the
    /// message says whose grant fell short and which verb where.
    NoGrant {
        message: String,
    },
}

/// Where the replacements of one accepted range edit are in the version it
/// made, in the order the request gave them. A span of no bytes is where a
/// part was only taken out.
pub type Landed = Vec<engram_kernel::edit::Span>;

/// The item a write of one item settled on: the first envelope's.
fn first_item(settled: &[RecordedSettled]) -> Option<(ItemId, Version)> {
    settled.iter().find_map(|settled| match settled {
        RecordedSettled::Item { item_id, version } => Some((item_id.clone(), version.clone())),
        RecordedSettled::Type { .. } => None,
    })
}

fn item_receipt(receipt: RecordedReceipt) -> Option<Receipt> {
    let (item_id, version) = first_item(&receipt.settled)?;
    Some(Receipt {
        position: receipt.position,
        operation_id: receipt.operation_id,
        item_id,
        version,
        warnings: receipt.warnings,
    })
}

/// The answer as the tools that write one item give it.
impl From<Answer> for SubmitResult {
    fn from(answer: Answer) -> Self {
        let no_item = || Self::NotServable {
            code: ErrorCode::Internal,
            message: "the write settled no item".to_owned(),
        };
        match answer {
            Answer::Applied { receipt, .. } => {
                item_receipt(receipt).map_or_else(no_item, |receipt| Self::Applied { receipt })
            }
            Answer::Replayed { receipt } => {
                item_receipt(receipt).map_or_else(no_item, |receipt| Self::Replayed { receipt })
            }
            Answer::Unchanged { settled, position } => {
                first_item(&settled).map_or_else(no_item, |(item_id, version)| Self::Unchanged {
                    item_id,
                    version,
                    position,
                })
            }
            Answer::Rejected { violations } => {
                let rejection = Rejection::from(violations);
                Self::Rejected {
                    violations: rejection.violations,
                    buckets: rejection.buckets,
                    violations_total: Some(rejection.total),
                }
            }
            Answer::Conflict {
                code,
                message,
                details,
            } => Self::Conflict {
                code,
                message,
                details,
            },
            Answer::NotServable { code, message } => Self::NotServable { code, message },
            Answer::NoGrant { message } => Self::NotServable {
                code: ErrorCode::NoGrant,
                message,
            },
        }
    }
}

/// Where the item a batch erases by identifier was erased, when it was.
async fn erased_position(
    state: &dyn StateView,
    batch: &Batch,
) -> Result<Option<Position>, StateError> {
    for envelope in &batch.envelopes {
        if envelope.kind == "item_erase"
            && let engram_kernel::Target::Item { item_id } = &envelope.target
            && let Some(mark) = state::erased(state, item_id).await?
        {
            return Ok(Some(mark.at));
        }
    }
    Ok(None)
}

/// What became of one batch before anything is written.
pub(crate) enum Settled {
    /// Answered from what is durable already: it stands whatever becomes of
    /// the group.
    Answered(Answer),
    /// Decided against a state that includes the group's earlier writes: it
    /// is true only once those have landed.
    Decided(Answer),
    /// Accepted with effects, ready to commit.
    Accepted(Box<Accepted>),
}

/// An accepted batch: its record, which carries the receipt, and the writes
/// the record folds into.
pub(crate) struct Accepted {
    pub record: LogRecord,
    pub writes: Vec<Write>,
    /// Where each range edit of the batch landed, for its answer.
    pub landed: Vec<Landed>,
}

/// The answer when state or the content role cannot be read: maintenance,
/// named with what failed and why.
fn unavailable(what: &str, error: &impl std::fmt::Debug) -> Settled {
    Settled::Answered(Answer::NotServable {
        code: ErrorCode::Maintenance,
        message: format!("{what}: {error:?}"),
    })
}

impl Deciding<'_> {
    /// Settle one batch. `state` is the current state with the writes of
    /// `pending` laid over it; `pending` are the group's records so far,
    /// which are not in the log yet. The batch's record, if it gets one,
    /// takes the position after them.
    pub(crate) async fn settle(
        &self,
        asked: &Asked<'_>,
        state: &dyn StateView,
        pending: &[LogRecord],
    ) -> Settled {
        let Asked {
            operation,
            batch,
            caller,
        } = asked;
        let (operation, batch) = (operation.clone(), *batch);
        // What the batch names is judged before anything is said about it:
        // an earlier answer under its operation id, the bytes it registers,
        // the kernel's refusal. The effects are judged again once known.
        if let Err(refusal) = authorize::targets(state, self.judged(), caller, batch).await {
            return Settled::Decided(refusal);
        }
        let request = match self
            .before_the_kernel(operation.as_ref(), batch, pending)
            .await
        {
            Ok(request) => request,
            Err(answered) => return *answered,
        };

        let (effects, settled, warnings) = match self.decide(batch, state, pending, caller).await {
            Verdict::Accept {
                effects,
                settled,
                declared,
                warnings,
            } => (effects, came_to(settled, declared), warnings),
            Verdict::Reject { violations } => {
                return Settled::Decided(Answer::Rejected {
                    violations: violations
                        .into_iter()
                        .map(|violation| on_the_wire(violation, batch))
                        .collect(),
                });
            }
        };
        if settled.is_empty() {
            return Settled::Answered(Answer::NotServable {
                code: ErrorCode::Internal,
                message: "an accepted batch settled no envelope".to_owned(),
            });
        }
        // Judged after the kernel, on the same view: a grant or a
        // revocation earlier in the commit order decides this batch.
        if let Err(refusal) = self.allowed(asked, state, &effects, &settled).await {
            return Settled::Decided(refusal);
        }
        if let Some(refused) = self.unkept(state, batch, &effects).await {
            return refused;
        }
        // Where the state this batch was decided against stands.
        let stands_at = state.watermark().0 + offset::wire(pending.len());
        if effects.is_empty() {
            // Already in the target state: no record, and the operation id
            // stays off the books. An erase answered again carries where the
            // item was erased.
            let position = match erased_position(state, batch).await {
                Ok(Some(at)) => at,
                Ok(None) => Position::from(stands_at),
                Err(error) => return unavailable("cannot read the erasure mark", &error),
            };
            return Settled::Decided(Answer::Unchanged { settled, position });
        }
        let receipt = RecordedReceipt {
            position: Position::from(stands_at + 1),
            operation_id: operation,
            settled,
            warnings,
        };
        let schema_version = match self.schema_version(state).await {
            Ok(version) => version,
            Err(error) => return unavailable("cannot read the schema version", &error),
        };
        let landed = effects
            .iter()
            .filter_map(|effect| match effect {
                AtomicOp::EditText { landed, .. } => Some(landed.clone()),
                _ => None,
            })
            .collect();
        let blobs = match self.blobs_of(&effects).await {
            Ok(blobs) => blobs,
            Err(error) => return unavailable("the content store failed", &error),
        };
        let effects = match recorded_effects(state, receipt.position.0, &effects, &blobs).await {
            Ok(effects) => effects,
            Err(refusal) => return Settled::Answered(refusal),
        };
        let record = record_of(
            self.model,
            schema_version,
            request,
            (batch, caller),
            effects,
            &receipt,
        );
        match fold(state, &record).await {
            Ok(writes) => Settled::Accepted(Box::new(Accepted {
                record,
                writes,
                landed,
            })),
            Err(error) => Settled::Answered(Answer::NotServable {
                code: ErrorCode::Internal,
                message: format!("an accepted batch does not fold: {error:?}"),
            }),
        }
    }

    /// Whether the caller may have what the kernel accepted: the effects,
    /// and the items it found already as asked.
    async fn allowed(
        &self,
        asked: &Asked<'_>,
        state: &dyn StateView,
        effects: &[AtomicOp],
        settled: &[RecordedSettled],
    ) -> Result<(), Answer> {
        let unchanged = unchanged_items(settled, effects);
        authorize::allowed(
            state,
            self.judged(),
            asked.caller,
            asked.batch,
            effects,
            &unchanged,
        )
        .await
    }

    /// What a batch is answered with before the kernel sees it: a request
    /// that does not read, an operation id already on the books or earlier
    /// in the group, media whose bytes are not stored as declared. `Ok` is
    /// the request's fingerprint, for the kernel's turn.
    async fn before_the_kernel(
        &self,
        operation: Option<&OperationId>,
        batch: &Batch,
        pending: &[LogRecord],
    ) -> Result<String, Box<Settled>> {
        let request = fingerprint(&batch.envelopes).map_err(|unreadable| {
            Box::new(Settled::Answered(Answer::Rejected {
                violations: vec![on_the_wire(unreadable, batch)],
            }))
        })?;
        if let Some(operation) = operation {
            if let Some(answered) = self.answered_before(operation, &request).await {
                return Err(Box::new(Settled::Answered(answered)));
            }
            if let Some(earlier) = pending
                .iter()
                .find(|record| record.operation_id.as_ref() == Some(operation))
            {
                return Err(Box::new(Settled::Decided(same_or_conflict(
                    operation, &request, earlier,
                ))));
            }
        }
        if let Some(violation) = self.verify_content(batch).await {
            return Err(Box::new(Settled::Answered(Answer::Rejected {
                violations: vec![violation],
            })));
        }
        Ok(request)
    }

    /// What a governing batch is refused with when what already stands
    /// does not keep the covenant it puts.
    async fn unkept(
        &self,
        state: &dyn StateView,
        batch: &Batch,
        effects: &[AtomicOp],
    ) -> Option<Settled> {
        if !self.governing {
            return None;
        }
        match model::conformance(state, &self.model.domain, effects).await {
            Ok(broken) if broken.is_empty() => None,
            Ok(broken) => Some(Settled::Decided(Answer::Rejected {
                violations: broken
                    .into_iter()
                    .map(|violation| on_the_wire(violation, batch))
                    .collect(),
            })),
            Err(error) => Some(Settled::Answered(Answer::NotServable {
                code: ErrorCode::Maintenance,
                message: format!("cannot check what stands against the covenant: {error:?}"),
            })),
        }
    }

    /// Where the batch is judged.
    fn judged(&self) -> authorize::Judged<'_> {
        authorize::Judged {
            domain: &self.model.domain,
            governing: self.governing,
        }
    }

    /// The schema version a batch is judged against: the system domain's
    /// types are fixed and never versioned.
    async fn schema_version(&self, state: &dyn StateView) -> Result<u64, StateError> {
        if self.model.domain == SYSTEM_DOMAIN {
            return Ok(Schema::system().version);
        }
        state::schema_version(state, &self.model.domain).await
    }

    /// The kernel's verdict on a batch, every need answered from committed
    /// state: the current state, and the log for older versions.
    async fn decide(
        &self,
        batch: &Batch,
        state: &dyn StateView,
        pending: &[LogRecord],
        caller: &Caller,
    ) -> Verdict {
        let committed = Committed {
            view: state,
            domain: &self.model.domain,
            log: self.log,
            keyring: self.keyring,
            tenant: self.tenant,
            pending,
            caller,
        };
        // Only the batch that activates a changeset may tighten a type; what
        // stands is checked against what it leaves before it commits.
        let mut session = if self.governing {
            start_governed(self.model, batch)
        } else {
            start(self.model, batch)
        };
        let mut reply = session.step(Supplied::Missing);
        loop {
            match reply {
                Step::Need(needs) => {
                    let supplied = match needs.first() {
                        Some(Need::ItemByPath { path, .. }) => committed.at_path(path).await,
                        Some(Need::ItemVersion { item_id, version }) => {
                            committed.at_version(item_id, version).await
                        }
                        Some(Need::Schema { .. }) => {
                            match state::schema(state, &self.model.domain).await {
                                Ok(schema) => Supplied::Schema(schema),
                                Err(error) => Supplied::Unreadable(format!("{error:?}")),
                            }
                        }
                        Some(Need::NodeByKey {
                            domain,
                            type_number,
                            key,
                        }) => committed.node(domain, *type_number, key).await,
                        Some(Need::EdgeByEnds {
                            type_number,
                            from,
                            to,
                            ..
                        }) => committed.edge(*type_number, from, to).await,
                        Some(Need::ItemById { item_id }) => committed.by_id(item_id).await,
                        Some(Need::EdgeCount { item_id }) => {
                            match structure::edge_count(state, item_id).await {
                                Ok(count) => Supplied::Count(count),
                                Err(error) => unreadable(&error),
                            }
                        }
                        Some(Need::Steps { item_id, after }) => {
                            committed.steps(item_id, after).await
                        }
                        Some(Need::Adjacent {
                            item_id,
                            way,
                            type_number,
                        }) => committed.adjacent(item_id, *way, *type_number).await,
                        Some(Need::Erased { item_id }) => {
                            match state::erased(state, item_id).await {
                                Ok(mark) => {
                                    Supplied::Erased(mark.map(|mark| engram_kernel::ErasedAt {
                                        at: mark.at.0,
                                        version: mark.version,
                                    }))
                                }
                                Err(error) => unreadable(&error),
                            }
                        }
                        Some(Need::EraseTarget { item_id }) => {
                            committed.erase_target(item_id).await
                        }
                        Some(Need::Now) => Supplied::Now(unix_now()),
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
    async fn answered_before(&self, operation: &OperationId, request: &str) -> Option<Answer> {
        match self.recorded(operation).await {
            Ok(Some(record)) => Some(same_or_conflict(operation, request, &record)),
            Ok(None) => None,
            Err(error) => Some(Answer::NotServable {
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
        let record = read_opened(self.log, self.tenant, position, 1, self.keyring)
            .await?
            .into_iter()
            .next()
            .map(|opened| opened.record)
            .filter(|record| record.operation_id.as_ref() == Some(operation))
            .ok_or_else(|| {
                LogError::Maintenance(format!(
                    "the record at {at} does not carry the operation id it is indexed under"
                ))
            })?;
        Ok(Some(record))
    }

    /// The run of sealed bytes each media value the batch writes names, by
    /// the digest the value carries: the bytes an earlier program kept in
    /// the clear have none.
    async fn blobs_of(
        &self,
        effects: &[AtomicOp],
    ) -> Result<HashMap<String, String>, ContentError> {
        let mut blobs = HashMap::new();
        let Some(content) = self.content else {
            return Ok(blobs);
        };
        for effect in effects {
            if let AtomicOp::PutNode(node) = effect
                && let NodeValue::Media { digest, .. } = &node.value
                && let Some(blob) = content.blob_of(self.tenant, digest).await?
            {
                blobs.insert(digest.to_string(), blob.as_str().to_owned());
            }
        }
        Ok(blobs)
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
    schema_version: u64,
    request: String,
    (batch, caller): (&Batch, &Caller),
    effects: Vec<RecordedEffect>,
    receipt: &RecordedReceipt,
) -> LogRecord {
    let identity = &caller.identity;
    let actor_kind = match identity.kind {
        Kind::Human => AttributionRecordActorKind::Human,
        Kind::Agent => AttributionRecordActorKind::Agent,
        Kind::Service => AttributionRecordActorKind::Service,
        Kind::Operator => AttributionRecordActorKind::Operator,
    };
    let on_behalf_of = identity
        .on_behalf_of
        .as_ref()
        .map(|party| party.name.clone());
    LogRecord {
        position: receipt.position.0,
        operation_id: receipt.operation_id.clone(),
        // kept only where a repeat of the operation id is compared with it
        fingerprint: receipt.operation_id.as_ref().map(|_| request),
        domain: model.domain.clone(),
        schema_version,
        batch: canonical_batch(&batch.envelopes),
        attribution: batch
            .envelopes
            .iter()
            .map(|envelope| AttributionRecord {
                initiated_by: envelope.attribution.initiated_by.clone(),
                intent: envelope.attribution.intent.clone(),
                occurred_at: envelope.attribution.occurred_at.clone(),
                parent_tx: envelope.attribution.parent_tx.clone(),
                actor_kind: Some(actor_kind),
                on_behalf_of: on_behalf_of.clone(),
            })
            .collect(),
        effects,
        receipt: receipt.clone(),
        reclaim: None,
    }
}

/// The items a batch settled on that none of its effects touches: those
/// it found already as it asked.
fn unchanged_items(settled: &[RecordedSettled], effects: &[AtomicOp]) -> Vec<ItemId> {
    let touched: std::collections::BTreeSet<&ItemId> = effects
        .iter()
        .filter_map(|effect| match effect {
            AtomicOp::PutNode(node) => Some(&node.item_id),
            AtomicOp::EditText { item_id, .. }
            | AtomicOp::DeleteNode { item_id, .. }
            | AtomicOp::PutStruct { item_id, .. }
            | AtomicOp::DeleteStruct { item_id, .. }
            | AtomicOp::Erase { item_id } => Some(item_id),
            AtomicOp::PutType { .. } => None,
        })
        .collect();
    settled
        .iter()
        .filter_map(|settled| match settled {
            RecordedSettled::Item { item_id, .. } if !touched.contains(item_id) => {
                Some(item_id.clone())
            }
            RecordedSettled::Item { .. } | RecordedSettled::Type { .. } => None,
        })
        .collect()
}

/// What each envelope of an accepted batch came to, items first.
fn came_to(
    settled: Vec<engram_kernel::Settled>,
    declared: Vec<TypeStanding>,
) -> Vec<RecordedSettled> {
    settled
        .into_iter()
        .map(|settled| RecordedSettled::Item {
            item_id: settled.item_id,
            version: settled.version,
        })
        .chain(declared.into_iter().map(|standing| RecordedSettled::Type {
            type_: recorded_type(&standing.decl),
            name: standing.decl.name,
            schema_version: standing.schema_version,
        }))
        .collect()
}

/// Which element of a graph write an envelope is: the list it came from and
/// its place in that list. Envelopes of other kinds are no element.
fn element_of(batch: &Batch, index: usize) -> Option<ElementRef> {
    let kind = batch.envelopes.get(index)?.kind.as_str();
    let list = match kind {
        "node_put" => ElementRefList::Nodes,
        "edge_put" => ElementRefList::Edges,
        _ => return None,
    };
    let place = batch.envelopes[..index]
        .iter()
        .filter(|earlier| earlier.kind == kind)
        .count();
    Some(ElementRef {
        list,
        index: offset::wire(place),
    })
}

/// A kernel violation in the shape a caller receives.
/// A violation the kernel found without a batch, such as one of a value
/// that stands, in the shape the tools give.
pub fn on_the_wire_alone(violation: engram_kernel::Violation) -> WireViolation {
    on_the_wire(
        violation,
        &Batch {
            envelopes: Vec::new(),
        },
    )
}

pub(crate) fn on_the_wire(violation: engram_kernel::Violation, batch: &Batch) -> WireViolation {
    let mut wire = WireViolation {
        code: violation.code,
        message: violation.message,
        path: violation.path,
        element: element_of(batch, violation.index),
        details: violation.details.into_iter().collect(),
        layer: None,
        rule: None,
        severity: None,
        aggregation_key: None,
    };
    if let Some(rule) = violation.rule {
        wire.layer = std::num::NonZeroU64::new(rule.layer.number());
        wire.rule = ViolationRule::try_from(rule.name).ok();
        wire.severity = Some(match rule.severity {
            Severity::Error => ViolationSeverity::Error,
            Severity::Warning => ViolationSeverity::Warning,
            Severity::Info => ViolationSeverity::Info,
        });
        wire.aggregation_key = ViolationAggregationKey::try_from(rule.aggregation_key).ok();
    }
    wire
}

fn io_violation(envelope: &engram_kernel::Envelope, error: &ContentError) -> WireViolation {
    violation_at(
        envelope.path(),
        ErrorCode::Maintenance,
        format!("the content store failed: {error:?}"),
    )
}

/// A violation about the item at one path, with nothing more to say.
fn violation_at(
    path: Option<&engram_contract::Path>,
    code: ErrorCode,
    message: String,
) -> WireViolation {
    WireViolation {
        code,
        message,
        path: path.cloned(),
        element: None,
        details: HashMap::new(),
        layer: None,
        rule: None,
        severity: None,
        aggregation_key: None,
    }
}

/// The answer to an operation id that `record` already carries: its receipt
/// when the request is the same one, a conflict when it is another.
fn same_or_conflict(operation: &OperationId, request: &str, record: &LogRecord) -> Answer {
    if record.fingerprint.as_deref() == Some(request) {
        return Answer::Replayed {
            receipt: record.receipt.clone(),
        };
    }
    let mut details = HashMap::new();
    details.insert("operation_id".to_owned(), operation.to_string());
    Answer::Conflict {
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
    /// The domain the batch is judged in: where its paths and edges are.
    domain: &'a str,
    log: &'a dyn LogStore,
    keyring: &'a Keyring,
    tenant: &'a TenantId,
    pending: &'a [LogRecord],
    caller: &'a Caller,
}

/// The current time in seconds since the Unix epoch.
fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

impl Committed<'_> {
    /// Every current edge of a type at an item one way. The state the batch
    /// is judged on already carries the group's pending records.
    async fn adjacent(
        &self,
        item_id: &ItemId,
        way: engram_kernel::Way,
        type_number: u64,
    ) -> Supplied {
        let way = match way {
            engram_kernel::Way::Out => crate::keys::Way::Out,
            engram_kernel::Way::In => crate::keys::Way::In,
        };
        match structure::edges_at(self.view, item_id, way, Some(type_number), usize::MAX).await {
            Ok(edges) => Supplied::Adjacent(
                edges
                    .into_iter()
                    .map(|adjacent| engram_kernel::Adjacent {
                        edge: adjacent.edge,
                        peer: adjacent.peer,
                    })
                    .collect(),
            ),
            Err(error) => unreadable(&error),
        }
    }

    /// What an erase finds at an identifier: a current or deleted item of
    /// this domain the caller may see, as the kernel sees it.
    async fn erase_target(&self, item_id: &ItemId) -> Supplied {
        let scope = match ReadScope::of(self.view, self.caller, self.domain).await {
            Ok(scope) => scope,
            Err(error) => return unreadable(&error),
        };
        if let Some(entry) = match state::item(self.view, item_id).await {
            Ok(entry) => entry,
            Err(error) => return unreadable(&error),
        } {
            if entry.domain != self.domain || !scope.sees_item(entry.kind, &entry.path) {
                return Supplied::EraseTarget(None);
            }
            return Supplied::EraseTarget(Some(EraseView {
                item_id: item_id.clone(),
                kind: match entry.kind {
                    ItemKind::Text => EraseKind::Text,
                    ItemKind::Media => EraseKind::Media,
                },
                path: Some(entry.path),
                version: entry.version,
                deleted: entry.deleted,
                key: None,
                from: None,
                to: None,
            }));
        }
        let entry = match structure::entry(self.view, item_id).await {
            Ok(Some(entry)) => entry,
            Ok(None) => return Supplied::EraseTarget(None),
            Err(error) => return unreadable(&error),
        };
        if entry.domain != self.domain {
            return Supplied::EraseTarget(None);
        }
        let schema = match state::schema(self.view, self.domain).await {
            Ok(schema) => schema,
            Err(error) => return unreadable(&error),
        };
        let declared = schema
            .types
            .iter()
            .find(|decl| decl.number == entry.type_number);
        let Some(decl) = declared else {
            return Supplied::EraseTarget(None);
        };
        if engram_kernel::reserved_name(&decl.name) || !scope.sees_type(&decl.name) {
            return Supplied::EraseTarget(None);
        }
        Supplied::EraseTarget(Some(EraseView {
            item_id: item_id.clone(),
            kind: match entry.kind {
                StructKind::Node => EraseKind::Node {
                    type_number: entry.type_number,
                },
                StructKind::Edge => EraseKind::Edge {
                    type_number: entry.type_number,
                },
            },
            path: None,
            version: entry.version,
            deleted: entry.deleted,
            key: entry.key,
            from: entry.from,
            to: entry.to,
        }))
    }

    /// The current item at a path.
    async fn at_path(&self, path: &Path) -> Supplied {
        let reference = match state::at_path(self.view, self.domain, path).await {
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
                path: Some(path.clone()),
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
        if let Some(answer) = self.structure_version(item_id, version).await {
            return answer;
        }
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
                    path: Some(row.path.clone()),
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
    /// The current node or edge of an identifier, as the kernel sees it.
    /// The error is why the current state could not say.
    async fn structure(&self, item_id: &ItemId) -> Result<Option<ItemView>, String> {
        match structure::entry(self.view, item_id).await {
            Ok(Some(entry)) if entry.deleted => Ok(None),
            Ok(Some(entry)) => structure::view_of(item_id, &entry)
                .map(Some)
                .ok_or_else(|| {
                    format!(
                        "item {} does not read back as a node or an edge",
                        String::from(item_id.clone())
                    )
                }),
            Ok(None) => Ok(None),
            Err(error) => Err(unread(&error)),
        }
    }

    /// The current node a type and a key name.
    async fn node(&self, domain: &str, type_number: u64, key: &str) -> Supplied {
        match structure::node_in(self.view, domain, type_number, key).await {
            Ok(Some(item_id)) => match self.structure(&item_id).await {
                Ok(view) => Supplied::Item(view),
                Err(reason) => Supplied::Unreadable(reason),
            },
            Ok(None) => Supplied::Item(None),
            Err(error) => unreadable(&error),
        }
    }

    /// The current edge of a type between two items.
    async fn edge(&self, type_number: u64, from: &ItemId, to: &ItemId) -> Supplied {
        match structure::edge_at(self.view, self.domain, type_number, from, to).await {
            Ok(Some(item_id)) => match self.structure(&item_id).await {
                Ok(view) => Supplied::Item(view),
                Err(reason) => Supplied::Unreadable(reason),
            },
            Ok(None) => Supplied::Item(None),
            Err(error) => unreadable(&error),
        }
    }

    /// The current item of an identifier, whatever it is: a node or an
    /// edge, or a text or a media item.
    async fn by_id(&self, item_id: &ItemId) -> Supplied {
        match self.structure(item_id).await {
            Ok(Some(view)) => return Supplied::Item(Some(view)),
            Ok(None) => {}
            Err(reason) => return Supplied::Unreadable(reason),
        }
        let entry = match state::item(self.view, item_id).await {
            Ok(Some(entry)) if !entry.deleted => entry,
            Ok(_) => return Supplied::Item(None),
            Err(error) => return unreadable(&error),
        };
        let value = current_value(self.view, item_id, &entry).await;
        match value.ok().as_ref().and_then(kernel_value) {
            Some(value) => Supplied::Item(Some(ItemView {
                item_id: item_id.clone(),
                path: Some(entry.path),
                version: entry.version,
                value,
            })),
            None => Supplied::Missing,
        }
    }

    /// The committed value of a node or an edge at one version: the current
    /// entry when that is the version asked for, else the record at the
    /// position its row names. `None` when the identifier is not a node's
    /// or an edge's.
    async fn structure_version(&self, item_id: &ItemId, version: &Version) -> Option<Supplied> {
        let entry = match structure::entry(self.view, item_id).await {
            Ok(Some(entry)) => entry,
            Ok(None) => return None,
            Err(error) => return Some(unreadable(&error)),
        };
        let row = match structure::row(self.view, item_id, version).await {
            Ok(Some(row)) if row.change != Change::Deleted => row,
            Ok(_) => return Some(Supplied::Item(None)),
            Err(error) => return Some(unreadable(&error)),
        };
        let held = if entry.version.get() == version.get() {
            Some(entry)
        } else {
            let at = row.position.0;
            match self.pending.iter().find(|record| record.position == at) {
                Some(record) => structure::entry_in(record, item_id, version),
                None => {
                    match past_structure(self.log, self.keyring, self.tenant, item_id, &row).await {
                        Ok(entry) => Some(entry),
                        Err(error) => return Some(Supplied::Unreadable(error.message)),
                    }
                }
            }
        };
        Some(match held.as_ref().and_then(structure::kernel_value) {
            Some(value) => Supplied::Item(Some(ItemView {
                item_id: item_id.clone(),
                path: None,
                version: version.clone(),
                value,
            })),
            None => Supplied::Unreadable(format!(
                "version {} of item {} does not read back as a node or an edge",
                version.get(),
                String::from(item_id.clone())
            )),
        })
    }

    /// The value of a version that is no longer the current one: in the
    /// record at the position its row names. A record of this group is not
    /// in the log yet and is read where it waits.
    async fn past_value(
        &self,
        item_id: &ItemId,
        row: &VersionRow,
    ) -> Result<RecordedValue, ReadError> {
        past_value_among(
            self.pending,
            self.log,
            self.keyring,
            self.tenant,
            item_id,
            row,
        )
        .await
    }

    /// What each committed version of a text after `after` changed. An
    /// item with no version after it has no changes; a version further
    /// back than edits are placed from, or one whose row does not say what
    /// it changed, has no answer.
    async fn steps(&self, item_id: &ItemId, after: &Version) -> Supplied {
        let latest = match state::item(self.view, item_id).await {
            Ok(Some(entry)) => entry.version.get(),
            Ok(None) => return Supplied::Steps(Some(Vec::new())),
            Err(error) => return unreadable(&error),
        };
        if latest <= after.get() {
            return Supplied::Steps(Some(Vec::new()));
        }
        if latest - after.get() > EDIT_WINDOW {
            return Supplied::Steps(None);
        }
        match state::changes_since(self.view, item_id, after.get(), latest).await {
            Ok(changes) => Supplied::Steps(changes.map(|changes| {
                changes
                    .into_iter()
                    .map(|(version, changed)| engram_kernel::edit::Step {
                        version,
                        hunks: changed
                            .into_iter()
                            .map(|[start, old, new]| engram_kernel::edit::Hunk { start, old, new })
                            .collect(),
                    })
                    .collect()
            })),
            Err(error) => unreadable(&error),
        }
    }
}

fn unread(error: &StateError) -> String {
    format!("the current state cannot be read: {error:?}")
}

fn unreadable(error: &StateError) -> Supplied {
    Supplied::Unreadable(unread(error))
}

/// A recorded value as the kernel sees it. A value that does not read back,
/// a digest or an interval that does not parse, is not guessed at.
fn kernel_value(value: &RecordedValue) -> Option<ItemValue> {
    Some(match value {
        RecordedValue::Text {
            body, derivations, ..
        } => ItemValue::Text {
            body: body.clone(),
            derivations: derivations
                .iter()
                .map(RecordedDerivation::to_kernel)
                .collect::<Option<Vec<_>>>()?,
        },
        // A value read back from the log or the state is always whole.
        RecordedValue::TextPatch { .. } => return None,
        RecordedValue::Media {
            media_type,
            size,
            digest,
            title,
            ..
        } => ItemValue::Media {
            media_type: media_type.clone(),
            size: *size,
            digest: engram_contract::Digest::try_from(digest.clone()).ok()?,
            title: title.clone(),
        },
    })
}

/// The effects of an accepted batch as the record at position `at` keeps
/// them, in order; or why they cannot be recorded.
async fn recorded_effects(
    state: &dyn StateView,
    at: u64,
    effects: &[AtomicOp],
    blobs: &HashMap<String, String>,
) -> Result<Vec<RecordedEffect>, Answer> {
    let mut texts = Texts {
        view: state,
        at,
        standing: HashMap::new(),
        blobs,
    };
    let mut recorded = Vec::with_capacity(effects.len());
    for effect in effects {
        match texts.recorded(effect).await {
            Ok(Some(effect)) => recorded.push(effect),
            Ok(None) => {
                return Err(Answer::NotServable {
                    code: ErrorCode::Internal,
                    message: "an accepted batch carries an effect that cannot be recorded"
                        .to_owned(),
                });
            }
            Err(error) => {
                return Err(Answer::NotServable {
                    code: ErrorCode::Maintenance,
                    message: unread(&error),
                });
            }
        }
    }
    Ok(recorded)
}

/// A text as the batch being recorded leaves it, or as it stood before.
struct Standing {
    body: String,
    /// The position of the record that holds this version.
    at: u64,
    /// What the item has gathered since its keyframe.
    gathered: Gathered,
}

/// The texts a batch writes, as its record keeps them: each version whole
/// or as a patch on the version before, by the keyframe rule. A later
/// envelope of the batch builds on what an earlier one left.
struct Texts<'a> {
    view: &'a dyn StateView,
    /// The position the batch's record takes.
    at: u64,
    standing: HashMap<ItemId, Standing>,
    /// The run each media digest the batch writes is held in.
    blobs: &'a HashMap<String, String>,
}

impl Texts<'_> {
    /// The text an item holds before the version being recorded: what this
    /// batch left, or the committed one.
    async fn before(&mut self, item_id: &ItemId) -> Result<Option<Standing>, StateError> {
        if let Some(standing) = self.standing.remove(item_id) {
            return Ok(Some(standing));
        }
        let Some(entry) = state::item(self.view, item_id).await? else {
            return Ok(None);
        };
        if entry.deleted || entry.kind != ItemKind::Text {
            return Ok(None);
        }
        let Some(row) = state::version_row(self.view, item_id, &entry.version).await? else {
            return Ok(None);
        };
        Ok(state::body(self.view, item_id).await?.map(|body| Standing {
            body,
            at: row.position.0,
            gathered: entry.gathered(),
        }))
    }

    /// One version of a text as the record keeps it. `edits` are the parts
    /// an edit replaced; a write that gave the whole body has none, and its
    /// one changed part is what is left of both bodies after their common
    /// ends are cut off.
    async fn text(
        &mut self,
        item_id: &ItemId,
        body: &str,
        derivations: &[engram_kernel::Derivation],
        edits: Option<&[engram_kernel::edit::Edit]>,
    ) -> Result<RecordedValue, StateError> {
        let derivations: Vec<RecordedDerivation> =
            derivations.iter().map(RecordedDerivation::from).collect();
        let size = offset::wire(body.len());
        let before = self.before(item_id).await?;
        let (value, gathered) = match before.and_then(|before| {
            let base = std::num::NonZeroU64::new(before.at)?;
            Some((before, base))
        }) {
            None => (
                RecordedValue::Text {
                    body: body.to_owned(),
                    derivations,
                    changed: Vec::new(),
                    continued: None,
                },
                Gathered::default(),
            ),
            Some((before, base)) => {
                let edits: Vec<RecordedEdit> = match edits {
                    Some(edits) => edits.iter().map(RecordedEdit::from).collect(),
                    None => engram_kernel::edit::trim(&before.body, body)
                        .iter()
                        .map(RecordedEdit::from)
                        .collect(),
                };
                let adding = added_by(&edits);
                if before.gathered.keyframe_due(adding, size) {
                    (
                        RecordedValue::Text {
                            body: body.to_owned(),
                            derivations,
                            changed: hunks_of(&edits),
                            continued: None,
                        },
                        Gathered::default(),
                    )
                } else {
                    (
                        RecordedValue::TextPatch {
                            base,
                            edits,
                            derivations,
                        },
                        before.gathered.and(adding),
                    )
                }
            }
        };
        self.standing.insert(
            item_id.clone(),
            Standing {
                body: body.to_owned(),
                at: self.at,
                gathered,
            },
        );
        Ok(value)
    }

    /// An erase as the record keeps it: the item, the version it had and
    /// what kind it was, with no content.
    async fn erased(&self, item_id: &ItemId) -> Result<Option<RecordedEffect>, StateError> {
        if let Some(entry) = state::item(self.view, item_id).await? {
            return Ok(Some(RecordedEffect::Erase {
                item_id: item_id.clone(),
                version: entry.version,
                kind: match entry.kind {
                    ItemKind::Text => RecordedEffectKind::Text,
                    ItemKind::Media => RecordedEffectKind::Media,
                },
            }));
        }
        let Some(entry) = structure::entry(self.view, item_id).await? else {
            return Ok(None);
        };
        Ok(Some(RecordedEffect::Erase {
            item_id: item_id.clone(),
            version: entry.version,
            kind: match entry.kind {
                StructKind::Node => RecordedEffectKind::Node,
                StructKind::Edge => RecordedEffectKind::Edge,
            },
        }))
    }

    /// An effect as the record keeps it. `None` for an effect no record
    /// can keep: a node or an edge put at a path is not something this
    /// program writes.
    async fn recorded(&mut self, effect: &AtomicOp) -> Result<Option<RecordedEffect>, StateError> {
        Ok(match effect {
            AtomicOp::PutNode(node) => match &node.value {
                NodeValue::Text { body, derivations } => Some(RecordedEffect::PutNode {
                    item_id: node.item_id.clone(),
                    path: node.path.clone(),
                    version: node.version.clone(),
                    value: self.text(&node.item_id, body, derivations, None).await?,
                    reclaimed: None,
                }),
                _ => recorded_effect(effect, self.blobs),
            },
            AtomicOp::EditText {
                item_id,
                path,
                version,
                placed,
                body,
                derivations,
                ..
            } => Some(RecordedEffect::PutNode {
                item_id: item_id.clone(),
                path: path.clone(),
                version: version.clone(),
                value: self
                    .text(item_id, body, derivations, Some(placed.as_slice()))
                    .await?,
                reclaimed: None,
            }),
            AtomicOp::DeleteNode { item_id, .. } => {
                self.standing.remove(item_id);
                recorded_effect(effect, self.blobs)
            }
            AtomicOp::Erase { item_id } => self.erased(item_id).await?,
            _ => recorded_effect(effect, self.blobs),
        })
    }
}

/// An effect that is no text version, as a record keeps it. A put at a path
/// carries a media value here; a node or an edge there is not a record this
/// program writes.
fn recorded_effect(effect: &AtomicOp, blobs: &HashMap<String, String>) -> Option<RecordedEffect> {
    Some(match effect {
        AtomicOp::PutType {
            decl,
            schema_version,
            next_type,
            next_field,
        } => RecordedEffect::PutType {
            type_: recorded_type(decl),
            schema_version: *schema_version,
            next_type: *next_type,
            next_field: *next_field,
        },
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
                    blob: blobs.get(digest.as_str()).cloned(),
                },
                // A text version is recorded by `Texts`, which knows the
                // version before it.
                NodeValue::Text { .. } | NodeValue::Node { .. } | NodeValue::Edge { .. } => {
                    return None;
                }
            },
            reclaimed: None,
        },
        AtomicOp::PutStruct {
            item_id,
            version,
            schema_version,
            value,
        } => match value {
            ItemValue::Node {
                type_number,
                key,
                fields,
                derivations,
            } => RecordedEffect::PutKeyedNode {
                item_id: item_id.clone(),
                type_: *type_number,
                key: key.clone(),
                version: version.clone(),
                schema_version: *schema_version,
                fields: structure::recorded_fields(fields),
                derivations: derivations.iter().map(RecordedDerivation::from).collect(),
                reclaimed: None,
            },
            ItemValue::Edge {
                type_number,
                from,
                to,
                fields,
                derivations,
            } => RecordedEffect::PutEdge {
                item_id: item_id.clone(),
                type_: *type_number,
                from: from.clone(),
                to: to.clone(),
                version: version.clone(),
                schema_version: *schema_version,
                fields: structure::recorded_fields(fields),
                derivations: derivations.iter().map(RecordedDerivation::from).collect(),
                reclaimed: None,
            },
            ItemValue::Text { .. } | ItemValue::Media { .. } => return None,
        },
        AtomicOp::DeleteStruct { item_id, version } => RecordedEffect::DeleteStructure {
            item_id: item_id.clone(),
            version: version.clone(),
        },
        AtomicOp::Erase { .. } | AtomicOp::EditText { .. } => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::unix_now;

    #[test]
    fn the_wall_clock_is_the_seconds_since_the_epoch() {
        let now = unix_now();
        assert!(now > 1_600_000_000, "{now}");
    }
}
