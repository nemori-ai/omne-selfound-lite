//! The storage roles, as ports.
//!
//! Every method takes the tenant first and is awaited: a backend decides how
//! its own I/O stays off the caller's thread. The log role stores sealed
//! records and does not look inside them.

pub use engram_access::Area;
use std::time::{Duration, SystemTime};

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
    /// The lease shown is not the tenant's lease: it was released, or
    /// another holder took the tenant over. Nothing was written.
    NotWriter,
}

/// Why a lease was not granted.
#[derive(Debug)]
pub enum AcquireError {
    /// Another holder has the tenant's lease until `expires`.
    Held {
        expires: SystemTime,
    },
    Log(LogError),
}

/// A writer's lease on one tenant's log: who holds it, in which epoch, and
/// until when. A tenant has at most one lease at a time and its epoch only
/// grows, so a record lands only from the holder of the newest epoch. The
/// clock decides when a lease may be taken over and never orders anything.
///
/// A lease is what [`LogStore::acquire`] answers; an append cannot be asked
/// for without one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lease {
    holder: String,
    epoch: u64,
    expires: SystemTime,
}

impl Lease {
    /// The lease a log backend grants. Only a backend's `acquire` and
    /// `renew` make one.
    pub fn granted(holder: &str, epoch: u64, expires: SystemTime) -> Self {
        Self {
            holder: holder.to_owned(),
            epoch,
            expires,
        }
    }

