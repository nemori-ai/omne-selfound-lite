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
    AcquireError, Baseline, BaselineInfo, CandidatePage, IndexError, IndexMark, IndexOp,
    KeySubject, KeywordIndex, KeywordQuery, Lease, LogError, LogStore,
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
    /// Where each passage says it was written: its record and effect.
    written: Mutex<Vec<(u64, u64)>>,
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
        let mut written = self.written.lock().unwrap();
        for op in ops {
            let IndexOp::ReplaceItem { passages: docs, .. } = op else {
                continue;
            };
            *passages += docs.len();
            written.extend(docs.iter().map(|doc| (doc.written_at.0, doc.effect_index)));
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
fn keyring() -> &'static Arc<Keyring> {
    static KEYRING: std::sync::OnceLock<Arc<Keyring>> = std::sync::OnceLock::new();
    KEYRING.get_or_init(|| {
        engram_conformance::master::keyring(Arc::new(common::keys::MemKeys::default()))
    })
}

struct FakeLog {
    records: Vec<LogRecord>,
    keys: Arc<Keyring>,
    /// The records as they were sealed, for a test that destroys a key
    /// after the log was written.
    sealed: Option<Vec<SealedRecord>>,
}

fn log(records: Vec<LogRecord>) -> FakeLog {
    FakeLog {
        records,
        keys: Arc::clone(keyring()),
        sealed: None,
    }
}

/// A keyring of this test's own, so that destroying a key in it touches
/// no other test's log.
fn own_keyring() -> Arc<Keyring> {
    engram_conformance::master::keyring(Arc::new(common::keys::MemKeys::default()))
}

/// A log whose records are sealed now, so that a key can be destroyed
/// afterwards without the sealing being refused.
fn written_log(keys: &Arc<Keyring>, records: Vec<LogRecord>) -> FakeLog {
    let sealed = records
        .iter()
        .map(|record| {
            let owners = owners(std::slice::from_ref(record)).unwrap();
            let keys = wait(keys.keys(&tenant(), &owners)).unwrap();
            seal(record, &tenant(), &keys).unwrap()
        })
        .collect();
    FakeLog {
        records,
        keys: Arc::clone(keys),
        sealed: Some(sealed),
    }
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
        if let Some(records) = &self.sealed {
            return Ok(records
                .iter()
                .filter(|record| record.position().0 >= from.0)
                .take(limit)
                .cloned()
                .collect());
        }
        let mut sealed = Vec::new();
        for record in self
            .records
            .iter()
            .filter(|record| record.position >= from.0)
            .take(limit)
        {
            let keys = self
                .keys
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
    async fn maintenance(&self, _t: &TenantId) -> Result<Option<String>, LogError> {
        Ok(None)
    }
    async fn mark_maintenance(&self, _t: &TenantId, _r: &str) -> Result<(), LogError> {
        Ok(())
    }
    async fn clear_maintenance(&self, _t: &TenantId) -> Result<(), LogError> {
        Ok(())
    }
    async fn hold_backup(&self, _t: &TenantId, _h: &str, _ttl: Duration) -> Result<(), LogError> {
        Ok(())
    }
    async fn release_backup(&self, _t: &TenantId, _h: &str) -> Result<(), LogError> {
        Ok(())
    }
    async fn backup_held(&self, _t: &TenantId) -> Result<bool, LogError> {
        Ok(false)
    }
    async fn install_baseline(&self, _t: &TenantId, _b: &Baseline) -> Result<(), LogError> {
        Ok(())
    }
    async fn baseline(&self, _t: &TenantId) -> Result<Option<BaselineInfo>, LogError> {
        Ok(None)
    }
    async fn baseline_records(
        &self,
        _t: &TenantId,
        _id: &str,
    ) -> Result<Option<Vec<SealedRecord>>, LogError> {
        Ok(None)
    }
    async fn delete_prefix(&self, _t: &TenantId, _through: Position) -> Result<(), LogError> {
        Ok(())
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
        reclaim: None,
    }
}

fn tenant() -> TenantId {
    TenantId::try_from("tenant-a").unwrap()
}

#[test]
fn a_failed_advance_is_a_warning_and_three_in_a_row_are_degraded() {
    let index = Arc::new(FakeIndex::default());
    let projector = Projector::new(Arc::<FakeIndex>::clone(&index));
    let log = log(vec![record(1)]);
    let state = Position::from(0u64);

    *index.failing.lock().unwrap() = true;
    let warning = wait(projector.after_commit(&tenant(), &log, keyring(), &Position::from(1u64)))
        .expect("a failure is a warning");
    assert_eq!(warning.code.to_string(), "index_behind");
    assert!(
        warning.message.contains("(1 in a row)"),
        "the count names this failure: {}",
        warning.message
    );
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
    let log = log(vec![record(1), record(2)]);
    wait(projector.project(&tenant(), &log, keyring(), &Position::from(2u64))).unwrap();
    assert_eq!(*index.resets.lock().unwrap(), 1);
    let mark = index.mark.lock().unwrap().clone().unwrap();
    assert_eq!(
        (mark.watermark.0, mark.fingerprint.as_str()),
        (2, "passages-v4:fake")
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
    let log = log(vec![record(1), record(2)]);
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
        fingerprint: "passages-v4:fake".to_owned(),
        purged: Position::from(0u64),
    });
    let projector = Projector::new(Arc::<FakeIndex>::clone(&index));
    let log = log(vec![record(1)]);
    wait(projector.project(&tenant(), &log, keyring(), &Position::from(1u64))).unwrap();
    assert_eq!(*index.resets.lock().unwrap(), 1);
}

