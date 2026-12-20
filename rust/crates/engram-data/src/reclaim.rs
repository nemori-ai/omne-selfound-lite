//! Reclaim: the prefix of a tenant's log replaced by a baseline that keeps
//! what is still promised.
//!
//! A reclaim works on the log through its head `P` and the state as it
//! stands there. For each item it decides how many of its first versions
//! are no longer promised ([`no_longer_promised`], the one place that
//! says), and writes a baseline: each record of `1..=P` at its own
//! position, sealed again where it changed. A version that is no longer
//! promised stays in its record as a stub: it holds nothing a read could
//! serve, and keeps what the item's later versions are folded against. The
//! first version kept after a removed one is written whole. A record whose
//! items were all erased keeps only its operation id and receipt.
//!
//! Before anything is written the baseline is folded on its own and
//! compared with the state key by key: only the rows of the removed
//! versions and the references they held may differ. The baseline carries
//! the reclaim record at `P + 1`, so installing it is the commit: the log
//! holds both or neither. The tenant is marked under maintenance just
//! before; after the commit the state is brought to what the baseline
//! folds to, the old prefix is deleted, and the mark is cleared. A run that
//! finds the mark and the baseline it names finishes that reclaim; a mark
//! whose baseline was never installed is cleared, and the reclaim starts
//! over.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, UNIX_EPOCH};

use async_trait::async_trait;
use engram_contract::{Digest, ItemId, Position, TenantId, Version};
use engram_kernel::SYSTEM_DOMAIN;
use engram_kernel::policy::{History, Policy, Retention};
use serde_json::{Map, Value};

use crate::fold::{self, FoldError};
use crate::keyring::{Keyring, KeyringError};
use crate::keys::{self, DEFAULT_DOMAIN};
use crate::media;
use crate::model;
use crate::offset;
use crate::ports::{
    Baseline, BlobStore, ContentError, Direction, KeyRange, LoadError, LogError, LogStore,
    StateError, StateStore, StateView, Write,
};
use crate::record::{
    LogRecord, RecordedEffect, RecordedGathered, RecordedHunk, RecordedReceipt, RecordedReclaim,
    RecordedSettled, RecordedTarget, RecordedValue, sha256_hex,
};
use crate::seal::{OpenError, OpenedRecord, SealError, SealedRecord, prepare};
use crate::state::{self, ItemKind};
use crate::structure;

/// How many records one read of the log asks for.
const PAGE: usize = 256;
/// How long a reclaim waits between two looks at a backup hold.
const HOLD_POLL: Duration = Duration::from_millis(100);
const SECONDS_PER_DAY: u64 = 86_400;
/// What every reclaim's maintenance mark and baseline name starts with.
const RECLAIM: &str = "reclaim-";

/// When a version stopped being an item's latest one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Replaced {
    /// An earlier reclaim removed it.
    Gone,
    /// The version after it was made at this second.
    At(u64),
    /// The time it was replaced does not read.
    Unknown,
}

/// How many of an item's first versions are no longer promised: versions 1
/// through the answer. `replaced[k - 1]` says when version `k` stopped
/// being the latest, so the item has `replaced.len() + 1` versions, and
/// the latest is always kept. The policy is the one in effect now: a
/// legal hold that has ended no longer holds.
///
/// | history | retention | no longer promised |
/// | --- | --- | --- |
/// | any | legal hold | none |
/// | latest | any other | every version before the latest |
/// | versioned or immutable | forever or on request | none |
/// | versioned or immutable | a period of days | those replaced at least that long ago |
pub fn no_longer_promised(
    history: History,
    retention: &Retention,
    replaced: &[Replaced],
    now: u64,
) -> u64 {
    let all = offset::wire(replaced.len());
    match (retention, history) {
        (Retention::LegalHold { .. }, _)
        | (Retention::Forever | Retention::OnRequest, History::Versioned | History::Immutable) => 0,
        (_, History::Latest) => all,
        (Retention::Period { days }, History::Versioned | History::Immutable) => {
            let kept_for = days.saturating_mul(SECONDS_PER_DAY);
            offset::wire(
                replaced
                    .iter()
                    .take_while(|replaced| match replaced {
                        Replaced::Gone => true,
                        Replaced::At(at) => at.saturating_add(kept_for) <= now,
                        Replaced::Unknown => false,
                    })
                    .count(),
            )
        }
    }
}

/// The second an attribution's time names, when it reads as one.
fn seconds_of(occurred_at: &str) -> Option<u64> {
    occurred_at.strip_prefix("unix:")?.parse().ok()
}

