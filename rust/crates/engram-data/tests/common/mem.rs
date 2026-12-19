//! In-memory ports and a rig that runs the real commit path on them.
//!
//! The property tests commit thousands of records per run. The file backend
//! syncs every append, which would turn seconds into minutes, so these tests
//! use ports that keep the same contract in memory.
//! The file backend's own contract tests and the end-to-end suite cover the
//! real directories.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]
#![allow(
    dead_code,
    reason = "each test binary uses a different part of this shared module, so an expectation would fail in some"
)]

use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::ops::Bound;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use tokio::sync::{OwnedRwLockReadGuard, RwLock};

use super::keys::MemKeys;
use super::lineage::{Claim, Unit};
use super::picture::{Picture, picture};
use super::{Model, Op, PATHS, wire};
use engram_conformance::writes::{CitationClaim, DerivationClaim, MutationKind, Payload, Typed};
use engram_contract::{
    Digest, ItemId, OperationId, Path, Position, Receipt, SubmitResult, TenantId, Version,
};
use engram_data::keyring::Keyring;
use engram_data::ports::{
    AcquireError, Applied, Baseline, BaselineInfo, Begun, ContentError, ContentStore, Direction,
    KeyRange, Lease, LogError, LogStore, StateError, StateStore, StateView, Upload, UploadId,
    Write,
};
use engram_data::record::LogRecord;
use engram_data::seal::SealedRecord;
use engram_data::{IdSource, Projector, Source, Stores, Writer, WriterLimits, catch_up};
use engram_kernel::{
    ActiveModel, Attribution, Batch, ByteSpan, Envelope, Limits, RangeUnit, SourceRange, Target,
};

pub(crate) fn tenant() -> TenantId {
    TenantId::try_from("tenant-a").unwrap()
}

pub(crate) fn path(value: &str) -> Path {
    Path::try_from(value).unwrap()
}

pub(crate) fn item_id(value: &str) -> ItemId {
    ItemId::try_from(value).unwrap()
}

pub(crate) fn version(value: u64) -> Version {
    Version::from(NonZeroU64::new(value).unwrap())
}

/// Run a future to its end on this thread. The tests stay synchronous; only
/// the ports are awaited.
pub(crate) fn wait<F: Future>(future: F) -> F::Output {
    thread_local! {
        static RUNTIME: tokio::runtime::Runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("a current-thread runtime builds");
    }
    RUNTIME.with(|runtime| runtime.block_on(future))
}

/// A deliberate defect of the log's lease, used to show that a check notices
/// a backend that breaks the port's contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LogFault {
    /// An append lands whatever lease it is shown.
    AppendIgnoresLease,
    /// A lease is granted while another holder's has not run out.
    AcquireIgnoresHolder,
    /// A takeover keeps the epoch it found.
    EpochStandsStill,
    /// A release leaves the lease held.
    ReleaseKeepsLease,
    /// A maintenance mark is never taken away.
    MaintenanceSticks,
    /// A backup hold never runs out.
    HoldNeverExpires,
    /// Installing a baseline reports success and keeps nothing.
    BaselineNotKept,
    /// Deleting the prefix takes a record after it away too.
    PrefixDeleteRewritesTail,
    /// Not a defect: a backup takes a hold of 300 milliseconds the moment a
    /// baseline is installed, as one started between two steps would.
    HoldOnBaseline,
}

/// Poll a future once: its output if it is done, `None` if it waits. What
/// the future did on that poll stays done.
pub(crate) async fn poll_once<F: Future + Unpin>(future: &mut F) -> Option<F::Output> {
    std::future::poll_fn(|context| {
        std::task::Poll::Ready(match std::pin::Pin::new(&mut *future).poll(context) {
            std::task::Poll::Ready(output) => Some(output),
            std::task::Poll::Pending => None,
        })
    })
    .await
}

/// Run futures together on this task and give their outputs in order. Each
/// is polled in order before anything else runs, so on the tests' single
/// thread what they hand to another task arrives together and in order.
pub(crate) async fn all<F: Future>(futures: Vec<F>) -> Vec<F::Output> {
    let mut running: Vec<_> = futures.into_iter().map(Box::pin).collect();
    let mut outputs: Vec<Option<F::Output>> = running.iter().map(|_| None).collect();
    std::future::poll_fn(|context| {
        let mut waiting = false;
        for (future, output) in running.iter_mut().zip(outputs.iter_mut()) {
            if output.is_none() {
                match future.as_mut().poll(context) {
                    std::task::Poll::Ready(done) => *output = Some(done),
                    std::task::Poll::Pending => waiting = true,
                }
            }
        }
        if waiting {
            std::task::Poll::Pending
        } else {
            std::task::Poll::Ready(())
        }
    })
    .await;
    outputs.into_iter().map(Option::unwrap).collect()
}

/// The reference log: sealed records as it was given them, and the lease
/// with the port's contract and nothing else. The fields are the log of
/// the tests' own tenant; any other tenant has a log of its own inside.
#[derive(Clone, Default)]
pub(crate) struct MemLog {
    pub sealed: Arc<Mutex<Vec<SealedRecord>>>,
    lease: Arc<Mutex<Option<Granted>>>,
    fault: Option<LogFault>,
    /// The logs of the other tenants, by tenant id.
    others: Arc<Mutex<BTreeMap<String, Arc<MemLog>>>>,
    /// Whether this is one of those: the log of one other tenant.
    inner: bool,
    /// How many appends landed.
    pub appends: Arc<AtomicU64>,
    /// How many records reads have handed out.
    pub reads: Arc<AtomicU64>,
    /// While set, every append fails as a store would, and nothing lands.
    pub failing: Arc<AtomicBool>,
    /// An append waits for this before it lands: a test that holds it keeps
    /// the writer busy.
    pub gate: Arc<tokio::sync::Mutex<()>>,
    /// The holder whose renewals do not reach the log, as those of a
    /// process cut off from its store would not.
    cut_off: Arc<Mutex<Option<String>>>,
    /// The deployment's keys: they travel with the log, so every rig over
    /// this log takes its keys from the same key role and master key.
    keyring: Arc<std::sync::OnceLock<Arc<Keyring>>>,
    /// The key role behind `keyring`, for a test that removes a key.
    keys: Arc<std::sync::OnceLock<Arc<MemKeys>>>,
    /// How many renewals were granted.
    pub renewals: Arc<AtomicU64>,
    /// The tenant's maintenance mark, while it stands.
    maintenance: Arc<Mutex<Option<String>>>,
    /// The tenant's backup hold, while it has not run out.
    backup: Arc<Mutex<Option<BackupHold>>>,
    /// The baseline the tenant's log holds.
    baseline: Arc<Mutex<Option<Baseline>>>,
}

