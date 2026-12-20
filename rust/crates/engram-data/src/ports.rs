//! The storage roles, as ports.
//!
//! Every method takes the tenant first and is awaited: a backend decides how
//! its own I/O stays off the caller's thread. The log role stores sealed
//! records and does not look inside them.

pub use engram_access::Area;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use engram_contract::{Digest, ItemId, OperationId, Path, Position, TenantId};

use crate::cipher::ContentKey;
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

/// A baseline: a sealed run of records that replaces the log's prefix
/// through `through`. The positions of its records are at most `through`
/// and need not be consecutive: a reclaim drops the versions it removes
/// from where they stood.
#[derive(Clone, Debug)]
pub struct Baseline {
    /// The name this baseline is read back by.
    pub id: String,
    /// The last position the baseline replaces.
    pub through: Position,
    /// The checksum over the baseline's records, as `sha256:<hex>`.
    pub digest: Digest,
    /// The records, in ascending position order.
    pub records: Vec<SealedRecord>,
}

/// What a log says of the baseline it holds now: the name it is read back
/// by, the last position it replaces, and the checksum of its records.
#[derive(Clone, Debug)]
pub struct BaselineInfo {
    pub id: String,
    pub through: Position,
    pub digest: Digest,
}

/// The name of one run of media bytes in the content role: minted at
/// random by the data plane, so it says nothing of the bytes. 1 to 64
/// lowercase letters and digits.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BlobId(String);

impl BlobId {
    /// A name read back from where it was kept, when it is one.
    pub fn new(name: &str) -> Option<Self> {
        let fits = !name.is_empty()
            && name.len() <= 64
            && name
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit());
        fits.then(|| Self(name.to_owned()))
    }

    /// A new name from the operating system's random source.
    pub fn mint() -> Self {
        Self(format!("b{}", uuid::Uuid::new_v4().simple()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Whose content a key seals: the tenant's own records, one item, or one
/// run of media bytes.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum KeySubject {
    /// The parts of a record that belong to no item, such as its
    /// fingerprint.
    Tenant,
    Item(ItemId),
    Blob(BlobId),
}

impl KeySubject {
    const TENANT: &'static str = "tenant";
    const ITEM: &'static str = "item:";
    const BLOB: &'static str = "blob:";

    /// The subject as the key role stores and orders it. A backend keeps
    /// this string and does not interpret it.
    pub fn name(&self) -> String {
        match self {
            Self::Tenant => Self::TENANT.to_owned(),
            Self::Item(item) => format!("{}{}", Self::ITEM, item.as_str()),
            Self::Blob(blob) => format!("{}{}", Self::BLOB, blob.as_str()),
        }
    }

    /// The subject a stored name stands for, when it is one.
    pub fn from_name(name: &str) -> Option<Self> {
        if name == Self::TENANT {
            return Some(Self::Tenant);
        }
        if let Some(blob) = name.strip_prefix(Self::BLOB) {
            return BlobId::new(blob).map(Self::Blob);
        }
        let item = name.strip_prefix(Self::ITEM)?;
        ItemId::try_from(item).ok().map(Self::Item)
    }
}

/// Which master key wrapped a key. It names the master key and says
/// nothing about its bytes.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MasterKeyId(String);

impl MasterKeyId {
    /// A master key's identifier: 1 to 64 lowercase letters, digits and
    /// hyphens.
    pub fn new(name: &str) -> Option<Self> {
        let fits = !name.is_empty()
            && name.len() <= 64
            && name
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
        fits.then(|| Self(name.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for MasterKeyId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// A key as the key role keeps it: wrapped by a master key, with the name
/// of that master key. The bytes are not a key without it.
#[derive(Clone, PartialEq, Eq)]
pub struct WrappedKey {
    pub bytes: Vec<u8>,
    pub under: MasterKeyId,
}

impl std::fmt::Debug for WrappedKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WrappedKey")
            .field("bytes", &self.bytes.len())
            .field("under", &self.under)
            .finish()
    }
}

/// What the key role holds for one subject. Absent, live and destroyed are
/// three answers: a key that was never made is not a key that was erased.
#[derive(Clone, Debug)]
pub enum KeyState {
    Absent,
    Live(WrappedKey),
    /// Destroyed by the erasure recorded at `at`. The mark is permanent.
    Destroyed {
        at: Position,
        /// The master key that wrapped the bytes before they were
        /// destroyed, when the role knows it. A backup of the key role
        /// still holds them under that master, so the erasure is permanent
        /// only once that master is gone.
        under: Option<MasterKeyId>,
    },
}

impl PartialEq for KeyState {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Absent, Self::Absent) => true,
            (Self::Live(one), Self::Live(other)) => one == other,
            (
                Self::Destroyed {
                    at: one,
                    under: one_under,
                },
                Self::Destroyed {
                    at: other,
                    under: other_under,
                },
            ) => one.0 == other.0 && one_under == other_under,
            _ => false,
        }
    }
}

impl Eq for KeyState {}

/// Why the key role did not do what was asked.
#[derive(Debug)]
pub enum KeyError {
    /// A key was asked to be made for a subject whose key was destroyed.
    /// Nothing of the group was made.
    Destroyed {
        subject: KeySubject,
        at: Position,
    },
    Io(String),
    Corrupt(String),
}

impl std::fmt::Display for KeyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Destroyed { subject, at } => write!(
                f,
                "the key of {} was destroyed by the erasure at position {}",
                subject.name(),
                at.0
            ),
            Self::Io(detail) => write!(f, "the key role cannot be used: {detail}"),
            Self::Corrupt(detail) => write!(f, "the key role holds something unreadable: {detail}"),
        }
    }
}

