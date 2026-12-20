//! `engramd backup`, `engramd restore` and `engramd verify`: a data backup of
//! each tenant's log and the original bytes its records cite, put back into
//! an empty data root, and the checks a restore makes run on a tenant in
//! place.
//!
//! The key role is not in a data backup: `engramd keys backup` keeps it
//! apart, and a restore asks for it to be put back first.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use engram_contract::{Digest, Position, TenantId};
use engram_data::backup::{
    self, BaselineEntry, Chain, CheckError, FileEntry, MANIFEST_FILE, Manifest, RecordsEntry,
    RunEntry,
};
use engram_data::composition::Composition;
use engram_data::keyring::{Keyring, KeyringError};
use engram_data::ports::{
    AcquireError, Baseline, BlobId, BlobStore, KeySubject, Lease, LoadError, LogStore,
};
use engram_data::record::Sha256Hex;
use engram_data::seal::{BlockingOpener, SealedRecord};

use crate::assemble::{self, Assembled};
use crate::commands::{flag_value, operator_keyring};
use crate::home::{self, ProcessEnv, Startup};
use crate::import::lease_holder;

/// How many records are read, checked or appended at a time.
const PAGE: usize = 256;

/// How many bytes of a run are copied at a time.
const COPY_BYTES: u64 = 1 << 20;

/// How long a backup's hold stands without being taken again: past it, a
/// backup that was stopped part of the way no longer keeps a reclaim out.
const HOLD: Duration = Duration::from_mins(15);

/// The backends and keys an operator's backup command works with.
pub(crate) struct Opened {
    pub(crate) assembled: Assembled,
    pub(crate) keyring: Arc<Keyring>,
    pub(crate) tenants: Vec<TenantId>,
}

pub(crate) async fn open(startup: &Startup) -> Result<Opened, String> {
    let tokens = home::load_tokens(&startup.tokens).map_err(|error| error.to_string())?;
    let composition = assemble::load(
        &assemble::source(&ProcessEnv, startup),
        Composition::minimal(),
    )?;
    let assembled = assemble::assemble(assemble::plan(&composition)?, &startup.data_root)?;
    let keyring = operator_keyring(startup, &tokens, &assembled.plan).await?;
    // The file backend's copy of the texts is folded from opened records.
    assembled
        .log
        .open_records_with(Arc::new(BlockingOpener::new(Arc::clone(&keyring))));
    let mut seen = BTreeSet::new();
    let tenants = tokens
        .tenants()
        .into_iter()
        .filter(|tenant| seen.insert(tenant.to_string()))
        .collect();
    Ok(Opened {
        assembled,
        keyring,
        tenants,
    })
}

pub(crate) fn blobs_of(assembled: &Assembled) -> Result<&dyn BlobStore, String> {
    assembled.blobs.as_deref().ok_or_else(|| {
        "the composition names no content role; a backup keeps the original bytes there".to_owned()
    })
}

fn log_failed(tenant: &TenantId, doing: &str, error: impl std::fmt::Debug) -> String {
    format!("cannot {doing} the log of {tenant:?}: {error:?}")
}

/// `engramd backup --out <dir>`: back each tenant up into `<dir>/<tenant>/`.
/// It runs beside a serving process and takes no lease: the records up to
/// the head it reads first are what it holds, and the bytes they cite were
/// written before them. Backing up again into the same directory writes
/// only what is new, and the manifest last.
pub async fn backup(startup: &Startup, args: &[String]) -> Result<(), String> {
    let out = flag_value(args, "--out")
        .map(PathBuf::from)
        .ok_or_else(|| "usage: engramd backup --out <dir>".to_owned())?;
    let opened = open(startup).await?;
    let blobs = blobs_of(&opened.assembled)?;
    for tenant in &opened.tenants {
        let log = opened.assembled.log.as_ref();
        // A tenant under maintenance is part of the way through a reclaim
        // or a restore: what its log holds now is not a history to keep.
        if let Some(reason) = log
            .maintenance(tenant)
            .await
            .map_err(|error| log_failed(tenant, "read the mark of", error))?
        {
            return Err(format!(
                "{tenant:?} is under maintenance and is not backed up: {reason}"
            ));
        }
        let holder = lease_holder("backup");
        log.hold_backup(tenant, &holder, HOLD)
            .await
            .map_err(|error| log_failed(tenant, "hold", error))?;
        let done = back_up(
            log,
            blobs,
            &opened.keyring,
            tenant,
            &out.join(tenant.as_str()),
        )
        .await;
        let released = log
            .release_backup(tenant, &holder)
            .await
            .map_err(|error| log_failed(tenant, "release the hold on", error));
        let through = both(done, released)?;
        println!("{tenant:?} backed up through position {through}");
    }
    Ok(())
}