/// A backup's hold on a tenant's log.
struct BackupHold {
    holder: String,
    expires: SystemTime,
}

/// The lease a log last granted, and whether it was given up since.
struct Granted {
    lease: Lease,
    released: bool,
}

impl MemLog {
    /// A log with one defect.
    pub(crate) fn faulty(fault: LogFault) -> Self {
        Self {
            fault: Some(fault),
            ..Self::default()
        }
    }

    /// Another handle on the same log, as a process opened afresh would
    /// have: it sees the same records, marks and baseline.
    pub(crate) fn another_handle(&self) -> Self {
        self.clone()
    }

    /// A log that holds the records before `position` and shares this
    /// one's key role: what an older backup of this log restores to beside
    /// the key role as it is now.
    pub(crate) fn cut_before(&self, position: u64) -> Arc<Self> {
        let kept: Vec<SealedRecord> = self
            .sealed
            .lock()
            .unwrap()
            .iter()
            .filter(|record| record.position().0 < position)
            .cloned()
            .collect();
        Arc::new(Self {
            sealed: Arc::new(Mutex::new(kept)),
            keyring: Arc::clone(&self.keyring),
            keys: Arc::clone(&self.keys),
            ..Self::default()
        })
    }

    /// The head: the last record's position, or the baseline's reach when
    /// the tail is empty.
    fn head_now(&self) -> u64 {
        let tail = self
            .sealed
            .lock()
            .unwrap()
            .last()
            .map_or(0, |record| record.position().0);
        let through = self
            .baseline
            .lock()
            .unwrap()
            .as_ref()
            .map_or(0, |baseline| baseline.through.0);
        tail.max(through)
    }

    /// Every record, opened. A test that damaged one sees the failure here.
    pub(crate) fn records(&self) -> Vec<LogRecord> {
        let sealed = self.sealed.lock().unwrap().clone();
        let keyring = self.keyring();
        sealed
            .iter()
            .map(|sealed| wait(sealed.open(&tenant(), &keyring)).unwrap())
            .collect()
    }

    /// `record` sealed as the tests' tenant's writer seals it, with keys
    /// from this log's key role.
    pub(crate) fn seal(&self, record: &LogRecord) -> SealedRecord {
        let keyring = self.keyring();
        let owners = engram_data::seal::owners(std::slice::from_ref(record)).unwrap();
        let keys = wait(keyring.keys(&tenant(), &owners)).unwrap();
        engram_data::seal(record, &tenant(), &keys).unwrap()
    }

    pub(crate) fn len(&self) -> usize {
        self.sealed.lock().unwrap().len()
    }

    /// Change the record at `index` and seal it again, as a writer that
    /// wrote something else would have: every checksum still holds, so what
    /// a test sees is how the content is judged.
    pub(crate) fn tamper(&self, index: usize, change: impl FnOnce(&mut LogRecord)) {
        let mut record = self.records().swap_remove(index);
        change(&mut record);
        let resealed = self.seal(&record);
        self.sealed.lock().unwrap()[index] = resealed;
    }

    /// Change one byte of the record at `index` and leave its checksum as
    /// it was, as a damaged disk would.
    pub(crate) fn damage(&self, index: usize) {
        let mut sealed = self.sealed.lock().unwrap();
        let stored = &sealed[index];
        let mut bytes = stored.bytes().to_vec();
        let last = bytes.len() - 2;
        bytes[last] ^= 1;
        sealed[index] = SealedRecord::restore(
            stored.format(),
            Position::from(stored.position().0),
            stored.operation().cloned(),
            bytes,
            stored.checksum(),
        );
    }

    /// The key role of the deployment this log belongs to.
    pub(crate) fn keys(&self) -> Arc<MemKeys> {
        Arc::clone(self.keys.get_or_init(|| Arc::new(MemKeys::default())))
    }

    /// The keyring of the deployment this log belongs to.
    pub(crate) fn keyring(&self) -> Arc<Keyring> {
        let keys = self.keys();
        Arc::clone(
            self.keyring
                .get_or_init(|| engram_conformance::master::keyring(keys)),
        )
    }

    /// Append a record a test crafted, sealed as a writer would seal it.
    pub(crate) fn push(&self, record: &LogRecord) {
        let sealed = self.seal(record);
        self.sealed.lock().unwrap().push(sealed);
    }

    /// The epoch of the lease the log last granted; 0 before the first.
    pub(crate) fn epoch(&self) -> u64 {
        self.lease
            .lock()
            .unwrap()
            .as_ref()
            .map_or(0, |granted| granted.lease.epoch())
    }

    /// Make the lease held now run out, as time passing would.
    pub(crate) fn expire_lease(&self) {
        if let Some(granted) = self.lease.lock().unwrap().as_mut() {
            granted.lease = Lease::granted(
                granted.lease.holder(),
                granted.lease.epoch(),
                SystemTime::UNIX_EPOCH,
            );
        }
    }

    /// Cut the writer that holds the lease now off from the log: from here
    /// on its renewals fail as a store that cannot be reached would fail
    /// them, until [`Self::reconnect`].
    pub(crate) fn cut_the_holder_off(&self) {
        let holder = self
            .lease
            .lock()
            .unwrap()
            .as_ref()
            .map(|granted| granted.lease.holder().to_owned());
        *self.cut_off.lock().unwrap() = holder;
    }

    pub(crate) fn reconnect(&self) {
        *self.cut_off.lock().unwrap() = None;
    }