impl std::error::Error for KeyError {}

/// What a rewrap did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rewrapped {
    /// The key was under the master key named, and now is under the new one.
    Rewrapped,
    /// Nothing to do: no live key, or one that is not under the master key
    /// named.
    Unchanged,
}

/// The key role: wrapped keys and the marks destroyed keys leave, per
/// tenant and subject. It neither knows nor unwraps a master key.
#[async_trait]
pub trait KeyStore: Send + Sync {
    /// Make the keys of `wanted` that are absent, all or none, durable on
    /// return; a live one is kept as it is. Answers, in the order asked,
    /// the key each subject has now.
    ///
    /// # Errors
    /// [`KeyError::Destroyed`] when a subject's key was destroyed: nothing of
    /// the group is made.
    async fn make(
        &self,
        tenant: &TenantId,
        wanted: &[(KeySubject, WrappedKey)],
    ) -> Result<Vec<WrappedKey>, KeyError>;
    async fn get(&self, tenant: &TenantId, subject: &KeySubject) -> Result<KeyState, KeyError>;
    /// Destroy the keys of `subjects`, as the erasure at `at` asks: the
    /// wrapped bytes leave the backend's files, and a mark stays. A subject
    /// with no key gets the mark too; one destroyed before keeps its own.
    async fn destroy(
        &self,
        tenant: &TenantId,
        subjects: &[KeySubject],
        at: Position,
    ) -> Result<(), KeyError>;
    /// Put the mark an erasure left, at `at`, under the master key `under`
    /// that wrapped the bytes when they were destroyed: a key-role backup
    /// or an import carries the mark as it was taken. A live key is
    /// replaced by the mark; one destroyed before keeps its own.
    async fn mark_destroyed(
        &self,
        tenant: &TenantId,
        subject: &KeySubject,
        at: Position,
        under: Option<&MasterKeyId>,
    ) -> Result<(), KeyError>;
    /// Replace the key of `subject` with `to` when it is live under `from`.
    /// Compared and replaced in one step; the old wrapped bytes leave the
    /// backend's files.
    async fn rewrap(
        &self,
        tenant: &TenantId,
        subject: &KeySubject,
        from: &MasterKeyId,
        to: WrappedKey,
    ) -> Result<Rewrapped, KeyError>;
    /// At most `limit` subjects of the tenant with what is held for each,
    /// in the order of their names, after `after` when it is given.
    async fn scan(
        &self,
        tenant: &TenantId,
        after: Option<&KeySubject>,
        limit: usize,
    ) -> Result<Vec<(KeySubject, KeyState)>, KeyError>;
}

