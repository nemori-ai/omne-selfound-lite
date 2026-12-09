//! In-memory ports and a rig that runs the real commit path on them.
//!
//! The property tests commit thousands of records per run. The file backend
//! syncs every append and every snapshot, which would turn seconds into
//! minutes, so these tests use ports that keep the same contract in memory.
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
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio::sync::RwLock;

use super::lineage::{Claim, Unit};
use super::{Model, Op, PATHS, wire};
use engram_contract::{
    Digest, ItemId, OperationId, Path, Position, Receipt, SubmitResult, TenantId, Version,
};
use engram_data::current::CurrentState;
use engram_data::ports::{
    ContentError, ContentStore, LogError, LogStore, StateError, StateStore, WriteLock,
};
use engram_data::record::LogRecord;
use engram_data::seal::SealedRecord;
use engram_data::{Committer, IdSource, load};
use engram_kernel::{
    ActiveModel, Attribution, Batch, ByteSpan, CitationClaim, DerivationClaim, Envelope, History,
    Limits, MutationKind, Payload, Policy, RangeUnit, SourceRange,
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

struct NoLock;
impl WriteLock for NoLock {}

/// Run a future to its end on this thread. The tests stay synchronous; only
/// the ports are awaited.
pub(crate) fn wait<F: Future>(future: F) -> F::Output {
    thread_local! {
        static RUNTIME: tokio::runtime::Runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a current-thread runtime builds");
    }
    RUNTIME.with(|runtime| runtime.block_on(future))
}

/// A log that keeps sealed records as it was given them.
#[derive(Default)]
pub(crate) struct MemLog {
    pub sealed: Mutex<Vec<SealedRecord>>,
}

impl MemLog {
    /// Every record, opened. A test that damaged one sees the failure here.
    pub(crate) fn records(&self) -> Vec<LogRecord> {
        self.sealed
            .lock()
            .unwrap()
            .iter()
            .map(|sealed| sealed.open().unwrap())
            .collect()
    }

    pub(crate) fn len(&self) -> usize {
        self.sealed.lock().unwrap().len()
    }

    /// Change the record at `index` in place, as someone editing the stored
    /// bytes would: the record's own checksum is left as `change` leaves it.
    pub(crate) fn tamper(&self, index: usize, change: impl FnOnce(&mut LogRecord)) {
        let mut sealed = self.sealed.lock().unwrap();
        let mut record: LogRecord = serde_json::from_slice(sealed[index].bytes()).unwrap();
        change(&mut record);
        sealed[index] = SealedRecord::headerless(serde_json::to_vec(&record).unwrap()).unwrap();
    }

    /// Append a record a test crafted, sealed as a writer would seal it.
    pub(crate) fn push(&self, record: &LogRecord) {
        self.sealed.lock().unwrap().push(engram_data::seal(record));
    }
}

#[async_trait]
impl LogStore for MemLog {
    async fn head(&self, _tenant: &TenantId) -> Result<Position, LogError> {
        Ok(Position::from(wire(self.sealed.lock().unwrap().len())))
    }
    async fn append(
        &self,
        _tenant: &TenantId,
        expected: Position,
        records: &[SealedRecord],
    ) -> Result<Position, LogError> {
        let mut sealed = self.sealed.lock().unwrap();
        let head = wire(sealed.len());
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
        Ok(Position::from(wire(sealed.len())))
    }
    async fn read(
        &self,
        _tenant: &TenantId,
        from: Position,
        limit: usize,
    ) -> Result<Vec<SealedRecord>, LogError> {
        Ok(self
            .sealed
            .lock()
            .unwrap()
            .iter()
            .filter(|record| record.position().0 >= from.0)
            .take(limit)
            .cloned()
            .collect())
    }
    async fn position_of(
        &self,
        _tenant: &TenantId,
        operation: &OperationId,
    ) -> Result<Option<Position>, LogError> {
        Ok(self
            .sealed
            .lock()
            .unwrap()
            .iter()
            .find(|record| record.operation() == Some(operation))
            .map(|record| record.position().clone()))
    }
    async fn repair_tail(&self, tenant: &TenantId) -> Result<Position, LogError> {
        self.head(tenant).await
    }
    async fn write_lock(&self, _tenant: &TenantId) -> Result<Box<dyn WriteLock>, LogError> {
        Ok(Box::new(NoLock))
    }
}

/// What a snapshot store answers on load.
#[derive(Default)]
pub(crate) enum Stored {
    #[default]
    Nothing,
    Snapshot(Box<CurrentState>),
    /// A file that is there but does not parse as the current shape.
    Unparseable,
}

#[derive(Default)]
pub(crate) struct MemStates {
    pub stored: Mutex<Stored>,
    pub saves: AtomicU64,
}

#[async_trait]
impl StateStore for MemStates {
    async fn load(&self, _tenant: &TenantId) -> Result<Option<CurrentState>, StateError> {
        match &*self.stored.lock().unwrap() {
            Stored::Nothing => Ok(None),
            Stored::Snapshot(snapshot) => Ok(Some((**snapshot).clone())),
            Stored::Unparseable => Err(StateError::Corrupt(
                "the snapshot does not parse".to_owned(),
            )),
        }
    }
    async fn save(&self, _tenant: &TenantId, snapshot: &CurrentState) -> Result<(), StateError> {
        *self.stored.lock().unwrap() = Stored::Snapshot(Box::new(snapshot.clone()));
        self.saves.fetch_add(1, Ordering::SeqCst);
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
        policy: Policy {
            text_history: History::Versioned,
            media_bytes_immutable: true,
        },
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

/// The real commit path over in-memory ports.
pub(crate) struct Rig {
    pub log: Arc<MemLog>,
    pub states: Arc<MemStates>,
    pub state: Arc<RwLock<CurrentState>>,
    pub committer: Committer,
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
        let log = Arc::new(MemLog::default());
        let states = Arc::new(MemStates::default());
        let current = wait(load(&tenant(), log.as_ref(), states.as_ref())).unwrap();
        let state = Arc::new(RwLock::new(current));
        let committer = Committer::new(
            Arc::<MemLog>::clone(&log),
            Arc::<MemStates>::clone(&states),
            Arc::new(MemContent::with_fixtures(super::MEDIA_COUNT)),
            model_with_limit(sources_per_item),
            Arc::clone(&state),
            Arc::new(SeqIds::default()),
        );
        Self {
            log,
            states,
            state,
            committer,
        }
    }

    pub(crate) fn envelope(
        &self,
        kind: MutationKind,
        at: &str,
        payload: Payload,
        based_on: Option<u64>,
        intent: &str,
    ) -> Envelope {
        Envelope {
            kind,
            item_id: item_id(&self.committer.mint_item_id()),
            path: path(at),
            payload,
            based_on: based_on.map(version),
            attribution: attribution("agent-a", intent),
        }
    }

    pub(crate) fn submit(&self, envelope: Envelope) -> SubmitResult {
        wait(self.committer.submit(
            &tenant(),
            None,
            &Batch {
                envelopes: vec![envelope],
            },
        ))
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
        self.submit(self.envelope(
            MutationKind::ItemDelete,
            at,
            Payload::Delete,
            based_on,
            "tool:item_delete",
        ))
    }

    /// The state a restarted process would fold from this log alone.
    pub(crate) fn refold(&self) -> CurrentState {
        wait(load(&tenant(), self.log.as_ref(), &MemStates::default())).unwrap()
    }

    pub(crate) fn snapshot(&self) -> CurrentState {
        self.state.blocking_read().clone()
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