    /// The log of another tenant than the tests' own, made when first
    /// asked for. `None` when this log is the one that holds `tenant`.
    fn other(&self, tenant: &TenantId) -> Option<Arc<Self>> {
        if self.inner || tenant.as_str() == self::tenant().as_str() {
            return None;
        }
        Some(Arc::clone(
            self.others
                .lock()
                .unwrap()
                .entry(tenant.to_string())
                .or_insert_with(|| {
                    Arc::new(Self {
                        fault: self.fault,
                        inner: true,
                        ..Self::default()
                    })
                }),
        ))
    }

    /// Whether `lease` is the grant the tenant stands under.
    fn stands(&self, lease: &Lease) -> bool {
        self.lease
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|granted| !granted.released && granted.lease.same_grant(lease))
    }
}

#[async_trait]
impl LogStore for MemLog {
    async fn head(&self, tenant: &TenantId) -> Result<Position, LogError> {
        if let Some(other) = self.other(tenant) {
            return other.head(tenant).await;
        }
        Ok(Position::from(self.head_now()))
    }
    async fn acquire(
        &self,
        tenant: &TenantId,
        holder: &str,
        ttl: Duration,
    ) -> Result<Lease, AcquireError> {
        if let Some(other) = self.other(tenant) {
            return other.acquire(tenant, holder, ttl).await;
        }
        let now = SystemTime::now();
        let mut current = self.lease.lock().unwrap();
        let mut epoch = 0;
        if let Some(granted) = current.as_ref() {
            epoch = granted.lease.epoch();
            if !granted.released && granted.lease.expires() > now {
                if self.fault == Some(LogFault::AcquireIgnoresHolder) {
                    return Ok(Lease::granted(holder, epoch, now + ttl));
                }
                return if granted.lease.holder() == holder {
                    Ok(granted.lease.clone())
                } else {
                    Err(AcquireError::Held {
                        expires: granted.lease.expires(),
                    })
                };
            }
        }
        if self.fault != Some(LogFault::EpochStandsStill) || epoch == 0 {
            epoch += 1;
        }
        let lease = Lease::granted(holder, epoch, now + ttl);
        *current = Some(Granted {
            lease: lease.clone(),
            released: false,
        });
        Ok(lease)
    }
    async fn renew(
        &self,
        tenant: &TenantId,
        lease: &Lease,
        ttl: Duration,
    ) -> Result<Lease, LogError> {
        if let Some(other) = self.other(tenant) {
            return other.renew(tenant, lease, ttl).await;
        }
        if self.cut_off.lock().unwrap().as_deref() == Some(lease.holder()) {
            return Err(LogError::Io("the log cannot be reached".to_owned()));
        }
        if !self.stands(lease) {
            return Err(LogError::NotWriter);
        }
        let renewed = Lease::granted(lease.holder(), lease.epoch(), SystemTime::now() + ttl);
        self.renewals.fetch_add(1, Ordering::SeqCst);
        *self.lease.lock().unwrap() = Some(Granted {
            lease: renewed.clone(),
            released: false,
        });
        Ok(renewed)
    }
    async fn release(&self, tenant: &TenantId, lease: &Lease) -> Result<(), LogError> {
        if let Some(other) = self.other(tenant) {
            return other.release(tenant, lease).await;
        }
        let mut current = self.lease.lock().unwrap();
        match current.as_mut() {
            None => Ok(()),
            Some(granted) if granted.released => Ok(()),
            Some(granted) if granted.lease.same_grant(lease) => {
                granted.released = self.fault != Some(LogFault::ReleaseKeepsLease);
                Ok(())
            }
            Some(_) => Err(LogError::NotWriter),
        }
    }
    async fn append(
        &self,
        tenant: &TenantId,
        lease: &Lease,
        expected: Position,
        records: &[SealedRecord],
    ) -> Result<Position, LogError> {
        if let Some(other) = self.other(tenant) {
            return other.append(tenant, lease, expected, records).await;
        }
        let _open = self.gate.lock().await;
        if self.failing.load(Ordering::SeqCst) {
            return Err(LogError::Io("injected".to_owned()));
        }
        // The lease is checked under the same lock the records land under.
        let head = self.head_now();
        let mut sealed = self.sealed.lock().unwrap();
        if !self.stands(lease) && self.fault != Some(LogFault::AppendIgnoresLease) {
            return Err(LogError::NotWriter);
        }
        let follows = records
            .iter()
            .zip(head + 1..)
            .all(|(record, position)| record.position().0 == position);
        if expected.0 != head || !follows {
            return Err(LogError::Maintenance(format!(
                "append expecting {} on a log at {head}",
                expected.0
            )));
        }
        sealed.extend_from_slice(records);
        self.appends.fetch_add(1, Ordering::SeqCst);
        drop(sealed);
        Ok(Position::from(self.head_now()))
    }
    async fn read(
        &self,
        tenant: &TenantId,
        from: Position,
        limit: usize,
    ) -> Result<Vec<SealedRecord>, LogError> {
        if let Some(other) = self.other(tenant) {
            return other.read(tenant, from, limit).await;
        }
        let baseline = self.baseline.lock().unwrap().clone();
        let mut read: Vec<SealedRecord> = Vec::new();
        if let Some(baseline) = baseline {
            read.extend(
                baseline
                    .records
                    .iter()
                    .filter(|record| record.position().0 >= from.0)
                    .take(limit)
                    .cloned(),
            );
            if read.len() < limit {
                let after = from.0.max(baseline.through.0 + 1);
                read.extend(
                    self.sealed
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|record| record.position().0 >= after)
                        .take(limit - read.len())
                        .cloned(),
                );
            }
        } else {
            read.extend(
                self.sealed
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|record| record.position().0 >= from.0)
                    .take(limit)
                    .cloned(),
            );
        }
        self.reads.fetch_add(wire(read.len()), Ordering::SeqCst);
        Ok(read)
    }
    async fn position_of(
        &self,
        tenant: &TenantId,
        operation: &OperationId,
    ) -> Result<Option<Position>, LogError> {
        if let Some(other) = self.other(tenant) {
            return other.position_of(tenant, operation).await;
        }
        let tail = self
            .sealed
            .lock()
            .unwrap()
            .iter()
            .find(|record| record.operation() == Some(operation))
            .map(|record| record.position().clone());
        if tail.is_some() {
            return Ok(tail);
        }
        Ok(self.baseline.lock().unwrap().as_ref().and_then(|baseline| {
            baseline
                .records
                .iter()
                .find(|record| record.operation() == Some(operation))
                .map(|record| record.position().clone())
        }))
    }
    async fn maintenance(&self, tenant: &TenantId) -> Result<Option<String>, LogError> {
        if let Some(other) = self.other(tenant) {
            return other.maintenance(tenant).await;
        }
        Ok(self.maintenance.lock().unwrap().clone())
    }
    async fn mark_maintenance(&self, tenant: &TenantId, reason: &str) -> Result<(), LogError> {
        if let Some(other) = self.other(tenant) {
            return other.mark_maintenance(tenant, reason).await;
        }
        *self.maintenance.lock().unwrap() = Some(reason.to_owned());
        Ok(())
    }
    async fn clear_maintenance(&self, tenant: &TenantId) -> Result<(), LogError> {
        if let Some(other) = self.other(tenant) {
            return other.clear_maintenance(tenant).await;
        }
        if self.fault != Some(LogFault::MaintenanceSticks) {
            *self.maintenance.lock().unwrap() = None;
        }
        Ok(())
    }
    async fn hold_backup(
        &self,
        tenant: &TenantId,
        holder: &str,
        ttl: Duration,
    ) -> Result<(), LogError> {
        if let Some(other) = self.other(tenant) {
            return other.hold_backup(tenant, holder, ttl).await;
        }
        *self.backup.lock().unwrap() = Some(BackupHold {
            holder: holder.to_owned(),
            expires: SystemTime::now() + ttl,
        });
        Ok(())
    }
    async fn release_backup(&self, tenant: &TenantId, holder: &str) -> Result<(), LogError> {
        if let Some(other) = self.other(tenant) {
            return other.release_backup(tenant, holder).await;
        }
        let mut hold = self.backup.lock().unwrap();
        if hold
            .as_ref()
            .is_some_and(|standing| standing.holder == holder)
        {
            *hold = None;
        }
        Ok(())
    }
    async fn backup_held(&self, tenant: &TenantId) -> Result<bool, LogError> {
        if let Some(other) = self.other(tenant) {
            return other.backup_held(tenant).await;
        }
        let hold = self.backup.lock().unwrap();
        Ok(hold.as_ref().is_some_and(|standing| {
            self.fault == Some(LogFault::HoldNeverExpires) || standing.expires > SystemTime::now()
        }))
    }
    async fn install_baseline(
        &self,
        tenant: &TenantId,
        baseline: &Baseline,
    ) -> Result<(), LogError> {
        if let Some(other) = self.other(tenant) {
            return other.install_baseline(tenant, baseline).await;
        }
        let head = self.head_now();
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
        if self.fault == Some(LogFault::BaselineNotKept) {
            return Ok(());
        }
        *self.baseline.lock().unwrap() = Some(baseline.clone());
        if self.fault == Some(LogFault::HoldOnBaseline) {
            *self.backup.lock().unwrap() = Some(BackupHold {
                holder: "backup-late".to_owned(),
                expires: SystemTime::now() + Duration::from_millis(300),
            });
        }
        Ok(())
    }
    async fn baseline(&self, tenant: &TenantId) -> Result<Option<BaselineInfo>, LogError> {
        if let Some(other) = self.other(tenant) {
            return other.baseline(tenant).await;
        }
        Ok(self
            .baseline
            .lock()
            .unwrap()
            .as_ref()
            .map(|baseline| BaselineInfo {
                id: baseline.id.clone(),
                through: baseline.through.clone(),
                digest: baseline.digest.clone(),
            }))
    }
    async fn baseline_records(
        &self,
        tenant: &TenantId,
        id: &str,
    ) -> Result<Option<Vec<SealedRecord>>, LogError> {
        if let Some(other) = self.other(tenant) {
            return other.baseline_records(tenant, id).await;
        }
        Ok(self
            .baseline
            .lock()
            .unwrap()
            .as_ref()
            .filter(|baseline| baseline.id == id)
            .map(|baseline| baseline.records.clone()))
    }
    async fn delete_prefix(&self, tenant: &TenantId, through: Position) -> Result<(), LogError> {
        if let Some(other) = self.other(tenant) {
            return other.delete_prefix(tenant, through).await;
        }
        let baseline = self.baseline.lock().unwrap().clone();
        let Some(baseline) = baseline else {
            return Err(LogError::Corrupt(
                "no baseline reaches there, so nothing is deleted".to_owned(),
            ));
        };
        if through.0 > baseline.through.0 {
            return Err(LogError::Corrupt(format!(
                "the baseline reaches {} and not {through}",
                baseline.through.0
            )));
        }
        let mut sealed = self.sealed.lock().unwrap();
        sealed.retain(|record| record.position().0 > through.0);
        if self.fault == Some(LogFault::PrefixDeleteRewritesTail) {
            sealed.pop();
        }
        Ok(())
    }
}