/// Why a reclaim did not run, or stopped.
#[derive(Debug)]
pub enum ReclaimError {
    /// A backup holds the tenant's log.
    BackupInProgress,
    /// The tenant is under maintenance for something other than a reclaim.
    Maintenance(String),
    /// The baseline does not fold to the state it replaces: what differs.
    Differs(String),
    Log(LogError),
    State(StateError),
    Content(ContentError),
    Keys(KeyringError),
    Seal(String),
}

impl std::fmt::Display for ReclaimError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BackupInProgress => {
                f.write_str("BackupInProgress: a backup holds the log; reclaim once it is done")
            }
            Self::Maintenance(reason) => write!(f, "the tenant is under maintenance: {reason}"),
            Self::Differs(what) => write!(
                f,
                "the baseline does not fold to the current state, so nothing was written: {what}"
            ),
            Self::Log(error) => write!(f, "the log: {error:?}"),
            Self::State(error) => write!(f, "the current state: {error:?}"),
            Self::Content(error) => write!(f, "the content role: {error:?}"),
            Self::Keys(error) => write!(f, "the keys: {error}"),
            Self::Seal(error) => write!(f, "a record: {error}"),
        }
    }
}

impl std::error::Error for ReclaimError {}

impl From<LogError> for ReclaimError {
    fn from(error: LogError) -> Self {
        Self::Log(error)
    }
}

impl From<StateError> for ReclaimError {
    fn from(error: StateError) -> Self {
        Self::State(error)
    }
}

impl From<ContentError> for ReclaimError {
    fn from(error: ContentError) -> Self {
        Self::Content(error)
    }
}

impl From<KeyringError> for ReclaimError {
    fn from(error: KeyringError) -> Self {
        Self::Keys(error)
    }
}

impl From<SealError> for ReclaimError {
    fn from(error: SealError) -> Self {
        Self::Seal(error.to_string())
    }
}

impl From<OpenError> for ReclaimError {
    fn from(error: OpenError) -> Self {
        Self::Seal(error.to_string())
    }
}

impl From<FoldError> for ReclaimError {
    fn from(error: FoldError) -> Self {
        match error {
            FoldError::Refused(why) => Self::Seal(why),
            FoldError::State(error) => Self::State(error),
        }
    }
}

impl From<LoadError> for ReclaimError {
    fn from(error: LoadError) -> Self {
        match error {
            LoadError::Log(error) => Self::Log(error),
            LoadError::State(error) => Self::State(error),
            LoadError::Maintenance(why) => Self::Seal(why),
        }
    }
}

/// What a reclaim did.
#[derive(Debug, Clone)]
pub enum Outcome {
    /// Nothing in the log is past its promise: the log is as it was.
    NothingToReclaim { head: Position, swept: usize },
    /// The prefix through `through` is replaced; `versions` versions were
    /// removed, `records` records changed, and `swept` unreferenced media
    /// runs were removed.
    Reclaimed {
        through: Position,
        versions: usize,
        records: usize,
        swept: usize,
    },
    /// A reclaim that had committed was finished.
    Finished { through: Position, swept: usize },
}

/// One tenant's stores, as a reclaim works on them.
pub struct Reclaim<'a> {
    pub tenant: &'a TenantId,
    pub log: &'a dyn LogStore,
    pub states: &'a dyn StateStore,
    pub keyring: &'a Keyring,
    /// The content role, when the deployment holds one: unreferenced runs
    /// and stale upload slots are swept from it.
    pub blobs: Option<&'a dyn BlobStore>,
    /// Seconds since the Unix epoch: what a period of days is judged against.
    pub now: u64,
    /// How long an uncommitted upload stays untouched before a sweep drops it.
    pub upload_grace: Duration,
}

// The stores are trait objects with no Debug of their own.
impl std::fmt::Debug for Reclaim<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reclaim")
            .field("tenant", self.tenant)
            .field("now", &self.now)
            .finish_non_exhaustive()
    }
}

/// The maintenance mark a reclaim leaves while it runs.
fn mark_of(id: &str, through: u64) -> String {
    format!(
        "{id}: a reclaim through position {through} is under way; run `engramd reclaim` to \
         finish it"
    )
}

/// The baseline a reclaim mark names; `None` for a mark something else
/// left.
fn marked_baseline(reason: &str) -> Option<&str> {
    let (id, _) = reason.split_once(": ")?;
    id.starts_with(RECLAIM).then_some(id)
}