/// Why the master-key source could not wrap or unwrap a key.
#[derive(Debug, PartialEq, Eq)]
pub enum MasterKeyError {
    /// The master key that wrapped this key is not held by the source.
    Missing(MasterKeyId),
    /// The wrapped bytes do not unwrap under the master key they name.
    Unwrap(MasterKeyId),
}

/// Where the master keys come from: the deployment's source. The data plane
/// asks it three things and nothing else.
#[async_trait]
pub trait MasterKeys: Send + Sync {
    /// The master key new keys are wrapped by.
    fn current(&self) -> MasterKeyId;
    /// The master keys the source holds, the current one included. A source
    /// that knows only the current one says so.
    fn held(&self) -> Vec<MasterKeyId> {
        vec![self.current()]
    }
    /// When the master key `id` was made, in seconds since the Unix epoch,
    /// when the source keeps the time.
    fn made_unix(&self, _id: &MasterKeyId) -> Option<u64> {
        None
    }
    /// Read the source again, for a caller that reports on it from a long
    /// lived process and an operator's command may have changed it. A
    /// source that cannot change under the process keeps what it has.
    fn refresh(&self) {}
    /// `key`, wrapped by the current master key.
    async fn wrap(&self, key: &ContentKey) -> Result<WrappedKey, MasterKeyError>;
    /// The key `wrapped` holds, unwrapped by the master key it names.
    async fn unwrap(&self, wrapped: &WrappedKey) -> Result<ContentKey, MasterKeyError>;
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
    /// Give a backend that keeps a copy of what records hold the means to
    /// open sealed ones. A backend that keeps none has nothing to do.
    fn open_records_with(&self, _opener: Arc<dyn crate::seal::RecordOpener>) {}

    /// The tenant's maintenance mark: its reason while it stands. A tenant
    /// with one is not served; a tenant without one answers `None`.
    async fn maintenance(&self, tenant: &TenantId) -> Result<Option<String>, LogError>;
    /// Put the tenant's maintenance mark on with the reason. Durable when
    /// it returns: a log opened afresh reads it. Setting it again replaces
    /// the reason.
    async fn mark_maintenance(&self, tenant: &TenantId, reason: &str) -> Result<(), LogError>;
    /// Take the tenant's maintenance mark away. A mark that is not there is
    /// left as it was.
    async fn clear_maintenance(&self, tenant: &TenantId) -> Result<(), LogError>;
    /// Register a backup's hold on the tenant's log: while an unexpired
    /// hold stands a reclaim does not delete the prefix. The hold runs out
    /// when `ttl` has passed; a second hold replaces the first.
    async fn hold_backup(
        &self,
        tenant: &TenantId,
        holder: &str,
        ttl: Duration,
    ) -> Result<(), LogError>;
    /// Give the backup hold up. A hold that is not there, or is another
    /// holder's, is left as it was.
    async fn release_backup(&self, tenant: &TenantId, holder: &str) -> Result<(), LogError>;
    /// Whether an unexpired backup hold stands on the tenant's log.
    async fn backup_held(&self, tenant: &TenantId) -> Result<bool, LogError>;