    pub fn holder(&self) -> &str {
        &self.holder
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn expires(&self) -> SystemTime {
        self.expires
    }

    /// Whether this is the same grant as `other`: the same holder in the
    /// same epoch. A renewal moves the expiry and stays the same grant.
    pub fn same_grant(&self, other: &Self) -> bool {
        self.epoch == other.epoch && self.holder == other.holder
    }
}

#[derive(Debug)]
pub enum ContentError {
    Io(String),
    Missing,
    Corrupt(String),
    InvalidRange(String),
    /// The declared size is over what the store takes.
    TooLarge {
        limit: u64,
    },
    /// No upload in progress goes by this id: it was never begun, or it was
    /// abandoned, or it ran out.
    UploadNotFound,
    /// The upload is already complete: its bytes are stored and stay as
    /// they are.
    UploadCompleted,
    /// Parts are still missing, so the upload cannot be completed yet. It
    /// stays in progress.
    UploadIncomplete {
        missing: Vec<u64>,
    },
    /// A part that is not what the upload declared: a number past the last
    /// part, a size other than the part's, or bytes other than the ones
    /// already received under that number.
    PartRefused(String),
}

/// An upload in progress, as the store that holds it names it. The name
/// means something to that store only; everyone else hands it back as it
/// was given.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct UploadId(String);

impl UploadId {
    pub fn new(name: impl Into<String>) -> Self {
        Self(name.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Where an upload stands: how its bytes are cut into parts, and which
/// parts have arrived. Every part is `part_bytes` long but the last, which
/// is what remains.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Upload {
    pub id: UploadId,
    pub part_bytes: u64,
    /// The numbers of the parts received, from 0, in order.
    pub received: Vec<u64>,
}

/// What beginning an upload comes to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Begun {
    /// The digest already has bytes of this size: there is nothing to send.
    Exists,
    /// An upload is in progress: a new one, or the one begun earlier for
    /// the same digest and size, with the parts it has.
    InProgress(Upload),
}

/// The bounds a store keeps on uploads in parts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UploadLimits {
    /// The size of every part but the last.
    pub part_bytes: u64,
    /// The largest object an upload may declare.
    pub total_bytes: u64,
    /// How long an upload nobody touches is kept.
    pub kept_for: Duration,
}

impl Default for UploadLimits {
    fn default() -> Self {
        Self {
            part_bytes: 8 << 20,
            total_bytes: 16 << 30,
            kept_for: Duration::from_hours(24),
        }
    }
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

/// The append-only log. Appending is the commit point.
#[async_trait]
pub trait LogStore: Send + Sync {
    /// The position of the last record. Bytes of an append that never
    /// landed whole are not counted.
    async fn head(&self, tenant: &TenantId) -> Result<Position, LogError>;
    /// Take the tenant's lease for `holder`. Granted when nobody holds one,
    /// when the one held has expired, or when it was released; each of those
    /// starts a new epoch. The holder of an unexpired lease gets that lease
    /// back unchanged. A grant leaves the log ending in a whole record.
    async fn acquire(
        &self,
        tenant: &TenantId,
        holder: &str,
        ttl: Duration,
    ) -> Result<Lease, AcquireError>;
    /// Move the lease's expiry to `ttl` from now. The epoch stays. A lease
    /// that expired and that nobody took over can still be renewed.
    async fn renew(
        &self,
        tenant: &TenantId,
        lease: &Lease,
        ttl: Duration,
    ) -> Result<Lease, LogError>;
    /// Give the lease up. The epoch stays; the next grant starts a new one.
    /// Releasing what is not held by anyone changes nothing.
    async fn release(&self, tenant: &TenantId, lease: &Lease) -> Result<(), LogError>;
    /// Append the records after `expected`, all of them or none. Their
    /// positions follow `expected` without a gap. Returns the new head.
    ///
    /// The lease is checked in the same storage operation that lands the
    /// records: under a lease that is not the tenant's, nothing lands and
    /// the answer is [`LogError::NotWriter`].
    async fn append(
        &self,
        tenant: &TenantId,
        lease: &Lease,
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

    /// Begin sending the bytes of `digest` in parts, or go on with the
    /// upload begun earlier for the same digest and size. A size over the
    /// store's bound is refused as [`ContentError::TooLarge`]. Nothing of an
    /// upload can be read, or counts as stored, until it is completed.
    async fn begin_upload(
        &self,
        tenant: &TenantId,
        digest: &engram_contract::Digest,
        size: u64,
    ) -> Result<Begun, ContentError>;
    /// Where an upload in progress stands.
    async fn upload(&self, tenant: &TenantId, upload: &UploadId) -> Result<Upload, ContentError>;
    /// Receive one part. Sending a part again with the same bytes changes
    /// nothing; with other bytes it is refused.
    async fn put_part(
        &self,
        tenant: &TenantId,
        upload: &UploadId,
        part: u64,
        bytes: &[u8],
    ) -> Result<(), ContentError>;
    /// Put the parts together and store them under the digest, once every
    /// part is there and the whole hashes to it. With parts missing the
    /// upload stays in progress ([`ContentError::UploadIncomplete`]). Bytes
    /// that do not hash to the digest end the upload and leave nothing
    /// ([`ContentError::Corrupt`]). Completing a completed upload changes
    /// nothing.
    async fn complete_upload(
        &self,
        tenant: &TenantId,
        upload: &UploadId,
    ) -> Result<(), ContentError>;
    /// Give an upload in progress up: its parts are dropped. Giving up what
    /// is not in progress changes nothing, except that a completed upload
    /// is not undone ([`ContentError::UploadCompleted`]).
    async fn abort_upload(&self, tenant: &TenantId, upload: &UploadId) -> Result<(), ContentError>;
    /// Drop the tenant's uploads that nobody has touched for longer than
    /// the store keeps them, as of `now`. Returns how many were dropped.
    async fn expire_uploads(&self, tenant: &TenantId, now: SystemTime)
    -> Result<u64, ContentError>;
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
    /// The domain the item is in.
    pub domain: String,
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

/// Where a reader of a keyword search sees. There is no default: whoever
/// builds a query says which.
#[derive(Clone, Debug)]
pub enum Seen {
    /// Every path: the reader is not narrowed.
    Everything,
    /// For each party that must be allowed, the areas its grants reach: a
    /// passage is matched and counted only when its path lies in one area
    /// of every party. A party with no area sees nothing.
    Parties(Vec<Vec<Area>>),
}

/// A keyword search, already admitted by the read face.
#[derive(Clone, Debug)]
pub struct KeywordQuery {
    /// Only passages of this domain match and are counted.
    pub domain: String,
    pub text: String,
    pub all_terms: bool,
    pub prefix: Option<engram_contract::Path>,
    /// Where the reader sees.
    pub seen: Seen,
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
