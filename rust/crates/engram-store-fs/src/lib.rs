//! File-directory implementations of the log, state and content ports.
//!
//! Layout per tenant: `<root>/<tenant>/log.jsonl`, `log.lock`, `state.json`.
//! Appends are whole lines plus one `sync_all`; the tail is repaired under the
//! writer lock; the snapshot is written to a temporary file and renamed.
//!
//! A record is a complete line: a trailing segment with no newline is a torn
//! append that never committed, and no read counts it. A format-1 line is the
//! record's own bytes with nothing beside them, so the line is handed to the
//! data plane to be framed; this crate never looks inside a record.
//!
//! Per tenant the log keeps a table in memory: where each line starts, which
//! position each operation id was appended at, and how many lines have been
//! checked. The table follows the file as it grows. It is a cache of the
//! file: whenever the file stops agreeing with it, it is built again from the
//! file, so a file changed behind its back costs a rescan, never a wrong
//! answer.
//!
//! Every port method runs its file work on the blocking pool.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use engram_contract::{Digest, OperationId, Position, TenantId};
use engram_data::current::CurrentState;
use engram_data::offset;
use engram_data::ports::{
    ContentError, ContentStore, LogError, LogStore, StateError, StateStore, WriteLock,
};
use engram_data::seal::SealedRecord;
use fs2::FileExt;

/// Run file work on the blocking pool. `lost` names the failure of a task
/// that was cancelled or panicked, in the port's own error type.
async fn off_thread<T, E>(
    lost: fn(String) -> E,
    work: impl FnOnce() -> Result<T, E> + Send + 'static,
) -> Result<T, E>
where
    T: Send + 'static,
    E: Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or_else(|error| Err(lost(format!("the storage task did not finish: {error}"))))
}

/// A tenant id as a directory name, or why it cannot be one.
fn tenant_dir_name(tenant: &TenantId) -> Result<String, String> {
    let name = tenant.to_string();
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!("tenant id `{name}` is not a safe directory name"));
    }
    Ok(name)
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "the signature `map_err` calls with an owned error"
)]
fn log_io(error: std::io::Error) -> LogError {
    LogError::Io(error.to_string())
}

#[derive(Clone, Debug)]
pub struct FileLog {
    files: Arc<LogFiles>,
}

#[derive(Debug)]
struct LogFiles {
    root: PathBuf,
    /// Per tenant log file: what is known about its lines. Each table has
    /// its own lock, so one tenant's append never holds up another's read.
    tables: Mutex<HashMap<PathBuf, Arc<Mutex<LineTable>>>>,
}

/// What is known about the complete lines of one log file.
#[derive(Debug, Default)]
struct LineTable {
    /// The byte offset each complete line starts at.
    starts: Vec<u64>,
    /// The offset just past the last complete line.
    end: u64,
    /// The position each operation id was appended at.
    operations: HashMap<OperationId, u64>,
    /// How many lines, from the first, have passed the tail repair's check.
    verified: usize,
}

impl LineTable {
    /// Bring the table up to a file of `len` bytes.
    ///
    /// A file that is shorter than the table, or whose last known line is no
    /// longer the record it was, has been changed behind the table: the
    /// table is dropped and built again from the first byte. Otherwise only
    /// what follows the last complete line is scanned.
    fn refresh(&mut self, file: &mut File, len: u64) -> std::io::Result<()> {
        if len == self.end {
            return Ok(());
        }
        if len < self.end || !self.last_line_stands(file)? {
            *self = Self::default();
        }
        file.seek(SeekFrom::Start(self.end))?;
        let mut added = Vec::new();
        file.read_to_end(&mut added)?;
        let mut from = 0usize;
        while let Some(newline) = added[from..].iter().position(|byte| *byte == b'\n') {
            let line = &added[from..from + newline];
            self.starts.push(self.end + offset::wire(from));
            let position = offset::wire(self.starts.len());
            if let Ok(record) = SealedRecord::headerless(line.to_vec())
                && let Some(operation) = record.operation()
            {
                self.operations.entry(operation.clone()).or_insert(position);
            }
            from += newline + 1;
        }
        self.end += offset::wire(from);
        Ok(())
    }

