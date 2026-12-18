//! The log record: what one accepted batch leaves behind.
//!
//! A record carries the batch as it was asked, its fingerprint, the effects
//! and the receipt, and names the domain and schema version the batch was
//! judged in. Attribution is recorded but never fingerprinted: replay is
//! judged on what was asked, not on who asked.
//!
//! The record's shape is declared in `contracts/engram/v1/record.schema.json`
//! and the types here are rendered from it; this module adds what a shape
//! cannot say: how a record is built from a decision, how a request is
//! fingerprinted, and how a record of an older format becomes a current one.

use engram_contract::ErrorCode;
use engram_kernel::{
    Attribution, ByteSpan, Citation, Derivation, Envelope, FieldDecl, FieldType, RangeUnit, Ref,
    SourceRange, Target, TypeDecl, TypeKind, canonical_request,
};
use sha2::{Digest as _, Sha256};

use crate::keys::DEFAULT_DOMAIN;
use crate::ports::Fingerprint;

#[expect(
    clippy::allow_attributes,
    reason = "an expectation would break each time the generator's output changed"
)]
#[allow(
    unreachable_pub,
    clippy::all,
    clippy::pedantic,
    reason = "typify renders this module from the record schema; the lint table governs hand-written code"
)]
mod types {
    include!("record_types.rs");
}

pub use types::{
    AttributionRecord, AttributionRecordActorKind, CanonicalEnvelope, LogRecord, RecordV1,
    RecordedCitation, RecordedDerivation, RecordedEdit, RecordedEffect, RecordedEffectKind,
    RecordedField, RecordedFieldType, RecordedFieldValue, RecordedGathered, RecordedHunk,
    RecordedRange, RecordedReceipt, RecordedReclaim, RecordedRef, RecordedSettled, RecordedSpan,
    RecordedTarget, RecordedType, RecordedTypeKind, RecordedUnit, RecordedValue, SealedLogRecord,
};

impl From<ByteSpan> for RecordedSpan {
    fn from(span: ByteSpan) -> Self {
        Self {
            start: span.start(),
            end: span.end(),
        }
    }
}

impl From<SourceRange> for RecordedRange {
    fn from(range: SourceRange) -> Self {
        Self {
            unit: match range.unit() {
                RangeUnit::Bytes => RecordedUnit::Bytes,
                RangeUnit::Ms => RecordedUnit::Ms,
                RangeUnit::Pages => RecordedUnit::Pages,
            },
            start: range.start(),
            end: range.end(),
        }
    }
}

impl From<&Citation> for RecordedCitation {
    fn from(citation: &Citation) -> Self {
        Self {
            item_id: citation.item_id.clone(),
            version: citation.version.clone(),
            range: citation.range.map(RecordedRange::from),
            at: citation.at.map(RecordedSpan::from),
        }
    }
}

impl From<&Derivation> for RecordedDerivation {
    fn from(derivation: &Derivation) -> Self {
        Self {
            kind: derivation.kind.clone(),
            processor: derivation.processor.clone(),
            span: derivation.span.map(RecordedSpan::from),
            citations: derivation
                .citations
                .iter()
                .map(RecordedCitation::from)
                .collect(),
        }
    }
}

impl RecordedSpan {
    /// `None` for a reversed interval, which no accepted write records.
    fn to_kernel(self) -> Option<ByteSpan> {
        ByteSpan::new(self.start, self.end)
    }
}

impl RecordedRange {
    fn to_kernel(self) -> Option<SourceRange> {
        let unit = match self.unit {
            RecordedUnit::Bytes => RangeUnit::Bytes,
            RecordedUnit::Ms => RangeUnit::Ms,
            RecordedUnit::Pages => RangeUnit::Pages,
        };
        SourceRange::new(unit, self.start, self.end)
    }
}