async fn back_up(
    log: &dyn LogStore,
    blobs: &dyn BlobStore,
    keyring: &Keyring,
    tenant: &TenantId,
    dir: &Path,
) -> Result<u64, String> {
    let head = log
        .head(tenant)
        .await
        .map_err(|error| log_failed(tenant, "read the head of", error))?
        .0;
    let baseline = log
        .baseline(tenant)
        .await
        .map_err(|error| log_failed(tenant, "read the baseline of", error))?;
    let earlier = read_manifest(dir, tenant).filter(|earlier| {
        earlier.through <= head
            && earlier.baseline.as_ref().map(|entry| &entry.id)
                == baseline.as_ref().map(|info| &info.id)
    });
    std::fs::create_dir_all(dir.join("blobs"))
        .map_err(|error| format!("cannot make {}: {error}", dir.display()))?;
    let mut copy = Copy {
        blobs,
        keyring,
        tenant,
        dir,
        files: Vec::new(),
        runs: BTreeSet::new(),
    };
    let mut records: Vec<RecordsEntry> = Vec::new();
    let mut baseline_entry = None;
    let from = match &earlier {
        Some(earlier) => {
            copy.files.extend(earlier.files.iter().cloned());
            copy.runs.extend(earlier.runs.iter().cloned());
            records.extend(earlier.records.iter().cloned());
            baseline_entry.clone_from(&earlier.baseline);
            earlier.through + 1
        }
        None => match &baseline {
            Some(info) => {
                let installed = log
                    .baseline_records(tenant, &info.id)
                    .await
                    .map_err(|error| log_failed(tenant, "read the baseline of", error))?
                    .ok_or_else(|| format!("the baseline of {tenant:?} went while it was read"))?;
                let file = backup::baseline_file(&info.id);
                copy.write(&file, &installed).await?;
                baseline_entry = Some(BaselineEntry {
                    id: info.id.clone(),
                    through: info.through.0,
                    digest: info.digest.to_string(),
                    file,
                });
                info.through.0 + 1
            }
            None => 1,
        },
    };
    if from <= head {
        let tail = tail_of(log, tenant, from, head).await?;
        let file = backup::records_file(from, head);
        copy.write(&file, &tail).await?;
        records.push(RecordsEntry {
            from,
            to: head,
            file,
        });
    }
    let manifest = Manifest {
        format: backup::FORMAT,
        tenant: tenant.to_string(),
        through: head,
        baseline: baseline_entry,
        records,
        files: copy.files,
        runs: copy.runs.into_iter().collect(),
        master: keyring.current_master().to_string(),
    };
    // A manifest that would not read back is not written: the log moved
    // under the backup between the reads it was built from.
    let bytes = manifest.encode();
    Manifest::decode(&bytes, tenant).map_err(|error| {
        format!("the log of {tenant:?} changed while it was backed up; back it up again: {error}")
    })?;
    // The files the manifest names are durable before it names them.
    sync_dir(dir)?;
    write_file(dir, MANIFEST_FILE, &bytes)?;
    sync_dir(dir)?;
    Ok(head)
}

