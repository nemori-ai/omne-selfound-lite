//! Projector contract: a failed advance is a counted warning, never a lost
//! write, and a fingerprint change rebuilds from zero.
//!
//! The index here is a fake on purpose: it is the one test double the slice
//! allows, because a real backend cannot be made to fail on demand.

use std::sync::{Arc, Mutex};

use engram_contract::{ItemId, OperationId, Position, Receipt, TenantId, Version};
use engram_data::current::CurrentState;
use engram_data::ports::{
    CandidatePage, IndexError, IndexMark, IndexOp, KeywordIndex, KeywordQuery, LogError, LogStore,
    WriteLock,
};
use engram_data::project::{Projector, Readiness, readiness};
use engram_data::record::LogRecord;

#[derive(Default)]
struct FakeIndex {
    mark: Mutex<Option<IndexMark>>,
    applies: Mutex<u32>,
    resets: Mutex<u32>,
    failing: Mutex<bool>,
}

impl KeywordIndex for FakeIndex {
    fn analysis(&self) -> String {
        "fake".to_owned()
    }
    fn mark(&self, _tenant: &TenantId) -> Result<Option<IndexMark>, IndexError> {
        Ok(self.mark.lock().unwrap().clone())
    }
    fn apply(
        &self,
        _tenant: &TenantId,
        _ops: &[IndexOp],
        mark: &IndexMark,
    ) -> Result<(), IndexError> {
        if *self.failing.lock().unwrap() {
            return Err(IndexError::Io("injected".to_owned()));
        }
        *self.mark.lock().unwrap() = Some(mark.clone());
        *self.applies.lock().unwrap() += 1;
        Ok(())
    }
    fn reset(&self, _tenant: &TenantId, fingerprint: &str) -> Result<(), IndexError> {
        *self.mark.lock().unwrap() = Some(IndexMark {
            watermark: Position::from(0u64),
            fingerprint: fingerprint.to_owned(),
        });
        *self.resets.lock().unwrap() += 1;
        Ok(())
    }
    fn search(
        &self,
        _tenant: &TenantId,
        _query: &KeywordQuery,
    ) -> Result<CandidatePage, IndexError> {
        Ok(CandidatePage {
            candidates: Vec::new(),
            total: 0,
        })
    }
    fn spans(&self, _query: &str, _passage: &str) -> Vec<(u64, u64)> {
        Vec::new()
    }
}

struct NoLock;
impl WriteLock for NoLock {}

struct FakeLog {
    records: Vec<LogRecord>,
}

impl LogStore for FakeLog {
    fn head(&self, _tenant: &TenantId) -> Result<Position, LogError> {
        Ok(Position::from(self.records.len() as u64))
    }
    fn append(&self, _t: &TenantId, _e: Position, _r: &LogRecord) -> Result<Position, LogError> {
        unimplemented!("the projector never appends")
    }
    fn read(
        &self,
        _t: &TenantId,
        from: Position,
        limit: usize,
    ) -> Result<Vec<LogRecord>, LogError> {
        Ok(self
            .records
            .iter()
            .filter(|record| record.position > from.0)
            .take(limit)
            .cloned()
            .collect())
    }
    fn receipt(
        &self,
        _t: &TenantId,
        _o: &OperationId,
    ) -> Result<Option<(String, Receipt)>, LogError> {
        Ok(None)
    }
    fn repair_tail(&self, _tenant: &TenantId) -> Result<Position, LogError> {
        self.head(_tenant)
    }
    fn write_lock(&self, _tenant: &TenantId) -> Result<Box<dyn WriteLock>, LogError> {
        Ok(Box::new(NoLock))
    }
}

fn record(position: u64) -> LogRecord {
    LogRecord {
        position,
        operation_id: None,
        fingerprint: format!("f{position}"),
        batch: Vec::new(),
        attribution: Vec::new(),
        effects: Vec::new(),
        receipt: Receipt {
            position: Position::from(position),
            operation_id: None,
            item_id: ItemId::try_from("i1").unwrap(),
            version: Version::from(std::num::NonZeroU64::new(1).unwrap()),
            warnings: Vec::new(),
        },
        checksum: String::new(),
    }
}

fn tenant() -> TenantId {
    TenantId::try_from("tenant-a").unwrap()
}

#[test]
fn a_failed_advance_is_a_warning_and_three_in_a_row_are_degraded() {
    let index = Arc::new(FakeIndex::default());
    let projector = Projector::new(index.clone());
    let log = FakeLog {
        records: vec![record(1)],
    };
    let state = CurrentState::default();

    *index.failing.lock().unwrap() = true;
    let warning = projector
        .after_commit(&tenant(), &log, Position::from(1u64))
        .expect("a failure is a warning");
    assert_eq!(warning.code.to_string(), "index_behind");
    assert_eq!(projector.failures(), 1);
    assert_eq!(
        readiness(&projector, &state, &tenant()).unwrap(),
        Readiness::Stale
    );

    for _ in 0..2 {
        projector.after_commit(&tenant(), &log, Position::from(1u64));
    }
    assert_eq!(projector.failures(), 3);
    assert!(matches!(
        readiness(&projector, &state, &tenant()),
        Err(IndexError::Corrupt(_))
    ));

    *index.failing.lock().unwrap() = false;
    assert!(
        projector
            .after_commit(&tenant(), &log, Position::from(1u64))
            .is_none()
    );
    assert_eq!(projector.failures(), 0);
    assert_eq!(
        readiness(&projector, &state, &tenant()).unwrap(),
        Readiness::Ready
    );
}

#[test]
fn a_foreign_fingerprint_resets_before_advancing() {
    let index = Arc::new(FakeIndex::default());
    *index.mark.lock().unwrap() = Some(IndexMark {
        watermark: Position::from(1u64),
        fingerprint: "another-analysis".to_owned(),
    });
    let projector = Projector::new(index.clone());
    let log = FakeLog {
        records: vec![record(1), record(2)],
    };
    projector
        .project(&tenant(), &log, Position::from(2u64))
        .unwrap();
    assert_eq!(*index.resets.lock().unwrap(), 1);
    assert_eq!(
        index
            .mark
            .lock()
            .unwrap()
            .as_ref()
            .map(|mark| mark.watermark.0),
        Some(2),
        "the index advances past the reset"
    );
}

#[test]
fn an_index_ahead_of_the_log_is_reset_rather_than_trusted() {
    let index = Arc::new(FakeIndex::default());
    *index.mark.lock().unwrap() = Some(IndexMark {
        watermark: Position::from(9u64),
        fingerprint: "passages-v1:fake".to_owned(),
    });
    let projector = Projector::new(index.clone());
    let log = FakeLog {
        records: vec![record(1)],
    };
    projector
        .project(&tenant(), &log, Position::from(1u64))
        .unwrap();
    assert_eq!(*index.resets.lock().unwrap(), 1);
}
