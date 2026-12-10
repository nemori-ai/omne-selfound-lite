//! The five text and media writes, named the way tests think of them.
//!
//! An envelope carries its kind as a name and its payload as data, and the
//! kernel keeps each kind's own types to itself. A test still wants to say
//! "a text put of this body, citing that version" without spelling JSON, so
//! the shapes here say it and [`Typed`] turns one into the envelope a host
//! would have built. Nothing outside tests uses them.

use engram_contract::{Digest, ItemId, Path, Version};
use engram_kernel::{Attribution, ByteSpan, Envelope, RangeUnit, SourceRange, Target};
use serde_json::{Value, json};

/// Which of the five writes an envelope is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MutationKind {
    TextPut,
    TextAppend,
    MediaPut,
    ItemMove,
    ItemDelete,
}

impl MutationKind {
    /// The name the kind is registered under.
    pub fn name(self) -> &'static str {
        match self {
            Self::TextPut => "text_put",
            Self::TextAppend => "text_append",
            Self::MediaPut => "media_put",
            Self::ItemMove => "item_move",
            Self::ItemDelete => "item_delete",
        }
    }
}

/// What a write carries.
#[derive(Clone, Debug)]
pub enum Payload {
    Text {
        body: String,
        derivation: Option<DerivationClaim>,
    },
    TextAppend {
        addition: String,
        derivation: Option<DerivationClaim>,
    },
    Media {
        media_type: String,
        size: u64,
        digest: Digest,
        title: Option<String>,
    },
    Move {
        to: Path,
    },
    Delete,
}

/// What a write says its text came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DerivationClaim {
    pub kind: String,
    pub processor: String,
    pub sources: Vec<CitationClaim>,
}

/// One cited source of a claim.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CitationClaim {
    pub item_id: ItemId,
    pub version: Version,
    pub range: Option<SourceRange>,
    pub at: Option<ByteSpan>,
}

/// A write with every part named; `Envelope::from` spells it as data.
#[derive(Clone, Debug)]
pub struct Typed {
    pub kind: MutationKind,
    pub item_id: ItemId,
    pub path: Path,
    pub payload: Payload,
    pub based_on: Option<Version>,
    pub attribution: Attribution,
}

impl From<Typed> for Envelope {
    fn from(write: Typed) -> Self {
        Self {
            kind: write.kind.name().to_owned(),
            target: Target::Path {
                path: write.path,
                item_id: write.item_id,
            },
            payload: data(&write.payload),
            based_on: write.based_on,
            attribution: write.attribution,
        }
    }
}

/// The payload as the data an envelope carries.
pub fn data(payload: &Payload) -> Value {
    match payload {
        Payload::Text { body, derivation } => {
            with_claim(json!({"form": "text", "body": body}), derivation.as_ref())
        }
        Payload::TextAppend {
            addition,
            derivation,
        } => with_claim(
            json!({"form": "text_append", "addition": addition}),
            derivation.as_ref(),
        ),
        Payload::Media {
            media_type,
            size,
            digest,
            title,
        } => json!({
            "form": "media",
            "media_type": media_type,
            "size": size,
            "digest": digest,
            "title": title,
        }),
        Payload::Move { to } => json!({"form": "move", "to": to}),
        Payload::Delete => json!({"form": "delete"}),
    }
}

fn with_claim(mut payload: Value, claim: Option<&DerivationClaim>) -> Value {
    if let Some(claim) = claim {
        let sources: Vec<Value> = claim
            .sources
            .iter()
            .map(|source| {
                json!({
                    "item_id": source.item_id,
                    "version": source.version,
                    "range": source.range.map(|range| json!({
                        "unit": match range.unit() {
                            RangeUnit::Bytes => "bytes",
                            RangeUnit::Ms => "ms",
                            RangeUnit::Pages => "pages",
                        },
                        "start": range.start(),
                        "end": range.end(),
                    })),
                    "at": source.at.map(|at| json!({"start": at.start(), "end": at.end()})),
                })
            })
            .collect();
        payload["derivation"] = json!({
            "kind": claim.kind,
            "processor": claim.processor,
            "sources": sources,
        });
    }
    payload
}