/// The records of the log at positions `from..=head`, read a page at a time.
async fn tail_of(
    log: &dyn LogStore,
    tenant: &TenantId,
    from: u64,
    head: u64,
) -> Result<Vec<SealedRecord>, String> {
    let mut tail = Vec::new();
    let mut at = from;
    while at <= head {
        let page = log
            .read(tenant, Position::from(at), PAGE)
            .await
            .map_err(|error| log_failed(tenant, "read", error))?;
        let page: Vec<SealedRecord> = page
            .into_iter()
            .take_while(|record| record.position().0 <= head)
            .collect();
        let Some(last) = page.last() else {
            return Err(format!(
                "the log of {tenant:?} has no record at position {at}"
            ));
        };
        at = last.position().0 + 1;
        tail.extend(page);
    }
    Ok(tail)
}

/// What one backup writes into its directory: the files it lists and the
/// runs the records cite.
struct Copy<'a> {
    blobs: &'a dyn BlobStore,
    keyring: &'a Keyring,
    tenant: &'a TenantId,
    dir: &'a Path,
    files: Vec<FileEntry>,
    runs: BTreeSet<RunEntry>,
}

impl Copy<'_> {
    /// Write `records` as the file `name`, after the runs they cite.
    async fn write(&mut self, name: &str, records: &[SealedRecord]) -> Result<(), String> {
        for record in records {
            for run in cited(record, self.tenant, self.keyring).await? {
                let entry = copy_run(
                    self.blobs,
                    self.keyring,
                    self.tenant,
                    self.dir,
                    &run,
                    &mut self.files,
                )
                .await?;
                self.runs.extend(entry);
            }
        }
        self.files
            .push(write_file(self.dir, name, &backup::records_bytes(records))?);
        Ok(())
    }
}

/// The manifest an earlier backup left in `dir`, when it reads.
fn read_manifest(dir: &Path, tenant: &TenantId) -> Option<Manifest> {
    let bytes = std::fs::read(dir.join(MANIFEST_FILE)).ok()?;
    Manifest::decode(&bytes, tenant).ok()
}

/// The runs a record's versions cite and still promise.
async fn cited(
    record: &SealedRecord,
    tenant: &TenantId,
    keyring: &Keyring,
) -> Result<Vec<backup::Run>, String> {
    let opened = backup::open(record, tenant, keyring)
        .await
        .map_err(|error| error.to_string())?;
    backup::runs_of(&opened).map_err(|error| error.to_string())
}

/// Copy the run a version cites into the backup, unless it is there
/// already; gives the entry the manifest lists for it. A run whose key was
/// destroyed is not copied: the version answers as erased.
async fn copy_run(
    blobs: &dyn BlobStore,
    keyring: &Keyring,
    tenant: &TenantId,
    dir: &Path,
    run: &backup::Run,
    files: &mut Vec<FileEntry>,
) -> Result<Option<RunEntry>, String> {
    let Some(blob) = &run.blob else {
        return Err(format!(
            "BackupUnsupported: item {} version {} keeps its original bytes unsealed, as an \
             earlier program wrote them; a backup holds sealed bytes only",
            run.item.as_str(),
            run.version
        ));
    };
    let entry = run.entry();
    let name = backup::blob_file(blob);
    if files.iter().any(|file| file.name == name) {
        return Ok(entry);
    }
    if let Err(KeyringError::Destroyed { .. }) = keyring
        .content_key(tenant, &KeySubject::Blob(blob.clone()))
        .await
    {
        return Ok(None);
    }
    let size = blobs
        .stored_len(tenant, blob)
        .await
        .map_err(|error| format!("cannot read the content role of {tenant:?}: {error:?}"))?
        .ok_or_else(|| {
            format!(
                "ContentMissing: the original bytes of item {} version {} are not in the content \
                 role",
                run.item.as_str(),
                run.version
            )
        })?;
    let temp = dir.join(format!("{name}.partial"));
    let mut file = std::fs::File::create(&temp)
        .map_err(|error| format!("cannot write {}: {error}", temp.display()))?;
    let mut hasher = Sha256Hex::default();
    let mut offset = 0;
    while offset < size {
        let piece = blobs
            .read_at(tenant, blob, offset, COPY_BYTES.min(size - offset))
            .await
            .map_err(|error| format!("cannot read the content role of {tenant:?}: {error:?}"))?;
        if piece.is_empty() {
            return Err(format!(
                "the run {} of {tenant:?} ended at {offset} of {size} bytes",
                blob.as_str()
            ));
        }
        hasher.update(&piece);
        file.write_all(&piece)
            .map_err(|error| format!("cannot write {}: {error}", temp.display()))?;
        offset += engram_data::offset::wire(piece.len());
    }
    file.sync_all()
        .map_err(|error| format!("cannot write {}: {error}", temp.display()))?;
    std::fs::rename(&temp, dir.join(&name))
        .map_err(|error| format!("cannot write {name}: {error}"))?;
    files.push(FileEntry {
        name,
        bytes: size,
        sha256: format!("sha256:{}", hasher.finish()),
    });
    Ok(entry)
}