    /// Install a baseline: a sealed run of records replacing positions 1
    /// through `baseline.through`. Atomic: either the baseline in force is
    /// the new one or the one before it was; durable when it returns. A
    /// baseline already held is replaced. Afterwards a read by position
    /// answers the baseline's records first, then those after `through`.
    async fn install_baseline(
        &self,
        tenant: &TenantId,
        baseline: &Baseline,
    ) -> Result<(), LogError>;
    /// The baseline the tenant's log holds now, and where it reaches.
    async fn baseline(&self, tenant: &TenantId) -> Result<Option<BaselineInfo>, LogError>;
    /// The records of the baseline `id`, as they were installed; `None`
    /// when the log holds no baseline of that name.
    async fn baseline_records(
        &self,
        tenant: &TenantId,
        id: &str,
    ) -> Result<Option<Vec<SealedRecord>>, LogError>;
    /// Delete the original records at positions up to `through`. Only when
    /// a baseline reaching at least there is held. The call can be made
    /// again to finish; the records after `through` keep their bytes and
    /// their positions.
    async fn delete_prefix(&self, tenant: &TenantId, through: Position) -> Result<(), LogError>;

    /// Where the copies this backend itself keeps of what records hold
    /// stand: the least watermark among them, or none when it keeps none.
    /// A copy behind the log is catching up, never a second authority.
    async fn copy_watermark(&self, _tenant: &TenantId) -> Result<Option<Position>, LogError> {
        Ok(None)
    }
}

/// The name of an upload's place in the content role: derived by the data
/// plane with a key, so it says nothing of the bytes. 64 lowercase hex
/// digits.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UploadSlot(String);