    /// Whether the last line the table knows is still, in the file, the
    /// record at that line's position. An empty table has nothing to lose.
    fn last_line_stands(&self, file: &mut File) -> std::io::Result<bool> {
        let Some(&start) = self.starts.last() else {
            return Ok(true);
        };
        let mut line = vec![0u8; offset::bound(self.end - start)];
        file.seek(SeekFrom::Start(start))?;
        if file.read_exact(&mut line).is_err() || line.pop() != Some(b'\n') {
            return Ok(false);
        }
        Ok(SealedRecord::headerless(line)
            .is_ok_and(|record| record.position().0 == offset::wire(self.starts.len())))
    }

    fn head(&self) -> u64 {
        offset::wire(self.starts.len())
    }

    /// A line this process has just appended and synced at the table's end.
    fn note_appended(&mut self, record: &SealedRecord) {
        self.starts.push(self.end);
        self.end += offset::wire(record.bytes().len()) + 1;
        if let Some(operation) = record.operation() {
            self.operations
                .entry(operation.clone())
                .or_insert(record.position().0);
        }
    }

    /// The bytes holding lines `first..first + limit` (zero-based), when the
    /// table has line `first`.
    fn window(&self, first: usize, limit: usize) -> Option<(u64, u64)> {
        let begin = *self.starts.get(first)?;
        let stop = first
            .checked_add(limit)
            .and_then(|after| self.starts.get(after).copied())
            .unwrap_or(self.end);
        Some((begin, stop))
    }
}

/// The lines in `bytes`, each without its newline.
fn lines_of(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
}

impl LogFiles {
    fn tenant_dir(&self, tenant: &TenantId) -> Result<PathBuf, LogError> {
        Ok(self
            .root
            .join(tenant_dir_name(tenant).map_err(LogError::Io)?))
    }

    fn log_path(&self, tenant: &TenantId) -> Result<PathBuf, LogError> {
        Ok(self.tenant_dir(tenant)?.join("log.jsonl"))
    }

    fn ensure_dir(&self, tenant: &TenantId) -> Result<PathBuf, LogError> {
        let dir = self.tenant_dir(tenant)?;
        fs::create_dir_all(&dir).map_err(log_io)?;
        Ok(dir)
    }