/// A deliberate defect of the state backend, used to show that a check
/// notices a backend that breaks the port's contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StateFault {
    /// An apply leaves the keys it was told to delete.
    DeleteSkipped,
    /// A scan leaves out the greatest key of its range.
    ScanDropsLast,
    /// A descending scan answers in ascending order.
    ScanIgnoresDirection,
    /// A scan takes the end of its range in.
    ScanIncludesEnd,
    /// A put of a key that has a value keeps the old one.
    PutKeepsOld,
    /// An apply writes its keys and leaves the watermark where it was.
    WatermarkNotWritten,
    /// A view reads the table as it is when asked, not as it was when the
    /// view was opened.
    ViewReadsLive,
}

/// The reference state backend: one ordered map and its watermark per
/// tenant, with the port's contract and nothing else. A view holds the read
/// lock, so an apply waits for the views opened before it.
#[derive(Default)]
pub(crate) struct MemStates {
    tables: Mutex<BTreeMap<String, Arc<RwLock<MemTable>>>>,
    fault: Option<StateFault>,
    /// How many applies took effect.
    pub applies: AtomicU64,
    /// While set, every apply fails as a store would.
    pub failing: AtomicBool,
}

#[derive(Default)]
struct MemTable {
    watermark: u64,
    entries: BTreeMap<Vec<u8>, Vec<u8>>,
}