/// Write one file of a backup whole: a temporary file, synced, renamed.
fn write_file(dir: &Path, name: &str, bytes: &[u8]) -> Result<FileEntry, String> {
    let target = dir.join(name);
    let temp = dir.join(format!("{name}.partial"));
    let failed = |error: std::io::Error| format!("cannot write {}: {error}", target.display());
    let mut file = std::fs::File::create(&temp).map_err(failed)?;
    file.write_all(bytes).map_err(failed)?;
    file.sync_all().map_err(failed)?;
    std::fs::rename(&temp, &target).map_err(failed)?;
    Ok(FileEntry {
        name: name.to_owned(),
        bytes: engram_data::offset::wire(bytes.len()),
        sha256: format!("sha256:{}", engram_data::record::sha256_hex(bytes)),
    })
}

/// The length and `sha256:<hex>` of a file, read a piece at a time.
fn file_sum(path: &Path) -> std::io::Result<(u64, String)> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256Hex::default();
    let mut piece = vec![0; usize::try_from(COPY_BYTES).unwrap_or(usize::MAX)];
    let mut total = 0;
    loop {
        let read = std::io::Read::read(&mut file, &mut piece)?;
        if read == 0 {
            return Ok((total, format!("sha256:{}", hasher.finish())));
        }
        hasher.update(&piece[..read]);
        total += engram_data::offset::wire(read);
    }
}

fn sync_dir(dir: &Path) -> Result<(), String> {
    for one in [dir.to_path_buf(), dir.join("blobs")] {
        std::fs::File::open(&one)
            .and_then(|handle| handle.sync_all())
            .map_err(|error| format!("cannot sync {}: {error}", one.display()))?;
    }
    Ok(())
}

/// `engramd restore --from <dir> [--to <position>]`: put each tenant's
/// backup back into an empty data root, after the key role. The tenant is
/// under maintenance from the first write until every check has passed;
/// running the command again with the same backup goes on from where it
/// stopped. `--to` replays only up to an earlier position, not before the
/// baseline's reach.
pub async fn restore(startup: &Startup, args: &[String], lease: Duration) -> Result<(), String> {
    let from = flag_value(args, "--from")
        .map(PathBuf::from)
        .ok_or_else(|| "usage: engramd restore --from <dir> [--to <position>]".to_owned())?;
    let to = match flag_value(args, "--to") {
        None => None,
        Some(raw) => Some(
            raw.parse::<u64>()
                .map_err(|_| format!("--to is {raw:?}; it must be a log position"))?,
        ),
    };
    let opened = open(startup).await?;
    let blobs = blobs_of(&opened.assembled)?;
    for tenant in &opened.tenants {
        let log = opened.assembled.log.as_ref();
        let dir = from.join(tenant.as_str());
        let mark = Mark::new(&from);
        refuse_unless_empty(log, tenant, &mark).await?;
        let mut held = match log.acquire(tenant, &lease_holder("restore"), lease).await {
            Ok(held) => held,
            Err(AcquireError::Held { .. }) => {
                return Err(format!(
                    "NotEmpty: {tenant:?} is being served; restore into a data root nobody serves"
                ));
            }
            Err(error) => return Err(log_failed(tenant, "take the lease of", error)),
        };
        let restoring = Restoring {
            log,
            assembled: &opened.assembled,
            blobs,
            keyring: &opened.keyring,
            tenant,
            dir: &dir,
            mark: &mark,
            lease,
        };
        let done = restoring.run(&mut held, to).await;
        let released = log
            .release(tenant, &held)
            .await
            .map_err(|error| log_failed(tenant, "give up the lease of", error));
        let through = both(done, released)?;
        println!("{tenant:?} restored through position {through}");
    }
    Ok(())
}