    /// Run `action` on the tenant's table, brought up to the file as it is
    /// now, together with the open file and its length. `None` when there is
    /// no log file yet.
    fn with_table<T>(
        &self,
        tenant: &TenantId,
        action: impl FnOnce(&mut LineTable, &mut File, u64) -> Result<T, LogError>,
    ) -> Result<Option<T>, LogError> {
        let path = self.log_path(tenant)?;
        let mut file = match OpenOptions::new().read(true).write(true).open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(log_io(error)),
        };
        let len = file.metadata().map_err(log_io)?.len();
        // A table left half-built by a panic is checked against the file
        // again before it is used, so a poisoned lock costs a rescan.
        let table = Arc::clone(
            self.tables
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(path)
                .or_default(),
        );
        let mut table = table.lock().unwrap_or_else(PoisonError::into_inner);
        table.refresh(&mut file, len).map_err(log_io)?;
        action(&mut table, &mut file, len).map(Some)
    }

    /// Forget what is known about the tenant's file, so the next use scans it.
    fn forget(&self, tenant: &TenantId) -> Result<(), LogError> {
        let path = self.log_path(tenant)?;
        self.tables
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&path);
        Ok(())
    }

    fn head(&self, tenant: &TenantId) -> Result<Position, LogError> {
        let head = self.with_table(tenant, |table, _, _| Ok(table.head()))?;
        Ok(Position::from(head.unwrap_or(0)))
    }

    fn append(
        &self,
        tenant: &TenantId,
        expected: &Position,
        records: &[SealedRecord],
    ) -> Result<Position, LogError> {
        self.ensure_dir(tenant)?;
        let path = self.log_path(tenant)?;
        // Create the file, so the table below has something to open.
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(log_io)?;
        let mut lines = Vec::new();
        for record in records {
            // Format 1 is a line of its own bytes; no other format has a
            // line form yet.
            if record.format() != 1 || record.bytes().contains(&b'\n') {
                return Err(LogError::Corrupt(format!(
                    "a format {} record has no line form in this log",
                    record.format()
                )));
            }
            lines.extend_from_slice(record.bytes());
            lines.push(b'\n');
        }
        let appended = self.with_table(tenant, |table, file, len| {
            let head = table.head();
            if head != expected.0 {
                return Err(LogError::Corrupt(format!(
                    "expected head {}, found {head}",
                    expected.0
                )));
            }
            for (record, position) in records.iter().zip(head + 1..) {
                if record.position().0 != position {
                    return Err(LogError::Corrupt(format!(
                        "record position {} does not follow head {head}",
                        record.position().0
                    )));
                }
            }
            // Bytes after the last complete line are a torn append; writing
            // after them would fuse the two into one corrupt record.
            if len != table.end {
                return Err(LogError::Corrupt(
                    "the log ends in a torn line; repair the tail before appending".to_owned(),
                ));
            }
            file.seek(SeekFrom::End(0)).map_err(log_io)?;
            file.write_all(&lines).map_err(log_io)?;
            file.sync_all().map_err(log_io)?;
            for record in records {
                table.note_appended(record);
            }
            Ok(table.head())
        })?;
        appended
            .map(Position::from)
            .ok_or_else(|| LogError::Io("the log file vanished while appending".to_owned()))
    }

    /// The raw lines at positions `from..` (at most `limit`), by the table.
    fn lines(&self, tenant: &TenantId, from: u64, limit: usize) -> Result<Vec<Vec<u8>>, LogError> {
        let Ok(first) = usize::try_from(from.saturating_sub(1)) else {
            return Ok(Vec::new());
        };
        let lines = self.with_table(tenant, |table, file, _| {
            let Some((begin, stop)) = table.window(first, limit) else {
                return Ok(Vec::new());
            };
            file.seek(SeekFrom::Start(begin)).map_err(log_io)?;
            let mut bytes = Vec::new();
            file.take(stop - begin)
                .read_to_end(&mut bytes)
                .map_err(log_io)?;
            Ok(lines_of(&bytes).map(<[u8]>::to_vec).collect())
        })?;
        Ok(lines.unwrap_or_default())
    }

    fn read(
        &self,
        tenant: &TenantId,
        from: &Position,
        limit: usize,
    ) -> Result<Vec<SealedRecord>, LogError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let first = from.0.max(1);
        let framed: Vec<Option<SealedRecord>> = self
            .lines(tenant, first, limit)?
            .into_iter()
            .map(|line| SealedRecord::headerless(line).ok())
            .collect();
        let in_place = framed.iter().zip(first..).all(|(record, position)| {
            record
                .as_ref()
                .is_some_and(|record| record.position().0 == position)
        });
        if in_place {
            return Ok(framed.into_iter().flatten().collect());
        }
        // A line that is not the record at its position: the table and the
        // file disagree, or the file is damaged. Either way the file is what
        // there is, so the answer comes from scanning it.
        self.forget(tenant)?;
        self.scan(tenant, first, limit)
    }

    /// The records of the file in file order whose position is at least
    /// `from`, at most `limit` of them. A line that does not frame as a
    /// record fails the scan: nothing is skipped.
    fn scan(
        &self,
        tenant: &TenantId,
        from: u64,
        limit: usize,
    ) -> Result<Vec<SealedRecord>, LogError> {
        let bytes = match fs::read(self.log_path(tenant)?) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(log_io(error)),
        };
        // Only complete lines are records: nothing after the last newline.
        let complete = bytes.iter().rposition(|byte| *byte == b'\n').unwrap_or(0);
        let mut records = Vec::new();
        for line in lines_of(&bytes[..complete]) {
            let record = SealedRecord::headerless(line.to_vec())
                .map_err(|error| LogError::Corrupt(error.to_string()))?;
            if record.position().0 >= from && records.len() < limit {
                records.push(record);
            }
        }
        Ok(records)
    }

    fn position_of(
        &self,
        tenant: &TenantId,
        operation: &OperationId,
    ) -> Result<Option<Position>, LogError> {
        let position = self.with_table(tenant, |table, _, _| {
            Ok(table.operations.get(operation).copied())
        })?;
        Ok(position.flatten().map(Position::from))
    }

    /// Drop a torn or unreadable tail and say where the log ends.
    ///
    /// A trailing segment with no newline is a torn write. A last line that
    /// is not the intact record at its position never landed whole: its
    /// effects were never materialized, because the append is the commit
    /// point, so it is dropped and the log ends at the last good record. The
    /// same damage anywhere before the tail is refused, not skipped. Lines
    /// already checked are not checked again.
    fn repair_tail(&self, tenant: &TenantId) -> Result<Position, LogError> {
        self.ensure_dir(tenant)?;
        let repaired = self.with_table(tenant, |table, file, len| {
            if len != table.end {
                file.set_len(table.end).map_err(log_io)?;
                file.sync_all().map_err(log_io)?;
            }
            let Some((begin, stop)) = table.window(table.verified, usize::MAX) else {
                return Ok(table.head());
            };
            file.seek(SeekFrom::Start(begin)).map_err(log_io)?;
            let mut bytes = Vec::new();
            file.take(stop - begin)
                .read_to_end(&mut bytes)
                .map_err(log_io)?;
            let total = table.starts.len();
            for (index, line) in (table.verified..total).zip(lines_of(&bytes)) {
                let intact = SealedRecord::headerless(line.to_vec()).is_ok_and(|record| {
                    record.position().0 == offset::wire(index + 1) && record.intact()
                });
                if intact {
                    table.verified = index + 1;
                    continue;
                }
                if index + 1 != total {
                    return Err(LogError::Maintenance(format!(
                        "log line {} is corrupt and is not the tail",
                        index + 1
                    )));
                }
                file.set_len(table.starts[index]).map_err(log_io)?;
                file.sync_all().map_err(log_io)?;
                // The table is built again from the shortened file.
                let kept = offset::wire(index);
                *table = LineTable::default();
                return Ok(kept);
            }
            Ok(table.head())
        })?;
        Ok(Position::from(repaired.unwrap_or(0)))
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
            .map_err(log_io)?;
        file.lock_exclusive().map_err(log_io)?;
        Ok(Box::new(FileLock { _file: file }))
    }
}

