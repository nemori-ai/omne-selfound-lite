//! Projector contract: a failed advance is a counted warning, never a lost
//! write, and a fingerprint change rebuilds from zero.
//!
//! The index here is a fake on purpose: it is the one test double the slice
//! allows, because a real backend cannot be made to fail on demand.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::mem::wait;
use engram_contract::{ItemId, OperationId, Position, TenantId, Version};
use engram_data::keyring::Keyring;
use engram_data::ports::{
    AcquireError, CandidatePage, IndexError, IndexMark, IndexOp, KeywordIndex, KeywordQuery, Lease,
    LogError, LogStore,
};
use engram_data::project::{Projector, Readiness, readiness};
use engram_data::record::LogRecord;
use engram_data::seal::{SealedRecord, owners, seal};

#[derive(Default)]
struct FakeIndex {
    mark: Mutex<Option<IndexMark>>,
    applies: Mutex<u32>,
    resets: Mutex<u32>,
    failing: Mutex<bool>,
    passages: Mutex<usize>,
    purged: Mutex<u32>,
}

#[async_trait::async_trait]
impl KeywordIndex for FakeIndex {
    fn analysis(&self) -> String {
        "fake".to_owned()
    }
    async fn mark(&self, _tenant: &TenantId) -> Result<Option<IndexMark>, IndexError> {
        Ok(self.mark.lock().unwrap().clone())
    }
    async fn apply(
        &self,
        _tenant: &TenantId,
        ops: &[IndexOp],
        mark: &IndexMark,
    ) -> Result<(), IndexError> {
        if *self.failing.lock().unwrap() {
            return Err(IndexError::Io("injected".to_owned()));
        }
        let mut passages = self.passages.lock().unwrap();
        for op in ops {
            let IndexOp::ReplaceItem { passages: docs, .. } = op else {
                continue;
            };
            *passages += docs.len();
        }
        *self.mark.lock().unwrap() = Some(mark.clone());
        *self.applies.lock().unwrap() += 1;
        Ok(())
    }
    async fn retry_purge(&self, _tenant: &TenantId, _mark: &IndexMark) -> Result<(), IndexError> {
        *self.purged.lock().unwrap() += 1;
        Ok(())
    }
    async fn reset(&self, _tenant: &TenantId, fingerprint: &str) -> Result<(), IndexError> {
        *self.mark.lock().unwrap() = Some(IndexMark {
            watermark: Position::from(0u64),
            fingerprint: fingerprint.to_owned(),
            purged: Position::from(0u64),
        });
        *self.resets.lock().unwrap() += 1;
        Ok(())
    }
    async fn search(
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

/// The keys the fake log seals with and the projector opens with.
fn keyring() -> &'static Keyring {
    static KEYRING: std::sync::OnceLock<Arc<Keyring>> = std::sync::OnceLock::new();
    KEYRING.get_or_init(|| {
        engram_conformance::master::keyring(Arc::new(common::keys::MemKeys::default()))
    })
}

struct FakeLog {
    records: Vec<LogRecord>,
}

#[async_trait::async_trait]
impl LogStore for FakeLog {
    async fn head(&self, _tenant: &TenantId) -> Result<Position, LogError> {
        Ok(Position::from(u64::try_from(self.records.len()).unwrap()))
    }
    async fn acquire(
        &self,
        _t: &TenantId,
        _holder: &str,
        _ttl: Duration,
    ) -> Result<Lease, AcquireError> {
        unimplemented!("the projector never writes")
    }
    async fn renew(&self, _t: &TenantId, _l: &Lease, _ttl: Duration) -> Result<Lease, LogError> {
        unimplemented!("the projector never writes")
    }
    async fn release(&self, _t: &TenantId, _l: &Lease) -> Result<(), LogError> {
        unimplemented!("the projector never writes")
    }
    async fn append(
        &self,
        _t: &TenantId,
        _l: &Lease,
        _e: Position,
        _r: &[SealedRecord],
    ) -> Result<Position, LogError> {
        unimplemented!("the projector never writes")
    }
    async fn read(
        &self,
        tenant: &TenantId,
        from: Position,
        limit: usize,
    ) -> Result<Vec<SealedRecord>, LogError> {
        let mut sealed = Vec::new();
        for record in self
            .records
            .iter()
            .filter(|record| record.position >= from.0)
            .take(limit)
        {
            let keys = keyring()
                .keys(tenant, &owners(std::slice::from_ref(record)).unwrap())
                .await
                .unwrap();
            sealed.push(seal(record, tenant, &keys).unwrap());
        }
        Ok(sealed)
    }
    async fn position_of(
        &self,
        _t: &TenantId,
        _o: &OperationId,
    ) -> Result<Option<Position>, LogError> {
        Ok(None)
    }
}

fn record(position: u64) -> LogRecord {
    LogRecord {
        position,
        operation_id: None,
        fingerprint: None,
        domain: "default".to_owned(),
        schema_version: 0,
        batch: Vec::new(),
        attribution: Vec::new(),
        effects: Vec::new(),
        receipt: engram_data::record::RecordedReceipt::item(
            Position::from(position),
            None,
            ItemId::try_from("i1").unwrap(),
            Version::from(std::num::NonZeroU64::new(1).unwrap()),
        ),
    }
}

fn tenant() -> TenantId {
    TenantId::try_from("tenant-a").unwrap()
}

#[test]
fn a_failed_advance_is_a_warning_and_three_in_a_row_are_degraded() {
    let index = Arc::new(FakeIndex::default());
    let projector = Projector::new(Arc::<FakeIndex>::clone(&index));
    let log = FakeLog {
        records: vec![record(1)],
    };
    let state = Position::from(0u64);

    *index.failing.lock().unwrap() = true;
    let warning = wait(projector.after_commit(&tenant(), &log, keyring(), &Position::from(1u64)))
        .expect("a failure is a warning");
    assert_eq!(warning.code.to_string(), "index_behind");
    assert_eq!(projector.failures(), 1);
    assert_eq!(
        wait(readiness(&projector, &state, &tenant())).unwrap(),
        Readiness::Stale
    );

    for _ in 0..2 {
        wait(projector.after_commit(&tenant(), &log, keyring(), &Position::from(1u64)));
    }
    assert_eq!(projector.failures(), 3);
    assert!(matches!(
        wait(readiness(&projector, &state, &tenant())),
        Err(IndexError::Corrupt(_))
    ));

    *index.failing.lock().unwrap() = false;
    assert!(
        wait(projector.after_commit(&tenant(), &log, keyring(), &Position::from(1u64))).is_none()
    );
    assert_eq!(projector.failures(), 0);
    assert_eq!(
        wait(readiness(&projector, &state, &tenant())).unwrap(),
        Readiness::Ready
    );
}

/// An index built before domains is under `passages-v2`, whose passages
/// carry no domain. Even caught up to the head it is reset and rebuilt.
/// Keeping the rule at v2 turns this red.
#[test]
fn an_index_under_the_previous_passage_rule_is_rebuilt() {
    let index = Arc::new(FakeIndex::default());
    *index.mark.lock().unwrap() = Some(IndexMark {
        watermark: Position::from(2u64),
        fingerprint: "passages-v2:fake".to_owned(),
        purged: Position::from(0u64),
    });
    let projector = Projector::new(Arc::<FakeIndex>::clone(&index));
    let log = FakeLog {
        records: vec![record(1), record(2)],
    };
    wait(projector.project(&tenant(), &log, keyring(), &Position::from(2u64))).unwrap();
    assert_eq!(*index.resets.lock().unwrap(), 1);
    let mark = index.mark.lock().unwrap().clone().unwrap();
    assert_eq!(
        (mark.watermark.0, mark.fingerprint.as_str()),
        (2, "passages-v3:fake")
    );
}

#[test]
fn a_foreign_fingerprint_resets_before_advancing() {
    let index = Arc::new(FakeIndex::default());
    *index.mark.lock().unwrap() = Some(IndexMark {
        watermark: Position::from(1u64),
        fingerprint: "another-analysis".to_owned(),
        purged: Position::from(0u64),
    });
    let projector = Projector::new(Arc::<FakeIndex>::clone(&index));
    let log = FakeLog {
        records: vec![record(1), record(2)],
    };
    wait(projector.project(&tenant(), &log, keyring(), &Position::from(2u64))).unwrap();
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
        fingerprint: "passages-v3:fake".to_owned(),
        purged: Position::from(0u64),
    });
    let projector = Projector::new(Arc::<FakeIndex>::clone(&index));
    let log = FakeLog {
        records: vec![record(1)],
    };
    wait(projector.project(&tenant(), &log, keyring(), &Position::from(1u64))).unwrap();
    assert_eq!(*index.resets.lock().unwrap(), 1);
}

