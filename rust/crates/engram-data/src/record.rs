//! The log record: what one accepted batch leaves behind.
//!
//! A record carries the semantic batch, its fingerprint, the effects, the
//! receipt and a checksum over itself. Attribution is recorded but never
//! fingerprinted: replay is judged on what was asked, not on who asked.

use engram_contract::{ErrorCode, ItemId, Path, Receipt, Version};
use engram_kernel::{Envelope, MutationKind, Payload};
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

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "form", rename_all = "snake_case")]
pub enum CanonicalPayload {
    Text {
        body: String,
    },
    TextAppend {
        addition: String,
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
    Text {
        body: String,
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
                Payload::Text {
                    body,
                    derivation: _,
                } => CanonicalPayload::Text { body: body.clone() },
                Payload::TextAppend {
                    addition,
                    derivation: _,
                } => CanonicalPayload::TextAppend {
                    addition: addition.clone(),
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

/// A named failure mapped to the wire code the caller will see.
pub fn maintenance(message: impl Into<String>) -> (ErrorCode, String) {
    (ErrorCode::Maintenance, message.into())
}
