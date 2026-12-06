//! File-directory implementations of the log and state ports.
//!
//! Layout per tenant: `<root>/<tenant>/log.jsonl`, `log.lock`, `state.json`.
//! Appends are one line plus `sync_all`; the tail is repaired under the
//! writer lock; the snapshot is written to a temporary file and renamed.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::PathBuf;

use engram_contract::{OperationId, Position, Receipt, TenantId};
use engram_data::current::CurrentState;
use engram_data::ports::{Fingerprint, LogError, LogStore, StateError, StateStore, WriteLock};
use engram_data::record::LogRecord;
use fs2::FileExt;

pub struct FileLog {
    root: PathBuf,
}

impl FileLog {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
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
        let text = String::from_utf8_lossy(&bytes);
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
}

struct FileLock {
    _file: File,
}

impl WriteLock for FileLock {}

impl LogStore for FileLog {
    fn head(&self, tenant: &TenantId) -> Result<Position, LogError> {
        Ok(Position::from(self.records(tenant)?.len() as u64))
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
            .open(&path)
            .map_err(|error| LogError::Io(error.to_string()))?;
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
            file.set_len(valid_end as u64)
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
            file.set_len(keep as u64)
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