#[test]
fn the_fingerprint_names_the_passage_rule_and_analysis() {
    let projector = Projector::new(Arc::new(FakeIndex::default()));
    assert_eq!(projector.fingerprint(), "passages-v3:fake");
}

#[test]
fn reset_leaves_the_projector_fingerprint_at_zero() {
    let index = Arc::new(FakeIndex::default());
    let projector = Projector::new(Arc::<FakeIndex>::clone(&index));
    wait(projector.reset(&tenant())).unwrap();
    let mark = index.mark.lock().unwrap().clone().unwrap();
    assert_eq!(mark.watermark.0, 0);
    assert_eq!(mark.fingerprint, "passages-v3:fake");
}

#[test]
fn a_text_record_becomes_passages_at_the_new_watermark() {
    let index = Arc::new(FakeIndex::default());
    let projector = Projector::new(Arc::<FakeIndex>::clone(&index));
    let mut text = record(1);
    text.effects
        .push(engram_data::record::RecordedEffect::PutNode {
            item_id: ItemId::try_from("i1").unwrap(),
            path: engram_contract::Path::try_from("a.md").unwrap(),
            version: Version::from(std::num::NonZeroU64::new(1).unwrap()),
            value: engram_data::record::RecordedValue::Text {
                body: "one\n\ntwo".to_owned(),
                derivations: Vec::new(),
                changed: Vec::new(),
            },
        });
    assert_eq!(engram_data::passages("one\n\ntwo").len(), 2);
    assert_eq!(text.effects.len(), 1);
    let log = FakeLog {
        records: vec![text],
    };
    wait(projector.project(&tenant(), &log, keyring(), &Position::from(1u64))).unwrap();
    assert_eq!(*index.applies.lock().unwrap(), 1);
    assert_eq!(*index.passages.lock().unwrap(), 2);
    assert_eq!(index.mark.lock().unwrap().as_ref().unwrap().watermark.0, 1);
}