/// The outcome of a command's work and of giving up what it held for it:
/// when both failed, the answer says both.
fn both<T>(done: Result<T, String>, released: Result<(), String>) -> Result<T, String> {
    match (done, released) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
        (Err(error), Err(also)) => Err(format!("{error}; and {also}")),
    }
}

/// The maintenance mark a restore leaves: it names the backup, so the same
/// backup goes on and another is refused.
struct Mark {
    prefix: String,
    again: String,
}

impl Mark {
    fn new(from: &Path) -> Self {
        let from = std::fs::canonicalize(from).unwrap_or_else(|_| from.to_path_buf());
        let shown = from.display();
        Self {
            prefix: format!("restore of {shown}: "),
            again: format!("; run `engramd restore --from {shown}` to go on"),
        }
    }

    fn reason(&self, what: &str) -> String {
        format!("{}{what}{}", self.prefix, self.again)
    }

    fn ours(&self, reason: &str) -> bool {
        reason.starts_with(&self.prefix)
    }
}

/// A data root that holds the tenant is refused, unless what it holds is a
/// restore of the same backup that stopped.
async fn refuse_unless_empty(
    log: &dyn LogStore,
    tenant: &TenantId,
    mark: &Mark,
) -> Result<(), String> {
    let reason = log
        .maintenance(tenant)
        .await
        .map_err(|error| log_failed(tenant, "read the mark of", error))?;
    match reason {
        Some(reason) if mark.ours(&reason) => return Ok(()),
        Some(reason) => {
            return Err(format!(
                "NotEmpty: {tenant:?} is under maintenance for something else: {reason}"
            ));
        }
        None => {}
    }
    let head = log
        .head(tenant)
        .await
        .map_err(|error| log_failed(tenant, "read the head of", error))?
        .0;
    let baseline = log
        .baseline(tenant)
        .await
        .map_err(|error| log_failed(tenant, "read the baseline of", error))?;
    if head > 0 || baseline.is_some() {
        return Err(format!(
            "NotEmpty: the log of {tenant:?} reaches position {head}; restore into an empty data \
             root"
        ));
    }
    Ok(())
}

struct Restoring<'a> {
    log: &'a dyn LogStore,
    assembled: &'a Assembled,
    blobs: &'a dyn BlobStore,
    keyring: &'a Keyring,
    tenant: &'a TenantId,
    dir: &'a Path,
    mark: &'a Mark,
    lease: Duration,
}