impl FileLog {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            files: Arc::new(LogFiles {
                root: root.into(),
                tables: Mutex::new(HashMap::new()),
            }),
        }
    }

    async fn run<T: Send + 'static>(
        &self,
        tenant: &TenantId,
        work: impl FnOnce(&LogFiles, &TenantId) -> Result<T, LogError> + Send + 'static,
    ) -> Result<T, LogError> {
        let files = Arc::clone(&self.files);
        let tenant = tenant.clone();
        off_thread(LogError::Io, move || work(&files, &tenant)).await
    }
}

struct FileLock {
    _file: File,
}

impl WriteLock for FileLock {}

#[async_trait]
impl LogStore for FileLog {
    async fn head(&self, tenant: &TenantId) -> Result<Position, LogError> {
        self.run(tenant, LogFiles::head).await
    }

    async fn append(
        &self,
        tenant: &TenantId,
        expected: Position,
        records: &[SealedRecord],
    ) -> Result<Position, LogError> {
        let records = records.to_vec();
        self.run(tenant, move |files, tenant| {
            files.append(tenant, &expected, &records)
        })
        .await
    }

    async fn read(
        &self,
        tenant: &TenantId,
        from: Position,
        limit: usize,
    ) -> Result<Vec<SealedRecord>, LogError> {
        self.run(tenant, move |files, tenant| {
            files.read(tenant, &from, limit)
        })
        .await
    }

    async fn position_of(
        &self,
        tenant: &TenantId,
        operation: &OperationId,
    ) -> Result<Option<Position>, LogError> {
        let operation = operation.clone();
        self.run(tenant, move |files, tenant| {
            files.position_of(tenant, &operation)
        })
        .await
    }

    async fn repair_tail(&self, tenant: &TenantId) -> Result<Position, LogError> {
        self.run(tenant, LogFiles::repair_tail).await
    }

    async fn write_lock(&self, tenant: &TenantId) -> Result<Box<dyn WriteLock>, LogError> {
        self.run(tenant, LogFiles::write_lock).await
    }
}

#[derive(Clone, Debug)]
pub struct FileState {
    files: Arc<StateFiles>,
}

#[derive(Debug)]
struct StateFiles {
    root: PathBuf,
}

impl FileState {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            files: Arc::new(StateFiles { root: root.into() }),
        }
    }
}

