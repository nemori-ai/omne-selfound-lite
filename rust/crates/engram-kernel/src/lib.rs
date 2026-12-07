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

/// One mutation as the host frames it for the kernel.
#[derive(Clone, Debug)]
pub struct Envelope {
    pub kind: MutationKind,
    pub item_id: ItemId,
    pub path: Path,
    pub payload: Payload,
    pub based_on: Option<Version>,
    pub attribution: Attribution,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MutationKind {
    TextPut,
    TextAppend,
    MediaPut,
    /// Give the item at the envelope's path another path. Text and media
    /// alike; the item keeps its id and value.
    ItemMove,
    /// Delete the item at the envelope's path, leaving its tombstone.
    ItemDelete,
}

#[derive(Clone, Debug)]
pub enum Payload {
    Text {
        body: String,
    },
    TextAppend {
        addition: String,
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
    ItemByPath { domain: DomainId, path: Path },
}

/// What the host answers for a need.
#[derive(Clone, Debug)]
pub enum Supplied {
    Item(Option<ItemView>),
    /// The host could not produce the answer. The session refuses rather
    /// than guessing.
    Missing,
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
    },
    Reject {
        violations: Vec<Violation>,
    },
}

#[derive(Clone, Debug)]
pub struct Violation {
    pub code: ErrorCode,
    pub path: Path,
    pub message: String,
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
pub use decide::{Session, start};