/// What a start does with a reclaim that stopped: a mark whose baseline
/// was never installed is cleared, since that reclaim did not commit. A
/// mark whose baseline is installed stays: the tenant is not served until
/// the reclaim is run again and finishes. The caller holds the tenant's
/// lease.
///
/// # Errors
/// The log cannot be read or written.
pub async fn settle_after_start(log: &dyn LogStore, tenant: &TenantId) -> Result<(), LogError> {
    let Some(reason) = log.maintenance(tenant).await? else {
        return Ok(());
    };
    let Some(id) = marked_baseline(&reason) else {
        return Ok(());
    };
    let installed = log.baseline(tenant).await?;
    if installed.is_none_or(|baseline| baseline.id != id) {
        log.clear_maintenance(tenant).await?;
    }
    Ok(())
}

impl Reclaim<'_> {
    /// Run a reclaim, or finish one that committed. The caller holds the
    /// tenant's lease.
    ///
    /// # Errors
    /// [`ReclaimError::BackupInProgress`] while a backup holds the log;
    /// [`ReclaimError::Maintenance`] when something else put the tenant
    /// under maintenance; [`ReclaimError::Differs`] when the baseline would
    /// not fold to the state, and nothing is written; a store failure.
    pub async fn run(&self) -> Result<Outcome, ReclaimError> {
        if let Some(reason) = self.log.maintenance(self.tenant).await? {
            match marked_baseline(&reason) {
                Some(id) => {
                    let installed = self.log.baseline(self.tenant).await?;
                    if installed.is_some_and(|baseline| baseline.id == id) {
                        let (through, swept) = self.finish(id).await?;
                        return Ok(Outcome::Finished { through, swept });
                    }
                    // Marked and never committed: the log is as it was.
                    self.log.clear_maintenance(self.tenant).await?;
                }
                None => return Err(ReclaimError::Maintenance(reason)),
            }
        }
        if self.log.backup_held(self.tenant).await? {
            return Err(ReclaimError::BackupInProgress);
        }
        let head = fold::catch_up(self.tenant, self.log, self.states, self.keyring).await?;
        let view = self.states.view(self.tenant).await?;
        let plan = self.plan(view.as_ref(), head.0).await?;
        if plan.changed == 0 {
            let swept = self.sweep(view.as_ref(), &[]).await?;
            return Ok(Outcome::NothingToReclaim { head, swept });
        }
        self.verify(view.as_ref(), &plan).await?;
        drop(view);

        let id = format!("{RECLAIM}{}", head.0);
        let through = head.0 + 1;
        let digest = digest_of(&plan.records);
        let reclaim = self
            .seal(&LogRecord {
                position: through,
                operation_id: None,
                fingerprint: None,
                domain: DEFAULT_DOMAIN.to_owned(),
                schema_version: 0,
                batch: Vec::new(),
                attribution: Vec::new(),
                effects: Vec::new(),
                receipt: RecordedReceipt {
                    operation_id: None,
                    position: Position::from(through),
                    settled: Vec::new(),
                    warnings: Vec::new(),
                },
                reclaim: Some(RecordedReclaim {
                    through: std::num::NonZeroU64::new(head.0).ok_or_else(|| {
                        ReclaimError::Seal("an empty log has nothing to reclaim".into())
                    })?,
                    baseline: id.clone(),
                    digest: digest.to_string(),
                }),
            })
            .await?;
        let mut records = plan.records;
        records.push(reclaim);
        let baseline = Baseline {
            id: id.clone(),
            through: Position::from(through),
            digest: digest_of(&records),
            records,
        };
        self.log
            .mark_maintenance(self.tenant, &mark_of(&id, head.0))
            .await?;
        #[cfg(debug_assertions)]
        crate::crash::stop_at("reclaim_before_baseline");
        self.log.install_baseline(self.tenant, &baseline).await?;
        #[cfg(debug_assertions)]
        crate::crash::stop_at("reclaim_after_baseline");
        let (_, swept) = self.finish(&id).await?;
        Ok(Outcome::Reclaimed {
            through: head,
            versions: plan.versions,
            records: plan.changed,
            swept,
        })
    }

    /// Finish a reclaim whose baseline `id` is installed: bring the state to
    /// what the baseline folds to, wait for any backup hold, delete the old
    /// prefix, sweep unreferenced bytes, and clear the mark. Each step can
    /// be done again.
    async fn finish(&self, id: &str) -> Result<(Position, usize), ReclaimError> {
        let records = self
            .log
            .baseline_records(self.tenant, id)
            .await?
            .ok_or_else(|| ReclaimError::Seal(format!("the baseline {id} is not held")))?;
        let Some(last) = records.last() else {
            return Err(ReclaimError::Seal(format!(
                "the baseline {id} holds no record"
            )));
        };
        let through = last.position().0;
        let replaced = through.saturating_sub(1);
        let reclaimed_runs = self.bring_state_to(&records, through).await?;
        #[cfg(debug_assertions)]
        crate::crash::stop_at("reclaim_after_state");
        while self.log.backup_held(self.tenant).await? {
            tokio::time::sleep(HOLD_POLL).await;
        }
        let half = replaced / 2;
        if half > 0 {
            self.log
                .delete_prefix(self.tenant, Position::from(half))
                .await?;
        }
        #[cfg(debug_assertions)]
        crate::crash::stop_at("reclaim_mid_prefix");
        self.log
            .delete_prefix(self.tenant, Position::from(replaced))
            .await?;
        #[cfg(debug_assertions)]
        crate::crash::stop_at("reclaim_before_sweep");
        let view = self.states.view(self.tenant).await?;
        let swept = self.sweep(view.as_ref(), &reclaimed_runs).await?;
        drop(view);
        self.log.clear_maintenance(self.tenant).await?;
        Ok((Position::from(replaced), swept))
    }

    async fn sweep(
        &self,
        view: &dyn StateView,
        reclaimed_runs: &[(String, Option<String>)],
    ) -> Result<usize, ReclaimError> {
        let Some(blobs) = self.blobs else {
            return Ok(0);
        };
        let now = UNIX_EPOCH + Duration::from_secs(self.now);
        let before = now.checked_sub(self.upload_grace).unwrap_or(UNIX_EPOCH);
        Ok(media::sweep_unreferenced(
            blobs,
            self.keyring,
            view,
            self.tenant,
            before,
            reclaimed_runs,
        )
        .await?)
    }

    /// Make the state what `records`, the baseline, folds to, at `through`.
    /// The state stands at the position before the reclaim record, or at
    /// the record itself once a step that folded it has run. Also returns
    /// every `(digest, blob)` named by a reclaimed media stub in `records`.
    async fn bring_state_to(
        &self,
        records: &[SealedRecord],
        through: u64,
    ) -> Result<Vec<(String, Option<String>)>, ReclaimError> {
        let mut folded = Scratch::default();
        let mut reclaimed_runs = Vec::new();
        for sealed in records {
            let opened = sealed.open_opened(self.tenant, self.keyring).await?;
            for effect in &opened.record.effects {
                if let RecordedEffect::PutNode {
                    reclaimed: Some(true),
                    value: RecordedValue::Media { digest, blob, .. },
                    ..
                } = effect
                {
                    reclaimed_runs.push((digest.clone(), blob.clone()));
                }
            }
            folded.fold(&opened).await?;
        }
        let view = self.states.view(self.tenant).await?;
        let watermark = view.watermark().0;
        let writes = folded.writes_from(view.as_ref()).await?;
        drop(view);
        if watermark + 1 == through {
            self.states
                .apply(
                    self.tenant,
                    Position::from(through),
                    Position::from(through),
                    &writes,
                )
                .await?;
            self.states.settle(self.tenant).await?;
            return Ok(reclaimed_runs);
        }
        if watermark == through && writes.is_empty() {
            return Ok(reclaimed_runs);
        }
        Err(ReclaimError::Differs(format!(
            "the state stands at position {watermark}, and the baseline's record is at {through}; \
             {} keys differ",
            writes.len()
        )))
    }

    /// Seal a record this program builds with the keys its parts take.
    async fn seal(&self, record: &LogRecord) -> Result<SealedRecord, ReclaimError> {
        let prepared = prepare(record)?;
        let owners: Vec<_> = prepared.owners().cloned().collect();
        let keys = self.keyring.keys(self.tenant, &owners).await?;
        Ok(prepared.seal(self.tenant, &keys)?)
    }

    /// Which versions are no longer promised, and the baseline's records
    /// through `head`.
    async fn plan(&self, view: &dyn StateView, head: u64) -> Result<Plan, ReclaimError> {
        let removed = self.removed(view).await?;
        let mut versions = 0;
        let mut whole: BTreeMap<ItemId, u64> = BTreeMap::new();
        for (item_id, gone) in &removed {
            versions += gone.versions.len();
            if gone.text
                && let Some(last) = gone.versions.last()
            {
                whole.insert(item_id.clone(), last + 1);
            }
        }
        let mut original = Scratch::default();
        let mut records = Vec::new();
        let mut changed = 0;
        let mut from = 1;
        while from <= head {
            let page = self
                .log
                .read(self.tenant, Position::from(from), PAGE)
                .await?;
            let Some(last) = page.last() else {
                break;
            };
            from = last.position().0 + 1;
            for sealed in page {
                if sealed.position().0 > head {
                    break;
                }
                let opened = sealed.open_opened(self.tenant, self.keyring).await?;
                original.fold(&opened).await?;
                match self
                    .kept(&sealed, &opened, &removed, &whole, &original)
                    .await?
                {
                    Some(rewritten) => {
                        changed += 1;
                        records.push(rewritten);
                    }
                    None => records.push(sealed),
                }
            }
        }
        Ok(Plan {
            records,
            removed,
            versions,
            changed,
        })
    }

    /// The record the baseline keeps at a position, when it is not the one
    /// the log holds: a record about versions no longer promised, one of an
    /// older format, or one whose items were all erased. `original` is the
    /// state just after the record.
    async fn kept(
        &self,
        sealed: &SealedRecord,
        opened: &OpenedRecord,
        removed: &BTreeMap<ItemId, Gone>,
        whole: &BTreeMap<ItemId, u64>,
        original: &Scratch,
    ) -> Result<Option<SealedRecord>, ReclaimError> {
        let record = &opened.record;
        if record.reclaim.is_some() {
            return Ok(None);
        }
        let erases = record
            .effects
            .iter()
            .any(|effect| matches!(effect, RecordedEffect::Erase { .. }));
        if !opened.erased.is_empty() {
            // A record of erased items keeps their operation id and receipt
            // and nothing else. One that also holds other items, or the
            // erasure itself, is kept as it is.
            if record.effects.is_empty() && !erases {
                return Ok(Some(self.seal(&hollow(record)).await?));
            }
            return Ok(None);
        }
        let touched = record.effects.iter().any(|effect| {
            subject(effect).is_some_and(|(item_id, version)| {
                removed
                    .get(item_id)
                    .is_some_and(|gone| gone.versions.contains(&version))
                    || whole.get(item_id) == Some(&version)
            })
        });
        if !touched && sealed.format() >= crate::seal::WRITTEN_FORMAT {
            return Ok(None);
        }
        let mut record = record.clone();
        for effect in &mut record.effects {
            let Some((item_id, version)) = subject(effect).map(|(id, v)| (id.clone(), v)) else {
                continue;
            };
            if removed
                .get(&item_id)
                .is_some_and(|gone| gone.versions.contains(&version))
            {
                stub(effect);
            } else if whole.get(&item_id) == Some(&version) {
                whole_at(effect, &item_id, version, original).await?;
            }
        }
        strip_payloads(&mut record, removed);
        Ok(Some(self.seal(&record).await?))
    }

    /// Per item, the versions that are no longer promised and still have
    /// their rows: what this reclaim removes.
    async fn removed(&self, view: &dyn StateView) -> Result<BTreeMap<ItemId, Gone>, ReclaimError> {
        let mut policies: BTreeMap<String, Policy> = BTreeMap::new();
        let mut removed = BTreeMap::new();
        for (key, bytes) in state::scan_all(view, keys::items()).await? {
            let Some(item_id) = keys::item_of(&key) else {
                continue;
            };
            let entry = state::item_entry(&bytes)?;
            let type_name = match entry.kind {
                ItemKind::Text => "text",
                ItemKind::Media => "media",
            };
            let policy = policy_of(view, &mut policies, &entry.domain).await?;
            let mut rows = Vec::new();
            for number in 1..=entry.version.get() {
                let at = Version::from(nonzero(number));
                rows.push(
                    state::version_row(view, &item_id, &at)
                        .await?
                        .map(|row| row.occurred_at),
                );
            }
            let gone = gone_of(
                policy,
                type_name,
                Some(entry.path.as_str()),
                &rows,
                self.now,
            );
            if !gone.is_empty() {
                removed.insert(
                    item_id,
                    Gone {
                        versions: gone,
                        text: entry.kind == ItemKind::Text,
                    },
                );
            }
        }
        for (key, _) in state::scan_all(view, keys::structures()).await? {
            let Some(item_id) = keys::structure_of(&key) else {
                continue;
            };
            let Some(entry) = structure::entry(view, &item_id).await? else {
                continue;
            };
            // Governance is kept in every version: grants, boundaries and
            // domains, and each domain's covenants and changesets.
            if entry.domain == SYSTEM_DOMAIN || governs(entry.type_number) {
                continue;
            }
            let schema = state::schema(view, &entry.domain).await?;
            let type_name = crate::graph::type_name_of(&schema, entry.type_number)
                .map_err(|error| ReclaimError::Seal(error.message))?;
            let policy = policy_of(view, &mut policies, &entry.domain).await?;
            let mut rows = Vec::new();
            for number in 1..=entry.version.get() {
                let at = Version::from(nonzero(number));
                rows.push(
                    structure::row(view, &item_id, &at)
                        .await?
                        .map(|row| row.occurred_at),
                );
            }
            let gone = gone_of(policy, type_name.as_str(), None, &rows, self.now);
            if !gone.is_empty() {
                removed.insert(
                    item_id,
                    Gone {
                        versions: gone,
                        text: false,
                    },
                );
            }
        }
        Ok(removed)
    }

    /// Fold the baseline's records on their own and compare the result
    /// with the state key by key. Only the rows of the removed versions and
    /// the references of the items that had them may differ.
    async fn verify(&self, view: &dyn StateView, plan: &Plan) -> Result<(), ReclaimError> {
        let mut folded = Scratch::default();
        for sealed in &plan.records {
            let opened = sealed.open_opened(self.tenant, self.keyring).await?;
            folded.fold(&opened).await?;
        }
        let now: BTreeMap<Vec<u8>, Vec<u8>> = state::scan_all(view, everything())
            .await?
            .into_iter()
            .collect();
        let mut unexpected = Vec::new();
        let keys: BTreeSet<&Vec<u8>> = now.keys().chain(folded.entries.keys()).collect();
        for key in keys {
            if now.get(key) == folded.entries.get(key) {
                continue;
            }
            let allowed = if let Some((item_id, version)) = keys::version_of(key) {
                !folded.entries.contains_key(key)
                    && plan
                        .removed
                        .get(&item_id)
                        .is_some_and(|gone| gone.versions.contains(&version))
            } else if let Some((_, item_id)) = keys::refs_of(key) {
                plan.removed.contains_key(&item_id)
            } else if let Some(digest) = keys::raw_of(key) {
                // Original bytes cited only by removed versions have no
                // references left after the reclaim, so their raw entry goes
                // with them.
                !folded.entries.contains_key(key)
                    && !folded
                        .entries
                        .keys()
                        .any(|k| keys::refs_of(k).is_some_and(|(d, _)| d == digest))
            } else {
                false
            };
            if !allowed {
                unexpected.push(String::from_utf8_lossy(key).into_owned());
            }
        }
        if unexpected.is_empty() {
            return Ok(());
        }
        let shown: Vec<&str> = unexpected.iter().take(5).map(String::as_str).collect();
        Err(ReclaimError::Differs(format!(
            "{} keys, among them {}",
            unexpected.len(),
            shown.join(", ")
        )))
    }
}

