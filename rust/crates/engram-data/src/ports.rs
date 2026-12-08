//! The three storage roles this slice uses, as ports.
//!
//! The commit coordinator owns a log port, a state port and (from the media
//! slice) a content port. Every method takes the tenant first.

use engram_contract::{OperationId, Path, Position, Receipt, TenantId};

use crate::record::LogRecord;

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
pub trait LogStore: Send + Sync {
    fn head(&self, tenant: &TenantId) -> Result<Position, LogError>;
    fn append(
        &self,
        tenant: &TenantId,
        expected: Position,
        record: &LogRecord,
    ) -> Result<Position, LogError>;
    fn read(
        &self,
        tenant: &TenantId,
        from: Position,
        limit: usize,
    ) -> Result<Vec<LogRecord>, LogError>;
    fn receipt(
        &self,
        tenant: &TenantId,
        operation: &OperationId,
    ) -> Result<Option<(Fingerprint, Receipt)>, LogError>;
    fn repair_tail(&self, tenant: &TenantId) -> Result<Position, LogError>;
    /// Take the per-tenant writer lock. Held across the whole submit.
    fn write_lock(&self, tenant: &TenantId) -> Result<Box<dyn WriteLock>, LogError>;
}

/// The content role: bytes addressed by digest, written once, read back and
/// checked. Every method is tenant-scoped.
pub trait ContentStore: Send + Sync {
    /// Whether the digest has bytes of exactly this size.
    fn has(
        &self,
        tenant: &TenantId,
        digest: &engram_contract::Digest,
        size: u64,
    ) -> Result<bool, ContentError>;
    fn put(
        &self,
        tenant: &TenantId,
        digest: &engram_contract::Digest,
        bytes: &[u8],
    ) -> Result<(), ContentError>;
    /// The stored byte size, if the digest is present.
    fn size(
        &self,
        tenant: &TenantId,
        digest: &engram_contract::Digest,
    ) -> Result<Option<u64>, ContentError>;
    fn verify(
        &self,
        tenant: &TenantId,
        digest: &engram_contract::Digest,
    ) -> Result<(), ContentError>;
    /// Bytes `start..=end`, both inclusive.
    fn read_range(
        &self,
        tenant: &TenantId,
        digest: &engram_contract::Digest,
        start: u64,
        end: u64,
    ) -> Result<Vec<u8>, ContentError>;
}

/// The current-state snapshot. It is a cache of the log's fold, never the
/// authority.
pub trait StateStore: Send + Sync {
    fn load(&self, tenant: &TenantId) -> Result<Option<crate::current::CurrentState>, StateError>;
    fn save(
        &self,
        tenant: &TenantId,
        snapshot: &crate::current::CurrentState,
    ) -> Result<(), StateError>;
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
pub trait KeywordIndex: Send + Sync {
    /// The analysis this backend applies, as a stable identifier.
    fn analysis(&self) -> String;
    fn mark(&self, tenant: &TenantId) -> Result<Option<IndexMark>, IndexError>;
    /// Apply the operations in order and record the mark atomically.
    fn apply(&self, tenant: &TenantId, ops: &[IndexOp], mark: &IndexMark)
    -> Result<(), IndexError>;
    /// Leave an empty index at watermark 0 under this fingerprint.
    fn reset(&self, tenant: &TenantId, fingerprint: &str) -> Result<(), IndexError>;
    fn search(&self, tenant: &TenantId, query: &KeywordQuery) -> Result<CandidatePage, IndexError>;
    /// Byte ranges inside `passage` that match the query's terms.
    fn spans(&self, query: &str, passage: &str) -> Vec<(u64, u64)>;
}
