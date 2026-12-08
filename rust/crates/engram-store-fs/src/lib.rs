//! File-directory implementations of the log and state ports.
//!
//! Layout per tenant: `<root>/<tenant>/log.jsonl`, `log.lock`, `state.json`.
//! Appends are one line plus `sync_all`; the tail is repaired under the
//! writer lock; the snapshot is written to a temporary file and renamed.
//!
//! A record is a complete line: a trailing segment with no newline is a torn
//! append that never committed, and no read counts it. Reading by position
//! seeks through a table of where each line starts, kept per tenant and
//! brought up to the file's length before each read; every record it returns
//! is checked to sit at the position asked for, and anything the table cannot
//! answer for certain is answered by scanning the file.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};

use engram_contract::{OperationId, Position, Receipt, TenantId};
use engram_data::current::CurrentState;
use engram_data::offset;
use engram_data::ports::{Fingerprint, LogError, LogStore, StateError, StateStore, WriteLock};
use engram_data::record::LogRecord;
use fs2::FileExt;

#[derive(Debug)]
pub struct FileLog {
    root: PathBuf,
    /// Per tenant: where each complete line of its log starts.
    lines: Mutex<HashMap<PathBuf, LineTable>>,
}

/// The byte offset of every complete line in a log file, and the offset just
/// past the last one.
#[derive(Debug, Default)]
struct LineTable {
    starts: Vec<u64>,
    end: u64,
}

impl LineTable {
    /// Bring the table up to a file of `len` bytes: scan only what follows the
    /// last complete line, or everything again when the file is shorter.
    /// Bytes appended after `len` was taken are scanned too; they are lines
    /// all the same.
    fn refresh(&mut self, file: &mut File, len: u64) -> std::io::Result<()> {
        if len < self.end {
            *self = Self::default();
        }
        if len == self.end {
            return Ok(());
        }
        file.seek(SeekFrom::Start(self.end))?;
        let mut added = Vec::new();
        file.read_to_end(&mut added)?;
        let mut start = self.end;
        for (at, byte) in added.iter().enumerate() {
            if *byte == b'\n' {
                self.starts.push(start);
                start = self.end + offset::wire(at) + 1;
            }
        }
        self.end = start;
        Ok(())
    }

    /// The bytes holding lines `first..first + limit`, when the table has
    /// line `first`.
    fn window(&self, first: usize, limit: usize) -> Option<(u64, u64)> {
        let begin = *self.starts.get(first)?;
        let stop = first
            .checked_add(limit)
            .and_then(|after| self.starts.get(after).copied())
            .unwrap_or(self.end);
        Some((begin, stop))
    }
}

impl FileLog {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            lines: Mutex::new(HashMap::new()),
        }
    }

    fn tenant_dir(&self, tenant: &TenantId) -> Result<PathBuf, LogError> {
        let name = tenant.to_string();
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(LogError::Io(format!(
                "tenant id `{name}` is not a safe directory name"
            )));
        }
        Ok(self.root.join(name))
    }

    fn log_path(&self, tenant: &TenantId) -> Result<PathBuf, LogError> {
        Ok(self.tenant_dir(tenant)?.join("log.jsonl"))
    }

    fn ensure_dir(&self, tenant: &TenantId) -> Result<PathBuf, LogError> {
        let dir = self.tenant_dir(tenant)?;
        fs::create_dir_all(&dir).map_err(|error| LogError::Io(error.to_string()))?;
        Ok(dir)
    }

    fn records(&self, tenant: &TenantId) -> Result<Vec<LogRecord>, LogError> {
        let path = self.log_path(tenant)?;
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(LogError::Io(error.to_string())),
        };
        // Only complete lines are records: nothing after the last newline.
        let complete = bytes.iter().rposition(|byte| *byte == b'\n').unwrap_or(0);
        let text = String::from_utf8_lossy(&bytes[..complete]);
        let mut records = Vec::new();
        for line in text.split('\n') {
            if line.is_empty() {
                continue;
            }
            let record = serde_json::from_str::<LogRecord>(line).map_err(|error| {
                LogError::Corrupt(format!("a log line does not parse: {error}"))
            })?;
            records.push(record);
        }
        Ok(records)
    }

    /// Records `from..` (at most `limit`) through the line table: `None` when
    /// the table cannot answer for certain, because the window starts past
    /// its last line or a line there is not the record at its position.
    fn read_by_offset(
        &self,
        tenant: &TenantId,
        from: u64,
        limit: usize,
    ) -> Result<Option<Vec<LogRecord>>, LogError> {
        let path = self.log_path(tenant)?;
        // A file that will not open is the scan's to report: absent is empty,
        // anything else an error.
        let Ok(mut file) = File::open(&path) else {
            return Ok(None);
        };
        let len = file
            .metadata()
            .map_err(|error| LogError::Io(error.to_string()))?
            .len();
        let Ok(first) = usize::try_from(from.saturating_sub(1)) else {
            return Ok(None);
        };
        let window = {
            // A table left half-built by a panic is still checked line by
            // line below, so a poisoned lock costs nothing but a rescan.
            let mut tables = self.lines.lock().unwrap_or_else(PoisonError::into_inner);
            let table = tables.entry(path).or_default();
            table
                .refresh(&mut file, len)
                .map_err(|error| LogError::Io(error.to_string()))?;
            table.window(first, limit)
        };
        let Some((begin, stop)) = window else {
            return Ok(None);
        };
        file.seek(SeekFrom::Start(begin))
            .map_err(|error| LogError::Io(error.to_string()))?;
        let mut bytes = Vec::new();
        file.take(stop - begin)
            .read_to_end(&mut bytes)
            .map_err(|error| LogError::Io(error.to_string()))?;
        let mut records = Vec::new();
        for (expected, line) in (from.max(1)..).zip(bytes.split(|byte| *byte == b'\n')) {
            if line.is_empty() {
                break;
            }
            match serde_json::from_slice::<LogRecord>(line) {
                Ok(record) if record.position == expected => records.push(record),
                _ => return Ok(None),
            }
        }
        Ok(Some(records))
    }
}