/// What this reclaim takes from one item.
#[derive(Debug)]
struct Gone {
    /// The versions removed, ascending: a run that ends before the latest.
    versions: Vec<u64>,
    text: bool,
}

/// The baseline's records through the head and what they remove.
struct Plan {
    records: Vec<SealedRecord>,
    removed: BTreeMap<ItemId, Gone>,
    versions: usize,
    /// How many records differ from the ones the log holds.
    changed: usize,
}

/// Whether a type is one of the types governance is kept in.
fn governs(type_number: u64) -> bool {
    engram_kernel::Schema::system()
        .types
        .iter()
        .chain(engram_kernel::Schema::domain_types().iter())
        .any(|declared| declared.number == type_number)
}

fn nonzero(number: u64) -> std::num::NonZeroU64 {
    std::num::NonZeroU64::new(number).unwrap_or(std::num::NonZeroU64::MIN)
}

/// The policy of a domain, read once per reclaim.
async fn policy_of<'p>(
    view: &dyn StateView,
    policies: &'p mut BTreeMap<String, Policy>,
    domain: &str,
) -> Result<&'p Policy, ReclaimError> {
    if !policies.contains_key(domain) {
        let (_, _, policy) = model::standing(view, domain).await?;
        policies.insert(domain.to_owned(), policy);
    }
    policies
        .get(domain)
        .ok_or_else(|| ReclaimError::Seal(format!("no policy was read for `{domain}`")))
}