#[async_trait]
impl StateStore for FileState {
    async fn load(&self, tenant: &TenantId) -> Result<Option<CurrentState>, StateError> {
        let files = Arc::clone(&self.files);
        let tenant = tenant.clone();
        off_thread(StateError::Io, move || files.load(&tenant)).await
    }

    async fn save(&self, tenant: &TenantId, snapshot: &CurrentState) -> Result<(), StateError> {
        let files = Arc::clone(&self.files);
        let tenant = tenant.clone();
        let snapshot = snapshot.clone();
        off_thread(StateError::Io, move || files.save(&tenant, &snapshot)).await
    }
}

impl StateFiles {
    fn path_for(&self, tenant: &TenantId) -> Result<PathBuf, StateError> {
        let name = tenant_dir_name(tenant).map_err(StateError::Io)?;
        Ok(self.root.join(name).join("state.json"))
    }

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

#[derive(Clone, Debug)]
pub struct FileContent {
    files: Arc<ContentFiles>,
}

#[derive(Debug)]
struct ContentFiles {
    root: PathBuf,
}

impl FileContent {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            files: Arc::new(ContentFiles { root: root.into() }),
        }
    }

    async fn run<T: Send + 'static>(
        &self,
        tenant: &TenantId,
        digest: &Digest,
        work: impl FnOnce(&ContentFiles, &TenantId, &Digest) -> Result<T, ContentError> + Send + 'static,
    ) -> Result<T, ContentError> {
        let files = Arc::clone(&self.files);
        let tenant = tenant.clone();
        let digest = digest.clone();
        off_thread(ContentError::Io, move || work(&files, &tenant, &digest)).await
    }
}

#[async_trait]
impl ContentStore for FileContent {
    async fn has(
        &self,
        tenant: &TenantId,
        digest: &Digest,
        size: u64,
    ) -> Result<bool, ContentError> {
        self.run(tenant, digest, move |files, tenant, digest| {
            files.has(tenant, digest, size)
        })
        .await
    }

    async fn put(
        &self,
        tenant: &TenantId,
        digest: &Digest,
        bytes: &[u8],
    ) -> Result<(), ContentError> {
        let bytes = bytes.to_vec();
        self.run(tenant, digest, move |files, tenant, digest| {
            files.put(tenant, digest, &bytes)
        })
        .await
    }

    async fn size(&self, tenant: &TenantId, digest: &Digest) -> Result<Option<u64>, ContentError> {
        self.run(tenant, digest, ContentFiles::size).await
    }

    async fn verify(&self, tenant: &TenantId, digest: &Digest) -> Result<(), ContentError> {
        self.run(tenant, digest, ContentFiles::verify).await
    }

    async fn read_range(
        &self,
        tenant: &TenantId,
        digest: &Digest,
        start: u64,
        end: u64,
    ) -> Result<Vec<u8>, ContentError> {
        self.run(tenant, digest, move |files, tenant, digest| {
            files.read_range(tenant, digest, start, end)
        })
        .await
    }
}

impl ContentFiles {
    fn tenant_dir(&self, tenant: &TenantId) -> Result<PathBuf, ContentError> {
        let name = tenant_dir_name(tenant).map_err(ContentError::Io)?;
        Ok(self.root.join(name).join("content").join("sha256"))
    }

    fn path_for(&self, tenant: &TenantId, digest: &Digest) -> Result<PathBuf, ContentError> {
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

    fn has(&self, tenant: &TenantId, digest: &Digest, size: u64) -> Result<bool, ContentError> {
        Ok(self
            .size(tenant, digest)?
            .is_some_and(|stored| stored == size))
    }

    fn put(&self, tenant: &TenantId, digest: &Digest, bytes: &[u8]) -> Result<(), ContentError> {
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

    fn size(&self, tenant: &TenantId, digest: &Digest) -> Result<Option<u64>, ContentError> {
        let path = self.path_for(tenant, digest)?;
        match fs::metadata(&path) {
            Ok(metadata) => Ok(Some(metadata.len())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(ContentError::Io(error.to_string())),
        }
    }

    fn verify(&self, tenant: &TenantId, digest: &Digest) -> Result<(), ContentError> {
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
        digest: &Digest,
        start: u64,
        end: u64,
    ) -> Result<Vec<u8>, ContentError> {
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
