//! File-directory implementations of the log, state and content ports.
//!
//! Layout per tenant: `<root>/<tenant>/log.jsonl`, `log.lock`, `log.lease`,
//! `state.json`. Appends are whole lines plus one `sync_all`; the tail is
//! repaired by the lease holder. Current state lives in memory; `state.json`
//! is its checkpoint, written to a temporary file and renamed, never on the
//! commit path.
//!
//! The writer's lease is an exclusive lock on `log.lock`, held for as long
//! as the lease is, plus the epoch in `log.lease`. The lock is what keeps a
//! second process out, and the operating system drops it when its holder
//! dies; the epoch only grows, across holders and across restarts. A lease
//! another process holds cannot be taken over while that process lives,
//! whatever its expiry says: this backend serves one process.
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

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write as _};
use std::ops::Bound;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use engram_contract::{Digest, OperationId, Position, TenantId};
use engram_data::composition::{BackendDeclaration, Guarantee, Role};
use engram_data::offset;
use engram_data::ports::{
    AcquireError, Applied, ContentError, ContentStore, Direction, KeyRange, Lease, LogError,
    LogStore, StateError, StateStore, StateView, Write,
};
use engram_data::seal::SealedRecord;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use tokio::sync::{OwnedRwLockReadGuard, RwLock};

/// What this backend says about itself. It takes the log, the state and the
/// content of a deployment that lives in one directory and one process.
pub const DECLARATION: BackendDeclaration = BackendDeclaration {
    kind: "file",
    roles: &[Role::Log, Role::State, Role::Content],
    guarantees: &[
        Guarantee::AtomicAppend,
        Guarantee::TotalOrder,
        Guarantee::UniquePosition,
        Guarantee::EpochLease,
        Guarantee::RecordsVerbatim,
        Guarantee::AtomicApply,
        Guarantee::ConsistentView,
        Guarantee::OrderedScan,
        Guarantee::Resettable,
        Guarantee::WriteOnceByDigest,
        Guarantee::VerifiedRead,
        Guarantee::MissingAndCorruptDistinct,
        Guarantee::RangeRead,
    ],
    capabilities: &[],
    // The state is a table in this process's memory, and the lease is a
    // lock a second process cannot take over.
    shared_across_processes: false,
    conformance: &[Role::Log, Role::State, Role::Content],
};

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
    /// The leases held through this handle, by tenant directory.
    leases: Mutex<HashMap<PathBuf, HeldLease>>,
}

/// A lease held through this handle. The lock on `log.lock` lives exactly
/// as long as this does.
#[derive(Debug)]
struct HeldLease {
    lease: Lease,
    lock: File,
}

/// Whether a lease on disk is held or was given up.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Standing {
    Held,
    Released,
}

/// `log.lease` as it is written.
#[derive(Default, Serialize, Deserialize)]
struct LeaseFile {
    epoch: u64,
    holder: String,
    /// When the lease runs out, in milliseconds since the Unix epoch.
    expires_ms: u64,
    released: bool,
}