/// The versions of one item this reclaim removes: those no longer promised
/// whose rows are still there. `rows[k - 1]` is the time on version `k`'s
/// row, `None` when an earlier reclaim removed it.
fn gone_of(
    policy: &Policy,
    type_name: &str,
    path: Option<&str>,
    rows: &[Option<String>],
    now: u64,
) -> Vec<u64> {
    let effective = policy.effective_at(type_name, path, Some(now));
    let replaced: Vec<Replaced> = rows
        .iter()
        .skip(1)
        .map(|row| match row {
            None => Replaced::Gone,
            Some(at) => seconds_of(at).map_or(Replaced::Unknown, Replaced::At),
        })
        .collect();
    let through = no_longer_promised(effective.history.0, &effective.retention.0, &replaced, now);
    (1..=through)
        .filter(|number| {
            usize::try_from(*number - 1)
                .ok()
                .and_then(|index| rows.get(index))
                .is_some_and(Option::is_some)
        })
        .collect()
}

/// The item and version an effect leaves a version of.
fn subject(effect: &RecordedEffect) -> Option<(&ItemId, u64)> {
    match effect {
        RecordedEffect::PutNode {
            item_id, version, ..
        }
        | RecordedEffect::PutKeyedNode {
            item_id, version, ..
        }
        | RecordedEffect::PutEdge {
            item_id, version, ..
        } => Some((item_id, version.get())),
        RecordedEffect::DeleteNode { .. }
        | RecordedEffect::PutType { .. }
        | RecordedEffect::DeleteStructure { .. }
        | RecordedEffect::Erase { .. } => None,
    }
}