impl MemStates {
    /// A backend with one defect.
    pub(crate) fn faulty(fault: StateFault) -> Self {
        Self {
            fault: Some(fault),
            ..Self::default()
        }
    }

    fn table(&self, tenant: &TenantId) -> Arc<RwLock<MemTable>> {
        Arc::clone(
            self.tables
                .lock()
                .unwrap()
                .entry(tenant.to_string())
                .or_default(),
        )
    }

    /// Claim a watermark the entries were never folded to.
    pub(crate) fn set_watermark(&self, watermark: u64) {
        self.table(&tenant()).blocking_write().watermark = watermark;
    }

    /// Put a key the log never wrote, as a damaged store would.
    pub(crate) fn insert(&self, key: Vec<u8>, value: Vec<u8>) {
        self.table(&tenant())
            .blocking_write()
            .entries
            .insert(key, value);
    }

    /// Change the value under `key` in place, as a damaged store would.
    pub(crate) fn rewrite(&self, key: &[u8], change: impl FnOnce(&[u8]) -> Vec<u8>) {
        let table = self.table(&tenant());
        let mut table = table.blocking_write();
        let changed = change(table.entries.get(key).unwrap());
        table.entries.insert(key.to_vec(), changed);
    }
}

struct MemView {
    table: OwnedRwLockReadGuard<MemTable>,
    fault: Option<StateFault>,
}

/// The view of a backend with [`StateFault::ViewReadsLive`]: it holds the
/// table, not a moment of it.
struct LiveView {
    table: Arc<RwLock<MemTable>>,
    opened_at: u64,
}