impl Restoring<'_> {
    /// Check, put back, fold and check the runs, in the order of the
    /// restore's table; gives the position the tenant was restored through.
    async fn run(&self, lease: &mut Lease, to: Option<u64>) -> Result<u64, String> {
        let (manifest, baseline, tail) = match self.checked().await {
            Ok(checked) => checked,
            Err(error) => return Err(self.refused(&error).await),
        };
        let target = match to {
            None => manifest.through,
            Some(to) if to > manifest.through => {
                return Err(format!(
                    "the backup of {:?} reaches position {}; it cannot be restored to {to}",
                    self.tenant, manifest.through
                ));
            }
            Some(to) => {
                if let Some(entry) = &manifest.baseline
                    && to < entry.through
                {
                    return Err(format!(
                        "position {to} is before the baseline's reach, position {}; the backup \
                         of {:?} cannot be restored to it",
                        entry.through, self.tenant
                    ));
                }
                to
            }
        };
        self.log
            .mark_maintenance(self.tenant, &self.mark.reason("checking"))
            .await
            .map_err(|error| log_failed(self.tenant, "mark", error))?;
        if let Err(error) = self
            .put_back(&manifest, baseline, &tail, target, lease)
            .await
        {
            return Err(self.marked(&error).await);
        }
        if let Err(error) = self.fold_and_check(target).await {
            return Err(self.refused(&error).await);
        }
        self.log
            .clear_maintenance(self.tenant)
            .await
            .map_err(|error| log_failed(self.tenant, "clear the mark of", error))?;
        Ok(target)
    }

    /// Mark what a check found and give its answer.
    async fn refused(&self, error: &CheckError) -> String {
        self.marked(&error.to_string()).await
    }

    /// Leave `what` stopped the restore in the mark, and give it as the
    /// answer.
    async fn marked(&self, what: &str) -> String {
        let marked = self
            .log
            .mark_maintenance(self.tenant, &self.mark.reason(what))
            .await;
        match marked {
            Ok(()) => format!("{:?}: {what}", self.tenant),
            Err(failed) => format!(
                "{:?}: {what}; the mark could not be written: {failed:?}",
                self.tenant
            ),
        }
    }

    /// The checks before anything is written: the manifest, every file,
    /// the records in order, and the keys they are opened with.
    async fn checked(&self) -> Result<(Manifest, Option<Baseline>, Vec<SealedRecord>), CheckError> {
        let path = self.dir.join(MANIFEST_FILE);
        let bytes = std::fs::read(&path).map_err(|error| {
            CheckError::Corrupt(format!(
                "the manifest {} cannot be read: {error}",
                path.display()
            ))
        })?;
        let manifest = Manifest::decode(&bytes, self.tenant)?;
        let held = self.files_held(&manifest)?;
        let read = |name: &str| -> Result<Vec<SealedRecord>, CheckError> {
            let bytes = held.get(name).map_or(&[][..], Vec::as_slice);
            backup::records_from(bytes, name)
        };
        let (mut chain, baseline) = match &manifest.baseline {
            None => (Chain::new(), None),
            Some(entry) => {
                let baseline = baseline_of(entry, read(&entry.file)?)?;
                let chain = Chain::after_baseline(
                    &entry.id,
                    entry.through,
                    &entry.digest,
                    &baseline.records,
                )?;
                (chain, Some(baseline))
            }
        };
        let mut tail = Vec::new();
        for run in &manifest.records {
            let records = read(&run.file)?;
            chained(&mut chain, run, &records)?;
            tail.extend(records);
        }
        self.keys_back().await?;
        for record in baseline
            .iter()
            .flat_map(|baseline| &baseline.records)
            .chain(&tail)
        {
            backup::open(record, self.tenant, self.keyring).await?;
        }
        Ok((manifest, baseline, tail))
    }

    /// Every file the manifest lists, each with the length and checksum it
    /// lists; gives the bytes of the files that are not runs, by name.
    fn files_held(&self, manifest: &Manifest) -> Result<BTreeMap<String, Vec<u8>>, CheckError> {
        let mut held = BTreeMap::new();
        for entry in &manifest.files {
            let unreadable = |error: std::io::Error| {
                CheckError::Corrupt(format!("{} cannot be read: {error}", entry.name))
            };
            let path = self.dir.join(&entry.name);
            let (bytes, sum) = if backup::blob_of_file(&entry.name).is_some() {
                (None, file_sum(&path).map_err(unreadable)?)
            } else {
                let bytes = std::fs::read(&path).map_err(unreadable)?;
                let sum = (
                    engram_data::offset::wire(bytes.len()),
                    format!("sha256:{}", engram_data::record::sha256_hex(&bytes)),
                );
                (Some(bytes), sum)
            };
            if sum.0 != entry.bytes || sum.1 != entry.sha256 {
                return Err(CheckError::Corrupt(format!(
                    "{} is not the file the manifest lists",
                    entry.name
                )));
            }
            if let Some(bytes) = bytes {
                held.insert(entry.name.clone(), bytes);
            }
        }
        Ok(held)
    }

    /// The tenant's own key opens: the key role was put back and the
    /// master key unwraps it.
    async fn keys_back(&self) -> Result<(), CheckError> {
        match self
            .keyring
            .content_key(self.tenant, &KeySubject::Tenant)
            .await
        {
            Ok(_) => Ok(()),
            Err(KeyringError::Store(error)) => {
                Err(CheckError::Io(format!("the key role fails: {error:?}")))
            }
            Err(error) => Err(CheckError::KeysUnavailable(format!(
                "the tenant's key cannot be had ({error}); run `engramd keys restore` first"
            ))),
        }
    }

    /// Put the baseline, the records through `target` and the runs they
    /// cite back; what a stopped restore put back already is left.
    async fn put_back(
        &self,
        manifest: &Manifest,
        baseline: Option<Baseline>,
        tail: &[SealedRecord],
        target: u64,
        lease: &mut Lease,
    ) -> Result<(), String> {
        let tenant = self.tenant;
        for entry in &manifest.files {
            if let Some(blob) = backup::blob_of_file(&entry.name) {
                self.put_run(&blob, entry).await?;
            }
        }
        if let Some(baseline) = baseline {
            let installed = self
                .log
                .baseline(tenant)
                .await
                .map_err(|error| log_failed(tenant, "read the baseline of", error))?;
            if installed.is_none_or(|info| info.id != baseline.id) {
                self.log
                    .install_baseline(tenant, &baseline)
                    .await
                    .map_err(|error| log_failed(tenant, "install the baseline of", error))?;
            }
        }
        let mut head = self
            .log
            .head(tenant)
            .await
            .map_err(|error| log_failed(tenant, "read the head of", error))?;
        if head.0 > target {
            return Err(format!(
                "the data root holds {tenant:?} through position {}, past position {target}; \
                 restore into an empty data root",
                head.0
            ));
        }
        let wanted: Vec<&SealedRecord> = tail
            .iter()
            .filter(|record| record.position().0 > head.0 && record.position().0 <= target)
            .collect();
        for page in wanted.chunks(PAGE) {
            *lease = self
                .log
                .renew(tenant, lease, self.lease)
                .await
                .map_err(|error| log_failed(tenant, "renew the lease of", error))?;
            let page: Vec<SealedRecord> = page.iter().map(|record| (*record).clone()).collect();
            head = self
                .log
                .append(tenant, lease, head, &page)
                .await
                .map_err(|error| log_failed(tenant, "append to", error))?;
        }
        Ok(())
    }

    /// Copy one run back into the content role, unless it is there with
    /// the length the manifest lists or its key was destroyed since.
    async fn put_run(&self, blob: &BlobId, entry: &FileEntry) -> Result<(), String> {
        let tenant = self.tenant;
        let failed = |error| format!("cannot write the content role of {tenant:?}: {error:?}");
        if let Err(KeyringError::Destroyed { .. }) = self
            .keyring
            .content_key(tenant, &KeySubject::Blob(blob.clone()))
            .await
        {
            return Ok(());
        }
        if self.blobs.stored_len(tenant, blob).await.map_err(failed)? == Some(entry.bytes) {
            return Ok(());
        }
        let unreadable = |error: std::io::Error| format!("cannot read {}: {error}", entry.name);
        let mut file = std::fs::File::open(self.dir.join(&entry.name)).map_err(unreadable)?;
        let mut sink = self.blobs.create(tenant, blob).await.map_err(failed)?;
        let mut piece = vec![0; usize::try_from(COPY_BYTES).unwrap_or(usize::MAX)];
        loop {
            let read = std::io::Read::read(&mut file, &mut piece).map_err(unreadable)?;
            if read == 0 {
                break;
            }
            sink.append(&piece[..read]).await.map_err(failed)?;
        }
        sink.finish().await.map_err(failed)
    }

    /// Fold the records put back, then check each run a version through
    /// `target` cites.
    async fn fold_and_check(&self, target: u64) -> Result<(), CheckError> {
        let tenant = self.tenant;
        engram_data::catch_up(
            tenant,
            self.log,
            self.assembled.states.as_ref(),
            self.keyring,
        )
        .await
        .map_err(|error| match error {
            LoadError::Maintenance(detail) => CheckError::Corrupt(detail),
            other => CheckError::Io(format!("the fold fails: {other:?}")),
        })?;
        self.assembled
            .settled(tenant)
            .await
            .map_err(CheckError::Io)?;
        check_runs(self.log, self.blobs, self.keyring, tenant, target)
            .await
            .map(|_| ())
    }
}