/// Make a put of a version no longer promised a stub: it says it was
/// reclaimed, and keeps only what the item's later versions are folded
/// against. A text keeps no body; media keeps the run its bytes are in.
fn stub(effect: &mut RecordedEffect) {
    match effect {
        RecordedEffect::PutNode {
            value, reclaimed, ..
        } => {
            *reclaimed = Some(true);
            *value = match value {
                RecordedValue::Media {
                    media_type,
                    size,
                    digest,
                    blob,
                    ..
                } => RecordedValue::Media {
                    media_type: media_type.clone(),
                    size: *size,
                    digest: digest.clone(),
                    title: None,
                    blob: blob.clone(),
                },
                RecordedValue::Text { .. } | RecordedValue::TextPatch { .. } => {
                    RecordedValue::Text {
                        body: String::new(),
                        derivations: Vec::new(),
                        changed: Vec::new(),
                        continued: None,
                    }
                }
            };
        }
        RecordedEffect::PutKeyedNode {
            fields,
            derivations,
            reclaimed,
            ..
        }
        | RecordedEffect::PutEdge {
            fields,
            derivations,
            reclaimed,
            ..
        } => {
            *reclaimed = Some(true);
            fields.clear();
            derivations.clear();
        }
        RecordedEffect::DeleteNode { .. }
        | RecordedEffect::PutType { .. }
        | RecordedEffect::DeleteStructure { .. }
        | RecordedEffect::Erase { .. } => {}
    }
}