fn text_record(position: u64, body: &str) -> LogRecord {
    let mut record = record(position);
    record
        .effects
        .push(engram_data::record::RecordedEffect::PutNode {
            item_id: ItemId::try_from("i1").unwrap(),
            path: engram_contract::Path::try_from("a.md").unwrap(),
            version: Version::from(std::num::NonZeroU64::new(1).unwrap()),
            value: engram_data::record::RecordedValue::Text {
                body: body.to_owned(),
                derivations: Vec::new(),
                changed: Vec::new(),
            },
        });
    record
}

/// A write whose records the writer still holds is indexed from them: the
/// log here has none, so reading it would index nothing.
#[test]
fn after_records_indexes_the_group_at_hand_when_the_mark_stands_at_head() {
    let index = Arc::new(FakeIndex::default());
    *index.mark.lock().unwrap() = Some(IndexMark {
        watermark: Position::from(0u64),
        fingerprint: "passages-v3:fake".to_owned(),
        purged: Position::from(0u64),
    });
    let projector = Projector::new(Arc::<FakeIndex>::clone(&index));
    let log = FakeLog {
        records: Vec::new(),
    };
    let text = text_record(1, "one\n\ntwo");
    let warning = wait(projector.after_records(
        &tenant(),
        &log,
        keyring(),
        std::slice::from_ref(&text),
        &Position::from(0u64),
        &Position::from(1u64),
    ));
    assert!(warning.is_none());
    assert_eq!(*index.passages.lock().unwrap(), 2);
    let mark = index.mark.lock().unwrap().clone().unwrap();
    assert_eq!(
        (mark.watermark.0, mark.fingerprint.as_str()),
        (1, "passages-v3:fake")
    );
}

