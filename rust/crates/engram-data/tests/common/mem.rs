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
use std::sync::{Arc, Mutex, RwLock};

use super::wire;
use engram_contract::{
    Digest, ItemId, OperationId, Path, Position, Receipt, SubmitResult, TenantId, Version,
};
use engram_data::current::CurrentState;
use engram_data::ports::{
    ContentError, ContentStore, Fingerprint, LogError, LogStore, StateError, StateStore, WriteLock,
};
use engram_data::record::LogRecord;
use engram_data::{Committer, IdSource, load};
use engram_kernel::{
    ActiveModel, Attribution, Batch, Envelope, History, Limits, MutationKind, Payload, Policy,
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

#[derive(Default)]
pub(crate) struct MemLog {
    pub records: Mutex<Vec<LogRecord>>,
}

impl LogStore for MemLog {
    fn head(&self, _tenant: &TenantId) -> Result<Position, LogError> {
        Ok(Position::from(wire(self.records.lock().unwrap().len())))
    }
    fn append(
        &self,
        tenant: &TenantId,
        expected: Position,
        record: &LogRecord,
    ) -> Result<Position, LogError> {
        let head = self.head(tenant)?;
        if expected.0 != head.0 || record.position != head.0 + 1 {
            return Err(LogError::Maintenance(format!(
                "append at {} expecting {} on a log at {}",
                record.position, expected.0, head.0
            )));
        }
        self.records.lock().unwrap().push(record.clone());
        Ok(Position::from(record.position))
    }
    fn read(
        &self,
        _tenant: &TenantId,
        from: Position,
        limit: usize,
    ) -> Result<Vec<LogRecord>, LogError> {
        Ok(self
            .records
            .lock()
            .unwrap()
            .iter()
            .filter(|record| record.position >= from.0)
            .take(limit)
            .cloned()
            .collect())
    }
    fn receipt(
        &self,
        _tenant: &TenantId,
        operation: &OperationId,
    ) -> Result<Option<(Fingerprint, Receipt)>, LogError> {
        Ok(self
            .records
            .lock()
            .unwrap()
            .iter()
            .find(|record| record.operation_id.as_ref() == Some(operation))
            .map(|record| (record.fingerprint.clone(), record.receipt.clone())))
    }
    fn repair_tail(&self, tenant: &TenantId) -> Result<Position, LogError> {
        self.head(tenant)
    }
    fn write_lock(&self, _tenant: &TenantId) -> Result<Box<dyn WriteLock>, LogError> {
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

impl StateStore for MemStates {
    fn load(&self, _tenant: &TenantId) -> Result<Option<CurrentState>, StateError> {
        match &*self.stored.lock().unwrap() {
            Stored::Nothing => Ok(None),
            Stored::Snapshot(snapshot) => Ok(Some((**snapshot).clone())),
            Stored::Unparseable => Err(StateError::Corrupt(
                "the snapshot does not parse".to_owned(),
            )),
        }
    }
    fn save(&self, _tenant: &TenantId, snapshot: &CurrentState) -> Result<(), StateError> {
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

impl ContentStore for MemContent {
    fn has(&self, tenant: &TenantId, digest: &Digest, size: u64) -> Result<bool, ContentError> {
        Ok(self.size(tenant, digest)? == Some(size))
    }
    fn put(&self, _tenant: &TenantId, digest: &Digest, bytes: &[u8]) -> Result<(), ContentError> {
        self.sizes
            .lock()
            .unwrap()
            .insert(digest.to_string(), wire(bytes.len()));
        Ok(())
    }
    fn size(&self, _tenant: &TenantId, digest: &Digest) -> Result<Option<u64>, ContentError> {
        Ok(self.sizes.lock().unwrap().get(digest.as_str()).copied())
    }
    fn verify(&self, tenant: &TenantId, digest: &Digest) -> Result<(), ContentError> {
        match self.size(tenant, digest)? {
            Some(_) => Ok(()),
            None => Err(ContentError::Missing),
        }
    }
    fn read_range(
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
    ActiveModel {
        domain: "default".to_owned(),
        limits: Limits {
            text_body_bytes: 1 << 20,
            media_bytes: 1 << 20,
            sources_per_item: 1024,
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
        let log = Arc::new(MemLog::default());
        let states = Arc::new(MemStates::default());
        let current = load(&tenant(), log.as_ref(), states.as_ref()).unwrap();
        let state = Arc::new(RwLock::new(current));
        let committer = Committer::new(
            Arc::<MemLog>::clone(&log),
            Arc::<MemStates>::clone(&states),
            Arc::new(MemContent::with_fixtures(super::MEDIA_COUNT)),
            model(),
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
        self.committer.submit(
            &tenant(),
            None,
            &Batch {
                envelopes: vec![envelope],
            },
        )
    }

    pub(crate) fn write(&self, at: &str, body: &str, based_on: Option<u64>) -> SubmitResult {
        self.submit(self.envelope(
            MutationKind::TextPut,
            at,
            Payload::Text {
                body: body.to_owned(),
                derivation: None,
            },
            based_on,
            "tool:text_write",
        ))
    }

    pub(crate) fn append(&self, at: &str, addition: &str) -> SubmitResult {
        self.submit(self.envelope(
            MutationKind::TextAppend,
            at,
            Payload::TextAppend {
                addition: addition.to_owned(),
                derivation: None,
            },
            None,
            "tool:text_append",
        ))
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
        load(&tenant(), self.log.as_ref(), &MemStates::default()).unwrap()
    }

    pub(crate) fn snapshot(&self) -> CurrentState {
        self.state.read().unwrap().clone()
    }
}

/// The receipt of a write that must have been applied.
pub(crate) fn applied(result: SubmitResult) -> Receipt {
    match result {
        SubmitResult::Applied { receipt } => receipt,
        other => panic!("expected applied, got {other:?}"),
    }
}
