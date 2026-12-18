//! Sealing: the one place a log record becomes bytes, and bytes a record.
//!
//! The log role stores sealed records and never looks inside them: a format
//! number, the position, the operation id, the bytes, and a checksum over
//! those bytes. What the bytes mean is decided here, by format number, and
//! nowhere else. Written bytes are never rewritten; a record of an older
//! format is read as it was written and becomes a current record on the way
//! out.
//!
//! Format 1 is the line the first releases wrote: the record as compact
//! JSON, carrying its own position, operation id and, as its last field, a
//! checksum over the line with that checksum left empty. A file that keeps
//! such lines keeps no header beside them, so [`SealedRecord::headerless`]
//! frames one from its bytes alone, and the record's own checksum vouches
//! for them.
//!
//! Format 5 seals content: every member that carries what an item was
//! written with -- a path, a payload, a value, a node's key, what an effect
//! put there -- is moved into a piece sealed under that item's key (see
//! [`members`]), and the record that stays in the clear keeps the positions,
//! the identifiers, the kinds and the receipt. A piece is one string: the
//! nonce and the ciphertext. Whose it is and which members it holds follow
//! from what stays in the clear, so it names neither. Format 5 also leaves
//! out what a record says on its own -- the receipt's position, a parent
//! transaction there was none of -- and the fingerprint of a batch asked
//! under no operation id, which nothing compares. The checksum still covers
//! only the bytes that were written, so it is checked without a key; the
//! content is read only by [`open`], which needs one.
//!
//! Format 2 keeps the checksum beside the bytes. A backend with columns
//! stores the five things apart; a backend that keeps one line per record
//! stores [`SealedRecord::line`], one JSON object whose last member is the
//! record's bytes exactly as they were sealed. Formats 3 and 4 keep the
//! same frame; what changed is inside the record: format 3 leaves out the
//! members that hold nothing, and format 4 says of each attribution what
//! kind of party acted and for whom.

use std::collections::{BTreeMap, BTreeSet};

use engram_contract::{Digest, ItemId, OperationId, Position, TenantId, Version};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::cipher::{ContentKey, NONCE_BYTES};
use crate::keyring::{Keyring, KeyringError, Keys};
use crate::ports::{KeySubject, LogError, LogStore};
use crate::record::{
    CanonicalEnvelope, LogRecord, RecordV1, RecordedEffect, SealedLogRecord, Sha256Hex,
    recorded_fingerprint, sha256_hex, upcast,
};

mod base64;
mod members;

/// The format this program writes.
pub const WRITTEN_FORMAT: u32 = 5;

/// How a line that carries its header begins.
const FRAMED: &[u8] = b"{\"format\":";
/// What sits between a line's header and the record's bytes.
const RECORD_KEY: &[u8] = b",\"record\":";

/// The header of a line that keeps a record of format 2 or later. Format 2
/// always wrote the operation id, as null when there was none; from format
/// 3 on a line whose record has none leaves the member out.
#[derive(Serialize, Deserialize)]
struct Header {
    format: u32,
    position: u64,
    operation_id: Option<OperationId>,
    checksum: Digest,
}

/// The header of a line whose record was asked for under no operation id.
#[derive(Serialize)]
struct BareHeader {
    format: u32,
    position: u64,
    checksum: Digest,
}

/// Why sealed bytes cannot be read as a record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SealError {
    /// The bytes are not what was written: a checksum does not match, or the
    /// record inside disagrees with its envelope.
    Corrupt(String),
    /// A format this program does not know. A newer program wrote it.
    UnknownFormat(u32),
    /// The item's key was destroyed: what the record says of it is the
    /// erasure's, and cannot be opened.
    Erased { subject: String, at: u64 },
}

impl std::fmt::Display for SealError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Corrupt(detail) => f.write_str(detail),
            Self::UnknownFormat(format) => write!(
                f,
                "the record is in format {format}, which this program does not read; a newer program wrote it"
            ),
            Self::Erased { subject, at } => write!(
                f,
                "the key of `{subject}` was destroyed by the erasure at position {at}"
            ),
        }
    }
}

/// One record as the log role stores it. A backend keeps these five things
/// and gives them back unchanged.
#[derive(Clone, Debug)]
pub struct SealedRecord {
    format: u32,
    position: Position,
    operation: Option<OperationId>,
    bytes: Vec<u8>,
    /// The checksum stored beside the bytes; `None` for a headerless line,
    /// which was stored with none.
    checksum: Option<Digest>,
}

impl SealedRecord {
    /// A record a backend stored, given back as it was stored.
    pub fn restore(
        format: u32,
        position: Position,
        operation: Option<OperationId>,
        bytes: Vec<u8>,
        checksum: Digest,
    ) -> Self {
        Self {
            format,
            position,
            operation,
            bytes,
            checksum: Some(checksum),
        }
    }

    /// A format-1 record from its bytes alone, for a backend that kept the
    /// bytes and nothing beside them. The position and operation id are the
    /// ones the record carries. Nothing vouches for the bytes until
    /// [`SealedRecord::open`] checks the record's own checksum.
    pub fn headerless(bytes: Vec<u8>) -> Result<Self, SealError> {
        #[derive(Deserialize)]
        struct Frame {
            position: u64,
            operation_id: Option<OperationId>,
        }
        let frame: Frame = serde_json::from_slice(&bytes)
            .map_err(|error| SealError::Corrupt(format!("a log line does not parse: {error}")))?;
        Ok(Self {
            format: 1,
            position: Position::from(frame.position),
            operation: frame.operation_id,
            bytes,
            checksum: None,
        })
    }