impl LeaseFile {
    /// What the tenant's lease file says. A file that is missing or does not
    /// parse says nothing: no lease was ever granted that left a trace.
    fn read(dir: &std::path::Path) -> Self {
        fs::read(dir.join("log.lease"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// Replace the tenant's lease file: a temporary file, synced, renamed.
    fn write(dir: &std::path::Path, lease: &Lease, standing: Standing) -> Result<(), LogError> {
        let since_epoch = lease
            .expires()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let file = Self {
            epoch: lease.epoch(),
            holder: lease.holder().to_owned(),
            expires_ms: u64::try_from(since_epoch.as_millis()).unwrap_or(u64::MAX),
            released: standing == Standing::Released,
        };
        let bytes = serde_json::to_vec(&file).expect("a lease file is serializable");
        let staging = dir.join(format!("log.lease.tmp-{}", uuid::Uuid::new_v4()));
        {
            let mut staged = File::create(&staging).map_err(log_io)?;
            staged.write_all(&bytes).map_err(log_io)?;
            staged.sync_all().map_err(log_io)?;
        }
        fs::rename(&staging, dir.join("log.lease")).map_err(log_io)
    }

    fn expires(&self) -> SystemTime {
        UNIX_EPOCH + Duration::from_millis(self.expires_ms)
    }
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
        lease: &Lease,
        expected: &Position,
        records: &[SealedRecord],
    ) -> Result<Position, LogError> {
        let dir = self.ensure_dir(tenant)?;
        // The leases stay locked until the records are synced: the check and
        // the append are one step to anyone else asking for the lease.
        let leases = self.leases.lock().unwrap_or_else(PoisonError::into_inner);
        if !leases
            .get(&dir)
            .is_some_and(|held| held.lease.same_grant(lease))
        {
            return Err(LogError::NotWriter);
        }
        // A torn tail left by an append that failed is dropped first.
        self.repair_tail(tenant)?;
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

    /// The lock file's handle, exclusively locked, or `None` when another
    /// handle or another process holds the lock.
    fn lock(dir: &std::path::Path) -> Result<Option<File>, LogError> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.join("log.lock"))
            .map_err(log_io)?;
        match file.try_lock_exclusive() {
            Ok(()) => Ok(Some(file)),
            Err(error) if error.kind() == fs2::lock_contended_error().kind() => Ok(None),
            Err(error) => Err(log_io(error)),
        }
    }

    fn acquire(
        &self,
        tenant: &TenantId,
        holder: &str,
        ttl: Duration,
    ) -> Result<Lease, AcquireError> {
        let dir = self.ensure_dir(tenant).map_err(AcquireError::Log)?;
        let now = SystemTime::now();
        let mut leases = self.leases.lock().unwrap_or_else(PoisonError::into_inner);
        let lock = match leases.remove(&dir) {
            Some(held) if held.lease.expires() > now => {
                // Unexpired: the holder's own lease as it is, a refusal to
                // anyone else.
                let lease = held.lease.clone();
                leases.insert(dir, held);
                return if lease.holder() == holder {
                    Ok(lease)
                } else {
                    Err(AcquireError::Held {
                        expires: lease.expires(),
                    })
                };
            }
            // Expired, the holder's own or another's: the lock carries over
            // into the new epoch.
            Some(held) => held.lock,
            None => match Self::lock(&dir).map_err(AcquireError::Log)? {
                Some(lock) => lock,
                None => {
                    return Err(AcquireError::Held {
                        expires: LeaseFile::read(&dir).expires().max(now),
                    });
                }
            },
        };
        let lease = Lease::granted(holder, LeaseFile::read(&dir).epoch + 1, now + ttl);
        LeaseFile::write(&dir, &lease, Standing::Held).map_err(AcquireError::Log)?;
        // The new holder starts from a log that ends in a whole record.
        self.repair_tail(tenant).map_err(AcquireError::Log)?;
        leases.insert(
            dir,
            HeldLease {
                lease: lease.clone(),
                lock,
            },
        );
        Ok(lease)
    }

    fn renew(&self, tenant: &TenantId, lease: &Lease, ttl: Duration) -> Result<Lease, LogError> {
        let dir = self.tenant_dir(tenant)?;
        let mut leases = self.leases.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(held) = leases
            .get_mut(&dir)
            .filter(|held| held.lease.same_grant(lease))
        else {
            return Err(LogError::NotWriter);
        };
        let renewed = Lease::granted(lease.holder(), lease.epoch(), SystemTime::now() + ttl);
        LeaseFile::write(&dir, &renewed, Standing::Held)?;
        held.lease = renewed.clone();
        Ok(renewed)
    }

    fn release(&self, tenant: &TenantId, lease: &Lease) -> Result<(), LogError> {
        let dir = self.tenant_dir(tenant)?;
        let mut leases = self.leases.lock().unwrap_or_else(PoisonError::into_inner);
        match leases.get(&dir) {
            // Nobody holds a lease through this handle: nothing to release.
            None => Ok(()),
            Some(held) if held.lease.same_grant(lease) => {
                LeaseFile::write(&dir, lease, Standing::Released)?;
                // Dropping the entry drops the lock.
                leases.remove(&dir);
                Ok(())
            }
            Some(_) => Err(LogError::NotWriter),
        }
    }
}

impl FileLog {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            files: Arc::new(LogFiles {
                root: root.into(),
                tables: Mutex::new(HashMap::new()),
                leases: Mutex::new(HashMap::new()),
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

#[async_trait]
impl LogStore for FileLog {
    async fn head(&self, tenant: &TenantId) -> Result<Position, LogError> {
        self.run(tenant, LogFiles::head).await
    }

    async fn acquire(
        &self,
        tenant: &TenantId,
        holder: &str,
        ttl: Duration,
    ) -> Result<Lease, AcquireError> {
        let files = Arc::clone(&self.files);
        let tenant = tenant.clone();
        let holder = holder.to_owned();
        off_thread(
            |lost| AcquireError::Log(LogError::Io(lost)),
            move || files.acquire(&tenant, &holder, ttl),
        )
        .await
    }

    async fn renew(
        &self,
        tenant: &TenantId,
        lease: &Lease,
        ttl: Duration,
    ) -> Result<Lease, LogError> {
        let lease = lease.clone();
        self.run(tenant, move |files, tenant| {
            files.renew(tenant, &lease, ttl)
        })
        .await
    }

    async fn release(&self, tenant: &TenantId, lease: &Lease) -> Result<(), LogError> {
        let lease = lease.clone();
        self.run(tenant, move |files, tenant| files.release(tenant, &lease))
            .await
    }

    async fn append(
        &self,
        tenant: &TenantId,
        lease: &Lease,
        expected: Position,
        records: &[SealedRecord],
    ) -> Result<Position, LogError> {
        let lease = lease.clone();
        let records = records.to_vec();
        self.run(tenant, move |files, tenant| {
            files.append(tenant, &lease, &expected, &records)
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
}

/// The checkpoint format. 4 is current state as an ordered map of keys to
/// values; a checkpoint of any other format is discarded and the state is
/// folded again from the log.
const CHECKPOINT_FORMAT: u32 = 4;
/// The least time between two checkpoints written in the background.
const CHECKPOINT_EVERY: Duration = Duration::from_secs(5);

/// Current state in memory: an ordered map per tenant, rebuilt at startup
/// from the checkpoint in `state.json` and the log records after it.
///
/// The checkpoint is a cache of the map and never the authority. It is not
/// written on the commit path: an apply changes the map and, when a
/// checkpoint is due, hands a copy to the blocking pool. A view holds the
/// tenant's read lock, so an apply waits for the views opened before it.
#[derive(Clone, Debug)]
pub struct FileState {
    files: Arc<StateFiles>,
}

#[derive(Debug)]
struct StateFiles {
    root: PathBuf,
    tenants: Mutex<HashMap<String, Arc<TenantState>>>,
}

#[derive(Debug)]
struct TenantState {
    /// Where the tenant's checkpoint is kept.
    checkpoint: PathBuf,
    table: Arc<RwLock<Table>>,
    /// What the checkpoint on disk holds. Locked across a write, so two
    /// checkpoints never interleave.
    saved: Mutex<Saved>,
}

/// The map and the log position it has been folded through. Values are
/// shared, so a copy for a checkpoint costs the keys, not the values.
#[derive(Clone, Debug, Default)]
struct Table {
    watermark: u64,
    entries: BTreeMap<Vec<u8>, Arc<[u8]>>,
}

#[derive(Debug, Default)]
struct Saved {
    /// The watermark of the checkpoint on disk, when there is one this
    /// program can use.
    watermark: Option<u64>,
    /// When this process last wrote the checkpoint; `None` before it has.
    at: Option<Instant>,
}

/// Whether a checkpoint is written whatever was written before, or only when
/// one is due.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Checkpoint {
    Now,
    WhenDue,
}

/// `state.json` as it is written.
#[derive(Serialize, Deserialize)]
struct CheckpointFile {
    format: u32,
    watermark: u64,
    /// Every key and its value, both in hexadecimal, in key order.
    entries: Vec<(String, String)>,
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "the signature `map_err` takes, so call sites pass it by name"
)]
fn state_io(error: std::io::Error) -> StateError {
    StateError::Io(error.to_string())
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push(char::from(DIGITS[usize::from(byte >> 4)]));
        text.push(char::from(DIGITS[usize::from(byte & 15)]));
    }
    text
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    let digit = |byte: u8| char::from(byte).to_digit(16);
    let (pairs, odd) = text.as_bytes().as_chunks::<2>();
    if !odd.is_empty() {
        return None;
    }
    pairs
        .iter()
        .map(|[high, low]| u8::try_from(digit(*high)? * 16 + digit(*low)?).ok())
        .collect()
}

impl Table {
    /// The table a checkpoint file holds, when this program can use it: one
    /// in another format, or one that does not parse, is no table.
    fn from_checkpoint(bytes: &[u8]) -> Option<Self> {
        #[derive(Deserialize)]
        struct Format {
            format: u32,
        }
        let format: Format = serde_json::from_slice(bytes).ok()?;
        if format.format != CHECKPOINT_FORMAT {
            return None;
        }
        let file: CheckpointFile = serde_json::from_slice(bytes).ok()?;
        let entries = file
            .entries
            .iter()
            .map(|(key, value)| Some((unhex(key)?, Arc::from(unhex(value)?))))
            .collect::<Option<BTreeMap<Vec<u8>, Arc<[u8]>>>>()?;
        Some(Self {
            watermark: file.watermark,
            entries,
        })
    }

    fn to_checkpoint(&self) -> Vec<u8> {
        let file = CheckpointFile {
            format: CHECKPOINT_FORMAT,
            watermark: self.watermark,
            entries: self
                .entries
                .iter()
                .map(|(key, value)| (hex(key), hex(value)))
                .collect(),
        };
        serde_json::to_vec(&file).expect("a checkpoint is serializable")
    }
}

impl TenantState {
    /// Whether a background checkpoint is due: none is being written, and
    /// the last one is old enough.
    fn due(&self) -> bool {
        self.saved
            .try_lock()
            .is_ok_and(|saved| saved.at.is_none_or(|at| at.elapsed() >= CHECKPOINT_EVERY))
    }

    /// Write `table` as the checkpoint: to a temporary file, synced, then
    /// renamed over `state.json`. A table no newer than the checkpoint on
    /// disk is skipped, and so is one that is not due yet.
    fn write_checkpoint(&self, table: &Table, urgency: Checkpoint) -> Result<(), StateError> {
        let mut saved = self.saved.lock().unwrap_or_else(PoisonError::into_inner);
        let stale = saved
            .watermark
            .is_some_and(|on_disk| on_disk >= table.watermark);
        let early = urgency == Checkpoint::WhenDue
            && saved.at.is_some_and(|at| at.elapsed() < CHECKPOINT_EVERY);
        if stale || early {
            return Ok(());
        }
        let dir = self
            .checkpoint
            .parent()
            .ok_or_else(|| StateError::Io("the checkpoint has no directory".to_owned()))?;
        fs::create_dir_all(dir).map_err(state_io)?;
        let staging = dir.join(format!("state.json.tmp-{}", uuid::Uuid::new_v4()));
        {
            let mut file = File::create(&staging).map_err(state_io)?;
            file.write_all(&table.to_checkpoint()).map_err(state_io)?;
            file.sync_all().map_err(state_io)?;
        }
        fs::rename(&staging, &self.checkpoint).map_err(state_io)?;
        // Make the rename durable.
        if let Ok(dir_handle) = File::open(dir) {
            let _ = dir_handle.sync_all();
        }
        *saved = Saved {
            watermark: Some(table.watermark),
            at: Some(Instant::now()),
        };
        Ok(())
    }

    fn forget_checkpoint(&self) -> Result<(), StateError> {
        let mut saved = self.saved.lock().unwrap_or_else(PoisonError::into_inner);
        match fs::remove_file(&self.checkpoint) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(state_io(error)),
        }
        *saved = Saved::default();
        Ok(())
    }
}

impl StateFiles {
    fn known(&self, tenant: &TenantId) -> Option<Arc<TenantState>> {
        self.tenants
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(tenant.as_str())
            .cloned()
    }

    /// The tenant's state, read from its checkpoint the first time it is
    /// asked for. A checkpoint this program cannot use leaves an empty table
    /// at watermark 0, for the log to be folded into again.
    fn open(&self, tenant: &TenantId) -> Result<Arc<TenantState>, StateError> {
        let name = tenant_dir_name(tenant).map_err(StateError::Io)?;
        let mut tenants = self.tenants.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(state) = tenants.get(&name) {
            return Ok(Arc::clone(state));
        }
        let checkpoint = self.root.join(&name).join("state.json");
        let usable = match fs::read(&checkpoint) {
            Ok(bytes) => Table::from_checkpoint(&bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(state_io(error)),
        };
        let saved = Saved {
            watermark: usable.as_ref().map(|table| table.watermark),
            at: None,
        };
        let state = Arc::new(TenantState {
            checkpoint,
            table: Arc::new(RwLock::new(usable.unwrap_or_default())),
            saved: Mutex::new(saved),
        });
        tenants.insert(name, Arc::clone(&state));
        Ok(state)
    }
}

impl FileState {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            files: Arc::new(StateFiles {
                root: root.into(),
                tenants: Mutex::new(HashMap::new()),
            }),
        }
    }

    async fn tenant(&self, tenant: &TenantId) -> Result<Arc<TenantState>, StateError> {
        if let Some(state) = self.files.known(tenant) {
            return Ok(state);
        }
        let files = Arc::clone(&self.files);
        let tenant = tenant.clone();
        off_thread(StateError::Io, move || files.open(&tenant)).await
    }

    /// Write the tenant's checkpoint now, unless the one on disk already
    /// stands at the state's watermark. A process calls this once its state
    /// has caught up with the log and before it serves, so a start always
    /// leaves a checkpoint the next one can start from.
    pub async fn checkpoint(&self, tenant: &TenantId) -> Result<(), StateError> {
        let state = self.tenant(tenant).await?;
        let table = state.table.read().await.clone();
        off_thread(StateError::Io, move || {
            state.write_checkpoint(&table, Checkpoint::Now)
        })
        .await
    }
}

/// One tenant's table, read-locked for as long as the view lives.
struct FileView {
    table: OwnedRwLockReadGuard<Table>,
}

#[async_trait]
impl StateView for FileView {
    fn watermark(&self) -> Position {
        Position::from(self.table.watermark)
    }