/// Write the first text version kept after removed ones whole: its body,
/// what it changed and the counts it goes on from, as the state had them
/// just after its record.
async fn whole_at(
    effect: &mut RecordedEffect,
    item_id: &ItemId,
    version: u64,
    original: &Scratch,
) -> Result<(), ReclaimError> {
    let RecordedEffect::PutNode { value, .. } = effect else {
        return Ok(());
    };
    let derivations = match value {
        RecordedValue::Text { derivations, .. } | RecordedValue::TextPatch { derivations, .. } => {
            derivations.clone()
        }
        RecordedValue::Media { .. } => return Ok(()),
    };
    let body = state::body(original, item_id).await?.unwrap_or_default();
    let entry = state::item(original, item_id)
        .await?
        .ok_or_else(|| ReclaimError::Seal(format!("item {item_id:?} is not in the state")))?;
    let row = state::version_row(original, item_id, &Version::from(nonzero(version)))
        .await?
        .ok_or_else(|| {
            ReclaimError::Seal(format!("version {version} of {item_id:?} has no row"))
        })?;
    let gathered = if entry.version.get() == version {
        entry.gathered()
    } else {
        // A later version of the same record moved the counts on; the
        // version kept whole is the keyframe from here.
        crate::revision::Gathered::default()
    };
    *value = RecordedValue::Text {
        body,
        derivations,
        changed: row
            .changed
            .unwrap_or_default()
            .iter()
            .map(|[start, old_len, new_len]| RecordedHunk {
                start: *start,
                old_len: *old_len,
                new_len: *new_len,
            })
            .collect(),
        continued: Some(RecordedGathered {
            patches: gathered.patches,
            bytes: gathered.bytes,
        }),
    };
    Ok(())
}

/// Take what an envelope asked out of the envelopes of removed versions:
/// their payloads carried the content. Each envelope that is not a type
/// declaration settled on the next item of the receipt, in order.
fn strip_payloads(record: &mut LogRecord, removed: &BTreeMap<ItemId, Gone>) {
    let mut items = record
        .receipt
        .settled
        .iter()
        .filter_map(|settled| match settled {
            RecordedSettled::Item { item_id, version } => Some((item_id.clone(), version.get())),
            RecordedSettled::Type { .. } => None,
        });
    for envelope in &mut record.batch {
        if matches!(envelope.target, RecordedTarget::Type { .. }) {
            continue;
        }
        let Some((item_id, version)) = items.next() else {
            break;
        };
        if removed
            .get(&item_id)
            .is_some_and(|gone| gone.versions.contains(&version))
        {
            envelope.payload = Value::Object(Map::new());
        }
    }
}