struct FileLock {
    _file: File,
}

impl WriteLock for FileLock {}

impl LogStore for FileLog {
    fn head(&self, tenant: &TenantId) -> Result<Position, LogError> {
        Ok(Position::from(offset::wire(self.records(tenant)?.len())))
    }

    fn append(
        &self,
        tenant: &TenantId,
        expected: Position,
        record: &LogRecord,
    ) -> Result<Position, LogError> {
        self.ensure_dir(tenant)?;
        let head = self.head(tenant)?;
        if head.0 != expected.0 {
            return Err(LogError::Corrupt(format!(
                "expected head {}, found {}",
                expected.0, head.0
            )));
        }
        if record.position != head.0 + 1 {
            return Err(LogError::Corrupt(format!(
                "record position {} does not follow head {}",
                record.position, head.0
            )));
        }
        let path = self.log_path(tenant)?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(&path)
            .map_err(|error| LogError::Io(error.to_string()))?;
        // Reads skip a torn last line, so the head above does not see one;
        // writing after it would fuse the two into one corrupt record.
        if ends_torn(&mut file).map_err(|error| LogError::Io(error.to_string()))? {
            return Err(LogError::Corrupt(
                "the log ends in a torn line; repair the tail before appending".to_owned(),
            ));
        }
        let mut line =
            serde_json::to_string(record).map_err(|error| LogError::Io(error.to_string()))?;
        line.push('\n');
        file.write_all(line.as_bytes())
            .map_err(|error| LogError::Io(error.to_string()))?;
        file.sync_all()
            .map_err(|error| LogError::Io(error.to_string()))?;
        Ok(Position::from(record.position))
    }

    fn read(
        &self,
        tenant: &TenantId,
        from: Position,
        limit: usize,
    ) -> Result<Vec<LogRecord>, LogError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        if let Some(records) = self.read_by_offset(tenant, from.0, limit)? {
            return Ok(records);
        }
        let mut out = Vec::new();
        for record in self.records(tenant)? {
            if record.position >= from.0 && out.len() < limit {
                out.push(record);
            }
        }
        Ok(out)
    }

    fn receipt(
        &self,
        tenant: &TenantId,
        operation: &OperationId,
    ) -> Result<Option<(Fingerprint, Receipt)>, LogError> {
        for record in self.records(tenant)? {
            if record.operation_id.as_ref() == Some(operation) {
                return Ok(Some((record.fingerprint, record.receipt)));
            }
        }
        Ok(None)
    }

    fn repair_tail(&self, tenant: &TenantId) -> Result<Position, LogError> {
        self.ensure_dir(tenant)?;
        let path = self.log_path(tenant)?;
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Position::from(0u64));
            }
            Err(error) => return Err(LogError::Io(error.to_string())),
        };

        // Drop a trailing segment that has no newline: a torn write.
        let valid_end = match bytes.iter().rposition(|byte| *byte == b'\n') {
            Some(index) => index + 1,
            None => 0,
        };
        if valid_end != bytes.len() {
            let file = OpenOptions::new()
                .write(true)
                .open(&path)
                .map_err(|error| LogError::Io(error.to_string()))?;
            file.set_len(offset::wire(valid_end))
                .map_err(|error| LogError::Io(error.to_string()))?;
            file.sync_all()
                .map_err(|error| LogError::Io(error.to_string()))?;
        }

        let text = String::from_utf8_lossy(&bytes[..valid_end]);
        let lines: Vec<&str> = text.split('\n').filter(|line| !line.is_empty()).collect();
        let mut count = 0u64;
        for (index, line) in lines.iter().enumerate() {
            let parsed = serde_json::from_str::<LogRecord>(line);
            let valid = match &parsed {
                Ok(record) => record.checksum_matches() && record.position == count + 1,
                Err(_) => false,
            };
            if valid {
                count += 1;
                continue;
            }
            let is_last = index + 1 == lines.len();
            if !is_last {
                return Err(LogError::Maintenance(format!(
                    "log line {} is corrupt and is not the tail",
                    index + 1
                )));
            }
            // The tail record is unreadable: drop it so the log ends at the
            // last good record. Its effects were never materialized because
            // the append is the commit point and this record never landed
            // intact.
            let keep = offset_of_line(&bytes[..valid_end], index);
            let file = OpenOptions::new()
                .write(true)
                .open(&path)
                .map_err(|error| LogError::Io(error.to_string()))?;
            file.set_len(offset::wire(keep))
                .map_err(|error| LogError::Io(error.to_string()))?;
            file.sync_all()
                .map_err(|error| LogError::Io(error.to_string()))?;
            break;
        }
        Ok(Position::from(count))
    }

    fn write_lock(&self, tenant: &TenantId) -> Result<Box<dyn WriteLock>, LogError> {
        let dir = self.ensure_dir(tenant)?;
        let path = dir.join("log.lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|error| LogError::Io(error.to_string()))?;
        file.lock_exclusive()
            .map_err(|error| LogError::Io(error.to_string()))?;
        Ok(Box::new(FileLock { _file: file }))
    }
}

