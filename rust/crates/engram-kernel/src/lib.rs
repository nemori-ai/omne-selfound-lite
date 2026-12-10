//! The pure decision kernel for engram.
//!
//! The kernel decides, and only decides. It performs no IO, holds no state
//! between sessions, and reads no clock or random source: a session asks the
//! host for the current view of a path, then returns either an accept with
//! its effects or a reject with named violations. Ids, timestamps and
//! operation ids are the host's business.

use engram_contract::{Digest, ErrorCode, ItemId, Path, Receipt, Version, Warning};

/// A domain identifier. This slice serves one declared domain.
pub type DomainId = String;

/// A batch of mutations that must land together or not at all.
#[derive(Clone, Debug)]
pub struct Batch {
    pub envelopes: Vec<Envelope>,
}

/// One mutation as the host frames it for the kernel: a kind by its
/// registered name, what it addresses, and its payload as data. The host
/// builds nothing else; the kind's entry in the registry reads the payload.
#[derive(Clone, Debug)]
pub struct Envelope {
    pub kind: String,
    pub target: Target,
    pub payload: serde_json::Value,
    pub based_on: Option<Version>,
    pub attribution: Attribution,
}

impl Envelope {
    /// The path this envelope is about, when it is about one.
    pub fn path(&self) -> Option<&Path> {
        match &self.target {
            Target::Path { path, .. } => Some(path),
            Target::Type { .. } => None,
        }
    }
}

/// What an envelope addresses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// The item at a path. `item_id` is the identifier the host minted for
    /// the case that the write creates the item; an item already at the
    /// path keeps its own.
    Path { path: Path, item_id: ItemId },
    /// A type of the domain, by its name.
    Type { name: String },
}

/// An envelope whose kind was found in the registry and whose payload was
/// read as that kind's.
#[derive(Clone, Debug)]
pub(crate) struct Resolved {
    pub kind: MutationKind,
    pub item_id: ItemId,
    pub path: Path,
    pub payload: Payload,
    pub based_on: Option<Version>,
    #[expect(dead_code, reason = "attribution is recorded by the host, not judged")]
    pub attribution: Attribution,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MutationKind {
    TextPut,
    TextAppend,
    MediaPut,
    /// Give the item at the envelope's path another path. Text and media
    /// alike; the item keeps its id and value.
    ItemMove,
    /// Delete the item at the envelope's path, leaving its tombstone.
    ItemDelete,
    /// Declare a type or relax one. It has no item and no path.
    TypeDeclare,
}

#[derive(Clone, Debug)]
pub(crate) enum Payload {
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

/// What a write says its text came from, as the request frames it. It is
/// not what the item stores: a citation's `at` here is relative to this
/// call's text, and the kernel turns the claim into a [`Derivation`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DerivationClaim {
    pub kind: String,
    /// Who did the processing, as the writer says. Not verified.
    pub processor: String,
    pub sources: Vec<CitationClaim>,
}

/// One source a claim names: an item at one exact version, optionally a
/// range of it, optionally the part of this call's text it supports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CitationClaim {
    pub item_id: ItemId,
    pub version: Version,
    pub range: Option<SourceRange>,
    /// Relative to the text of this call: the whole body of a write, the
    /// addition of an append.
    pub at: Option<ByteSpan>,
}

/// Provenance a text value stores: who derived which part of the body from
/// which sources. Fixed once committed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Derivation {
    pub kind: String,
    pub processor: String,
    /// The part of the body this record covers; none when the text it came
    /// with was empty.
    pub span: Option<ByteSpan>,
    pub citations: Vec<Citation>,
}

/// One stored citation. Its `at` is relative to the whole body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Citation {
    pub item_id: ItemId,
    pub version: Version,
    pub range: Option<SourceRange>,
    pub at: Option<ByteSpan>,
}

/// A closed byte interval: both ends inclusive, `start <= end`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ByteSpan {
    start: u64,
    end: u64,
}

impl ByteSpan {
    /// `None` when the interval is reversed.
    pub fn new(start: u64, end: u64) -> Option<Self> {
        (start <= end).then_some(Self { start, end })
    }

    pub fn start(self) -> u64 {
        self.start
    }

    pub fn end(self) -> u64 {
        self.end
    }

    /// The part of `body` this span names: `None` when it reaches past the
    /// end or splits a character.
    pub fn slice(self, body: &str) -> Option<&str> {
        let start = usize::try_from(self.start).ok()?;
        let end = usize::try_from(self.end).ok()?;
        body.get(start..=end)
    }

    /// The whole of `text` placed at byte `offset` of a longer body; `None`
    /// when `text` is empty.
    pub fn covering(text: &str, offset: usize) -> Option<Self> {
        let last = text.len().checked_sub(1)?;
        Self::at(offset, offset.checked_add(last)?)
    }

    /// This span moved `offset` bytes later; `None` when that overflows.
    pub fn shifted(self, offset: usize) -> Option<Self> {
        let offset = u64::try_from(offset).ok()?;
        Self::new(
            self.start.checked_add(offset)?,
            self.end.checked_add(offset)?,
        )
    }

    fn at(start: usize, end: usize) -> Option<Self> {
        Self::new(u64::try_from(start).ok()?, u64::try_from(end).ok()?)
    }
}

/// A closed interval of a source in one unit, `start <= end`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceRange {
    unit: RangeUnit,
    start: u64,
    end: u64,
}

impl SourceRange {
    /// `None` when the interval is reversed.
    pub fn new(unit: RangeUnit, start: u64, end: u64) -> Option<Self> {
        (start <= end).then_some(Self { unit, start, end })
    }