impl RecordedDerivation {
    /// The record as the kernel sees it; `None` when an interval in it is
    /// reversed, which only a damaged record can hold.
    pub fn to_kernel(&self) -> Option<Derivation> {
        let citations = self
            .citations
            .iter()
            .map(|citation| {
                Some(Citation {
                    item_id: citation.item_id.clone(),
                    version: citation.version.clone(),
                    range: match citation.range {
                        Some(range) => Some(range.to_kernel()?),
                        None => None,
                    },
                    at: match citation.at {
                        Some(at) => Some(at.to_kernel()?),
                        None => None,
                    },
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Derivation {
            kind: self.kind.clone(),
            processor: self.processor.clone(),
            span: match self.span {
                Some(span) => Some(span.to_kernel()?),
                None => None,
            },
            citations,
        })
    }
}

/// A format 1 record as a current one. Format 1 named no domain and no
/// schema version: it was written in the one domain there was, before any
/// type could be declared. Its envelopes addressed an item by path, and
/// their payloads are the data a current envelope of the same kind carries.
pub fn upcast(old: RecordV1) -> LogRecord {
    LogRecord {
        position: old.position,
        operation_id: old.operation_id,
        fingerprint: Some(old.fingerprint),
        domain: DEFAULT_DOMAIN.to_owned(),
        schema_version: 0,
        batch: old
            .batch
            .into_iter()
            .map(|envelope| CanonicalEnvelope {
                kind: envelope.kind,
                target: RecordedTarget::Path {
                    item_id: envelope.item_id,
                    path: envelope.path,
                },
                payload: envelope.payload,
                based_on: envelope.based_on,
            })
            .collect(),
        attribution: old.attribution,
        effects: old.effects,
        receipt: RecordedReceipt {
            position: old.receipt.position,
            operation_id: old.receipt.operation_id,
            settled: vec![RecordedSettled::Item {
                item_id: old.receipt.item_id,
                version: old.receipt.version,
            }],
            warnings: old.receipt.warnings,
        },
        reclaim: None,
    }
}

impl RecordedReceipt {
    /// The receipt of a batch that settled on one item.
    pub fn item(
        position: engram_contract::Position,
        operation_id: Option<engram_contract::OperationId>,
        item_id: engram_contract::ItemId,
        version: engram_contract::Version,
    ) -> Self {
        Self {
            position,
            operation_id,
            settled: vec![RecordedSettled::Item { item_id, version }],
            warnings: Vec::new(),
        }
    }
}

/// A declared type as a record and current state keep it.
pub fn recorded_type(decl: &TypeDecl) -> RecordedType {
    RecordedType {
        number: decl.number,
        kind: match decl.kind {
            TypeKind::Node => RecordedTypeKind::Node,
            TypeKind::Edge => RecordedTypeKind::Edge,
        },
        name: decl.name.clone(),
        fields: decl
            .fields
            .iter()
            .map(|field| RecordedField {
                number: field.number,
                name: field.name.clone(),
                value: match field.value {
                    FieldType::Text => RecordedFieldType::Text,
                    FieldType::Integer => RecordedFieldType::Integer,
                    FieldType::Number => RecordedFieldType::Number,
                    FieldType::Boolean => RecordedFieldType::Boolean,
                    FieldType::Time => RecordedFieldType::Time,
                },
                required: field.required,
            })
            .collect(),
        from: decl.from.clone(),
        to: decl.to.clone(),
    }
}

/// A kept type as the kernel judges against it.
pub fn kernel_type(kept: &RecordedType) -> TypeDecl {
    TypeDecl {
        number: kept.number,
        kind: match kept.kind {
            RecordedTypeKind::Node => TypeKind::Node,
            RecordedTypeKind::Edge => TypeKind::Edge,
        },
        name: kept.name.clone(),
        fields: kept
            .fields
            .iter()
            .map(|field| FieldDecl {
                number: field.number,
                name: field.name.clone(),
                value: match field.value {
                    RecordedFieldType::Text => FieldType::Text,
                    RecordedFieldType::Integer => FieldType::Integer,
                    RecordedFieldType::Number => FieldType::Number,
                    RecordedFieldType::Boolean => FieldType::Boolean,
                    RecordedFieldType::Time => FieldType::Time,
                },
                required: field.required,
            })
            .collect(),
        from: kept.from.clone(),
        to: kept.to.clone(),
    }
}

fn recorded_ref(end: &Ref) -> RecordedRef {
    match end {
        Ref::Item(id) => RecordedRef::ItemRef(types::RecordedItemRef { id: id.clone() }),
        Ref::Key { node_type, key } => RecordedRef::KeyRef(types::RecordedKeyRef {
            type_: node_type.clone(),
            key: key.clone(),
        }),
    }
}

/// The batch as a record keeps it: each envelope without its attribution.
pub fn canonical_batch(envelopes: &[Envelope]) -> Vec<CanonicalEnvelope> {
    envelopes
        .iter()
        .map(|envelope| CanonicalEnvelope {
            kind: envelope.kind.clone(),
            target: match &envelope.target {
                Target::Path { path, item_id } => RecordedTarget::Path {
                    item_id: item_id.clone(),
                    path: path.clone(),
                },
                Target::Type { name } => RecordedTarget::Type { name: name.clone() },
                Target::Key {
                    node_type,
                    key,
                    item_id,
                } => RecordedTarget::Key {
                    type_: node_type.clone(),
                    key: key.clone(),
                    item_id: item_id.clone(),
                },
                Target::Ends {
                    edge_type,
                    from,
                    to,
                    item_id,
                } => RecordedTarget::Ends {
                    type_: edge_type.clone(),
                    from: recorded_ref(from),
                    to: recorded_ref(to),
                    item_id: item_id.clone(),
                },
                Target::Item { item_id } => RecordedTarget::Item {
                    item_id: item_id.clone(),
                },
            },
            payload: envelope.payload.clone(),
            based_on: envelope.based_on.clone(),
        })
        .collect()
}

/// The idempotency key of a batch: SHA-256 over what each envelope asks, in
/// the kernel's canonical spelling.
///
/// It covers what the caller asked for and nothing the server minted: an
/// item id is a server-side identity, so including it would make every
/// retry a different request and replay could never fire. A batch with an
/// envelope that does not read has no fingerprint; the refusal says why.
pub fn fingerprint(envelopes: &[Envelope]) -> Result<Fingerprint, engram_kernel::Violation> {
    let requests = envelopes
        .iter()
        .map(canonical_request)
        .collect::<Result<Vec<String>, _>>()?;
    Ok(sha256_hex(format!("[{}]", requests.join(",")).as_bytes()))
}

/// The fingerprint of a batch as a record keeps it: the one [`fingerprint`]
/// took of the envelopes it was asked with. A record of format 5 asked
/// under no operation id keeps none, and this gives it again.
///
/// # Errors
/// An envelope the kernel does not read as its kind, as [`fingerprint`].
pub fn recorded_fingerprint(
    batch: &[CanonicalEnvelope],
) -> Result<Fingerprint, engram_kernel::Violation> {
    let asked: Vec<Envelope> = batch.iter().map(asked).collect();
    fingerprint(&asked)
}

/// The envelope a recorded one was asked as. Attribution never enters a
/// fingerprint, so it is left empty.
fn asked(recorded: &CanonicalEnvelope) -> Envelope {
    let end = |end: &RecordedRef| match end {
        RecordedRef::ItemRef(item) => Ref::Item(item.id.clone()),
        RecordedRef::KeyRef(key) => Ref::Key {
            node_type: key.type_.clone(),
            key: key.key.clone(),
        },
    };
    Envelope {
        kind: recorded.kind.clone(),
        target: match &recorded.target {
            RecordedTarget::Path { item_id, path } => Target::Path {
                path: path.clone(),
                item_id: item_id.clone(),
            },
            RecordedTarget::Type { name } => Target::Type { name: name.clone() },
            RecordedTarget::Key {
                item_id,
                key,
                type_,
            } => Target::Key {
                node_type: type_.clone(),
                key: key.clone(),
                item_id: item_id.clone(),
            },
            RecordedTarget::Ends {
                from,
                item_id,
                to,
                type_,
            } => Target::Ends {
                edge_type: type_.clone(),
                from: end(from),
                to: end(to),
                item_id: item_id.clone(),
            },
            RecordedTarget::Item { item_id } => Target::Item {
                item_id: item_id.clone(),
            },
        },
        payload: recorded.payload.clone(),
        based_on: recorded.based_on.clone(),
        attribution: Attribution {
            initiated_by: String::new(),
            intent: String::new(),
            occurred_at: String::new(),
            parent_tx: None,
        },
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// SHA-256 of bytes handed over a piece at a time, for bytes too many to
/// hold at once. The pieces hash as their concatenation.
#[derive(Debug, Default)]
pub struct Sha256Hex(Sha256);

impl Sha256Hex {
    pub fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    pub fn finish(self) -> String {
        format!("{:x}", self.0.finalize())
    }
}

/// A named failure mapped to the wire code the caller will see.
pub fn maintenance(message: impl Into<String>) -> (ErrorCode, String) {
    (ErrorCode::Maintenance, message.into())
}
