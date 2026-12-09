//! Sealing: the one place a log record becomes bytes, and bytes a record.
//!
//! The log role stores sealed records and never looks inside them: a format
//! number, the position, the operation id, the bytes, and a checksum over
//! those bytes. What the bytes mean is decided here, by format number, and
//! nowhere else. Written bytes are never rewritten; a record of an older
//! format is read as it was written.
//!
//! Format 1 is the line the first five runs wrote: the record as compact
//! JSON, carrying its own position, operation id and a checksum over its own
//! re-serialization. A file that keeps such lines keeps no header beside
//! them, so [`SealedRecord::headerless`] frames one from its bytes alone; no
//! checksum was stored beside those bytes, and the record's own vouches for
//! them.

use engram_contract::{Digest, OperationId, Position, TenantId};
use serde::Deserialize;

use crate::ports::{LogError, LogStore};
use crate::record::{LogRecord, sha256_hex};

/// The format this program writes.
pub const WRITTEN_FORMAT: u32 = 1;

/// Why sealed bytes cannot be read as a record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SealError {
    /// The bytes are not what was written: a checksum does not match, or the
    /// record inside disagrees with its envelope.
    Corrupt(String),
    /// A format this program does not know. A newer program wrote it.
    UnknownFormat(u32),
}

impl std::fmt::Display for SealError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Corrupt(detail) => f.write_str(detail),
            Self::UnknownFormat(format) => write!(
                f,
                "the record is in format {format}, which this program does not read; a newer program wrote it"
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

    /// The record these bytes hold, after every check its format has: the
    /// checksum stored beside the bytes when there is one, and for format 1
    /// the record's own checksum, position and operation id against the
    /// envelope's.
    pub fn open(&self) -> Result<LogRecord, SealError> {
        let at = self.position.0;
        if self
            .checksum
            .as_ref()
            .is_some_and(|stored| &digest_of(&self.bytes) != stored)
        {
            return Err(SealError::Corrupt(format!(
                "record {at} fails its checksum"
            )));
        }
        match self.format {
            1 => {
                let record: LogRecord = serde_json::from_slice(&self.bytes).map_err(|error| {
                    SealError::Corrupt(format!("record {at} does not parse: {error}"))
                })?;
                if !record.checksum_matches() {
                    return Err(SealError::Corrupt(format!(
                        "record {at} fails its checksum"
                    )));
                }
                if record.position != at || record.operation_id != self.operation {
                    return Err(SealError::Corrupt(format!(
                        "record {at} disagrees with its envelope"
                    )));
                }
                Ok(record)
            }
            other => Err(SealError::UnknownFormat(other)),
        }
    }

    /// Whether [`SealedRecord::open`] would succeed. A backend may ask this
    /// of its own tail without learning what the bytes mean.
    pub fn intact(&self) -> bool {
        self.open().is_ok()
    }
}

/// Seal a record in the format this program writes. The only way a record
/// becomes bytes.
pub fn seal(record: &LogRecord) -> SealedRecord {
    let bytes = serde_json::to_vec(record).expect("a log record is serializable");
    let checksum = digest_of(&bytes);
    SealedRecord {
        format: WRITTEN_FORMAT,
        position: Position::from(record.position),
        operation: record.operation_id.clone(),
        bytes,
        checksum: Some(checksum),
    }
}

fn digest_of(bytes: &[u8]) -> Digest {
    Digest::try_from(format!("sha256:{}", sha256_hex(bytes)))
        .expect("sha256:<64 hex digits> is a digest")
}

/// The records at positions `from..` (at most `limit`), opened. Each must sit
/// at the position that follows the one before it; a record that does not
/// open, or sits elsewhere, fails the whole read by name.
pub async fn read_opened(
    log: &dyn LogStore,
    tenant: &TenantId,
    from: Position,
    limit: usize,
) -> Result<Vec<LogRecord>, LogError> {
    let first = from.0.max(1);
    let mut records = Vec::new();
    for (sealed, expected) in log
        .read(tenant, from, limit)
        .await?
        .into_iter()
        .zip(first..)
    {
        let found = sealed.position().0;
        if found != expected {
            return Err(LogError::Maintenance(format!(
                "expected the record at {expected}, found {found}"
            )));
        }
        records.push(sealed.open().map_err(|error| match error {
            SealError::Corrupt(detail) => LogError::Corrupt(detail),
            unknown @ SealError::UnknownFormat(_) => LogError::Maintenance(unknown.to_string()),
        })?);
    }
    Ok(records)
}