#[test]
fn the_fingerprint_names_the_passage_rule_and_analysis() {
    let projector = Projector::new(Arc::new(FakeIndex::default()));
    assert_eq!(projector.fingerprint(), "passages-v4:fake");
}

#[test]
fn reset_leaves_the_projector_fingerprint_at_zero() {
    let index = Arc::new(FakeIndex::default());
    let projector = Projector::new(Arc::<FakeIndex>::clone(&index));
    wait(projector.reset(&tenant())).unwrap();
    let mark = index.mark.lock().unwrap().clone().unwrap();
    assert_eq!(mark.watermark.0, 0);
    assert_eq!(mark.fingerprint, "passages-v4:fake");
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
                continued: None,
            },
            reclaimed: None,
        });
    assert_eq!(engram_data::passages("one\n\ntwo").len(), 2);
    assert_eq!(text.effects.len(), 1);
    let log = log(vec![text]);
    wait(projector.project(&tenant(), &log, keyring(), &Position::from(1u64))).unwrap();
    assert_eq!(*index.applies.lock().unwrap(), 1);
    assert_eq!(*index.passages.lock().unwrap(), 2);
    assert_eq!(index.mark.lock().unwrap().as_ref().unwrap().watermark.0, 1);
}

/// A text an item holds after the effect.
fn text_effect(item: &str, body: &str) -> engram_data::record::RecordedEffect {
    engram_data::record::RecordedEffect::PutNode {
        item_id: ItemId::try_from(item).unwrap(),
        path: engram_contract::Path::try_from(format!("{item}.md")).unwrap(),
        version: Version::from(std::num::NonZeroU64::new(1).unwrap()),
        value: engram_data::record::RecordedValue::Text {
            body: body.to_owned(),
            derivations: Vec::new(),
            changed: Vec::new(),
            continued: None,
        },
        reclaimed: None,
    }
}

/// A record that writes no text, so its effects do not number the same as
/// the texts of a record that does.
fn plain_effect(item: &str) -> engram_data::record::RecordedEffect {
    engram_data::record::RecordedEffect::DeleteNode {
        item_id: ItemId::try_from(item).unwrap(),
        path: engram_contract::Path::try_from(format!("{item}.md")).unwrap(),
        version: Version::from(std::num::NonZeroU64::new(1).unwrap()),
    }
}

fn text_record(position: u64, body: &str) -> LogRecord {
    let mut record = record(position);
    record.effects.push(text_effect("i1", body));
    record
}

/// A record of several effects at `position`: one that writes no text,
/// then a text for each of `items`, one passage each.
fn mixed_record(position: u64, items: &[&str]) -> LogRecord {
    let mut record = record(position);
    record.effects.push(plain_effect("gone"));
    for item in items {
        record.effects.push(text_effect(item, "one"));
    }
    record
}

/// Every passage says where it was written: the record that wrote it and
/// the effect in that record, counted as the record was written. Counting
/// from zero and ignoring the effects before the first text turns this red.
#[test]
fn a_passage_names_the_record_and_the_effect_that_wrote_it() {
    let index = Arc::new(FakeIndex::default());
    let projector = Projector::new(Arc::<FakeIndex>::clone(&index));
    let keys = own_keyring();
    let log = FakeLog {
        records: vec![mixed_record(1, &["a", "b"]), mixed_record(2, &["c"])],
        keys: Arc::clone(&keys),
        sealed: None,
    };
    wait(projector.project(&tenant(), &log, &keys, &Position::from(2u64))).unwrap();
    assert_eq!(
        *index.written.lock().unwrap(),
        [(1, 1), (1, 2), (2, 1)],
        "the first text of a record is its second effect"
    );
}