    pub fn unit(self) -> RangeUnit {
        self.unit
    }

    pub fn start(self) -> u64 {
        self.start
    }

    pub fn end(self) -> u64 {
        self.end
    }

    /// The same interval as a byte span, whatever its unit.
    pub fn span(self) -> ByteSpan {
        ByteSpan {
            start: self.start,
            end: self.end,
        }
    }
}

/// How a source range is addressed. Text is addressed only in bytes; media
/// in any unit, since the system does not decode it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RangeUnit {
    Bytes,
    Ms,
    Pages,
}

/// Who asked, how, and when. Recorded in the log; never part of the
/// request fingerprint.
#[derive(Clone, Debug)]
pub struct Attribution {
    pub initiated_by: String,
    pub intent: String,
    pub occurred_at: String,
    pub parent_tx: Option<String>,
}

/// What the kernel needs from the host before it can decide.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Need {
    ItemByPath {
        domain: DomainId,
        path: Path,
    },
    /// The committed value of an item at one version. Answered from
    /// committed state only, never from what the batch has done so far.
    ItemVersion {
        item_id: ItemId,
        version: Version,
    },
    /// The types of a domain as they stand.
    Schema {
        domain: DomainId,
    },
}

/// What the host answers for a need.
#[derive(Clone, Debug)]
pub enum Supplied {
    Item(Option<ItemView>),
    /// The schema the host holds for the domain it was asked about.
    Schema(Schema),
    /// The host could not produce the answer. The session refuses rather
    /// than guessing.
    Missing,
    /// The store failed while reading the answer. The session refuses with
    /// `maintenance`, naming the failure.
    Unreadable(String),
}

/// The host's view of the current item at a path.
#[derive(Clone, Debug)]
pub struct ItemView {
    pub item_id: ItemId,
    pub version: Version,
    pub value: ItemValue,
}

/// The value an item holds. A move carries it to the new path unchanged,
/// so media brings its metadata.
#[derive(Clone, Debug)]
pub enum ItemValue {
    Text {
        body: String,
        derivations: Vec<Derivation>,
    },
    Media {
        media_type: String,
        size: u64,
        digest: Digest,
        title: Option<String>,
    },
}

/// The session's next step: another need, or the final verdict.
#[derive(Clone, Debug)]
pub enum Step {
    Need(Vec<Need>),
    Done(Verdict),
}

#[derive(Clone, Debug)]
pub enum Verdict {
    /// Every envelope is admissible. `settled` names, per envelope and in
    /// order, the item it concerns and the version that item ends at. An
    /// envelope whose requested state already held settles without an
    /// effect, so an accept may carry no effects at all.
    Accept {
        effects: Vec<AtomicOp>,
        warnings: Vec<Warning>,
        settled: Vec<Settled>,
        /// Each type a declaration of the batch left standing, in the
        /// order asked, with the schema version it stands at.
        declared: Vec<TypeStanding>,
    },
    Reject {
        violations: Vec<Violation>,
    },
}

#[derive(Clone, Debug)]
pub struct Violation {
    pub code: ErrorCode,
    /// The path the refused envelope was about, when it was about one.
    pub path: Option<Path>,
    pub message: String,
    /// What a caller needs to put the request right, such as the names
    /// that would have been accepted.
    pub details: Vec<(String, String)>,
}

/// A type as a declaration left it, and the schema version it stands at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypeStanding {
    pub decl: TypeDecl,
    pub schema_version: u64,
}

/// Where one envelope leaves its item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settled {
    pub item_id: ItemId,
    pub version: Version,
}

/// The effects a verdict can carry: a whole node written, or a node
/// deleted. A move is a put at another path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AtomicOp {
    PutNode(Node),
    /// The item's tombstone: its last version, at the path it had.
    DeleteNode {
        item_id: ItemId,
        path: Path,
        version: Version,
    },
    /// A type as it stands after a declaration, with the schema version
    /// and the counters the declaration leaves.
    PutType {
        decl: TypeDecl,
        schema_version: u64,
        next_type: u64,
        next_field: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    pub item_id: ItemId,
    pub path: Path,
    pub value: NodeValue,
    pub version: Version,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NodeValue {
    Text {
        body: String,
        /// In commit order; empty for a text that is not derived.
        derivations: Vec<Derivation>,
    },
    Media {
        media_type: String,
        size: u64,
        digest: Digest,
        title: Option<String>,
    },
}

/// Limits come from the host's declaration, not from the request.
#[derive(Clone, Debug)]
pub struct Limits {
    pub text_body_bytes: u64,
    pub media_bytes: u64,
    /// Citations one item may carry across all its provenance records.
    pub sources_per_item: u64,
}

/// The only history policy this slice implements.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum History {
    Versioned,
}

#[derive(Clone, Debug)]
pub struct Policy {
    pub text_history: History,
    pub media_bytes_immutable: bool,
}

/// The declared model a session decides against.
#[derive(Clone, Debug)]
pub struct ActiveModel {
    pub domain: DomainId,
    pub limits: Limits,
    pub policy: Policy,
}

/// The receipt a host will return for an accepted batch. The kernel does not
/// mint it; this type documents the shape the host must fill.
pub type AcceptedReceipt = Receipt;

pub mod decide;
mod kinds;
mod schema;
pub use decide::{Session, start};
pub use kinds::{ContentNeed, canonical_request, content_needs, kind_names};
pub use schema::{BUILT_IN, FIELDS_PER_TYPE, FieldDecl, FieldType, Schema, TypeDecl, TypeKind};