#[async_trait]
impl StateView for LiveView {
    fn watermark(&self) -> Position {
        Position::from(self.opened_at)
    }
    async fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StateError> {
        Ok(self.table.read().await.entries.get(key).cloned())
    }
    async fn scan(
        &self,
        range: &KeyRange,
        direction: Direction,
        limit: usize,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, StateError> {
        let now = MemView {
            table: Arc::clone(&self.table).read_owned().await,
            fault: None,
        };
        now.scan(range, direction, limit).await
    }
}

#[async_trait]
impl StateView for MemView {
    fn watermark(&self) -> Position {
        Position::from(self.table.watermark)
    }
    async fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StateError> {
        Ok(self.table.entries.get(key).cloned())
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
        let end = match self.fault {
            Some(StateFault::ScanIncludesEnd) => Bound::Included(range.end.as_slice()),
            _ => Bound::Excluded(range.end.as_slice()),
        };
        let mut within: Vec<(Vec<u8>, Vec<u8>)> = self
            .table
            .entries
            .range::<[u8], _>((Bound::Included(range.start.as_slice()), end))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        if self.fault == Some(StateFault::ScanDropsLast) {
            within.pop();
        }
        if direction == Direction::Descending
            && self.fault != Some(StateFault::ScanIgnoresDirection)
        {
            within.reverse();
        }
        within.truncate(limit);
        Ok(within)
    }
}

#[async_trait]
impl StateStore for MemStates {
    async fn view(&self, tenant: &TenantId) -> Result<Box<dyn StateView>, StateError> {
        if self.fault == Some(StateFault::ViewReadsLive) {
            let table = self.table(tenant);
            let opened_at = table.read().await.watermark;
            return Ok(Box::new(LiveView { table, opened_at }));
        }
        let table = self.table(tenant).read_owned().await;
        Ok(Box::new(MemView {
            table,
            fault: self.fault,
        }))
    }
    async fn apply(
        &self,
        tenant: &TenantId,
        from: Position,
        through: Position,
        writes: &[Write],
    ) -> Result<Applied, StateError> {
        if self.failing.load(Ordering::SeqCst) {
            return Err(StateError::Io("injected".to_owned()));
        }
        let table = self.table(tenant);
        let mut table = table.write().await;
        let watermark = Position::from(table.watermark);
        if through.0 <= watermark.0 {
            return Ok(Applied::Before);
        }
        if from.0 > watermark.0 + 1 {
            return Err(StateError::Gap { watermark });
        }
        if from.0 <= watermark.0 {
            return Err(StateError::Straddles { watermark });
        }
        for write in writes {
            match (write, self.fault) {
                (Write::Put(key, value), Some(StateFault::PutKeepsOld)) => {
                    table.entries.entry(key.clone()).or_insert(value.clone());
                }
                (Write::Put(key, value), _) => {
                    table.entries.insert(key.clone(), value.clone());
                }
                (Write::Delete(_), Some(StateFault::DeleteSkipped)) => {}
                (Write::Delete(key), _) => {
                    table.entries.remove(key);
                }
            }
        }
        if self.fault != Some(StateFault::WatermarkNotWritten) {
            table.watermark = through.0;
        }
        self.applies.fetch_add(1, Ordering::SeqCst);
        Ok(Applied::Now)
    }
    async fn reset(&self, tenant: &TenantId) -> Result<(), StateError> {
        *self.table(tenant).write().await = MemTable::default();
        Ok(())
    }
}

/// Media fixtures: a digest and a size per index. The bytes themselves never
/// reach these tests.
pub(crate) fn media_digest(index: usize) -> Digest {
    Digest::try_from(format!("sha256:{:064x}", index + 1)).unwrap()
}

pub(crate) fn media_size(index: usize) -> u64 {
    10 + wire(index)
}

#[derive(Default)]
pub(crate) struct MemContent {
    sizes: Mutex<BTreeMap<String, u64>>,
}

impl MemContent {
    pub(crate) fn with_fixtures(count: usize) -> Self {
        let content = Self::default();
        for index in 0..count {
            content
                .sizes
                .lock()
                .unwrap()
                .insert(media_digest(index).to_string(), media_size(index));
        }
        content
    }
}

#[async_trait]
impl ContentStore for MemContent {
    async fn has(
        &self,
        tenant: &TenantId,
        digest: &Digest,
        size: u64,
    ) -> Result<bool, ContentError> {
        Ok(self.size(tenant, digest).await? == Some(size))
    }
    async fn put(
        &self,
        _tenant: &TenantId,
        digest: &Digest,
        bytes: &[u8],
    ) -> Result<(), ContentError> {
        self.sizes
            .lock()
            .unwrap()
            .insert(digest.to_string(), wire(bytes.len()));
        Ok(())
    }
    async fn size(&self, _tenant: &TenantId, digest: &Digest) -> Result<Option<u64>, ContentError> {
        Ok(self.sizes.lock().unwrap().get(digest.as_str()).copied())
    }
    async fn verify(&self, tenant: &TenantId, digest: &Digest) -> Result<(), ContentError> {
        match self.size(tenant, digest).await? {
            Some(_) => Ok(()),
            None => Err(ContentError::Missing),
        }
    }
    async fn read_range(
        &self,
        _tenant: &TenantId,
        _digest: &Digest,
        _start: u64,
        _end: u64,
    ) -> Result<Vec<u8>, ContentError> {
        Err(ContentError::Missing)
    }
    // This store stands in for bytes that are already there; nothing is
    // sent to it in parts.
    async fn begin_upload(
        &self,
        _tenant: &TenantId,
        _digest: &Digest,
        _size: u64,
    ) -> Result<Begun, ContentError> {
        Err(no_uploads())
    }
    async fn upload(&self, _tenant: &TenantId, _upload: &UploadId) -> Result<Upload, ContentError> {
        Err(no_uploads())
    }
    async fn put_part(
        &self,
        _tenant: &TenantId,
        _upload: &UploadId,
        _part: u64,
        _bytes: &[u8],
    ) -> Result<(), ContentError> {
        Err(no_uploads())
    }
    async fn complete_upload(
        &self,
        _tenant: &TenantId,
        _upload: &UploadId,
    ) -> Result<(), ContentError> {
        Err(no_uploads())
    }
    async fn abort_upload(
        &self,
        _tenant: &TenantId,
        _upload: &UploadId,
    ) -> Result<(), ContentError> {
        Err(no_uploads())
    }
    async fn expire_uploads(
        &self,
        _tenant: &TenantId,
        _now: SystemTime,
    ) -> Result<u64, ContentError> {
        Err(no_uploads())
    }
    // What this store holds is in the clear, as an earlier program kept it.
    async fn blob_of(
        &self,
        _tenant: &TenantId,
        _digest: &Digest,
    ) -> Result<Option<engram_data::ports::BlobId>, ContentError> {
        Ok(None)
    }
}

fn no_uploads() -> ContentError {
    ContentError::Io("this test store takes no uploads".to_owned())
}

/// Item ids in minting order, so a failure message names the same ids on
/// every run.
#[derive(Default)]
pub(crate) struct SeqIds(AtomicU64);

impl IdSource for SeqIds {
    fn item_id(&self) -> String {
        format!("item-{}", self.0.fetch_add(1, Ordering::SeqCst) + 1)
    }
}

pub(crate) fn model() -> ActiveModel {
    model_with_limit(1024)
}

pub(crate) fn model_with_limit(sources_per_item: u64) -> ActiveModel {
    ActiveModel {
        domain: "default".to_owned(),
        limits: Limits {
            text_body_bytes: 1 << 20,
            media_bytes: 1 << 20,
            sources_per_item,
        },
        policy: engram_kernel::policy::Policy::default(),
        covenant: engram_kernel::constraint::Covenant::default(),
    }
}

pub(crate) fn attribution(who: &str, intent: &str) -> Attribution {
    Attribution {
        initiated_by: who.to_owned(),
        intent: intent.to_owned(),
        occurred_at: "unix:1".to_owned(),
        parent_tx: None,
    }
}

/// What one read holds: a view of the state, opened once, and the log.
pub(crate) struct Reader {
    tenant: TenantId,
    view: Box<dyn StateView>,
    log: Arc<MemLog>,
    keyring: Arc<Keyring>,
}

impl Reader {
    pub(crate) fn source(&self) -> Source<'_> {
        Source {
            tenant: &self.tenant,
            view: self.view.as_ref(),
            log: self.log.as_ref(),
            keyring: self.keyring.as_ref(),
            scope: everything(),
        }
    }
}

/// A caller of one tenant's writer: the requests a test sends, built the
/// way the face builds them. It does not care what the writer commits to.
pub(crate) struct Driver {
    pub writer: Writer,
}

/// The real commit path over in-memory ports.
pub(crate) struct Rig {
    pub log: Arc<MemLog>,
    pub states: Arc<MemStates>,
    /// The keys the rig's records are sealed with.
    pub keyring: Arc<Keyring>,
    driver: Driver,
}

impl std::ops::Deref for Rig {
    type Target = Driver;
    fn deref(&self) -> &Driver {
        &self.driver
    }
}

impl Default for Rig {
    fn default() -> Self {
        Self::new()
    }
}

impl Rig {
    pub(crate) fn new() -> Self {
        Self::with_limit(1024)
    }

    /// A rig whose items may carry at most `sources_per_item` citations.
    pub(crate) fn with_limit(sources_per_item: u64) -> Self {
        Self::on(MemStates::default(), sources_per_item)
    }

    /// A rig whose current state is kept by `states`.
    pub(crate) fn on(states: MemStates, sources_per_item: u64) -> Self {
        Self::over(
            Arc::new(MemLog::default()),
            Arc::new(states),
            sources_per_item,
            WriterLimits::default(),
        )
    }

    /// A rig whose domain model is `model` and whose items may cite up to
    /// the limit it declares.
    pub(crate) fn with_model(model: ActiveModel) -> Self {
        let log = Arc::new(MemLog::default());
        let states = Arc::new(MemStates::default());
        let driver = Driver::start_with(
            Stores {
                log: Arc::<MemLog>::clone(&log),
                states: Arc::<MemStates>::clone(&states),
                content: Some(Arc::new(MemContent::with_fixtures(super::MEDIA_COUNT))),
                projector: None,
                keyring: log.keyring(),
            },
            model,
            WriterLimits::default(),
            0,
        );
        Self {
            keyring: log.keyring(),
            log,
            states,
            driver,
        }
    }