impl UploadSlot {
    /// A slot's name, when it is one.
    pub fn new(name: &str) -> Option<Self> {
        let fits = name.len() == 64
            && name
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
        fits.then(|| Self(name.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A run of bytes on its way into the content role. It appears under its
/// name only when it is finished; dropped unfinished, it leaves nothing
/// under the name.
#[async_trait]
pub trait BlobSink: Send {
    /// The next bytes of the run.
    async fn append(&mut self, bytes: &[u8]) -> Result<(), ContentError>;
    /// Make the run durable and give it its name.
    async fn finish(self: Box<Self>) -> Result<(), ContentError>;
}

/// The content role's port: runs of sealed bytes under names the data plane
/// mints, and the places of uploads in progress. It holds no key, opens
/// nothing and knows no digest, except that it still reads the bytes the
/// programs before this one stored in the clear under their digest.
/// Every method is tenant-scoped.
#[async_trait]
pub trait BlobStore: Send + Sync {
    /// Begin writing the run named `blob`.
    async fn create(
        &self,
        tenant: &TenantId,
        blob: &BlobId,
    ) -> Result<Box<dyn BlobSink>, ContentError>;
    /// How many bytes the run named `blob` holds, if it is there.
    async fn stored_len(
        &self,
        tenant: &TenantId,
        blob: &BlobId,
    ) -> Result<Option<u64>, ContentError>;
    /// At most `len` bytes of the run from `offset`: fewer when the run
    /// ends first. [`ContentError::Missing`] when there is no such run.
    async fn read_at(
        &self,
        tenant: &TenantId,
        blob: &BlobId,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, ContentError>;
    /// Delete the run; deleting what is not there changes nothing.
    async fn remove(&self, tenant: &TenantId, blob: &BlobId) -> Result<(), ContentError>;
    /// Every completed run the tenant holds, with the time it was written,
    /// in name order; a run still being written is not listed.
    async fn list_blobs(
        &self,
        tenant: &TenantId,
    ) -> Result<Vec<(BlobId, SystemTime)>, ContentError>;

    /// Keep `note` as what the upload in `slot` is, making the slot when it
    /// is new. It counts as the sender touching the upload.
    async fn note_upload(
        &self,
        tenant: &TenantId,
        slot: &UploadSlot,
        note: &[u8],
    ) -> Result<(), ContentError>;
    /// What was last kept as the upload in `slot`, if the slot is there.
    async fn upload_note(
        &self,
        tenant: &TenantId,
        slot: &UploadSlot,
    ) -> Result<Option<Vec<u8>>, ContentError>;
    /// The numbers of the parts the slot holds, in order.
    async fn parts(&self, tenant: &TenantId, slot: &UploadSlot) -> Result<Vec<u64>, ContentError>;
    /// Keep `bytes` as part `part`, unless the slot holds that part already:
    /// `true` when these bytes were kept, `false` when another's were there.
    async fn put_part(
        &self,
        tenant: &TenantId,
        slot: &UploadSlot,
        part: u64,
        bytes: &[u8],
    ) -> Result<bool, ContentError>;
    /// The bytes of part `part`, if the slot holds it.
    async fn read_part(
        &self,
        tenant: &TenantId,
        slot: &UploadSlot,
        part: u64,
    ) -> Result<Option<Vec<u8>>, ContentError>;
    /// Drop the slot's parts; its note stays.
    async fn drop_parts(&self, tenant: &TenantId, slot: &UploadSlot) -> Result<(), ContentError>;
    /// Drop the slot whole; dropping what is not there changes nothing.
    async fn drop_upload(&self, tenant: &TenantId, slot: &UploadSlot) -> Result<(), ContentError>;
    /// The slots nobody has touched since before `before`.
    async fn untouched(
        &self,
        tenant: &TenantId,
        before: SystemTime,
    ) -> Result<Vec<UploadSlot>, ContentError>;

    /// How many bytes an earlier program stored in the clear under
    /// `digest`, if it did.
    async fn legacy_len(
        &self,
        tenant: &TenantId,
        digest: &engram_contract::Digest,
    ) -> Result<Option<u64>, ContentError>;
    /// At most `len` of those bytes from `offset`.
    async fn legacy_read(
        &self,
        tenant: &TenantId,
        digest: &engram_contract::Digest,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, ContentError>;
}

/// Media bytes by digest, as the faces and the writer reach them: the data
/// plane's way to the content role. A digest is an address here; which run
/// of sealed bytes it names is the data plane's to know, and the role it
/// keeps holds no digest. Every method is tenant-scoped.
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
    /// The run that holds the bytes of `digest`, when it is a sealed run:
    /// none for bytes an earlier program kept in the clear.
    async fn blob_of(
        &self,
        tenant: &TenantId,
        digest: &engram_contract::Digest,
    ) -> Result<Option<BlobId>, ContentError>;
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
    /// Put what the state holds where it keeps it, so a copy on disk
    /// carries every applied write. A backend whose apply is already on
    /// disk does nothing. It is asked for after an erasure, whose promise
    /// includes the copy on disk.
    async fn settle(&self, _tenant: &TenantId) -> Result<(), StateError> {
        Ok(())
    }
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
    /// Where the passage stands in the commit order: the position of the
    /// record that wrote this version, and the index of the effect in that
    /// record. A backend answers passages of equal score in this order, so
    /// the order of a page does not depend on how it lays its own files out.
    pub written_at: Position,
    /// The index of the effect in the record at `written_at`.
    pub effect_index: u64,
}

/// One change to a tenant's keyword index. An empty passage list only drops.
#[derive(Clone, Debug)]
pub enum IndexOp {
    ReplaceItem {
        item_id: engram_contract::ItemId,
        passages: Vec<PassageDoc>,
    },
    /// An item was erased: drop every document of it, and leave nothing of
    /// it in the backend's own files.
    EraseItem { item_id: engram_contract::ItemId },
}

/// The watermark and analysis a keyword index was built under. Both travel
/// in one store commit with the content.
#[derive(Clone, Debug)]
pub struct IndexMark {
    pub watermark: Position,
    pub fingerprint: String,
    /// The position through which erasures have been cleared out of the
    /// backend's own files. An erasure at `position` is done on this copy
    /// when this is at or past it.
    pub purged: Position,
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
    /// Finish a purge an erasure left due: a backend that clears erased
    /// content out of its own files does so here when the last attempt did
    /// not finish. A backend with no such work does nothing.
    async fn retry_purge(&self, _tenant: &TenantId, _mark: &IndexMark) -> Result<(), IndexError> {
        Ok(())
    }
    /// Leave an empty index at watermark 0 under this fingerprint.
    async fn reset(&self, tenant: &TenantId, fingerprint: &str) -> Result<(), IndexError>;
    /// A page of the passages that match, best score first; passages of
    /// equal score come in the order they were written (the record, then the
    /// effect in it, then where the passage starts in the body). `total`
    /// counts every passage that matches, not the rest of the page.
    async fn search(
        &self,
        tenant: &TenantId,
        query: &KeywordQuery,
    ) -> Result<CandidatePage, IndexError>;
    /// Byte ranges inside `passage` that match the query's terms.
    fn spans(&self, query: &str, passage: &str) -> Vec<(u64, u64)>;
}

#[cfg(test)]
mod tests {
    use super::{
        ContentKey, KeyError, KeyState, KeySubject, MasterKeyError, MasterKeyId, MasterKeys,
        Position, WrappedKey,
    };
    use async_trait::async_trait;
    use engram_contract::ItemId;

    fn master(name: &str) -> MasterKeyId {
        MasterKeyId::new(name).expect("a master key name")
    }

    #[test]
    fn a_destroyed_key_state_equals_only_the_same_mark() {
        let under = master("master-a");
        let other_under = master("master-b");
        let mark = |at: Position, under: Option<MasterKeyId>| KeyState::Destroyed { at, under };
        let at = || Position::from(7u64);
        let other_at = || Position::from(8u64);
        assert_eq!(
            mark(at(), Some(under.clone())),
            mark(at(), Some(under.clone()))
        );
        assert_ne!(
            mark(at(), Some(under.clone())),
            mark(other_at(), Some(under.clone()))
        );
        assert_ne!(mark(at(), Some(under.clone())), mark(at(), None));
        assert_ne!(mark(at(), Some(under)), mark(at(), Some(other_under)));
        assert_eq!(KeyState::Absent, KeyState::Absent);
        assert_ne!(KeyState::Absent, mark(at(), None));
    }

    #[test]
    fn a_wrapped_key_prints_its_length_and_master_not_its_bytes() {
        let wrapped = WrappedKey {
            bytes: vec![0xab; 40],
            under: master("master-a"),
        };
        let shown = format!("{wrapped:?}");
        assert!(shown.contains("WrappedKey"), "{shown}");
        assert!(shown.contains("bytes: 40"), "{shown}");
        assert!(shown.contains("master-a"), "{shown}");
        assert!(!shown.contains("ab"), "{shown}");
    }

    #[test]
    fn key_errors_say_what_went_wrong() {
        let item = ItemId::try_from("0190aaaa-item").expect("an item id");
        let destroyed = KeyError::Destroyed {
            subject: KeySubject::Item(item.clone()),
            at: Position::from(9u64),
        };
        assert_eq!(
            destroyed.to_string(),
            format!(
                "the key of item:{} was destroyed by the erasure at position 9",
                item.as_str()
            )
        );
        assert_eq!(
            KeyError::Io("read failed".to_owned()).to_string(),
            "the key role cannot be used: read failed"
        );
        assert_eq!(
            KeyError::Corrupt("bad header".to_owned()).to_string(),
            "the key role holds something unreadable: bad header"
        );
    }

    struct OneMaster;

    #[async_trait]
    impl MasterKeys for OneMaster {
        fn current(&self) -> MasterKeyId {
            master("master-a")
        }

        async fn wrap(&self, _key: &ContentKey) -> Result<WrappedKey, MasterKeyError> {
            Err(MasterKeyError::Missing(self.current()))
        }

        async fn unwrap(&self, _wrapped: &WrappedKey) -> Result<ContentKey, MasterKeyError> {
            Err(MasterKeyError::Missing(self.current()))
        }
    }

    #[test]
    fn a_source_that_keeps_only_its_current_master_says_so() {
        let source = OneMaster;
        assert_eq!(source.held(), vec![master("master-a")]);
        assert_eq!(source.made_unix(&master("master-a")), None);
    }
}
