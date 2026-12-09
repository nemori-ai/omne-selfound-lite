//! The storage roles, as ports.
//!
//! Every method takes the tenant first and is awaited: a backend decides how
//! its own I/O stays off the caller's thread. The log role stores sealed
//! records and does not look inside them.

use async_trait::async_trait;
use engram_contract::{OperationId, Path, Position, TenantId};

use crate::seal::SealedRecord;

/// SHA-256 over the canonical batch, as lowercase hex.
pub type Fingerprint = String;

#[derive(Debug)]
pub enum LogError {
    Io(String),
    Corrupt(String),
    Maintenance(String),
}

#[derive(Debug)]
pub enum ContentError {
    Io(String),
    Missing,
    Corrupt(String),
    InvalidRange(String),
}

#[derive(Debug)]
pub enum StateError {
    Io(String),
    Corrupt(String),
    /// An apply that starts past the position after the watermark: applying
    /// it would leave a hole. Nothing was applied.
    Gap {
        watermark: Position,
    },
    /// An apply that starts at or before the watermark and ends past it.
    /// Nothing was applied; the caller regroups from the watermark.
    Straddles {
        watermark: Position,
    },
}

#[derive(Debug)]
pub enum LoadError {
    Log(LogError),
    State(StateError),
    Maintenance(String),
}

/// A held writer lock. Releasing is the implementation's business; dropping
/// the guard must release it.
pub trait WriteLock: Send {}

/// The append-only log. Appending is the commit point.
#[async_trait]
pub trait LogStore: Send + Sync {
    async fn head(&self, tenant: &TenantId) -> Result<Position, LogError>;
    /// Append the records after `expected`, all of them or none. Their
    /// positions follow `expected` without a gap. Returns the new head.
    async fn append(
        &self,
        tenant: &TenantId,
        expected: Position,
        records: &[SealedRecord],
    ) -> Result<Position, LogError>;
    /// The records at positions `from..`, at most `limit`, in order, as
    /// they were stored.
    async fn read(
        &self,
        tenant: &TenantId,
        from: Position,
        limit: usize,
    ) -> Result<Vec<SealedRecord>, LogError>;
    /// Where the record of an operation id sits, if one was appended.
    async fn position_of(
        &self,
        tenant: &TenantId,
        operation: &OperationId,
    ) -> Result<Option<Position>, LogError>;
    async fn repair_tail(&self, tenant: &TenantId) -> Result<Position, LogError>;
    /// Take the per-tenant writer lock. Held across the whole submit.
    async fn write_lock(&self, tenant: &TenantId) -> Result<Box<dyn WriteLock>, LogError>;
}

/// The content role: bytes addressed by digest, written once, read back and
/// checked. Every method is tenant-scoped.
#[async_trait]
pub trait ContentStore: Send + Sync {
    /// Whether the digest has bytes of exactly this size.
    async fn has(
        &self,
        tenant: &TenantId,
        digest: &engram_contract::Digest,
        size: u64,
    ) -> Result<bool, ContentError>;
    async fn put(
        &self,
        tenant: &TenantId,
        digest: &engram_contract::Digest,
        bytes: &[u8],
    ) -> Result<(), ContentError>;
    /// The stored byte size, if the digest is present.
    async fn size(
        &self,
        tenant: &TenantId,
        digest: &engram_contract::Digest,
    ) -> Result<Option<u64>, ContentError>;
    async fn verify(
        &self,
        tenant: &TenantId,
        digest: &engram_contract::Digest,
    ) -> Result<(), ContentError>;
    /// Bytes `start..=end`, both inclusive.
    async fn read_range(
        &self,
        tenant: &TenantId,
        digest: &engram_contract::Digest,
        start: u64,
        end: u64,
    ) -> Result<Vec<u8>, ContentError>;
}

/// One change to current state: a key gets a value, or stops existing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Write {
    Put(Vec<u8>, Vec<u8>),
    Delete(Vec<u8>),
}

/// The keys from `start` up to but not including `end`, in byte order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyRange {
    pub start: Vec<u8>,
    pub end: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Ascending,
    Descending,
}

/// What an apply did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Applied {
    /// The writes and the new watermark took effect together.
    Now,
    /// The whole interval was at or below the watermark already; nothing
    /// changed. A redo meets this.
    Before,
}

