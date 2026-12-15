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
//! Format 2 keeps the checksum beside the bytes. A backend with columns
//! stores the five things apart; a backend that keeps one line per record
//! stores [`SealedRecord::line`], one JSON object whose last member is the
//! record's bytes exactly as they were sealed. Formats 3 and 4 keep the
//! same frame; what changed is inside the record: format 3 leaves out the
//! members that hold nothing, and format 4 says of each attribution what
//! kind of party acted and for whom.

use engram_contract::{Digest, OperationId, Position, TenantId};
use serde::{Deserialize, Serialize};

use crate::ports::{LogError, LogStore};
use crate::record::{LogRecord, RecordV1, Sha256Hex, sha256_hex, upcast};

/// The format this program writes.
pub const WRITTEN_FORMAT: u32 = 4;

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

    /// A record from the line a one-line-per-record backend kept: a line
    /// with a header is taken apart into the five things it holds, and any
    /// other line is a format 1 record.
    pub fn from_line(line: Vec<u8>) -> Result<Self, SealError> {
        if !line.starts_with(FRAMED) {
            return Self::headerless(line);
        }
        let framed = || SealError::Corrupt("a log line has a header and no record".to_owned());
        let at = line
            .windows(RECORD_KEY.len())
            .position(|window| window == RECORD_KEY)
            .ok_or_else(framed)?;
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

    /// The record these bytes hold, as a current record, after every check
    /// its format has: the checksum stored beside the bytes when there is
    /// one, for format 1 the record's own checksum, and for every format the
    /// record's position and operation id against the envelope's.
    pub fn open(&self) -> Result<LogRecord, SealError> {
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
        let record = match self.format {
            1 => {
                if !vouches_for_itself(&self.bytes) {
                    return Err(fails());
                }
                let old: RecordV1 = serde_json::from_slice(&self.bytes).map_err(unreadable)?;
                upcast(old)
            }
            2..=4 => {
                if self.checksum.is_none() {
                    return Err(SealError::Corrupt(format!(
                        "record {at} has no checksum beside it"
                    )));
                }
                serde_json::from_slice(&self.bytes).map_err(unreadable)?
            }
            other => return Err(SealError::UnknownFormat(other)),
        };
        if record.position != at || record.operation_id != self.operation {
            return Err(SealError::Corrupt(format!(
                "record {at} disagrees with its envelope"
            )));
        }
        Ok(record)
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