    /// A record from the line a one-line-per-record backend kept: a line
    /// with a header is taken apart into the five things it holds, and any
    /// other line is a format 1 record.
    pub fn from_line(line: Vec<u8>) -> Result<Self, SealError> {
        if !line.starts_with(FRAMED) {
            return Self::headerless(line);
        }
        let framed = || SealError::Corrupt("a log line has a header and no record".to_owned());
        let at = find_record_key(&line).ok_or_else(framed)?;
        let Some((b'}', rest)) = line.split_last() else {
            return Err(framed());
        };
        let record = rest.get(at + RECORD_KEY.len()..).ok_or_else(framed)?;
        let mut header = line[..at].to_vec();
        header.push(b'}');
        let header: Header = serde_json::from_slice(&header).map_err(|error| {
            SealError::Corrupt(format!("a log line's header does not parse: {error}"))
        })?;
        Ok(Self {
            format: header.format,
            position: Position::from(header.position),
            operation: header.operation_id,
            bytes: record.to_vec(),
            checksum: Some(header.checksum),
        })
    }

    /// The record as one line, for a backend that keeps a line per record.
    /// A format 1 record is its own bytes, as the first releases wrote it.
    /// Later formats are one JSON object: the header's members, then the
    /// record's bytes unchanged as the last member.
    pub fn line(&self) -> Vec<u8> {
        if self.format == 1 {
            return self.bytes.clone();
        }
        let header = if self.format >= 3 && self.operation.is_none() {
            serde_json::to_vec(&BareHeader {
                format: self.format,
                position: self.position.0,
                checksum: self.checksum(),
            })
        } else {
            serde_json::to_vec(&Header {
                format: self.format,
                position: self.position.0,
                operation_id: self.operation.clone(),
                checksum: self.checksum(),
            })
        };
        let mut line = header.expect("a line header is serializable");
        line.pop();
        line.extend_from_slice(RECORD_KEY);
        line.extend_from_slice(&self.bytes);
        line.push(b'}');
        line
    }

    pub fn format(&self) -> u32 {
        self.format
    }

    pub fn position(&self) -> &Position {
        &self.position
    }