    /// A rig whose writer advances a keyword side-band after each group.
    pub(crate) fn indexed(projector: Arc<Projector>) -> Self {
        Self::build(
            Arc::new(MemLog::default()),
            Arc::new(MemStates::default()),
            1024,
            WriterLimits::default(),
            Some(projector),
        )
    }

    /// A rig over a log and a state that may be shared with another rig, as
    /// two processes share a store.
    pub(crate) fn over(
        log: Arc<MemLog>,
        states: Arc<MemStates>,
        sources_per_item: u64,
        limits: WriterLimits,
    ) -> Self {
        Self::build(log, states, sources_per_item, limits, None)
    }

    fn build(
        log: Arc<MemLog>,
        states: Arc<MemStates>,
        sources_per_item: u64,
        limits: WriterLimits,
        projector: Option<Arc<Projector>>,
    ) -> Self {
        // A rig that joins a log already written mints from a range of its
        // own, as two processes never mint the same id.
        let first_id = wire(log.len()) * 1000;
        let driver = Driver::start(
            Stores {
                log: Arc::<MemLog>::clone(&log),
                states: Arc::<MemStates>::clone(&states),
                content: Some(Arc::new(MemContent::with_fixtures(super::MEDIA_COUNT))),
                projector,
                keyring: log.keyring(),
            },
            sources_per_item,
            limits,
            first_id,
        );
        Self {
            keyring: log.keyring(),
            log,
            states,
            driver,
        }
    }
}

impl Driver {
    /// Start a tenant on `stores` the way a process does: the writer first,
    /// then the state caught up with the log. Item ids are minted in order
    /// from `first_id`, so two drivers given the same requests mint the
    /// same ids.
    pub(crate) fn start(
        stores: Stores,
        sources_per_item: u64,
        limits: WriterLimits,
        first_id: u64,
    ) -> Self {
        Self::start_with(stores, model_with_limit(sources_per_item), limits, first_id)
    }

    pub(crate) fn start_with(
        stores: Stores,
        model: ActiveModel,
        limits: WriterLimits,
        first_id: u64,
    ) -> Self {
        let writer = wait(async {
            let (log, states, keyring) = (
                Arc::clone(&stores.log),
                Arc::clone(&stores.states),
                Arc::clone(&stores.keyring),
            );
            let writer = Writer::start(
                tenant(),
                stores,
                model,
                Arc::new(SeqIds(AtomicU64::new(first_id))),
                limits,
            )
            .await
            .unwrap();
            // What a start does before it serves; a state the log cannot be
            // folded into is the next write's business to report.
            let _ = catch_up(&tenant(), log.as_ref(), states.as_ref(), &keyring).await;
            writer
        });
        Self { writer }
    }

    pub(crate) fn envelope(
        &self,
        kind: MutationKind,
        at: &str,
        payload: Payload,
        based_on: Option<u64>,
        intent: &str,
    ) -> Envelope {
        Envelope::from(Typed {
            kind,
            item_id: item_id(&self.writer.mint_item_id()),
            path: path(at),
            payload,
            based_on: based_on.map(version),
            attribution: attribution("agent-a", intent),
        })
    }

    pub(crate) fn submit(&self, envelope: Envelope) -> SubmitResult {
        wait(self.writer.submit(
            None,
            &Batch {
                envelopes: vec![envelope],
            },
            &owner(),
        ))
    }

    /// A text write as an envelope, for a test that submits it itself.
    pub(crate) fn text(&self, at: &str, body: &str, based_on: Option<u64>) -> Envelope {
        self.envelope(
            MutationKind::TextPut,
            at,
            Payload::Text {
                body: body.to_owned(),
                derivation: None,
            },
            based_on,
            "tool:text_write",
        )
    }

    /// Hand several one-envelope batches to the writer at once, each under
    /// its operation id, and give their answers in order. They reach the
    /// writer's queue together, so they are one group when they fit in one.
    pub(crate) fn together(&self, batches: Vec<(Option<&str>, Envelope)>) -> Vec<SubmitResult> {
        let batches: Vec<(Option<OperationId>, Batch)> = batches
            .into_iter()
            .map(|(operation, envelope)| {
                (
                    operation.map(|name| OperationId::try_from(name).unwrap()),
                    Batch {
                        envelopes: vec![envelope],
                    },
                )
            })
            .collect();
        let owner = owner();
        wait(all(batches
            .iter()
            .map(|(operation, batch)| self.writer.submit(operation.clone(), batch, &owner))
            .collect()))
    }

    pub(crate) fn write(&self, at: &str, body: &str, based_on: Option<u64>) -> SubmitResult {
        self.write_claimed(at, body, based_on, None)
    }

    pub(crate) fn write_claimed(
        &self,
        at: &str,
        body: &str,
        based_on: Option<u64>,
        derivation: Option<DerivationClaim>,
    ) -> SubmitResult {
        self.submit(self.envelope(
            MutationKind::TextPut,
            at,
            Payload::Text {
                body: body.to_owned(),
                derivation,
            },
            based_on,
            "tool:text_write",
        ))
    }

    pub(crate) fn append(&self, at: &str, addition: &str) -> SubmitResult {
        self.append_claimed(at, addition, None)
    }

    /// Change parts of a text: the item by its identifier, the version the
    /// edits were written against, and the edits as the wire spells them.
    pub(crate) fn edit(
        &self,
        item: &ItemId,
        based_on: u64,
        edits: serde_json::Value,
    ) -> SubmitResult {
        self.submit(Self::edit_envelope(item, based_on, edits))
    }