/// Current state: an ordered map of keys to values with a watermark, the
/// log position it has been folded through. It is a fold of the log, never
/// the authority. What a key means is the data plane's business; a backend
/// stores bytes.
#[async_trait]
pub trait StateStore: Send + Sync {
    /// A consistent read at one watermark. Applies made after the view was
    /// opened are not visible through it. A view is for one read: it may
    /// hold the backend's read lock until it is dropped.
    async fn view(&self, tenant: &TenantId) -> Result<Box<dyn StateView>, StateError>;
    /// Apply the writes of positions `from..=through` and move the watermark
    /// to `through`, together or not at all. `from` must be the position
    /// after the watermark; an interval wholly at or below the watermark is
    /// answered as applied before.
    async fn apply(
        &self,
        tenant: &TenantId,
        from: Position,
        through: Position,
        writes: &[Write],
    ) -> Result<Applied, StateError>;
    /// Leave an empty state at watermark 0, to be folded again from the log.
    async fn reset(&self, tenant: &TenantId) -> Result<(), StateError>;
}

/// Current state as one read sees it.
#[async_trait]
pub trait StateView: Send + Sync {
    /// The log position this view reflects.
    fn watermark(&self) -> Position;
    async fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StateError>;
    /// At most `limit` entries of `range`, from its low end or its high end.
    async fn scan(
        &self,
        range: &KeyRange,
        direction: Direction,
        limit: usize,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, StateError>;
}

/// One passage as the keyword side-band stores it: the body is the passage's
/// own slice, so the index never needs a second copy of the text.
#[derive(Clone, Debug)]
pub struct PassageDoc {
    pub path: Path,
    pub version: engram_contract::Version,
    pub start: u64,
    pub end: u64,
    pub text: String,
    /// The origin of the item the passage was cut from: derived when its
    /// value carries provenance.
    pub origin: engram_contract::Origin,
}

/// One change to a tenant's keyword index. An empty passage list only drops.
#[derive(Clone, Debug)]
pub enum IndexOp {
    ReplaceItem {
        item_id: engram_contract::ItemId,
        passages: Vec<PassageDoc>,
    },
}

/// The watermark and analysis a keyword index was built under. Both travel
/// in one store commit with the content.
#[derive(Clone, Debug)]
pub struct IndexMark {
    pub watermark: Position,
    pub fingerprint: String,
}

/// A keyword search, already admitted by the read face.
#[derive(Clone, Debug)]
pub struct KeywordQuery {
    pub text: String,
    pub all_terms: bool,
    pub prefix: Option<engram_contract::Path>,
    /// Only passages of this origin, counted the same way.
    pub origin: Option<engram_contract::Origin>,
    pub offset: u64,
    pub limit: u64,
}

/// A matched passage before the read face reviews it against current state.
#[derive(Clone, Debug)]
pub struct Candidate {
    pub item_id: engram_contract::ItemId,
    pub version: engram_contract::Version,
    pub start: u64,
    pub end: u64,
    pub score: f32,
}

#[derive(Clone, Debug)]
pub struct CandidatePage {
    pub candidates: Vec<Candidate>,
    pub total: u64,
}

#[derive(Debug)]
pub enum IndexError {
    Io(String),
    Corrupt(String),
    NoTerms,
}

/// The keyword side-band. It is a fold of the log, never the authority: a
/// discarded index is rebuilt from the same position stream.
#[async_trait]
pub trait KeywordIndex: Send + Sync {
    /// The analysis this backend applies, as a stable identifier.
    fn analysis(&self) -> String;
    async fn mark(&self, tenant: &TenantId) -> Result<Option<IndexMark>, IndexError>;
    /// Apply the operations in order and record the mark atomically.
    async fn apply(
        &self,
        tenant: &TenantId,
        ops: &[IndexOp],
        mark: &IndexMark,
    ) -> Result<(), IndexError>;
    /// Leave an empty index at watermark 0 under this fingerprint.
    async fn reset(&self, tenant: &TenantId, fingerprint: &str) -> Result<(), IndexError>;
    async fn search(
        &self,
        tenant: &TenantId,
        query: &KeywordQuery,
    ) -> Result<CandidatePage, IndexError>;
    /// Byte ranges inside `passage` that match the query's terms.
    fn spans(&self, query: &str, passage: &str) -> Vec<(u64, u64)>;
}