/// The baseline a manifest lists, with the records its file holds.
fn baseline_of(entry: &BaselineEntry, records: Vec<SealedRecord>) -> Result<Baseline, CheckError> {
    let digest = Digest::try_from(entry.digest.clone())
        .map_err(|error| CheckError::Corrupt(format!("the manifest's baseline digest: {error}")))?;
    Ok(Baseline {
        id: entry.id.clone(),
        through: Position::from(entry.through),
        digest,
        records,
    })
}

/// Check one file of records against the chain: each record in turn, none
/// past the file's end, and the file reaching the end it lists.
fn chained(
    chain: &mut Chain,
    run: &RecordsEntry,
    records: &[SealedRecord],
) -> Result<(), CheckError> {
    for record in records {
        if record.position().0 > run.to {
            return Err(CheckError::Corrupt(format!(
                "{} holds position {} past its end",
                run.file,
                record.position().0
            )));
        }
        chain.record(record)?;
    }
    if chain.reached() != run.to {
        return Err(CheckError::Corrupt(format!(
            "position {} is missing: {} ends at position {}",
            chain.reached() + 1,
            run.file,
            chain.reached()
        )));
    }
    Ok(())
}

/// Every run a version up to `through` cites, checked as a restore checks
/// it, in position order.
async fn check_runs(
    log: &dyn LogStore,
    blobs: &dyn BlobStore,
    keyring: &Keyring,
    tenant: &TenantId,
    through: u64,
) -> Result<u64, CheckError> {
    let mut at = 1;
    let mut checked = BTreeSet::new();
    while at <= through {
        let page = log
            .read(tenant, Position::from(at), PAGE)
            .await
            .map_err(|error| CheckError::Io(format!("the log cannot be read: {error:?}")))?;
        let Some(last) = page.last() else {
            break;
        };
        at = last.position().0 + 1;
        for record in page.iter().filter(|record| record.position().0 <= through) {
            let opened = backup::open(record, tenant, keyring).await?;
            for run in backup::runs_of(&opened)? {
                if checked.insert((run.blob.clone(), run.digest.to_string())) {
                    backup::check_run(blobs, keyring, tenant, &run).await?;
                }
            }
        }
    }
    Ok(through)
}