/// The mark is behind the group's start: the fold starts over from the
/// log, so the record the mark missed is indexed as well.
#[test]
fn after_records_projects_from_the_log_when_the_mark_is_not_at_head() {
    let index = Arc::new(FakeIndex::default());
    *index.mark.lock().unwrap() = Some(IndexMark {
        watermark: Position::from(0u64),
        fingerprint: "passages-v3:fake".to_owned(),
        purged: Position::from(0u64),
    });
    let projector = Projector::new(Arc::<FakeIndex>::clone(&index));
    let log = FakeLog {
        records: vec![text_record(1, "a\n\nb"), text_record(2, "c")],
    };
    let warning = wait(projector.after_records(
        &tenant(),
        &log,
        keyring(),
        &[text_record(2, "c")],
        &Position::from(1u64),
        &Position::from(2u64),
    ));
    assert!(warning.is_none());
    assert_eq!(*index.passages.lock().unwrap(), 3);
    assert_eq!(index.mark.lock().unwrap().as_ref().unwrap().watermark.0, 2);
}

/// A caught-up projection still asks the backend to finish a purge an
/// earlier merge left due.
#[test]
fn projecting_a_mark_at_head_retries_an_unfinished_purge() {
    let index = Arc::new(FakeIndex::default());
    *index.mark.lock().unwrap() = Some(IndexMark {
        watermark: Position::from(1u64),
        fingerprint: "passages-v3:fake".to_owned(),
        purged: Position::from(0u64),
    });
    let projector = Projector::new(Arc::<FakeIndex>::clone(&index));
    let log = FakeLog {
        records: vec![record(1)],
    };
    wait(projector.project(&tenant(), &log, keyring(), &Position::from(1u64))).unwrap();
    assert_eq!(*index.purged.lock().unwrap(), 1);
}

#[test]
fn readiness_is_stale_exactly_when_the_mark_lags_or_a_strike_stands() {
    let index = Arc::new(FakeIndex::default());
    let projector = Projector::new(Arc::<FakeIndex>::clone(&index));
    let state = Position::from(3u64);

    assert_eq!(
        wait(readiness(&projector, &Position::from(0u64), &tenant())).unwrap(),
        Readiness::Ready,
        "nothing written and nothing indexed is caught up"
    );
    assert_eq!(
        wait(readiness(&projector, &state, &tenant())).unwrap(),
        Readiness::Stale,
        "no mark while state has a watermark is stale"
    );
    *index.mark.lock().unwrap() = Some(IndexMark {
        watermark: Position::from(3u64),
        fingerprint: "passages-v3:fake".to_owned(),
        purged: Position::from(0u64),
    });
    assert_eq!(
        wait(readiness(&projector, &state, &tenant())).unwrap(),
        Readiness::Ready
    );
    *index.mark.lock().unwrap() = Some(IndexMark {
        watermark: Position::from(1u64),
        fingerprint: "passages-v3:fake".to_owned(),
        purged: Position::from(0u64),
    });
    assert_eq!(
        wait(readiness(&projector, &state, &tenant())).unwrap(),
        Readiness::Stale,
        "a lagging mark is stale"
    );
    *index.mark.lock().unwrap() = Some(IndexMark {
        watermark: Position::from(3u64),
        fingerprint: "passages-v3:fake".to_owned(),
        purged: Position::from(0u64),
    });
    *index.failing.lock().unwrap() = true;
    wait(projector.after_commit(
        &tenant(),
        &FakeLog {
            records: vec![record(4)],
        },
        keyring(),
        &Position::from(4u64),
    ));
    assert_eq!(projector.failures(), 1);
    assert_eq!(
        wait(readiness(&projector, &state, &tenant())).unwrap(),
        Readiness::Stale,
        "a caught-up mark with one strike still reports stale"
    );

    // An empty state with no mark is only ready when no strike stands.
    let empty_index = Arc::new(FakeIndex::default());
    let empty_projector = Projector::new(Arc::<FakeIndex>::clone(&empty_index));
    *empty_index.failing.lock().unwrap() = true;
    wait(empty_projector.after_commit(
        &tenant(),
        &FakeLog {
            records: vec![record(1)],
        },
        keyring(),
        &Position::from(1u64),
    ));
    assert_eq!(empty_projector.failures(), 1);
    assert_eq!(
        wait(readiness(
            &empty_projector,
            &Position::from(0u64),
            &tenant()
        ))
        .unwrap(),
        Readiness::Stale,
        "a strike with no mark is stale even when the state is empty"
    );
}