    pub fn operation(&self) -> Option<&OperationId> {
        self.operation.as_ref()
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The checksum over the bytes: the one stored beside them, or for a
    /// headerless line the one they have now.
    pub fn checksum(&self) -> Digest {
        self.checksum
            .clone()
            .unwrap_or_else(|| digest_of(&self.bytes))
    }

    /// Every check these bytes pass without a key: the checksum stored
    /// beside them when there is one, for format 1 the record's own
    /// checksum, and the record's position and operation id against the
    /// envelope's. A record of format 5 comes back with its content still
    /// sealed; one of an older format, which has none, as a record.
    ///
    /// # Errors
    /// [`SealError::Corrupt`] for bytes that are not what was written;
    /// [`SealError::UnknownFormat`] for a format this program does not read.
    pub fn check(&self) -> Result<Checked, SealError> {
        let at = self.position.0;
        let fails = || SealError::Corrupt(format!("record {at} fails its checksum"));
        let unreadable = |error: serde_json::Error| {
            SealError::Corrupt(format!("record {at} does not parse: {error}"))
        };
        if self
            .checksum
            .as_ref()
            .is_some_and(|stored| &digest_of(&self.bytes) != stored)
        {
            return Err(fails());
        }
        match self.format {
            1 => {
                if !vouches_for_itself(&self.bytes) {
                    return Err(fails());
                }
                let old: RecordV1 = serde_json::from_slice(&self.bytes).map_err(unreadable)?;
                let record = upcast(old);
                self.vouches(record).map(Checked::Opened)
            }
            2..=4 => {
                if self.checksum.is_none() {
                    return Err(SealError::Corrupt(format!(
                        "record {at} has no checksum beside it"
                    )));
                }
                let record: LogRecord = serde_json::from_slice(&self.bytes).map_err(unreadable)?;
                self.vouches(record).map(Checked::Opened)
            }
            5 => {
                if self.checksum.is_none() {
                    return Err(SealError::Corrupt(format!(
                        "record {at} has no checksum beside it"
                    )));
                }
                let skeleton: SealedLogRecord =
                    serde_json::from_slice(&self.bytes).map_err(unreadable)?;
                if skeleton.position != at || skeleton.operation_id != self.operation {
                    return Err(SealError::Corrupt(format!(
                        "record {at} disagrees with its envelope"
                    )));
                }
                Ok(Checked::Sealed(skeleton))
            }
            other => Err(SealError::UnknownFormat(other)),
        }
    }

    /// Whether [`SealedRecord::check`] would succeed. A backend may ask this
    /// of its own tail without learning what the bytes mean.
    pub fn intact(&self) -> bool {
        self.check().is_ok()
    }

    /// The record these bytes hold, with its content opened under the
    /// tenant's keys.
    ///
    /// # Errors
    /// [`SealError`] for bytes that are not what was written;
    /// [`KeyringError`] for a key that cannot be had, and for a destroyed
    /// one, which is reported as [`SealError::Erased`] by [`open`].
    pub async fn open(&self, tenant: &TenantId, keyring: &Keyring) -> Result<LogRecord, OpenError> {
        match self.check()? {
            Checked::Opened(record) => Ok(record),
            Checked::Sealed(skeleton) => open_record(self, skeleton, tenant, keyring).await,
        }
    }

    /// The record opened for folding or reading: an item whose key was
    /// destroyed leaves its effects out instead of failing the whole
    /// record, and the format number and the left-out effects are kept
    /// beside it.
    ///
    /// # Errors
    /// As [`SealedRecord::open`], except that a destroyed item's key is
    /// what this opening expects.
    pub async fn open_opened(
        &self,
        tenant: &TenantId,
        keyring: &Keyring,
    ) -> Result<OpenedRecord, OpenError> {
        match self.check()? {
            Checked::Opened(record) => drop_clear_destroyed(record, tenant, keyring).await,
            Checked::Sealed(skeleton) => open_record_dropped(self, skeleton, tenant, keyring).await,
        }
    }

    /// The record as its line would show it, opened: `format`, `position`,
    /// `operation_id` when there is one, `checksum`, and `record` with its
    /// content in place and the members a record of format 4 has: a record
    /// that keeps no fingerprint shows the one its request gives. A piece
    /// whose key was destroyed leaves `{"erased": <position>}` in each place
    /// it held, and in the fingerprint it would have given.
    ///
    /// # Errors
    /// As [`SealedRecord::open`], except that a destroyed key is not one.
    pub async fn opened_line(
        &self,
        tenant: &TenantId,
        keyring: &Keyring,
    ) -> Result<Value, OpenError> {
        let record = match self.check()? {
            Checked::Opened(record) => {
                serde_json::to_value(&record).expect("a log record is serializable")
            }
            Checked::Sealed(skeleton) => {
                let (mut record, erased) =
                    open_pieces(skeleton, tenant, keyring, Destroyed::Marked).await?;
                fingerprint_again(&mut record, &erased)?;
                record
            }
        };
        let mut line = Map::new();
        line.insert("format".to_owned(), Value::from(self.format));
        line.insert("position".to_owned(), Value::from(self.position.0));
        if let Some(operation) = &self.operation {
            line.insert(
                "operation_id".to_owned(),
                serde_json::to_value(operation).expect("an operation id is serializable"),
            );
        }
        line.insert(
            "checksum".to_owned(),
            serde_json::to_value(self.checksum()).expect("a digest is serializable"),
        );
        line.insert("record".to_owned(), record);
        Ok(Value::Object(line))
    }

    /// The record disagrees with the envelope it came in.
    fn vouches(&self, record: LogRecord) -> Result<LogRecord, SealError> {
        if record.position != self.position.0 || record.operation_id != self.operation {
            return Err(SealError::Corrupt(format!(
                "record {} disagrees with its envelope",
                self.position.0
            )));
        }
        Ok(record)
    }
}

/// What a record's bytes check to without a key: the record, when it has
/// no sealed content, or the skeleton it keeps in the clear.
#[derive(Clone, Debug)]
pub enum Checked {
    Opened(LogRecord),
    Sealed(SealedLogRecord),
}

/// A record opened for folding or reading, with what opening could not
/// put back: effects of items whose keys were destroyed are left out of
/// the record and kept here as what stays in the clear.
#[derive(Clone, Debug)]
pub struct OpenedRecord {
    pub record: LogRecord,
    /// For each effect kept in `record.effects`, its index in the record as
    /// written.
    pub effect_indices: Vec<usize>,
    /// The effects left out because the key of their item was destroyed.
    pub erased: Vec<ErasedEffect>,
}

impl OpenedRecord {
    /// A record as it was written, with none of its effects left out: for
    /// a reader that holds the record itself and has not opened it.
    pub fn whole(record: LogRecord) -> Self {
        let effect_indices = (0..record.effects.len()).collect();
        Self {
            record,
            effect_indices,
            erased: Vec::new(),
        }
    }
}

/// One effect left out of an opened record because the key of its item
/// was destroyed: what the record still says about it in the clear.
#[derive(Clone, Debug)]
pub struct ErasedEffect {
    /// The effect's index in the record as written.
    pub index: usize,
    pub item_id: ItemId,
    /// The effect's operation name.
    pub op: String,
    pub version: Option<Version>,
    /// The erasure that destroyed the item's key.
    pub at: Position,
}

/// Why a record could not be opened.
#[derive(Debug)]
pub enum OpenError {
    Seal(SealError),
    Keys(KeyringError),
}

impl From<SealError> for OpenError {
    fn from(error: SealError) -> Self {
        Self::Seal(error)
    }
}

impl From<KeyringError> for OpenError {
    fn from(error: KeyringError) -> Self {
        Self::Keys(error)
    }
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Seal(error) => error.fmt(f),
            Self::Keys(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for OpenError {}

/// Opens records for a backend that keeps a copy of their content and does
/// that work on a blocking thread: the file backend's copy of the texts.
pub trait RecordOpener: Send + Sync + std::fmt::Debug {
    /// The record `sealed` holds, opened under the tenant's keys.
    ///
    /// # Errors
    /// Why it was not opened, as [`SealedRecord::open`] says it.
    fn open(&self, tenant: &TenantId, sealed: &SealedRecord) -> Result<LogRecord, String>;
}

/// The opener a writer gives its log: it opens through the keyring and
/// waits for it on the runtime whose blocking thread calls it.
#[derive(Debug)]
pub struct BlockingOpener {
    keyring: std::sync::Arc<Keyring>,
}

impl BlockingOpener {
    pub fn new(keyring: std::sync::Arc<Keyring>) -> Self {
        Self { keyring }
    }
}

impl RecordOpener for BlockingOpener {
    fn open(&self, tenant: &TenantId, sealed: &SealedRecord) -> Result<LogRecord, String> {
        let runtime = tokio::runtime::Handle::try_current().map_err(|_| {
            format!(
                "record {} is sealed and is opened only on a thread of the runtime",
                sealed.position().0
            )
        })?;
        runtime
            .block_on(sealed.open_opened(tenant, &self.keyring))
            .map(|opened| opened.record)
            .map_err(|error| error.to_string())
    }
}

/// One record's clear shape, with its pieces' members still in it: what
/// the writer reads for the keys a group takes, and then seals.
pub struct Prepared {
    position: u64,
    operation: Option<OperationId>,
    skeleton: Value,
    pieces: BTreeMap<String, members::Piece>,
}

// The skeleton is the whole record; its pieces are named by their owner.
impl std::fmt::Debug for Prepared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Prepared")
            .field("position", &self.position)
            .field("operation", &self.operation)
            .field("pieces", &self.pieces.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl Prepared {
    /// The keys the record's parts take, one per owner, in the order of
    /// their names.
    pub fn owners(&self) -> impl Iterator<Item = &KeySubject> {
        self.pieces.values().map(|piece| &piece.owner)
    }

    /// Seal this record in the format this program writes, with the keys
    /// its owners' parts take. The only way a record becomes bytes.
    ///
    /// # Errors
    /// [`SealError::Erased`] for an item whose key is destroyed, which no
    /// record may be written about; [`SealError::Corrupt`] for a record
    /// whose parts a key does not cover.
    pub fn seal(mut self, tenant: &TenantId, keys: &Keys) -> Result<SealedRecord, SealError> {
        let position = self.position;
        let mut sealed = Vec::new();
        for (name, piece) in self.pieces {
            let key = keys.get(&piece.owner).ok_or_else(|| {
                SealError::Corrupt(format!("no key seals `{name}` of record {position}"))
            })?;
            let mut values = Vec::new();
            for slot in &piece.slots {
                values.push(members::take(&mut self.skeleton, slot).map_err(SealError::Corrupt)?);
            }
            let bound = bound(tenant, &name, position, &piece.pointers());
            sealed.push(Value::String(seal_piece(key, &values, &bound)));
        }
        if let Value::Object(map) = &mut self.skeleton {
            map.insert("sealed".to_owned(), Value::Array(sealed));
        }
        let bytes = serde_json::to_vec(&self.skeleton).expect("a skeleton is serializable");
        let checksum = digest_of(&bytes);
        Ok(SealedRecord {
            format: WRITTEN_FORMAT,
            position: Position::from(position),
            operation: self.operation,
            bytes,
            checksum: Some(checksum),
        })
    }
}

/// The clear shape of a record and its pieces, ready for the group's keys.
///
/// # Errors
/// [`SealError::Corrupt`] for a record whose receipt does not say whose
/// each envelope's content is.
pub fn prepare(record: &LogRecord) -> Result<Prepared, SealError> {
    let mut skeleton = serde_json::to_value(record).expect("a log record is serializable");
    leave_out_what_is_not_kept(&mut skeleton);
    let pieces = members::pieces(&skeleton).map_err(SealError::Corrupt)?;
    Ok(Prepared {
        position: record.position,
        operation: record.operation_id.clone(),
        skeleton,
        pieces,
    })
}

/// Every key sealing `records` takes, across the group: what a writer asks
/// the keyring for before it seals them.
///
/// # Errors
/// [`SealError::Corrupt`] for a record whose receipt does not say whose
/// each envelope's content is.
pub fn owners(records: &[LogRecord]) -> Result<Vec<KeySubject>, SealError> {
    let mut all: Vec<KeySubject> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for record in records {
        for subject in prepare(record)?.owners() {
            if seen.insert(subject.name()) {
                all.push(subject.clone());
            }
        }
    }
    Ok(all)
}

/// Seal a record in the format this program writes, with the keys its
/// owners' parts take. The only way a record becomes bytes.
///
/// # Errors
/// [`SealError::Erased`] for an item whose key is destroyed, which no record
/// may be written about; [`SealError::Corrupt`] for a record whose parts a
/// key does not cover.
pub fn seal(record: &LogRecord, tenant: &TenantId, keys: &Keys) -> Result<SealedRecord, SealError> {
    prepare(record)?.seal(tenant, keys)
}

/// Leave out of a record what format 5 does not keep: the receipt's
/// position, which is the record's; a parent transaction an attribution
/// does not have; and the fingerprint of a batch asked under no operation
/// id, which nothing compares a request with.
fn leave_out_what_is_not_kept(record: &mut Value) {
    let Some(map) = record.as_object_mut() else {
        return;
    };
    if map.get("operation_id").is_none_or(Value::is_null) {
        map.remove("fingerprint");
    }
    if let Some(receipt) = map.get_mut("receipt").and_then(Value::as_object_mut) {
        receipt.remove("position");
    }
    for attribution in attributions(map) {
        if attribution.get("parent_tx").is_some_and(Value::is_null) {
            attribution.remove("parent_tx");
        }
    }
}

/// Put back what [`leave_out_what_is_not_kept`] left out and the record
/// says on its own. The fingerprint stays out.
fn put_back_what_is_not_kept(record: &mut Value, position: u64) {
    let Some(map) = record.as_object_mut() else {
        return;
    };
    if let Some(receipt) = map.get_mut("receipt").and_then(Value::as_object_mut) {
        receipt.insert("position".to_owned(), Value::from(position));
    }
    for attribution in attributions(map) {
        attribution
            .entry("parent_tx".to_owned())
            .or_insert(Value::Null);
    }
}

fn attributions(record: &mut Map<String, Value>) -> impl Iterator<Item = &mut Map<String, Value>> {
    record
        .get_mut("attribution")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object_mut)
}

/// One piece as format 5 writes it: the members' values as a JSON array,
/// sealed under the owner's key, the nonce before the ciphertext, in base64.
fn seal_piece(key: &ContentKey, values: &[Value], bound: &[u8]) -> String {
    let plain = serde_json::to_vec(values).expect("a list of members is serializable");
    let (nonce, data) = key.seal(&plain, bound);
    let mut written = nonce.to_vec();
    written.extend_from_slice(&data);
    base64::encode(&written)
}

/// The `count` values a piece [`seal_piece`] wrote holds.
///
/// # Errors
/// What is wrong with the piece, worded to follow its owner's name.
fn open_piece(
    key: &ContentKey,
    written: &str,
    bound: &[u8],
    count: usize,
) -> Result<Vec<Value>, String> {
    let written = base64::decode(written).ok_or("is not base64")?;
    let (nonce, data) = written
        .split_first_chunk::<NONCE_BYTES>()
        .ok_or("is shorter than its nonce")?;
    let plain = key
        .open(nonce, data, bound)
        .map_err(|_| "does not open under its key".to_owned())?;
    let values: Vec<Value> = serde_json::from_slice(&plain)
        .map_err(|error| format!("is not a list of members: {error}"))?;
    if values.len() != count {
        return Err(format!("holds {} values for {count} members", values.len()));
    }
    Ok(values)
}

/// What a piece's associated data binds: the format, the tenant, whose
/// piece it is, the record's position, and the members it holds -- so a
/// piece moved to another record, another owner or another tenant, or
/// whose record would seal other members, does not open.
fn bound(tenant: &TenantId, name: &str, position: u64, members: &[String]) -> Vec<u8> {
    format!(
        "{WRITTEN_FORMAT}|{}|{name}|{position}|{}",
        tenant.as_str(),
        members.join(",")
    )
    .into_bytes()
}

/// A record of format 5 with its content put back: every piece opened under
/// its owner's key, its members at the pointers it names.
async fn open_record(
    sealed: &SealedRecord,
    skeleton: SealedLogRecord,
    tenant: &TenantId,
    keyring: &Keyring,
) -> Result<LogRecord, OpenError> {
    let position = skeleton.position;
    let (record, _) = open_pieces(skeleton, tenant, keyring, Destroyed::Refused).await?;
    let record: LogRecord = serde_json::from_value(record).map_err(|error| {
        SealError::Corrupt(format!("record {position} does not read opened: {error}"))
    })?;
    sealed.vouches(record).map_err(OpenError::Seal)
}

/// What one effect is about: the item, its version and the operation's
/// name in the record.
fn effect_subject(effect: &RecordedEffect) -> Option<(&ItemId, Option<&Version>, &'static str)> {
    Some(match effect {
        RecordedEffect::PutNode {
            item_id, version, ..
        } => (item_id, Some(version), "put_node"),
        RecordedEffect::DeleteNode {
            item_id, version, ..
        } => (item_id, Some(version), "delete_node"),
        RecordedEffect::PutKeyedNode {
            item_id, version, ..
        } => (item_id, Some(version), "put_keyed_node"),
        RecordedEffect::PutEdge {
            item_id, version, ..
        } => (item_id, Some(version), "put_edge"),
        RecordedEffect::DeleteStructure { item_id, version } => {
            (item_id, Some(version), "delete_structure")
        }
        RecordedEffect::Erase {
            item_id, version, ..
        } => (item_id, Some(version), "erase"),
        RecordedEffect::PutType { .. } => return None,
    })
}

/// A record of an older format has no sealed content: an item whose key was
/// destroyed later still has its effects left out, so a fold from the
/// beginning sees the same state as the one that ran before the erasure.
async fn drop_clear_destroyed(
    record: LogRecord,
    tenant: &TenantId,
    keyring: &Keyring,
) -> Result<OpenedRecord, OpenError> {
    let mut states: BTreeMap<String, Option<Position>> = BTreeMap::new();
    let mut effect_indices = Vec::new();
    let mut erased = Vec::new();
    let mut kept = Vec::with_capacity(record.effects.len());
    for (index, effect) in record.effects.into_iter().enumerate() {
        if let Some((item_id, version, op)) = effect_subject(&effect)
            && op != "erase"
        {
            let name = item_id.as_str().to_owned();
            let destroyed = if let Some(destroyed) = states.get(&name) {
                destroyed.clone()
            } else {
                let destroyed = match keyring
                    .content_key(tenant, &KeySubject::Item(item_id.clone()))
                    .await
                {
                    Err(KeyringError::Destroyed { at, .. }) => Some(at),
                    Ok(_) | Err(KeyringError::Missing(_)) => None,
                    Err(error) => return Err(error.into()),
                };
                states.insert(name, destroyed.clone());
                destroyed
            };
            if let Some(at) = destroyed {
                erased.push(ErasedEffect {
                    index,
                    item_id: item_id.clone(),
                    op: op.to_owned(),
                    version: version.cloned(),
                    at,
                });
                continue;
            }
        }
        effect_indices.push(index);
        kept.push(effect);
    }
    let record = LogRecord {
        effects: kept,
        ..record
    };
    Ok(OpenedRecord {
        record,
        effect_indices,
        erased,
    })
}

/// Open a record of format 5 whose content is partly under destroyed keys:
/// effects of an item whose key was destroyed are dropped, its envelopes
/// keep only their identifier and nothing is opened for them.
async fn open_record_dropped(
    sealed: &SealedRecord,
    skeleton: SealedLogRecord,
    tenant: &TenantId,
    keyring: &Keyring,
) -> Result<OpenedRecord, OpenError> {
    let position = skeleton.position;
    let (mut record, erased_pieces) =
        open_pieces(skeleton, tenant, keyring, Destroyed::Dropped).await?;
    let destroyed = destroyed_items(&erased_pieces)?;
    if destroyed.is_empty() {
        let record: LogRecord = serde_json::from_value(record).map_err(|error| {
            SealError::Corrupt(format!("record {position} does not read opened: {error}"))
        })?;
        let count = record.effects.len();
        let record = sealed.vouches(record).map_err(OpenError::Seal)?;
        return Ok(OpenedRecord {
            record,
            effect_indices: (0..count).collect(),
            erased: Vec::new(),
        });
    }
    leave_out_dropped(&mut record, &destroyed)
        .map_err(|why| SealError::Corrupt(format!("record {position} {why}")))?;
    let (effect_indices, erased) = drop_destroyed_effects(&mut record, &destroyed);
    let record: LogRecord = serde_json::from_value(record).map_err(|error| {
        SealError::Corrupt(format!("record {position} does not read opened: {error}"))
    })?;
    let record = sealed.vouches(record).map_err(OpenError::Seal)?;
    Ok(OpenedRecord {
        record,
        effect_indices,
        erased,
    })
}

/// The items whose keys opening this record found destroyed, by
/// identifier, with the erasure that destroyed each.
fn destroyed_items(
    erased_pieces: &[(String, u64)],
) -> Result<BTreeMap<String, (ItemId, Position)>, OpenError> {
    let mut destroyed = BTreeMap::new();
    for (name, at) in erased_pieces {
        match KeySubject::from_name(name) {
            Some(KeySubject::Item(item)) => {
                destroyed.insert(item.as_str().to_owned(), (item, Position::from(*at)));
            }
            _ => {
                return Err(SealError::Erased {
                    subject: name.clone(),
                    at: *at,
                }
                .into());
            }
        }
    }
    Ok(destroyed)
}

/// What opening leaves of an envelope or an attribution whose item's key
/// was destroyed: no target but the identifier, no payload, no intent.
fn leave_out_dropped(
    record: &mut Value,
    destroyed: &BTreeMap<String, (ItemId, Position)>,
) -> Result<(), String> {
    let settled = members::settled_items(record)?;
    let Some(map) = record.as_object_mut() else {
        return Err("is not an object".to_owned());
    };
    if let Some(Value::Array(batch)) = map.get_mut("batch") {
        for (index, envelope) in batch.iter_mut().enumerate() {
            let Some(Some(item)) = settled.get(index) else {
                continue;
            };
            if !destroyed.contains_key(item.as_str()) {
                continue;
            }
            if let Some(entry) = envelope.as_object_mut() {
                entry.insert(
                    "target".to_owned(),
                    serde_json::json!({"by": "item", "item_id": item.as_str()}),
                );
                entry.insert("payload".to_owned(), Value::Null);
            }
        }
    }
    if let Some(Value::Array(attributions)) = map.get_mut("attribution") {
        for (index, attribution) in attributions.iter_mut().enumerate() {
            let Some(Some(item)) = settled.get(index) else {
                continue;
            };
            if !destroyed.contains_key(item.as_str()) {
                continue;
            }
            if let Some(entry) = attribution.as_object_mut() {
                entry.insert("intent".to_owned(), Value::String(String::new()));
            }
        }
    }
    Ok(())
}

/// The effects a record keeps, and the ones left out because the key of
/// their item was destroyed.
fn drop_destroyed_effects(
    record: &mut Value,
    destroyed: &BTreeMap<String, (ItemId, Position)>,
) -> (Vec<usize>, Vec<ErasedEffect>) {
    let mut effect_indices = Vec::new();
    let mut erased = Vec::new();
    let Some(Value::Array(effects)) = record
        .as_object_mut()
        .and_then(|map| map.get_mut("effects"))
    else {
        return (effect_indices, erased);
    };
    let mut kept = Vec::with_capacity(effects.len());
    for (index, effect) in std::mem::take(effects).into_iter().enumerate() {
        let item = effect.get("item_id").and_then(Value::as_str);
        let op = effect
            .get("op")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if let Some(item) = item.filter(|item| destroyed.contains_key(*item))
            && op != "erase"
        {
            let version = effect
                .get("version")
                .and_then(|value| serde_json::from_value::<Version>(value.clone()).ok());
            let (item_id, at) = destroyed[item].clone();
            erased.push(ErasedEffect {
                index,
                item_id,
                op,
                version,
                at,
            });
            continue;
        }
        effect_indices.push(index);
        kept.push(effect);
    }
    if let Some(Value::Array(effects)) = record
        .as_object_mut()
        .and_then(|map| map.get_mut("effects"))
    {
        *effects = kept;
    }
    (effect_indices, erased)
}

/// What opening does with a piece whose key was destroyed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Destroyed {
    /// The record cannot be opened: [`SealError::Erased`].
    Refused,
    /// Each member the piece held reads `{"erased": <position>}`.
    Marked,
    /// The piece is left out: its owner's effects are dropped by the caller.
    Dropped,
}

/// The record of `skeleton` as JSON, every piece opened and its members put
/// back, and the pieces whose keys were destroyed.
async fn open_pieces(
    skeleton: SealedLogRecord,
    tenant: &TenantId,
    keyring: &Keyring,
    destroyed: Destroyed,
) -> Result<(Value, Vec<(String, u64)>), OpenError> {
    let position = skeleton.position;
    let mut record = serde_json::to_value(&skeleton).expect("a skeleton is serializable");
    if let Value::Object(map) = &mut record {
        map.remove("sealed");
    }
    put_back_what_is_not_kept(&mut record, position);
    let pieces = members::pieces(&record).map_err(SealError::Corrupt)?;
    if pieces.len() != skeleton.sealed.len() {
        return Err(SealError::Corrupt(format!(
            "record {position} has {} pieces where its owners take {}",
            skeleton.sealed.len(),
            pieces.len()
        ))
        .into());
    }
    let mut erased = Vec::new();
    for ((name, piece), written) in pieces.into_iter().zip(&skeleton.sealed) {
        let key = match keyring.content_key(tenant, &piece.owner).await {
            Ok(key) => key,
            Err(KeyringError::Destroyed { at, .. }) if destroyed == Destroyed::Marked => {
                for slot in &piece.slots {
                    members::put_back(&mut record, slot, erased_mark(at.0))
                        .map_err(SealError::Corrupt)?;
                }
                erased.push((name, at.0));
                continue;
            }
            Err(KeyringError::Destroyed { at, .. }) if destroyed == Destroyed::Dropped => {
                erased.push((name, at.0));
                continue;
            }
            Err(KeyringError::Destroyed { at, .. }) => {
                return Err(SealError::Erased {
                    subject: name,
                    at: at.0,
                }
                .into());
            }
            Err(error) => return Err(error.into()),
        };
        let bound = bound(tenant, &name, position, &piece.pointers());
        let values = open_piece(&key, written, &bound, piece.slots.len())
            .map_err(|why| SealError::Corrupt(format!("record {position}: `{name}` {why}")))?;
        for (slot, value) in piece.slots.iter().zip(values) {
            members::put_back(&mut record, slot, value).map_err(SealError::Corrupt)?;
        }
    }
    Ok((record, erased))
}

/// Give an opened record that keeps no fingerprint the one its request
/// has, so the record reads with the members a record of format 4 has. A
/// request a destroyed key sealed gives none: the fingerprint is erased
/// with it.
fn fingerprint_again(record: &mut Value, erased: &[(String, u64)]) -> Result<(), SealError> {
    let Some(map) = record.as_object_mut() else {
        return Ok(());
    };
    if map.contains_key("fingerprint") {
        return Ok(());
    }
    if let Some((_, at)) = erased.first() {
        map.insert("fingerprint".to_owned(), erased_mark(*at));
        return Ok(());
    }
    let position = map.get("position").cloned().unwrap_or(Value::Null);
    let batch: Vec<CanonicalEnvelope> = serde_json::from_value(
        map.get("batch").cloned().unwrap_or(Value::Null),
    )
    .map_err(|error| {
        SealError::Corrupt(format!(
            "record {position} has a batch that does not read: {error}"
        ))
    })?;
    let fingerprint = recorded_fingerprint(&batch).map_err(|refused| {
        SealError::Corrupt(format!(
            "record {position} asks for what the kernel does not read: {}",
            refused.message
        ))
    })?;
    map.insert("fingerprint".to_owned(), Value::String(fingerprint));
    Ok(())
}

/// What stands in an opened record where a destroyed key sealed something:
/// the position of the erasure that destroyed it.
fn erased_mark(at: u64) -> Value {
    let mut mark = Map::new();
    mark.insert("erased".to_owned(), Value::from(at));
    Value::Object(mark)
}

/// Whether a format 1 line carries the checksum of itself. The checksum is
/// the line's last member, and it was taken over the line with that member's
/// value left empty; taking it over the written bytes, with the 64 digits
/// cut out, is the same sum without re-serializing anything.
fn vouches_for_itself(line: &[u8]) -> bool {
    const KEY: &[u8] = b",\"checksum\":\"";
    const CLOSE: &[u8] = b"\"}";
    const DIGITS: usize = 64;
    let Some(cut) = line.len().checked_sub(DIGITS + CLOSE.len()) else {
        return false;
    };
    let (head, rest) = line.split_at(cut);
    let (digits, close) = rest.split_at(DIGITS);
    if !head.ends_with(KEY) || close != CLOSE {
        return false;
    }
    let mut sum = Sha256Hex::default();
    sum.update(head);
    sum.update(CLOSE);
    sum.finish().as_bytes() == digits
}

/// Where the record's bytes begin in a framed line: the first place the
/// record key stands. The scan looks for its first byte alone, so a header
/// with few commas is not compared byte by byte.
fn find_record_key(line: &[u8]) -> Option<usize> {
    let first = RECORD_KEY[0];
    let mut at = 0;
    while at + RECORD_KEY.len() <= line.len() {
        let next = line[at..].iter().position(|byte| *byte == first)? + at;
        if line[next..].starts_with(RECORD_KEY) {
            return Some(next);
        }
        at = next + 1;
    }
    None
}

fn digest_of(bytes: &[u8]) -> Digest {
    Digest::try_from(format!("sha256:{}", sha256_hex(bytes)))
        .expect("sha256:<64 hex digits> is a digest")
}

/// The records at positions `from..` (at most `limit`), opened. Each must sit
/// at the position that follows the one before it; a record that does not
/// open, or sits elsewhere, fails the whole read by name.
/// Whether the record has an effect the keyword index keeps: a put of a
/// text or media item, a deletion of one, or an erasure. A record of
/// format 5 keeps the kind of each effect in the clear, so a record with
/// none of them changes nothing in the index without being opened.
///
/// # Errors
/// [`SealError`] for bytes that are not what was written.
pub fn changes_index(sealed: &SealedRecord) -> Result<bool, OpenError> {
    let kept = |op: &str| matches!(op, "put_node" | "delete_node" | "erase");
    if sealed.format == 5 {
        // Read only the members that say so: the kind of each effect, the
        // position and the operation id. The rest of the skeleton, the
        // sealed pieces among it, needs no parsing to be skipped.
        let at = sealed.position.0;
        if sealed
            .checksum
            .as_ref()
            .is_some_and(|stored| &digest_of(&sealed.bytes) != stored)
        {
            return Err(SealError::Corrupt(format!("record {at} fails its checksum")).into());
        }
        if sealed.checksum.is_none() {
            return Err(
                SealError::Corrupt(format!("record {at} has no checksum beside it")).into(),
            );
        }
        let preview: IndexPreview = serde_json::from_slice(&sealed.bytes)
            .map_err(|error| SealError::Corrupt(format!("record {at} does not parse: {error}")))?;
        if preview.position != at || preview.operation_id != sealed.operation {
            return Err(
                SealError::Corrupt(format!("record {at} disagrees with its envelope")).into(),
            );
        }
        return Ok(preview.effects.iter().any(|effect| kept(&effect.op)));
    }
    match sealed.check()? {
        Checked::Opened(record) => Ok(record.effects.iter().any(|effect| {
            matches!(
                effect,
                RecordedEffect::PutNode { .. }
                    | RecordedEffect::DeleteNode { .. }
                    | RecordedEffect::Erase { .. }
            )
        })),
        Checked::Sealed(skeleton) => Ok(skeleton
            .effects
            .iter()
            .any(|effect| effect.get("op").and_then(Value::as_str).is_some_and(kept))),
    }
}

/// What the keyword index needs from a sealed record of format 5: whose
/// effects it has and which kind each is, beside what the envelope is
/// checked against. Everything else in the skeleton is skipped.
#[derive(Deserialize)]
struct IndexPreview {
    position: u64,
    #[serde(default)]
    operation_id: Option<OperationId>,
    effects: Vec<IndexEffect>,
}

#[derive(Deserialize)]
struct IndexEffect {
    op: String,
}

/// Whether records read from `first` stand where they should: one after
/// another, except where a baseline replaced the prefix, which keeps only
/// some of its positions. A gap is allowed only inside the baseline's reach,
/// which is asked of the log the first time a gap is seen.
async fn in_place(
    log: &dyn LogStore,
    tenant: &TenantId,
    read: &[SealedRecord],
    first: u64,
) -> Result<(), LogError> {
    let mut expected = first;
    let mut reach: Option<u64> = None;
    for sealed in read {
        let found = sealed.position().0;
        if found != expected {
            let through = if let Some(through) = reach {
                through
            } else {
                let through = log
                    .baseline(tenant)
                    .await?
                    .map_or(0, |baseline| baseline.through.0);
                reach = Some(through);
                through
            };
            if found < expected || found - 1 > through {
                return Err(LogError::Maintenance(format!(
                    "expected the record at {expected}, found {found}"
                )));
            }
        }
        expected = found + 1;
    }
    Ok(())
}

/// Open the records from `from` that can change the keyword index and
/// check the others without opening them. Answers the opened records and
/// the position the batch reached, which is `from` when there is none.
///
/// # Errors
/// As [`read_opened`].
pub async fn read_opened_for_index(
    log: &dyn LogStore,
    tenant: &TenantId,
    from: Position,
    limit: usize,
    keyring: &Keyring,
) -> Result<(Vec<OpenedRecord>, u64), LogError> {
    let first = from.0.max(1);
    let mut records = Vec::new();
    let mut last = from.0;
    let failures = |error: OpenError| match error {
        OpenError::Seal(SealError::Corrupt(detail)) => LogError::Corrupt(detail),
        OpenError::Seal(SealError::Erased { .. } | SealError::UnknownFormat(_))
        | OpenError::Keys(_) => LogError::Maintenance(error.to_string()),
    };
    let read = log.read(tenant, from, limit).await?;
    in_place(log, tenant, &read, first).await?;
    for sealed in read {
        last = sealed.position().0;
        if !changes_index(&sealed).map_err(failures)? {
            continue;
        }
        records.push(
            sealed
                .open_opened(tenant, keyring)
                .await
                .map_err(failures)?,
        );
    }
    Ok((records, last))
}

pub async fn read_opened(
    log: &dyn LogStore,
    tenant: &TenantId,
    from: Position,
    limit: usize,
    keyring: &Keyring,
) -> Result<Vec<OpenedRecord>, LogError> {
    let first = from.0.max(1);
    let mut records = Vec::new();
    let read = log.read(tenant, from, limit).await?;
    in_place(log, tenant, &read, first).await?;
    for sealed in read {
        records.push(
            sealed
                .open_opened(tenant, keyring)
                .await
                .map_err(|error| match error {
                    OpenError::Seal(SealError::Corrupt(detail)) => LogError::Corrupt(detail),
                    OpenError::Seal(SealError::Erased { .. } | SealError::UnknownFormat(_))
                    | OpenError::Keys(_) => LogError::Maintenance(error.to_string()),
                })?,
        );
    }
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::{SealedRecord, changes_index, digest_of, find_record_key};
    use engram_contract::{OperationId, Position};

    fn preview(position: u64, operation: Option<&str>, body: &str) -> SealedRecord {
        let operation = operation.map(|name| OperationId::try_from(name).expect("an operation id"));
        let bytes = body.as_bytes().to_vec();
        let checksum = digest_of(&bytes);
        SealedRecord::restore(5, Position::from(position), operation, bytes, checksum)
    }

    #[test]
    fn an_index_preview_says_which_effects_the_index_keeps() {
        let kept = preview(7, None, r#"{"position":7,"effects":[{"op":"put_node"}]}"#);
        assert!(changes_index(&kept).expect("a valid preview"));
        let not_kept = preview(
            7,
            None,
            r#"{"position":7,"effects":[{"op":"put_type"},{"op":"delete_structure"}]}"#,
        );
        assert!(!changes_index(&not_kept).expect("a valid preview"));
        let none = preview(7, None, r#"{"position":7,"effects":[]}"#);
        assert!(!changes_index(&none).expect("a valid preview"));
    }

    #[test]
    fn an_index_preview_that_disagrees_with_its_envelope_is_corrupt() {
        let wrong_position = preview(7, None, r#"{"position":8,"effects":[]}"#);
        assert!(changes_index(&wrong_position).is_err());
        let lacks_operation = preview(7, Some("op-1"), r#"{"position":7,"effects":[]}"#);
        assert!(changes_index(&lacks_operation).is_err());
        let extra_operation = preview(
            7,
            None,
            r#"{"position":7,"operation_id":"op-1","effects":[]}"#,
        );
        assert!(changes_index(&extra_operation).is_err());
    }

    #[test]
    fn a_record_key_is_found_where_the_framed_line_puts_it() {
        for line in [
            br#"{"a":1,"record":2}"#.as_slice(),
            br#"{"a":1,"b":2,"record":3}"#.as_slice(),
        ] {
            let at = line
                .windows(10)
                .position(|window| window == b",\"record\":")
                .expect("the key stands in the line");
            assert_eq!(find_record_key(line), Some(at));
        }
        assert_eq!(find_record_key(br#"{"record""#), None);
    }
}
