//! The log role on files: `log.jsonl`, its table of lines, and the writer's
//! lease on `log.lock` and `log.lease`. The copy of the texts kept as files
//! is brought along from here, after an append and when the lease is taken.

use std::collections::{BTreeSet, HashMap};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use engram_contract::{Digest, OperationId, Position, TenantId};
use engram_data::keys::DEFAULT_DOMAIN;
use engram_data::offset;
use engram_data::ports::{AcquireError, Baseline, BaselineInfo, Lease, LogError, LogStore};
use engram_data::record::LogRecord;
use engram_data::seal::{Checked, RecordOpener, SealedRecord};
use fs2::FileExt;
use serde::{Deserialize, Serialize};

use crate::mirror::{Drift, Mirror, Skipped};
use crate::{off_thread, tenant_dir_name};

#[expect(
    clippy::needless_pass_by_value,
    reason = "the signature `map_err` calls with an owned error"
)]
fn log_io(error: std::io::Error) -> LogError {
    LogError::Io(error.to_string())
}

/// The file a tenant's baseline lives in, under its directory: the head
/// line names the baseline, the lines after it are its records.
const BASELINE: &str = "log.baseline";
/// The file a tenant's maintenance mark lives in.
const MAINTENANCE: &str = "log.maintenance";
/// The file a tenant's backup hold lives in.
const BACKUP: &str = "log.backup";

/// A baseline as it was read: its head and its records.
#[derive(Debug)]
struct HeldBaseline {
    info: BaselineInfo,
    records: Vec<SealedRecord>,
}

/// A baseline file read once, with what told it apart: a file of another
/// length or time is read again.
#[derive(Debug)]
struct ReadBaseline {
    file: FileIdentity,
    len: u64,
    modified: Option<std::time::SystemTime>,
    held: Arc<HeldBaseline>,
}

/// The head line of a baseline file.
#[derive(Serialize, Deserialize)]
struct BaselineMeta {
    id: String,
    through: u64,
    digest: String,
}

#[derive(Serialize, Deserialize)]
struct MarkFile {
    reason: String,
}

#[derive(Serialize, Deserialize)]
struct BackupFile {
    holder: String,
    expires_ms: u64,
}

/// Replace `path` with `bytes` in one step: a staged file, synced, renamed,
/// and the directory synced so the rename itself survives a power cut.
fn atomic_write(path: &std::path::Path, bytes: &[u8]) -> Result<(), LogError> {
    let dir = path
        .parent()
        .ok_or_else(|| LogError::Io("a file with no directory".to_owned()))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let staging = dir.join(format!(".{name}.tmp-{}", uuid::Uuid::new_v4()));
    {
        let mut staged = File::create(&staging).map_err(log_io)?;
        staged.write_all(bytes).map_err(log_io)?;
        staged.sync_all().map_err(log_io)?;
    }
    fs::rename(&staging, path).map_err(log_io)?;
    File::open(dir)
        .and_then(|dir| dir.sync_all())
        .map_err(log_io)
}