    /// A range edit as an envelope, for a test that submits it itself.
    pub(crate) fn edit_envelope(
        item: &ItemId,
        based_on: u64,
        edits: serde_json::Value,
    ) -> Envelope {
        let mut payload = serde_json::json!({"form": "text_edit"});
        payload["edits"] = edits;
        Envelope {
            kind: "text_edit".to_owned(),
            target: Target::Item {
                item_id: item.clone(),
            },
            payload,
            based_on: Some(version(based_on)),
            attribution: attribution("agent-a", "tool:text_edit"),
        }
    }

    pub(crate) fn append_claimed(
        &self,
        at: &str,
        addition: &str,
        derivation: Option<DerivationClaim>,
    ) -> SubmitResult {
        self.submit(self.envelope(
            MutationKind::TextAppend,
            at,
            Payload::TextAppend {
                addition: addition.to_owned(),
                derivation,
            },
            None,
            "tool:text_append",
        ))
    }

    /// Send one generated operation as a caller would. Bases and claims are
    /// resolved against the model before it applies the operation; `ids`
    /// maps model item numbers to the ids the committer minted.
    pub(crate) fn drive(&self, model: &Model, ids: &[String], op: &Op) -> SubmitResult {
        let claimed = |claim: &Option<Claim>| claim.as_ref().map(|c| derivation(model, ids, c));
        match op {
            Op::Write {
                path,
                body,
                base,
                derived_from,
            } => self.write_claimed(
                PATHS[*path],
                body,
                model.resolve_base(PATHS[*path], *base),
                claimed(derived_from),
            ),
            Op::Append {
                path,
                addition,
                derived_from,
            } => self.append_claimed(PATHS[*path], addition, claimed(derived_from)),
            Op::MediaWrite { path, media, base } => self.media_write(
                PATHS[*path],
                *media,
                model.resolve_base(PATHS[*path], *base),
            ),
            Op::Move { from, to, base } => self.move_item(
                PATHS[*from],
                PATHS[*to],
                model.resolve_base(PATHS[*from], *base),
            ),
            Op::Delete { path, base } => {
                self.delete(PATHS[*path], model.resolve_base(PATHS[*path], *base))
            }
        }
    }

    pub(crate) fn media_write(
        &self,
        at: &str,
        media: usize,
        based_on: Option<u64>,
    ) -> SubmitResult {
        self.submit(self.envelope(
            MutationKind::MediaPut,
            at,
            Payload::Media {
                media_type: "application/octet-stream".to_owned(),
                size: media_size(media),
                digest: media_digest(media),
                title: None,
            },
            based_on,
            "tool:media_write",
        ))
    }

    pub(crate) fn move_item(&self, from: &str, to: &str, based_on: Option<u64>) -> SubmitResult {
        self.submit(self.envelope(
            MutationKind::ItemMove,
            from,
            Payload::Move { to: path(to) },
            based_on,
            "tool:item_move",
        ))
    }

    pub(crate) fn delete(&self, at: &str, based_on: Option<u64>) -> SubmitResult {
        self.submit(self.delete_envelope(at, based_on))
    }

    /// A deletion by path as an envelope, for a test that submits it itself.
    pub(crate) fn delete_envelope(&self, at: &str, based_on: Option<u64>) -> Envelope {
        self.envelope(
            MutationKind::ItemDelete,
            at,
            Payload::Delete,
            based_on,
            "tool:item_delete",
        )
    }
}

impl Rig {
    /// What a read of the rig's state reads from. It holds a view, so it is
    /// dropped before the next write.
    pub(crate) fn reader(&self) -> Reader {
        Reader {
            tenant: tenant(),
            view: self.view(),
            log: Arc::clone(&self.log),
            keyring: self.log.keyring(),
        }
    }

    /// One view of the rig's current state, as a read opens it.
    pub(crate) fn view(&self) -> Box<dyn StateView> {
        wait(self.states.view(&tenant())).unwrap()
    }

    /// The state a restarted process would fold from this log alone.
    pub(crate) fn refold(&self) -> Picture {
        let fresh = MemStates::default();
        wait(catch_up(
            &tenant(),
            self.log.as_ref(),
            &fresh,
            &self.log.keyring(),
        ))
        .unwrap();
        let view = wait(fresh.view(&tenant())).unwrap();
        wait(picture(view.as_ref()))
    }

    /// The rig's current state, read back whole.
    pub(crate) fn snapshot(&self) -> Picture {
        wait(picture(self.view().as_ref()))
    }
}

/// A generated claim as the kernel takes it. A citation of an item the model
/// has not handed out names an id nobody minted.
fn derivation(model: &Model, ids: &[String], claim: &Claim) -> DerivationClaim {
    let resolved = model.resolve(claim);
    DerivationClaim {
        kind: resolved.kind,
        processor: resolved.processor,
        sources: resolved
            .sources
            .iter()
            .map(|citation| CitationClaim {
                item_id: item_id(
                    ids.get(citation.item)
                        .map_or("never-minted", String::as_str),
                ),
                version: version(citation.version),
                range: citation.range.map(|span| {
                    let unit = match span.unit {
                        Unit::Bytes => RangeUnit::Bytes,
                        Unit::Ms => RangeUnit::Ms,
                        Unit::Pages => RangeUnit::Pages,
                    };
                    SourceRange::new(unit, span.start, span.end).unwrap()
                }),
                at: citation
                    .at
                    .map(|(start, end)| ByteSpan::new(start, end).unwrap()),
            })
            .collect(),
    }
}

/// The receipt of a write that must have been applied.
pub(crate) fn applied(result: SubmitResult) -> Receipt {
    match result {
        SubmitResult::Applied { receipt } => receipt,
        other => panic!("expected applied, got {other:?}"),
    }
}

/// The tenant's owner: every verb on the whole tenant.
fn owner() -> engram_data::authorize::Caller {
    engram_data::authorize::Caller::owner(
        engram_contract::TenantId::try_from("owner").expect("a tenant id"),
    )
}

/// What the tenant's owner reads: every item, through the deployment's
/// grants alone.
pub(crate) fn everything() -> &'static engram_data::scope::ReadScope {
    static EVERYTHING: std::sync::LazyLock<engram_data::scope::ReadScope> =
        std::sync::LazyLock::new(|| engram_data::scope::ReadScope::initial(&owner(), "default"));
    &EVERYTHING
}