/// An effect the log leaves out when it opens a record, because the key
/// of its item was destroyed, still counts in the places of the effects
/// after it; and a group taken from the writer, where nothing is left
/// out, names the same places for the effects it shares with the log.
#[test]
fn an_effect_left_out_of_an_opened_record_still_counts() {
    let items = ["a", "b", "c"];
    let keys = own_keyring();
    let log = written_log(&keys, vec![mixed_record(1, &items)]);

    let from_writer = Arc::new(FakeIndex::default());
    *from_writer.mark.lock().unwrap() = Some(IndexMark {
        watermark: Position::from(0u64),
        fingerprint: "passages-v4:fake".to_owned(),
        purged: Position::from(0u64),
    });
    let projector = Projector::new(Arc::<FakeIndex>::clone(&from_writer));
    let warning = wait(projector.after_records(
        &tenant(),
        &log,
        &keys,
        &[mixed_record(1, &items)],
        &Position::from(0u64),
        &Position::from(1u64),
    ));
    assert!(warning.is_none());
    assert_eq!(
        *from_writer.written.lock().unwrap(),
        [(1, 1), (1, 2), (1, 3)]
    );

    // The middle item's key is destroyed: opening the record leaves its
    // effect out, and the text after it is the third effect still.
    wait(keys.destroy(
        &tenant(),
        &[KeySubject::Item(ItemId::try_from("b").unwrap())],
        Position::from(2u64),
    ))
    .unwrap();
    let from_log = Arc::new(FakeIndex::default());
    let projector = Projector::new(Arc::<FakeIndex>::clone(&from_log));
    wait(projector.project(&tenant(), &log, &keys, &Position::from(1u64))).unwrap();
    assert_eq!(*from_log.written.lock().unwrap(), [(1, 1), (1, 3)]);
}

/// A write whose records the writer still holds is indexed from them: the
/// log here has none, so reading it would index nothing.
#[test]
fn after_records_indexes_the_group_at_hand_when_the_mark_stands_at_head() {
    let index = Arc::new(FakeIndex::default());
    *index.mark.lock().unwrap() = Some(IndexMark {
        watermark: Position::from(0u64),
        fingerprint: "passages-v4:fake".to_owned(),
        purged: Position::from(0u64),
    });
    let projector = Projector::new(Arc::<FakeIndex>::clone(&index));
    let log = log(Vec::new());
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
        (1, "passages-v4:fake")
    );
}

/// The mark is behind the group's start: the fold starts over from the
/// log, so the record the mark missed is indexed as well.
#[test]
fn after_records_projects_from_the_log_when_the_mark_is_not_at_head() {
    let index = Arc::new(FakeIndex::default());
    *index.mark.lock().unwrap() = Some(IndexMark {
        watermark: Position::from(0u64),
        fingerprint: "passages-v4:fake".to_owned(),
        purged: Position::from(0u64),
    });
    let projector = Projector::new(Arc::<FakeIndex>::clone(&index));
    let log = log(vec![text_record(1, "a\n\nb"), text_record(2, "c")]);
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
        fingerprint: "passages-v4:fake".to_owned(),
        purged: Position::from(0u64),
    });
    let projector = Projector::new(Arc::<FakeIndex>::clone(&index));
    let log = log(vec![record(1)]);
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
        fingerprint: "passages-v4:fake".to_owned(),
        purged: Position::from(0u64),
    });
    assert_eq!(
        wait(readiness(&projector, &state, &tenant())).unwrap(),
        Readiness::Ready
    );
    *index.mark.lock().unwrap() = Some(IndexMark {
        watermark: Position::from(1u64),
        fingerprint: "passages-v4:fake".to_owned(),
        purged: Position::from(0u64),
    });
    assert_eq!(
        wait(readiness(&projector, &state, &tenant())).unwrap(),
        Readiness::Stale,
        "a lagging mark is stale"
    );
    *index.mark.lock().unwrap() = Some(IndexMark {
        watermark: Position::from(3u64),
        fingerprint: "passages-v4:fake".to_owned(),
        purged: Position::from(0u64),
    });
    *index.failing.lock().unwrap() = true;
    wait(projector.after_commit(
        &tenant(),
        &log(vec![record(4)]),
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
        &log(vec![record(1)]),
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