fn millis_until(time: SystemTime) -> u64 {
    u64::try_from(
        time.duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(u64::MAX)
}

fn now_millis() -> u64 {
    millis_until(SystemTime::now())
}

#[derive(Clone, Debug)]
pub struct FileLog {
    files: Arc<LogFiles>,
}

/// How many records are folded into the copy of the texts at a time.
const MIRROR_BATCH: usize = 256;

#[derive(Debug)]
struct LogFiles {
    root: PathBuf,
    /// Per tenant log file: what is known about its lines. Each table has
    /// its own lock, so one tenant's append never holds up another's read.
    tables: Mutex<HashMap<PathBuf, Arc<Mutex<LineTable>>>>,
    /// The leases held through this handle, by tenant directory.
    leases: Mutex<HashMap<PathBuf, HeldLease>>,
    /// The copies of the texts kept as files, by tenant directory.
    mirrors: Mutex<HashMap<PathBuf, Arc<Mirror>>>,
    /// What opens a record whose content is sealed, once the process has
    /// keys. Until then the copy of the texts stays where it stands.
    opener: std::sync::OnceLock<Arc<dyn RecordOpener>>,
    /// The baselines read through this handle, by file.
    baselines: Mutex<HashMap<PathBuf, ReadBaseline>>,
}

/// A lease held through this handle. The lock on `log.lock` lives exactly
/// as long as this does.
#[derive(Debug)]
struct HeldLease {
    lease: Lease,
    lock: File,
}

/// `log.lease` as it is written: the epoch that only grows, and who was
/// last granted it until when. Whether the lease is held now is not here;
/// the lock on `log.lock` says that.
#[derive(Default, Serialize, Deserialize)]
struct LeaseFile {
    epoch: u64,
    holder: String,
    /// When the lease runs out, in milliseconds since the Unix epoch.
    expires_ms: u64,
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
    fn write(dir: &std::path::Path, lease: &Lease) -> Result<(), LogError> {
        let since_epoch = lease
            .expires()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let file = Self {
            epoch: lease.epoch(),
            holder: lease.holder().to_owned(),
            expires_ms: u64::try_from(since_epoch.as_millis()).unwrap_or(u64::MAX),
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

/// Which file a path names: a file written in place stays the same file, and
/// one replaced by a rename is another, whatever its length and time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileIdentity {
    device: u64,
    inode: u64,
}

impl FileIdentity {
    fn of(metadata: &Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }
}

/// What is known about the complete lines of one log file.
#[derive(Debug, Default)]
struct LineTable {
    /// The file the table describes; none until it has described one.
    file: Option<FileIdentity>,
    /// When that file was last written, as the table last saw it.
    modified: Option<SystemTime>,
    /// The position before the first line: zero for a log from the first
    /// position on, and the baseline's reach once a prefix is deleted.
    base: u64,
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
    /// Bring the table up to `file` as `metadata` describes it.
    ///
    /// Another file at the path, or the same one written since whose last
    /// known line is no longer there whole, as the record it was, has been
    /// changed behind the table: the table is dropped and built again from
    /// the first byte. Otherwise only what follows the last complete line is
    /// scanned. An empty file starts after `empty_base`.
    fn refresh(
        &mut self,
        file: &mut File,
        metadata: &Metadata,
        empty_base: u64,
    ) -> std::io::Result<()> {
        let (identity, len, modified) = (
            FileIdentity::of(metadata),
            metadata.len(),
            metadata.modified().ok(),
        );
        let written = len != self.end || modified != self.modified;
        if self.file != Some(identity) || (written && !self.last_line_stands(file)?) {
            *self = Self {
                file: Some(identity),
                ..Self::default()
            };
        }
        self.modified = modified;
        if len == 0 {
            self.base = empty_base;
        }
        if len == self.end {
            return Ok(());
        }
        file.seek(SeekFrom::Start(self.end))?;
        let mut added = Vec::new();
        file.read_to_end(&mut added)?;
        let mut from = 0usize;
        while let Some(newline) = added[from..].iter().position(|byte| *byte == b'\n') {
            let line = &added[from..from + newline];
            let start = self.end + offset::wire(from);
            let record = SealedRecord::from_line(line.to_vec()).ok();
            if self.starts.is_empty()
                && let Some(record) = &record
            {
                // The first line of a rebuilt table says where the tail
                // starts: after the prefix a deletion took away.
                self.base = record.position().0.saturating_sub(1);
            }
            self.starts.push(start);
            let position = self.base + offset::wire(self.starts.len());
            if let Some(operation) = record.and_then(|record| record.operation().cloned()) {
                self.operations.entry(operation).or_insert(position);
            }
            from += newline + 1;
        }
        self.end += offset::wire(from);
        Ok(())
    }

    /// Whether the last line the table knows is still, in the file, the
    /// record at that line's position: a file cut short of it does not hold
    /// it. An empty table has nothing to lose.
    fn last_line_stands(&self, file: &mut File) -> std::io::Result<bool> {
        let Some(&start) = self.starts.last() else {
            return Ok(true);
        };
        let mut line = vec![0u8; offset::bound(self.end - start)];
        file.seek(SeekFrom::Start(start))?;
        if file.read_exact(&mut line).is_err() || line.pop() != Some(b'\n') {
            return Ok(false);
        }
        Ok(SealedRecord::from_line(line)
            .is_ok_and(|record| record.position().0 == self.base + offset::wire(self.starts.len())))
    }

    fn head(&self) -> u64 {
        self.base + offset::wire(self.starts.len())
    }

    /// A line this process has just appended and synced at the table's end.
    fn note_appended(&mut self, record: &SealedRecord) {
        self.starts.push(self.end);
        self.end += offset::wire(record.line().len()) + 1;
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
        let metadata = file.metadata().map_err(log_io)?;
        let len = metadata.len();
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
        let empty_base = if len == 0 {
            self.baseline_through(tenant)?
        } else {
            0
        };
        table
            .refresh(&mut file, &metadata, empty_base)
            .map_err(log_io)?;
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
        // A baseline can reach past the tail: until the prefix it replaces is
        // deleted, the tail ends where the prefix ends.
        let through = self.baseline_through(tenant)?;
        Ok(Position::from(head.unwrap_or(0).max(through)))
    }

    /// Where the copies of the texts kept under the tenant's directory
    /// stand, read from the mark each copy writes beside itself. The least
    /// of them, or none when no copy exists yet: a copy behind the log is
    /// catching up, and one erasure is applied when the last of them is.
    /// Nothing is created here.
    fn copy_watermark(&self, tenant: &TenantId) -> Result<Option<Position>, LogError> {
        let dir = self.tenant_dir(tenant)?;
        let mut bases = vec![dir.clone()];
        if let Ok(entries) = fs::read_dir(dir.join(DOMAINS)) {
            bases.extend(
                entries
                    .flatten()
                    .map(|entry| dir.join(DOMAINS).join(entry.file_name())),
            );
        }
        let mut marks = Vec::new();
        for base in bases {
            let file = base.join(MIRROR_META).join("mark");
            let Ok(text) = fs::read_to_string(&file) else {
                continue;
            };
            let Ok(at) = text.trim().parse::<u64>() else {
                continue;
            };
            marks.push(at);
        }
        Ok(marks.into_iter().min().map(Position::from))
    }

    /// The tenant's copies of the texts as files, one per domain: the
    /// default domain's in the tenant's directory, and each other one's
    /// under `domains/<name>`. A copy is opened once per handle; those of
    /// `also` are opened, and made, if they are not there yet.
    fn mirrors(&self, tenant: &TenantId, also: &[&str]) -> Result<Vec<Arc<Mirror>>, LogError> {
        let dir = self.ensure_dir(tenant)?;
        let mut domains = BTreeSet::from([DEFAULT_DOMAIN.to_owned()]);
        if let Ok(entries) = fs::read_dir(dir.join(DOMAINS)) {
            domains.extend(
                entries
                    .flatten()
                    .filter_map(|entry| entry.file_name().to_str().map(str::to_owned)),
            );
        }
        // A name that starts with `_` is the system's, which keeps no texts.
        domains.extend(
            also.iter()
                .filter(|domain| !domain.starts_with('_'))
                .map(|domain| (*domain).to_owned()),
        );
        let mut open = self.mirrors.lock().unwrap_or_else(PoisonError::into_inner);
        domains
            .into_iter()
            .map(|domain| {
                let base = if domain == DEFAULT_DOMAIN {
                    dir.clone()
                } else {
                    dir.join(DOMAINS).join(&domain)
                };
                if let Some(mirror) = open.get(&base) {
                    return Ok(Arc::clone(mirror));
                }
                let mirror = Arc::new(Mirror::open_domain(&base, &domain).map_err(log_io)?);
                open.insert(base, Arc::clone(&mirror));
                Ok(mirror)
            })
            .collect()
    }

    /// The record at one position, for the copy to read a text version
    /// back from: the patches of a version lead to records before it.
    fn record_at(&self, tenant: &TenantId, at: u64) -> std::io::Result<LogRecord> {
        let sealed = self
            .read(tenant, &Position::from(at), 1)
            .map_err(|error| std::io::Error::other(format!("{error:?}")))?;
        let sealed = sealed
            .first()
            .ok_or_else(|| std::io::Error::other(format!("the log has no record at {at}")))?;
        self.opened(tenant, sealed).map_err(std::io::Error::other)
    }

    /// The record `sealed` holds, with its content: as it is, for a format
    /// that keeps it in the clear, or through the opener.
    fn opened(&self, tenant: &TenantId, sealed: &SealedRecord) -> Result<LogRecord, String> {
        match sealed.check().map_err(|error| error.to_string())? {
            Checked::Opened(record) => Ok(record),
            Checked::Sealed(_) => {
                let opener = self.opener.get().ok_or_else(|| {
                    format!(
                        "record {} is sealed and this process has no keys to open it",
                        sealed.position().0
                    )
                })?;
                opener.open(tenant, sealed)
            }
        }
    }

    /// Fold into `mirror` the records from its watermark up to `through`.
    fn fold_into(&self, tenant: &TenantId, mirror: &Mirror, through: u64) -> Result<(), LogError> {
        while mirror.mark() < through {
            let from = Position::from(mirror.mark() + 1);
            let wanted = usize::try_from(through - mirror.mark()).unwrap_or(usize::MAX);
            let records = self.read(tenant, &from, wanted.min(MIRROR_BATCH))?;
            if records.is_empty() {
                break;
            }
            for sealed in &records {
                let record = self.opened(tenant, sealed).map_err(LogError::Maintenance)?;
                mirror
                    .apply(&record, &|at| self.record_at(tenant, at))
                    .map_err(log_io)?;
            }
        }
        Ok(())
    }

    /// Bring the tenant's copy up to the log head. A copy that stands past
    /// the head, or has no watermark, is folded again from the first record.
    fn catch_mirror_up(&self, tenant: &TenantId, mirror: &Mirror) -> Result<(), LogError> {
        let head = self.head(tenant)?.0;
        if mirror.mark() == 0 || mirror.mark() > head {
            mirror.reset().map_err(log_io)?;
        }
        self.fold_into(tenant, mirror, head)
    }

    /// The copy after records were appended behind `before`: the records
    /// themselves when it stood at `before`, or whatever it is behind by.
    /// The copy is derived: a failure here leaves it behind, to be caught
    /// up at the next append or lease, and never fails the append.
    fn mirror_appended(&self, tenant: &TenantId, before: u64, records: &[SealedRecord]) {
        let Ok(opened) = records
            .iter()
            .map(|sealed| self.opened(tenant, sealed))
            .collect::<Result<Vec<_>, _>>()
        else {
            return;
        };
        let domains: Vec<&str> = opened.iter().map(|record| record.domain.as_str()).collect();
        let Ok(mirrors) = self.mirrors(tenant, &domains) else {
            return;
        };
        for mirror in mirrors {
            // A copy just made stands at 0 and is folded from the start.
            if mirror.mark() != before || before == 0 {
                let _ = self.catch_mirror_up(tenant, &mirror);
                continue;
            }
            for record in &opened {
                if mirror
                    .apply(record, &|at| self.record_at(tenant, at))
                    .is_err()
                {
                    break;
                }
            }
        }
    }

    /// Fold a copy nobody touched into `scratch`, up to where `mirror`
    /// stands, and say how `mirror` differs from it.
    fn compare_with_the_log(
        &self,
        tenant: &TenantId,
        mirror: &Mirror,
        scratch: &std::path::Path,
    ) -> Result<Drift, LogError> {
        let expected = Mirror::open_as(scratch, mirror.case()).map_err(log_io)?;
        self.fold_into(tenant, &expected, mirror.mark())?;
        mirror.drift_from(&expected).map_err(log_io)
    }

    /// The baseline file as it stands: its head and its records. `None`
    /// when there is none. The file this handle read before, still of the
    /// same length and time, is not read again.
    fn baseline_held(&self, tenant: &TenantId) -> Result<Option<Arc<HeldBaseline>>, LogError> {
        let path = self.tenant_dir(tenant)?.join(BASELINE);
        let metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.forget_baseline(&path);
                return Ok(None);
            }
            Err(error) => return Err(log_io(error)),
        };
        let (file, len, modified) = (
            FileIdentity::of(&metadata),
            metadata.len(),
            metadata.modified().ok(),
        );
        if let Some(read) = self
            .baselines
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&path)
            && read.file == file
            && read.len == len
            && read.modified == modified
        {
            return Ok(Some(Arc::clone(&read.held)));
        }
        // A baseline is replaced by a rename and never deleted: one that
        // went between the two calls is an error, not the absence of one.
        let bytes = fs::read(&path).map_err(log_io)?;
        let Some(at) = bytes.iter().position(|byte| *byte == b'\n') else {
            return Err(LogError::Corrupt(
                "the baseline file has no head line".to_owned(),
            ));
        };
        let meta: BaselineMeta = serde_json::from_slice(&bytes[..at]).map_err(|error| {
            LogError::Corrupt(format!("the baseline head does not parse: {error}"))
        })?;
        let digest = Digest::try_from(meta.digest)
            .map_err(|_| LogError::Corrupt("the baseline digest is not one".to_owned()))?;
        let mut records = Vec::new();
        for line in lines_of(&bytes[at + 1..]) {
            records.push(SealedRecord::from_line(line.to_vec()).map_err(|error| {
                LogError::Corrupt(format!("a baseline record does not frame: {error}"))
            })?);
        }
        let held = Arc::new(HeldBaseline {
            info: BaselineInfo {
                id: meta.id,
                through: Position::from(meta.through),
                digest,
            },
            records,
        });
        self.baselines
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                path,
                ReadBaseline {
                    file,
                    len,
                    modified,
                    held: Arc::clone(&held),
                },
            );
        Ok(Some(held))
    }

    fn forget_baseline(&self, path: &std::path::Path) {
        self.baselines
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(path);
    }

    fn baseline_meta(&self, tenant: &TenantId) -> Result<Option<BaselineInfo>, LogError> {
        Ok(self.baseline_held(tenant)?.map(|held| held.info.clone()))
    }

    fn baseline_through(&self, tenant: &TenantId) -> Result<u64, LogError> {
        Ok(self.baseline_meta(tenant)?.map_or(0, |info| info.through.0))
    }

    fn baseline_records_of(
        &self,
        tenant: &TenantId,
        id: &str,
    ) -> Result<Option<Vec<SealedRecord>>, LogError> {
        Ok(self
            .baseline_held(tenant)?
            .filter(|held| held.info.id == id)
            .map(|held| held.records.clone()))
    }

    fn install_baseline(&self, tenant: &TenantId, baseline: &Baseline) -> Result<(), LogError> {
        if baseline
            .records
            .windows(2)
            .any(|pair| pair[0].position().0 >= pair[1].position().0)
        {
            return Err(LogError::Corrupt(
                "the baseline's records are not in ascending position order".to_owned(),
            ));
        }
        if baseline
            .records
            .iter()
            .any(|record| record.position().0 > baseline.through.0)
        {
            return Err(LogError::Corrupt(
                "a baseline record stands past the baseline's reach".to_owned(),
            ));
        }
        let head = self.head(tenant)?.0;
        // A baseline may carry the record after the head, which becomes the
        // head with it. An empty log takes one of any reach: a restore puts
        // a log back from its baseline.
        let carries_next = baseline.through.0 == head + 1
            && baseline
                .records
                .last()
                .is_some_and(|record| record.position().0 == head + 1);
        if baseline.through.0 > head && !carries_next && head > 0 {
            return Err(LogError::Corrupt(format!(
                "the baseline reaches {} past the head {head}",
                baseline.through.0
            )));
        }
        let dir = self.ensure_dir(tenant)?;
        let meta = BaselineMeta {
            id: baseline.id.clone(),
            through: baseline.through.0,
            digest: baseline.digest.to_string(),
        };
        let mut bytes =
            serde_json::to_vec(&meta).map_err(|error| LogError::Corrupt(error.to_string()))?;
        bytes.push(b'\n');
        for record in &baseline.records {
            let line = record.line();
            if line.contains(&b'\n') {
                return Err(LogError::Corrupt(
                    "a baseline record does not fit on one line".to_owned(),
                ));
            }
            bytes.extend_from_slice(&line);
            bytes.push(b'\n');
        }
        let path = dir.join(BASELINE);
        atomic_write(&path, &bytes)?;
        self.forget_baseline(&path);
        Ok(())
    }

    fn delete_prefix(&self, tenant: &TenantId, through: &Position) -> Result<(), LogError> {
        let Some(info) = self.baseline_meta(tenant)? else {
            return Err(LogError::Corrupt(
                "no baseline reaches there, so nothing is deleted".to_owned(),
            ));
        };
        if through.0 > info.through.0 {
            return Err(LogError::Corrupt(format!(
                "the baseline reaches {} and not {through}",
                info.through.0
            )));
        }
        let dir = self.ensure_dir(tenant)?;
        let path = dir.join("log.jsonl");
        match fs::read(&path) {
            Ok(bytes) => {
                let complete = bytes
                    .iter()
                    .rposition(|byte| *byte == b'\n')
                    .map_or(0, |at| at + 1);
                let mut kept = Vec::new();
                for line in lines_of(&bytes[..complete]) {
                    let record = SealedRecord::from_line(line.to_vec()).map_err(|error| {
                        LogError::Corrupt(format!("a log line does not frame: {error}"))
                    })?;
                    if record.position().0 > through.0 {
                        kept.extend_from_slice(line);
                        kept.push(b'\n');
                    }
                }
                atomic_write(&path, &kept)?;
                self.forget(tenant)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(log_io(error)),
        }
        Ok(())
    }

    fn maintenance(&self, tenant: &TenantId) -> Result<Option<String>, LogError> {
        let path = self.tenant_dir(tenant)?.join(MAINTENANCE);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(log_io(error)),
        };
        let mark: MarkFile = serde_json::from_slice(&bytes).map_err(|error| {
            LogError::Corrupt(format!("the maintenance mark does not parse: {error}"))
        })?;
        Ok(Some(mark.reason))
    }

    fn mark_maintenance(&self, tenant: &TenantId, reason: &str) -> Result<(), LogError> {
        let dir = self.ensure_dir(tenant)?;
        let bytes = serde_json::to_vec(&MarkFile {
            reason: reason.to_owned(),
        })
        .map_err(|error| LogError::Corrupt(error.to_string()))?;
        atomic_write(&dir.join(MAINTENANCE), &bytes)
    }

    fn clear_maintenance(&self, tenant: &TenantId) -> Result<(), LogError> {
        let path = self.tenant_dir(tenant)?.join(MAINTENANCE);
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(log_io(error)),
        }
    }

    fn hold_backup(&self, tenant: &TenantId, holder: &str, ttl: Duration) -> Result<(), LogError> {
        let dir = self.ensure_dir(tenant)?;
        let bytes = serde_json::to_vec(&BackupFile {
            holder: holder.to_owned(),
            expires_ms: millis_until(SystemTime::now() + ttl),
        })
        .map_err(|error| LogError::Corrupt(error.to_string()))?;
        atomic_write(&dir.join(BACKUP), &bytes)
    }

    fn release_backup(&self, tenant: &TenantId, holder: &str) -> Result<(), LogError> {
        let path = self.tenant_dir(tenant)?.join(BACKUP);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(log_io(error)),
        };
        let hold: BackupFile = serde_json::from_slice(&bytes).map_err(|error| {
            LogError::Corrupt(format!("the backup hold does not parse: {error}"))
        })?;
        if hold.holder == holder {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(log_io(error)),
            }
        }
        Ok(())
    }

    fn backup_held(&self, tenant: &TenantId) -> Result<bool, LogError> {
        let path = self.tenant_dir(tenant)?.join(BACKUP);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(log_io(error)),
        };
        let hold: BackupFile = serde_json::from_slice(&bytes).map_err(|error| {
            LogError::Corrupt(format!("the backup hold does not parse: {error}"))
        })?;
        Ok(hold.expires_ms > now_millis())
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
            // One record is one line: its own bytes for format 1, a header
            // and the bytes for any later format.
            let line = record.line();
            if line.contains(&b'\n') {
                return Err(LogError::Corrupt(format!(
                    "record {} does not fit on one line",
                    record.position().0
                )));
            }
            lines.extend_from_slice(&line);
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
            // The table knows what this handle wrote, so its own write is
            // no reason to look at the file again.
            table.modified = file.metadata().ok().and_then(|now| now.modified().ok());
            Ok(table.head())
        })?;
        let head = appended
            .map(Position::from)
            .ok_or_else(|| LogError::Io("the log file vanished while appending".to_owned()))?;
        // The records are in the log; the copy of the texts follows without
        // holding up anyone who asks about a lease.
        drop(leases);
        self.mirror_appended(tenant, expected.0, records);
        Ok(head)
    }

    /// The raw lines at positions `from..` (at most `limit`), by the table.
    fn lines(&self, tenant: &TenantId, from: u64, limit: usize) -> Result<Vec<Vec<u8>>, LogError> {
        let first = from.max(1);
        let lines = self.with_table(tenant, |table, file, _| {
            let index = if first <= table.base.saturating_add(1) {
                0
            } else {
                let Ok(index) = usize::try_from(first - table.base - 1) else {
                    return Ok(Vec::new());
                };
                index
            };
            let Some((begin, stop)) = table.window(index, limit) else {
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
        if let Some(held) = self.baseline_held(tenant)? {
            let mut read: Vec<SealedRecord> = held
                .records
                .iter()
                .filter(|record| record.position().0 >= from.0)
                .take(limit)
                .cloned()
                .collect();
            if read.len() < limit {
                let after = from.0.max(held.info.through.0 + 1);
                read.extend(self.read_tail(tenant, after, limit - read.len())?);
            }
            return Ok(read);
        }
        self.read_tail(tenant, from.0.max(1), limit)
    }

    /// The records of the log file itself at positions `from..`, at most
    /// `limit`, in order.
    fn read_tail(
        &self,
        tenant: &TenantId,
        from: u64,
        limit: usize,
    ) -> Result<Vec<SealedRecord>, LogError> {
        let first = from.max(1);
        let framed: Vec<Option<SealedRecord>> = self
            .lines(tenant, first, limit)?
            .into_iter()
            .map(|line| SealedRecord::from_line(line).ok())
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
        let mut scanned = self.scan(tenant, first, limit)?;
        scanned.retain(|record| record.position().0 >= first);
        Ok(scanned)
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
            let record = SealedRecord::from_line(line.to_vec())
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
        if let Some(position) = position.flatten() {
            return Ok(Some(Position::from(position)));
        }
        if let Some(held) = self.baseline_held(tenant)? {
            for record in &held.records {
                if record.operation() == Some(operation) {
                    return Ok(Some(record.position().clone()));
                }
            }
        }
        Ok(None)
    }

    /// Drop a torn or unreadable tail.
    ///
    /// A trailing segment with no newline is a torn write. A last line that
    /// is not the intact record at its position never landed whole: its
    /// effects were never materialized, because the append is the commit
    /// point, so it is dropped and the log ends at the last good record. The
    /// same damage anywhere before the tail is refused, not skipped. Lines
    /// already checked are not checked again.
    fn repair_tail(&self, tenant: &TenantId) -> Result<(), LogError> {
        self.ensure_dir(tenant)?;
        self.with_table(tenant, |table, file, len| {
            if len != table.end {
                file.set_len(table.end).map_err(log_io)?;
                file.sync_all().map_err(log_io)?;
            }
            let Some((begin, stop)) = table.window(table.verified, usize::MAX) else {
                return Ok(());
            };
            file.seek(SeekFrom::Start(begin)).map_err(log_io)?;
            let mut bytes = Vec::new();
            file.take(stop - begin)
                .read_to_end(&mut bytes)
                .map_err(log_io)?;
            let total = table.starts.len();
            for (index, line) in (table.verified..total).zip(lines_of(&bytes)) {
                let intact = SealedRecord::from_line(line.to_vec()).is_ok_and(|record| {
                    record.position().0 == table.base + offset::wire(index + 1) && record.intact()
                });
                if intact {
                    table.verified = index + 1;
                    continue;
                }
                if index + 1 != total {
                    return Err(LogError::Maintenance(format!(
                        "log line {} is corrupt and is not the tail",
                        table.base + offset::wire(index + 1)
                    )));
                }
                file.set_len(table.starts[index]).map_err(log_io)?;
                file.sync_all().map_err(log_io)?;
                // The table is built again from the shortened file.
                *table = LineTable::default();
                return Ok(());
            }
            Ok(())
        })?;
        Ok(())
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
        LeaseFile::write(&dir, &lease).map_err(AcquireError::Log)?;
        // The new holder starts from a log that ends in a whole record.
        self.repair_tail(tenant).map_err(AcquireError::Log)?;
        leases.insert(
            dir,
            HeldLease {
                lease: lease.clone(),
                lock,
            },
        );
        drop(leases);
        // And it brings the copy of the texts up to the log, which may take
        // as long as the log is and holds nobody else up. A copy that cannot
        // be brought up stays behind and is not a reason to refuse the lease.
        if let Ok(mirrors) = self.mirrors(tenant, &[]) {
            for mirror in mirrors {
                let _ = self.catch_mirror_up(tenant, &mirror);
            }
        }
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
        LeaseFile::write(&dir, &renewed)?;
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
                // Dropping the entry drops the lock, which is the release:
                // the epoch on disk stays, and the next grant adds to it.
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
                mirrors: Mutex::new(HashMap::new()),
                opener: std::sync::OnceLock::new(),
                baselines: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// Remove the tenant's copy of the texts and fold it again from the
    /// log. The caller holds the tenant's lease, so nothing is appended
    /// meanwhile. Gives the position the copy stands at and what it left
    /// out.
    pub async fn rebuild_files(
        &self,
        tenant: &TenantId,
    ) -> Result<(Position, Vec<Skipped>), LogError> {
        self.run(tenant, |files, tenant| {
            let mut through = 0;
            let mut skipped = Vec::new();
            for mirror in files.mirrors(tenant, &[])? {
                mirror.reset().map_err(log_io)?;
                files.catch_mirror_up(tenant, &mirror)?;
                through = through.max(mirror.mark());
                skipped.extend(named_in(&mirror, mirror.skipped().map_err(log_io)?));
            }
            Ok((Position::from(through), skipped))
        })
        .await
    }

    /// Compare the tenant's copy of the texts with what the log gives at
    /// the position the copy stands at. Changes nothing in the copy. The
    /// caller holds the tenant's lease.
    pub async fn check_files(&self, tenant: &TenantId) -> Result<(Drift, Vec<Skipped>), LogError> {
        self.run(tenant, |files, tenant| {
            let mut drift = Drift::default();
            let mut skipped = Vec::new();
            for mirror in files.mirrors(tenant, &[])? {
                let scratch = files
                    .tenant_dir(tenant)?
                    .join(format!("files.check-{}", uuid::Uuid::new_v4().simple()));
                let compared = files.compare_with_the_log(tenant, &mirror, &scratch);
                // The scratch copy goes whether or not the comparison was
                // made; a comparison that was made left one to remove.
                let removed = fs::remove_dir_all(&scratch);
                let found = compared?;
                removed.map_err(log_io)?;
                let name = |paths: Vec<String>| {
                    paths
                        .into_iter()
                        .map(|path| in_domain(&mirror, &path))
                        .collect::<Vec<_>>()
                };
                drift.through = drift.through.max(found.through);
                drift.changed.extend(name(found.changed));
                drift.missing.extend(name(found.missing));
                drift.unexpected.extend(name(found.unexpected));
                skipped.extend(named_in(&mirror, mirror.skipped().map_err(log_io)?));
            }
            Ok((drift, skipped))
        })
        .await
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

    async fn copy_watermark(&self, tenant: &TenantId) -> Result<Option<Position>, LogError> {
        self.run(tenant, LogFiles::copy_watermark).await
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

    async fn maintenance(&self, tenant: &TenantId) -> Result<Option<String>, LogError> {
        self.run(tenant, LogFiles::maintenance).await
    }

    async fn mark_maintenance(&self, tenant: &TenantId, reason: &str) -> Result<(), LogError> {
        let reason = reason.to_owned();
        self.run(tenant, move |files, tenant| {
            files.mark_maintenance(tenant, &reason)
        })
        .await
    }

    async fn clear_maintenance(&self, tenant: &TenantId) -> Result<(), LogError> {
        self.run(tenant, LogFiles::clear_maintenance).await
    }

    async fn hold_backup(
        &self,
        tenant: &TenantId,
        holder: &str,
        ttl: Duration,
    ) -> Result<(), LogError> {
        let holder = holder.to_owned();
        self.run(tenant, move |files, tenant| {
            files.hold_backup(tenant, &holder, ttl)
        })
        .await
    }

    async fn release_backup(&self, tenant: &TenantId, holder: &str) -> Result<(), LogError> {
        let holder = holder.to_owned();
        self.run(tenant, move |files, tenant| {
            files.release_backup(tenant, &holder)
        })
        .await
    }

    async fn backup_held(&self, tenant: &TenantId) -> Result<bool, LogError> {
        self.run(tenant, LogFiles::backup_held).await
    }

    async fn install_baseline(
        &self,
        tenant: &TenantId,
        baseline: &Baseline,
    ) -> Result<(), LogError> {
        let baseline = baseline.clone();
        self.run(tenant, move |files, tenant| {
            files.install_baseline(tenant, &baseline)
        })
        .await
    }

    async fn baseline(&self, tenant: &TenantId) -> Result<Option<BaselineInfo>, LogError> {
        self.run(tenant, LogFiles::baseline_meta).await
    }

    async fn baseline_records(
        &self,
        tenant: &TenantId,
        id: &str,
    ) -> Result<Option<Vec<SealedRecord>>, LogError> {
        let id = id.to_owned();
        self.run(tenant, move |files, tenant| {
            files.baseline_records_of(tenant, &id)
        })
        .await
    }

    async fn delete_prefix(&self, tenant: &TenantId, through: Position) -> Result<(), LogError> {
        self.run(tenant, move |files, tenant| {
            files.delete_prefix(tenant, &through)
        })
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

    /// The copy of the texts follows sealed records once it has this.
    /// Every clone of this handle shares it; a second call keeps the first.
    fn open_records_with(&self, opener: Arc<dyn RecordOpener>) {
        let _ = self.files.opener.set(opener);
    }
}

/// Where the copies of the other domains than the default one live, under
/// the tenant's directory.
const DOMAINS: &str = "domains";
/// Where a copy of the texts keeps what it knows of itself.
const MIRROR_META: &str = "files.meta";

/// A path of a domain's copy as a report names it: as it is for the
/// default domain, after the domain's name for another.
fn in_domain(mirror: &Mirror, path: &str) -> String {
    if mirror.domain() == DEFAULT_DOMAIN {
        path.to_owned()
    } else {
        format!("{}:{path}", mirror.domain())
    }
}

/// A copy's skipped items, their paths as a report names them.
fn named_in(mirror: &Mirror, skipped: Vec<Skipped>) -> impl Iterator<Item = Skipped> + '_ {
    skipped.into_iter().map(|mut item| {
        item.path = in_domain(mirror, &item.path);
        item
    })
}