/// What the baseline keeps of a record whose items were all erased: its
/// place, its operation id and fingerprint, and its receipt.
fn hollow(record: &LogRecord) -> LogRecord {
    LogRecord {
        position: record.position,
        operation_id: record.operation_id.clone(),
        fingerprint: record.fingerprint.clone(),
        domain: record.domain.clone(),
        schema_version: record.schema_version,
        batch: Vec::new(),
        attribution: Vec::new(),
        effects: Vec::new(),
        receipt: record.receipt.clone(),
        reclaim: None,
    }
}

/// The checksum over records as the baseline keeps them: each line followed
/// by a newline.
pub(crate) fn digest_of(records: &[SealedRecord]) -> Digest {
    let mut bytes = Vec::new();
    for record in records {
        bytes.extend_from_slice(&record.line());
        bytes.push(b'\n');
    }
    Digest::try_from(format!("sha256:{}", sha256_hex(&bytes))).expect("a sha256 digest reads")
}

/// Every key of current state.
fn everything() -> KeyRange {
    KeyRange {
        start: Vec::new(),
        end: vec![u8::MAX],
    }
}

/// Fold `log` for `tenant` from position 1 (or its baseline) through `head`
/// into a fresh in-memory state view without writing anything to the data
/// root. Used by read-only commands such as export.
///
/// # Errors
/// The log cannot be read, has a hole below `head`, or a record cannot be
/// opened or folded.
pub async fn fold_read_only(
    tenant: &TenantId,
    log: &dyn LogStore,
    keyring: &Keyring,
) -> Result<(Position, Box<dyn StateView>), ReclaimError> {
    let head = log.head(tenant).await?;
    let mut folded = Scratch::default();
    let mut from = 1_u64;
    let mut reached = 0_u64;
    while from <= head.0 {
        let page = log.read(tenant, Position::from(from), PAGE).await?;
        let Some(last) = page.last() else {
            return Err(ReclaimError::Seal(format!(
                "the log has a hole at position {from} below head {}",
                head.0
            )));
        };
        let last_position = last.position().0;
        if last_position < from {
            return Err(ReclaimError::Seal(format!(
                "the log did not advance past position {from}"
            )));
        }
        for sealed in page {
            if sealed.position().0 > head.0 {
                break;
            }
            reached = sealed.position().0;
            let opened = sealed.open_opened(tenant, keyring).await?;
            folded.fold(&opened).await?;
        }
        from = last_position + 1;
    }
    if head.0 > 0 && reached < head.0 {
        return Err(ReclaimError::Seal(format!(
            "the log stopped at position {reached} before head {}",
            head.0
        )));
    }
    folded.watermark = head.0;
    Ok((head, Box::new(folded)))
}

/// A current state held in memory: what records fold to on their own.
#[derive(Default)]
struct Scratch {
    entries: BTreeMap<Vec<u8>, Vec<u8>>,
    watermark: u64,
}

impl Scratch {
    async fn fold(&mut self, opened: &OpenedRecord) -> Result<(), ReclaimError> {
        let writes = fold::fold_opened(self, opened).await?;
        for write in writes {
            match write {
                Write::Put(key, value) => {
                    self.entries.insert(key, value);
                }
                Write::Delete(key) => {
                    self.entries.remove(&key);
                }
            }
        }
        Ok(())
    }

    /// The writes that make `view` hold what this does.
    async fn writes_from(&self, view: &dyn StateView) -> Result<Vec<Write>, StateError> {
        let now: BTreeMap<Vec<u8>, Vec<u8>> = state::scan_all(view, everything())
            .await?
            .into_iter()
            .collect();
        let mut writes = Vec::new();
        for key in now.keys() {
            if !self.entries.contains_key(key) {
                writes.push(Write::Delete(key.clone()));
            }
        }
        for (key, value) in &self.entries {
            if now.get(key) != Some(value) {
                writes.push(Write::Put(key.clone(), value.clone()));
            }
        }
        Ok(writes)
    }
}

#[async_trait]
impl StateView for Scratch {
    fn watermark(&self) -> Position {
        Position::from(self.watermark)
    }

    async fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StateError> {
        Ok(self.entries.get(key).cloned())
    }

    async fn scan(
        &self,
        range: &KeyRange,
        direction: Direction,
        limit: usize,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, StateError> {
        let within = self
            .entries
            .range(range.start.clone()..range.end.clone())
            .map(|(key, value)| (key.clone(), value.clone()));
        Ok(match direction {
            Direction::Ascending => within.take(limit).collect(),
            Direction::Descending => within.rev().take(limit).collect(),
        })
    }
}