/// `engramd verify`: the checks a restore makes, on each tenant as it is,
/// beside a serving process. It takes no lease, sets no mark and writes
/// nothing.
pub async fn verify(startup: &Startup) -> Result<(), String> {
    let opened = open(startup).await?;
    let blobs = blobs_of(&opened.assembled)?;
    for tenant in &opened.tenants {
        let log = opened.assembled.log.as_ref();
        let through = verify_one(log, blobs, &opened.keyring, tenant)
            .await
            .map_err(|error| format!("{tenant:?}: {error}"))?;
        println!("{tenant:?} verified through position {through}");
    }
    Ok(())
}

async fn verify_one(
    log: &dyn LogStore,
    blobs: &dyn BlobStore,
    keyring: &Keyring,
    tenant: &TenantId,
) -> Result<u64, CheckError> {
    let io = |error| CheckError::Io(format!("the log cannot be read: {error:?}"));
    let head = log.head(tenant).await.map_err(io)?.0;
    let mut chain = match log.baseline(tenant).await.map_err(io)? {
        None => Chain::new(),
        Some(info) => {
            let records = log
                .baseline_records(tenant, &info.id)
                .await
                .map_err(io)?
                .ok_or_else(|| {
                    CheckError::Io(format!("the baseline {} went while it was read", info.id))
                })?;
            Chain::after_baseline(&info.id, info.through.0, info.digest.as_str(), &records)?
        }
    };
    while chain.reached() < head {
        let page = log
            .read(tenant, Position::from(chain.reached() + 1), PAGE)
            .await
            .map_err(io)?;
        if page.is_empty() {
            return Err(CheckError::Corrupt(format!(
                "position {} is missing: the log ends at position {}",
                chain.reached() + 1,
                chain.reached()
            )));
        }
        for record in page.iter().filter(|record| record.position().0 <= head) {
            chain.record(record)?;
        }
    }
    check_runs(log, blobs, keyring, tenant, head).await
}