/// Whether a non-empty file's last byte is not a newline.
fn ends_torn(file: &mut File) -> std::io::Result<bool> {
    if file.metadata()?.len() == 0 {
        return Ok(false);
    }
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0u8; 1];
    file.read_exact(&mut last)?;
    Ok(last[0] != b'\n')
}

fn offset_of_line(bytes: &[u8], line_index: usize) -> usize {
    let mut seen = 0usize;
    let mut offset = 0usize;
    for (index, byte) in bytes.iter().enumerate() {
        if *byte == b'\n' {
            if seen == line_index {
                return offset;
            }
            seen += 1;
            offset = index + 1;
        }
    }
    offset
}

#[derive(Debug)]
pub struct FileState {
    root: PathBuf,
}

impl FileState {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn path_for(&self, tenant: &TenantId) -> Result<PathBuf, StateError> {
        let name = tenant.to_string();
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(StateError::Io(format!(
                "tenant id `{name}` is not a safe directory name"
            )));
        }
        Ok(self.root.join(name).join("state.json"))
    }
}

impl StateStore for FileState {
    fn load(&self, tenant: &TenantId) -> Result<Option<CurrentState>, StateError> {
        let path = self.path_for(tenant)?;
        let mut text = String::new();
        match File::open(&path) {
            Ok(mut file) => {
                file.read_to_string(&mut text)
                    .map_err(|error| StateError::Io(error.to_string()))?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(StateError::Io(error.to_string())),
        }
        let state = serde_json::from_str(&text).map_err(|error| {
            StateError::Corrupt(format!("the snapshot does not parse: {error}"))
        })?;
        Ok(Some(state))
    }

    fn save(&self, tenant: &TenantId, snapshot: &CurrentState) -> Result<(), StateError> {
        let path = self.path_for(tenant)?;
        let dir = path
            .parent()
            .ok_or_else(|| StateError::Io("the snapshot has no directory".to_owned()))?;
        fs::create_dir_all(dir).map_err(|error| StateError::Io(error.to_string()))?;
        let staging = dir.join(format!("state.json.tmp-{}", uuid::Uuid::new_v4()));
        let bytes =
            serde_json::to_vec(snapshot).map_err(|error| StateError::Io(error.to_string()))?;
        {
            let mut file =
                File::create(&staging).map_err(|error| StateError::Io(error.to_string()))?;
            file.write_all(&bytes)
                .map_err(|error| StateError::Io(error.to_string()))?;
            file.sync_all()
                .map_err(|error| StateError::Io(error.to_string()))?;
        }
        fs::rename(&staging, &path).map_err(|error| StateError::Io(error.to_string()))?;
        // Make the rename durable.
        if let Ok(dir_handle) = File::open(dir) {
            let _ = dir_handle.sync_all();
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct FileContent {
    root: PathBuf,
}

impl FileContent {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn tenant_dir(&self, tenant: &TenantId) -> Result<PathBuf, engram_data::ports::ContentError> {
        let name = tenant.to_string();
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(engram_data::ports::ContentError::Io(format!(
                "tenant id `{name}` is not a safe directory name"
            )));
        }
        Ok(self.root.join(name).join("content").join("sha256"))
    }

    fn path_for(
        &self,
        tenant: &TenantId,
        digest: &engram_contract::Digest,
    ) -> Result<PathBuf, engram_data::ports::ContentError> {
        use engram_data::ports::ContentError;
        let hex = digest.to_string();
        let hex = hex
            .strip_prefix("sha256:")
            .filter(|rest| rest.len() == 64 && rest.chars().all(|c| c.is_ascii_hexdigit()))
            .ok_or_else(|| {
                ContentError::Corrupt(format!(
                    "`{}` is not sha256:<hex>",
                    String::from(digest.clone())
                ))
            })?;
        Ok(self.tenant_dir(tenant)?.join(hex))
    }
}

impl engram_data::ports::ContentStore for FileContent {
    fn has(
        &self,
        tenant: &TenantId,
        digest: &engram_contract::Digest,
        size: u64,
    ) -> Result<bool, engram_data::ports::ContentError> {
        Ok(self
            .size(tenant, digest)?
            .is_some_and(|stored| stored == size))
    }

    fn put(
        &self,
        tenant: &TenantId,
        digest: &engram_contract::Digest,
        bytes: &[u8],
    ) -> Result<(), engram_data::ports::ContentError> {
        use engram_data::ports::ContentError;
        let target = self.path_for(tenant, digest)?;
        let computed = format!("sha256:{}", engram_data::record::sha256_hex(bytes));
        if computed != digest.to_string() {
            return Err(ContentError::Corrupt(format!(
                "the bytes digest to {computed}, not {}",
                String::from(digest.clone())
            )));
        }
        if target.exists() {
            let stored = fs::read(&target).map_err(|error| ContentError::Io(error.to_string()))?;
            let stored_digest = format!("sha256:{}", engram_data::record::sha256_hex(&stored));
            return if stored_digest == digest.to_string() {
                Ok(())
            } else {
                Err(ContentError::Corrupt(
                    "the stored bytes disagree with the digest".to_owned(),
                ))
            };
        }
        let dir = target
            .parent()
            .ok_or_else(|| ContentError::Io("the content path has no directory".to_owned()))?;
        fs::create_dir_all(dir).map_err(|error| ContentError::Io(error.to_string()))?;
        let staging = dir.join(format!("tmp-{}", uuid::Uuid::new_v4()));
        {
            let mut file =
                File::create(&staging).map_err(|error| ContentError::Io(error.to_string()))?;
            file.write_all(bytes)
                .map_err(|error| ContentError::Io(error.to_string()))?;
            file.sync_all()
                .map_err(|error| ContentError::Io(error.to_string()))?;
        }
        fs::rename(&staging, &target).map_err(|error| ContentError::Io(error.to_string()))?;
        Ok(())
    }

    fn size(
        &self,
        tenant: &TenantId,
        digest: &engram_contract::Digest,
    ) -> Result<Option<u64>, engram_data::ports::ContentError> {
        let path = self.path_for(tenant, digest)?;
        match fs::metadata(&path) {
            Ok(metadata) => Ok(Some(metadata.len())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(engram_data::ports::ContentError::Io(error.to_string())),
        }
    }

    fn verify(
        &self,
        tenant: &TenantId,
        digest: &engram_contract::Digest,
    ) -> Result<(), engram_data::ports::ContentError> {
        use engram_data::ports::ContentError;
        let path = self.path_for(tenant, digest)?;
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(ContentError::Missing);
            }
            Err(error) => return Err(ContentError::Io(error.to_string())),
        };
        let computed = format!("sha256:{}", engram_data::record::sha256_hex(&bytes));
        if computed == digest.to_string() {
            Ok(())
        } else {
            Err(ContentError::Corrupt(format!(
                "the bytes digest to {computed}, not {}",
                String::from(digest.clone())
            )))
        }
    }

    fn read_range(
        &self,
        tenant: &TenantId,
        digest: &engram_contract::Digest,
        start: u64,
        end: u64,
    ) -> Result<Vec<u8>, engram_data::ports::ContentError> {
        use engram_data::ports::ContentError;
        if start > end {
            return Err(ContentError::InvalidRange(format!(
                "start {start} is after end {end}"
            )));
        }
        let path = self.path_for(tenant, digest)?;
        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(ContentError::Missing);
            }
            Err(error) => return Err(ContentError::Io(error.to_string())),
        };
        let length = end - start + 1;
        let mut buffer = vec![0u8; usize::try_from(length).unwrap_or(0)];
        file.seek(std::io::SeekFrom::Start(start))
            .map_err(|error| ContentError::Io(error.to_string()))?;
        file.read_exact(&mut buffer)
            .map_err(|error| ContentError::Io(error.to_string()))?;
        Ok(buffer)
    }
}
