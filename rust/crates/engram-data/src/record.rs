//! The log record: what one accepted batch leaves behind.
//!
//! A record carries the semantic batch, its fingerprint, the effects, the
//! receipt and a checksum over itself. Attribution is recorded but never
//! fingerprinted: replay is judged on what was asked, not on who asked.

use engram_contract::{ErrorCode, ItemId, Path, Receipt, Version};
use engram_kernel::{
    ByteSpan, Citation, CitationClaim, Derivation, DerivationClaim, Envelope, MutationKind,
    Payload, RangeUnit, SourceRange,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::ports::Fingerprint;

/// The semantic fields of one envelope, without attribution.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CanonicalEnvelope {
    pub kind: String,
    pub item_id: ItemId,
    pub path: Path,
    pub payload: CanonicalPayload,
    pub based_on: Option<Version>,
}

/// The text forms carry a claim only when the request made one; absent, the
/// field is not written, so a request without provenance keeps the bytes and
/// the fingerprint it had before claims existed.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "form", rename_all = "snake_case")]
pub enum CanonicalPayload {
    Text {
        body: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        derivation: Option<CanonicalClaim>,
    },
    TextAppend {
        addition: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        derivation: Option<CanonicalClaim>,
    },
    Media {
        media_type: String,
        size: u64,
        digest: String,
        title: Option<String>,
    },
    Move {
        to: Path,
    },
    Delete,
}

/// A derivation claim as the request made it. Each `at` is relative to the
/// text of that request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanonicalClaim {
    pub kind: String,
    pub processor: String,
    pub sources: Vec<CanonicalCitation>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanonicalCitation {
    pub item_id: ItemId,
    pub version: Version,
    pub range: Option<RecordedRange>,
    pub at: Option<RecordedSpan>,
}

/// Provenance as the log keeps it on a text value. Each `at` is relative to
/// the whole body.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedDerivation {
    pub kind: String,
    pub processor: String,
    pub span: Option<RecordedSpan>,
    pub citations: Vec<RecordedCitation>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedCitation {
    pub item_id: ItemId,
    pub version: Version,
    pub range: Option<RecordedRange>,
    pub at: Option<RecordedSpan>,
}

/// A closed byte interval.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedSpan {
    pub start: u64,
    pub end: u64,
}

/// A closed interval of a source in a unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedRange {
    pub unit: RecordedUnit,
    pub start: u64,
    pub end: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordedUnit {
    Bytes,
    Ms,
    Pages,
}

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

impl From<&CitationClaim> for CanonicalCitation {
    fn from(claim: &CitationClaim) -> Self {
        Self {
            item_id: claim.item_id.clone(),
            version: claim.version.clone(),
            range: claim.range.map(RecordedRange::from),
            at: claim.at.map(RecordedSpan::from),
        }
    }
}

impl From<&DerivationClaim> for CanonicalClaim {
    fn from(claim: &DerivationClaim) -> Self {
        Self {
            kind: claim.kind.clone(),
            processor: claim.processor.clone(),
            sources: claim.sources.iter().map(CanonicalCitation::from).collect(),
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

/// Attribution as recorded. It never enters a fingerprint.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AttributionRecord {
    pub initiated_by: String,
    pub intent: String,
    pub occurred_at: String,
    pub parent_tx: Option<String>,
}

/// One effect of an accepted batch, in the log's own vocabulary.
///
/// A put writes a whole node: a move is a put that gives an item another
/// path. A delete leaves the item's tombstone version and names the path it
/// had, so the fold can free that path without looking anything up.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum RecordedEffect {
    PutNode {
        item_id: ItemId,
        path: Path,
        version: Version,
        value: RecordedValue,
    },
    DeleteNode {
        item_id: ItemId,
        path: Path,
        version: Version,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RecordedValue {
    /// A text that is not derived writes no `derivations` field, so its bytes
    /// are what they were before provenance existed.
    Text {
        body: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        derivations: Vec<RecordedDerivation>,
    },
    Media {
        media_type: String,
        size: u64,
        digest: String,
        title: Option<String>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LogRecord {
    pub position: u64,
    pub operation_id: Option<engram_contract::OperationId>,
    pub fingerprint: Fingerprint,
    pub batch: Vec<CanonicalEnvelope>,
    pub attribution: Vec<AttributionRecord>,
    pub effects: Vec<RecordedEffect>,
    pub receipt: Receipt,
    pub checksum: String,
}

impl LogRecord {
    /// Recompute the checksum over everything but the checksum itself.
    pub fn computed_checksum(&self) -> String {
        let mut copy = self.clone();
        copy.checksum = String::new();
        let bytes = serde_json::to_vec(&copy).expect("a log record is serializable");
        sha256_hex(&bytes)
    }

    /// A record is valid when its checksum matches its own bytes.
    pub fn checksum_matches(&self) -> bool {
        self.computed_checksum() == self.checksum
    }
}

/// SHA-256 over the canonical batch. Two requests with the same semantic
/// content share a fingerprint regardless of attribution.
pub fn canonical_batch(envelopes: &[Envelope]) -> Vec<CanonicalEnvelope> {
    envelopes
        .iter()
        .map(|envelope| CanonicalEnvelope {
            kind: kind_name(envelope.kind).to_owned(),
            item_id: envelope.item_id.clone(),
            path: envelope.path.clone(),
            payload: match &envelope.payload {
                Payload::Text { body, derivation } => CanonicalPayload::Text {
                    body: body.clone(),
                    derivation: derivation.as_ref().map(CanonicalClaim::from),
                },
                Payload::TextAppend {
                    addition,
                    derivation,
                } => CanonicalPayload::TextAppend {
                    addition: addition.clone(),
                    derivation: derivation.as_ref().map(CanonicalClaim::from),
                },
                Payload::Media {
                    media_type,
                    size,
                    digest,
                    title,
                } => CanonicalPayload::Media {
                    media_type: media_type.clone(),
                    size: *size,
                    digest: digest.to_string(),
                    title: title.clone(),
                },
                Payload::Move { to } => CanonicalPayload::Move { to: to.clone() },
                Payload::Delete => CanonicalPayload::Delete,
            },
            based_on: envelope.based_on.clone(),
        })
        .collect()
}

/// The idempotency key of a batch.
///
/// It covers what the caller asked for and nothing the server minted:
/// `item_id` is a server-side identity, so including it would make every
/// retry a different request and replay could never fire.
pub fn fingerprint(envelopes: &[Envelope]) -> Fingerprint {
    #[derive(Serialize)]
    struct RequestEnvelope<'a> {
        kind: &'a str,
        path: &'a Path,
        payload: &'a CanonicalPayload,
        based_on: &'a Option<Version>,
    }
    let canonical = canonical_batch(envelopes);
    let requests: Vec<RequestEnvelope<'_>> = canonical
        .iter()
        .map(|envelope| RequestEnvelope {
            kind: &envelope.kind,
            path: &envelope.path,
            payload: &envelope.payload,
            based_on: &envelope.based_on,
        })
        .collect();
    let bytes = serde_json::to_vec(&requests).expect("a canonical batch is serializable");
    sha256_hex(&bytes)
}

fn kind_name(kind: MutationKind) -> &'static str {
    match kind {
        MutationKind::TextPut => "text_put",
        MutationKind::TextAppend => "text_append",
        MutationKind::MediaPut => "media_put",
        MutationKind::ItemMove => "item_move",
        MutationKind::ItemDelete => "item_delete",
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