    async fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StateError> {
        Ok(self.table.entries.get(key).map(|value| value.to_vec()))
    }

    async fn scan(
        &self,
        range: &KeyRange,
        direction: Direction,
        limit: usize,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, StateError> {
        if range.start >= range.end {
            return Ok(Vec::new());
        }
        let within = self.table.entries.range::<[u8], _>((
            Bound::Included(range.start.as_slice()),
            Bound::Excluded(range.end.as_slice()),
        ));
        let entry = |(key, value): (&Vec<u8>, &Arc<[u8]>)| (key.clone(), value.to_vec());
        Ok(match direction {
            Direction::Ascending => within.take(limit).map(entry).collect(),
            Direction::Descending => within.rev().take(limit).map(entry).collect(),
        })
    }
}

#[async_trait]
impl StateStore for FileState {
    async fn view(&self, tenant: &TenantId) -> Result<Box<dyn StateView>, StateError> {
        let state = self.tenant(tenant).await?;
        let table = Arc::clone(&state.table).read_owned().await;
        Ok(Box::new(FileView { table }))
    }

    async fn apply(
        &self,
        tenant: &TenantId,
        from: Position,
        through: Position,
        writes: &[Write],
    ) -> Result<Applied, StateError> {
        let state = self.tenant(tenant).await?;
        let due = {
            let mut table = state.table.write().await;
            let watermark = table.watermark;
            if through.0 <= watermark {
                return Ok(Applied::Before);
            }
            if from.0 > watermark + 1 {
                return Err(StateError::Gap {
                    watermark: Position::from(watermark),
                });
            }
            if from.0 <= watermark {
                return Err(StateError::Straddles {
                    watermark: Position::from(watermark),
                });
            }
            for write in writes {
                match write {
                    Write::Put(key, value) => {
                        table
                            .entries
                            .insert(key.clone(), Arc::from(value.as_slice()));
                    }
                    Write::Delete(key) => {
                        table.entries.remove(key);
                    }
                }
            }
            table.watermark = through.0;
            state.due().then(|| table.clone())
        };
        if let Some(table) = due {
            // Off the commit path, and not waited for. The checkpoint is a
            // cache: one that fails to write is made up for by the next one,
            // or by the redo of the next start.
            tokio::task::spawn_blocking(move || {
                let _ = state.write_checkpoint(&table, Checkpoint::WhenDue);
            });
        }
        Ok(Applied::Now)
    }

    async fn reset(&self, tenant: &TenantId) -> Result<(), StateError> {
        let state = self.tenant(tenant).await?;
        // The table stays write-locked until the checkpoint is gone, so no
        // view can see an empty table beside an old checkpoint.
        let mut table = Arc::clone(&state.table).write_owned().await;
        *table = Table::default();
        off_thread(StateError::Io, move || state.forget_checkpoint()).await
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
