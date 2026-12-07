//! Contract tests for the file backend behind the real commit path.
//!
//! Everything here uses a real temporary directory and the real ports: the
//! only test double the design allows (`Supplied`) lives inside the kernel
//! and is not reachable from this layer.

use std::path::Path as FsPath;
use std::sync::{Arc, RwLock};

use engram_contract::{
    ErrorCode, OperationId, Path, Position, SubmitResult, TenantId, TextReadResult,
};
use engram_data::ports::LogStore;
use engram_data::record::LogRecord;
use engram_data::{Address, Committer, CurrentState, ItemKind, Source, UuidIds, load, read_text};
use engram_kernel::{
    ActiveModel, Attribution, Batch, Envelope, History, Limits, MutationKind, Payload, Policy,
};
use engram_store_fs::{FileContent, FileLog, FileState};
use tempfile::TempDir;

const TENANT: &str = "tenant-a";
struct Harness {
    dir: TempDir,
    log: Arc<FileLog>,
    states: Arc<FileState>,
    state: Arc<RwLock<CurrentState>>,
    committer: Committer,
}

fn model(text_bytes: u64) -> ActiveModel {
    ActiveModel {
        domain: "default".to_owned(),
        limits: Limits {
            text_body_bytes: text_bytes,
            media_bytes: 1024,
        },
        policy: Policy {
            text_history: History::Versioned,
            media_bytes_immutable: true,
        },
    }
}

fn harness_with(text_bytes: u64) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let log = Arc::new(FileLog::new(dir.path()));
    let states = Arc::new(FileState::new(dir.path()));
    let current = load(&tenant(TENANT), log.as_ref(), states.as_ref()).unwrap();
    let state = Arc::new(RwLock::new(current));
    let committer = Committer::new(
        log.clone(),
        states.clone(),
        Arc::new(FileContent::new(dir.path())),
        model(text_bytes),
        state.clone(),
        Arc::new(UuidIds),
    );
    Harness {
        dir,
        log,
        states,
        state,
        committer,
    }
}

fn harness() -> Harness {
    harness_with(1024)
}

/// Reopen the tenant exactly as a restarted process would: same directory,
/// a fresh log handle, state rebuilt from snapshot and log.
fn reopen(harness: &Harness) -> (Committer, Arc<RwLock<CurrentState>>) {
    let log = Arc::new(FileLog::new(harness.dir.path()));
    let states = Arc::new(FileState::new(harness.dir.path()));
    let current = load(&tenant(TENANT), log.as_ref(), states.as_ref()).unwrap();
    let state = Arc::new(RwLock::new(current));
    let committer = Committer::new(
        log,
        states,
        Arc::new(FileContent::new(harness.dir.path())),
        model(1024),
        state.clone(),
        Arc::new(UuidIds),
    );
    (committer, state)
}

fn tenant(value: &str) -> TenantId {
    TenantId::try_from(value).unwrap()
}

fn path(value: &str) -> Path {
    Path::try_from(value).unwrap()
}

fn op(value: &str) -> OperationId {
    OperationId::try_from(value).unwrap()
}

fn envelope(path_value: &str, body: &str, based_on: Option<u64>) -> Envelope {
    Envelope {
        kind: MutationKind::TextPut,
        item_id: engram_contract::ItemId::try_from(uuid_like()).unwrap(),
        path: path(path_value),
        payload: Payload::Text {
            body: body.to_owned(),
        },
        based_on: based_on
            .map(|value| engram_contract::Version::from(std::num::NonZeroU64::new(value).unwrap())),
        attribution: Attribution {
            initiated_by: "agent-a".to_owned(),
            intent: "contract test".to_owned(),
            occurred_at: "2026-01-01T00:00:00Z".to_owned(),
            parent_tx: None,
        },
    }
}

fn uuid_like() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn put(harness: &Harness, path_value: &str, body: &str, based_on: Option<u64>) -> SubmitResult {
    put_with(harness, path_value, body, based_on, None)
}

fn put_with(
    harness: &Harness,
    path_value: &str,
    body: &str,
    based_on: Option<u64>,
    operation: Option<&str>,
) -> SubmitResult {
    harness.committer.submit(
        &tenant(TENANT),
        operation.map(op),
        &Batch {
            envelopes: vec![envelope(path_value, body, based_on)],
        },
    )
}

fn append(harness: &Harness, path_value: &str, addition: &str) -> SubmitResult {
    let mut base = envelope(path_value, "", None);
    base.kind = MutationKind::TextAppend;
    base.payload = Payload::TextAppend {
        addition: addition.to_owned(),
    };
    harness.committer.submit(
        &tenant(TENANT),
        None,
        &Batch {
            envelopes: vec![base],
        },
    )
}

fn receipt(result: &SubmitResult) -> &engram_contract::Receipt {
    match result {
        SubmitResult::Applied { receipt } | SubmitResult::Replayed { receipt } => receipt,
        other => panic!("expected a receipt, got {other:?}"),
    }
}

/// Read the current text at a path the way the face does: through the
/// tenant's state and its log in this directory.
fn read_in(
    harness: &Harness,
    tenant_name: &str,
    state: &RwLock<CurrentState>,
    path_value: &str,
    at_least: Option<&Position>,
) -> TextReadResult {
    let log = FileLog::new(harness.dir.path());
    let tenant = tenant(tenant_name);
    let source = Source {
        tenant: &tenant,
        state,
        log: &log,
    };
    read_text(&source, &Address::Path(path(path_value)), at_least).unwrap()
}

fn read(harness: &Harness, path_value: &str) -> TextReadResult {
    read_in(harness, TENANT, &harness.state, path_value, None)
}

fn served_body(result: &TextReadResult) -> (String, u64) {
    match result {
        TextReadResult::Served { item, .. } => (item.body.clone(), item.version.get()),
        other => panic!("expected served, got {other:?}"),
    }
}

#[test]
fn a_new_tenant_accepts_text_without_any_declaration() {
    let harness = harness();
    let result = put(&harness, "notes/a.md", "hello", None);
    let receipt = receipt(&result);
    assert_eq!(receipt.version.get(), 1);
    assert_eq!(receipt.position.0, 1);
    let (body, version) = served_body(&read(&harness, "notes/a.md"));
    assert_eq!(body, "hello");
    assert_eq!(version, 1);
}

#[test]
fn reading_a_missing_path_is_not_found() {
    let harness = harness();
    match read(&harness, "notes/none.md") {
        TextReadResult::NotFound { path, .. } => {
            assert_eq!(path.unwrap().to_string(), "notes/none.md")
        }
        other => panic!("expected not_found, got {other:?}"),
    }
}

#[test]
fn blind_overwrite_bumps_the_version_and_keeps_the_item_id() {
    let harness = harness();
    let first = put(&harness, "notes/a.md", "one", None);
    let second = put(&harness, "notes/a.md", "two", None);
    assert_eq!(receipt(&first).item_id, receipt(&second).item_id);
    assert_eq!(receipt(&second).version.get(), 2);
    assert_eq!(served_body(&read(&harness, "notes/a.md")).0, "two");
}

#[test]
fn a_stale_base_is_refused_and_the_item_is_unchanged() {
    let harness = harness();
    put(&harness, "notes/a.md", "one", None);
    put(&harness, "notes/a.md", "two", Some(1));
    let stale = put(&harness, "notes/a.md", "three", Some(1));
    match stale {
        SubmitResult::Rejected { violations } => {
            assert_eq!(violations[0].code, ErrorCode::VersionConflict);
        }
        other => panic!("expected rejected, got {other:?}"),
    }
    assert_eq!(
        served_body(&read(&harness, "notes/a.md")),
        ("two".to_owned(), 2)
    );
}

#[test]
fn append_keeps_the_previous_body() {
    let harness = harness();
    put(&harness, "notes/a.md", "hello", None);
    let result = append(&harness, "notes/a.md", " world");
    assert_eq!(receipt(&result).version.get(), 2);
    assert_eq!(served_body(&read(&harness, "notes/a.md")).0, "hello world");
}

#[test]
fn append_to_a_missing_path_is_refused() {
    let harness = harness();
    match append(&harness, "notes/none.md", "x") {
        SubmitResult::Rejected { violations } => {
            assert_eq!(violations[0].code, ErrorCode::NotFound);
        }
        other => panic!("expected rejected, got {other:?}"),
    }
}

#[test]
fn a_position_token_from_a_receipt_reads_your_own_write() {
    let harness = harness();
    let received = receipt(&put(&harness, "notes/a.md", "hello", None)).clone();
    match read_in(
        &harness,
        TENANT,
        &harness.state,
        "notes/a.md",
        Some(&received.position),
    ) {
        TextReadResult::Served { position, .. } => {
            assert!(position.0 >= received.position.0);
        }
        other => panic!("expected served, got {other:?}"),
    }
}

#[test]
fn a_future_token_is_not_caught_up() {
    let harness = harness();
    put(&harness, "notes/a.md", "hello", None);
    let future = Position::from(99u64);
    match read_in(
        &harness,
        TENANT,
        &harness.state,
        "notes/a.md",
        Some(&future),
    ) {
        TextReadResult::NotCaughtUp {
            watermark,
            requested,
        } => {
            assert_eq!(watermark.0, 1);
            assert_eq!(requested.0, 99);
        }
        other => panic!("expected not_caught_up, got {other:?}"),
    }
}

#[test]
fn listing_pages_with_total_partial_and_next() {
    let harness = harness();
    for name in ["a", "b", "c", "d", "e"] {
        put(&harness, &format!("notes/{name}.md"), name, None);
    }
    let state = harness.state.read().unwrap();
    let first = engram_data::list_items(&state, "notes/", None, None, Some(2), None).unwrap();
    let (items, total, partial, next) = match first {
        engram_contract::ItemListResult::Served {
            items,
            total,
            partial,
            next,
            ..
        } => (items, total, partial, next),
        other => panic!("expected served, got {other:?}"),
    };
    assert_eq!(items.len(), 2);
    assert_eq!(total, 5);
    assert!(partial);
    let cursor = next.clone().unwrap();
    assert_eq!(cursor.to_string(), "notes/b.md");

    let second =
        engram_data::list_items(&state, "notes/", None, Some(&cursor), Some(2), None).unwrap();
    match second {
        engram_contract::ItemListResult::Served {
            items,
            total,
            partial,
            next,
            ..
        } => {
            assert_eq!(items.len(), 2);
            assert_eq!(total, 5);
            assert!(partial);
            assert_eq!(next.unwrap().to_string(), "notes/d.md");
        }
        other => panic!("expected served, got {other:?}"),
    }
}

#[test]
fn a_limit_over_the_ceiling_is_refused_not_truncated() {
    let harness = harness();
    put(&harness, "notes/a.md", "x", None);
    let state = harness.state.read().unwrap();
    let error = engram_data::list_items(&state, "notes/", None, None, Some(201), None).unwrap_err();
    assert_eq!(error.code, ErrorCode::LimitTooLarge);
}

#[test]
fn listing_filters_by_kind() {
    let harness = harness();
    put(&harness, "notes/a.md", "x", None);
    let state = harness.state.read().unwrap();
    match engram_data::list_items(&state, "notes/", Some(ItemKind::Media), None, None, None)
        .unwrap()
    {
        engram_contract::ItemListResult::Served { items, total, .. } => {
            assert!(items.is_empty());
            assert_eq!(total, 0);
        }
        other => panic!("expected served, got {other:?}"),
    }
}

#[test]
fn restart_reads_the_same_text_back() {
    let harness = harness();
    put(&harness, "notes/a.md", "persisted", None);
    put(&harness, "notes/b.md", "second", None);
    let (restarted, state) = reopen(&harness);
    assert_eq!(state.read().unwrap().watermark.0, 2);
    let read_back = read_in(&harness, TENANT, &state, "notes/a.md", None);
    assert_eq!(served_body(&read_back).0, "persisted");
    // The restarted coordinator keeps writing at the right position.
    let result = restarted.submit(
        &tenant(TENANT),
        None,
        &Batch {
            envelopes: vec![envelope("notes/c.md", "third", None)],
        },
    );
    assert_eq!(receipt(&result).position.0, 3);
}

#[test]
fn a_torn_tail_is_truncated_and_the_earlier_records_survive() {
    let harness = harness();
    put(&harness, "notes/a.md", "one", None);
    put(&harness, "notes/b.md", "two", None);
    let log_path = harness.dir.path().join(TENANT).join("log.jsonl");
    // Simulate a write that died mid-line.
    let intact = std::fs::read(&log_path).unwrap();
    let mut torn = intact.clone();
    torn.extend_from_slice(b"{\"position\":3,\"operation_id\":null");
    std::fs::write(&log_path, &torn).unwrap();

    let (_, state) = reopen(&harness);
    assert_eq!(state.read().unwrap().watermark.0, 2);
    assert_eq!(
        served_body(&read_in(&harness, TENANT, &state, "notes/b.md", None)).0,
        "two"
    );
    let repaired = std::fs::read(&log_path).unwrap();
    assert!(repaired.ends_with(b"\n"));
    assert_eq!(repaired, intact);
}

#[test]
fn corruption_before_the_tail_is_maintenance_not_a_guess() {
    let harness = harness();
    put(&harness, "notes/a.md", "one", None);
    put(&harness, "notes/b.md", "two", None);
    let log_path = harness.dir.path().join(TENANT).join("log.jsonl");
    let text = std::fs::read_to_string(&log_path).unwrap();
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    // Damage the first record's checksum, leaving valid JSON behind.
    let first: LogRecord = serde_json::from_str(&lines[0]).unwrap();
    let mut value: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
    value["checksum"] = serde_json::Value::String("0".repeat(64));
    let _ = first;
    lines[0] = serde_json::to_string(&value).unwrap();
    std::fs::write(&log_path, lines.join("\n") + "\n").unwrap();

    let log = FileLog::new(harness.dir.path());
    let states = FileState::new(harness.dir.path());
    let result = load(&tenant(TENANT), &log, &states);
    assert!(
        result.is_err(),
        "a non-tail corrupt record must not be skipped"
    );
    // The writer path also refuses rather than continuing at a wrong head.
    let error = log.head(&tenant(TENANT));
    assert!(error.is_ok(), "head still counts lines; repair refuses");
    assert!(log.repair_tail(&tenant(TENANT)).is_err());
}

#[test]
fn the_same_operation_id_and_request_replays_the_original_receipt() {
    let harness = harness();
    let first = put_with(&harness, "notes/a.md", "hello", None, Some("op-1"));
    let first_receipt = receipt(&first).clone();
    let replay = put_with(&harness, "notes/a.md", "hello", None, Some("op-1"));
    match replay {
        SubmitResult::Replayed { receipt: replayed } => {
            assert_eq!(replayed.position.0, first_receipt.position.0);
            assert_eq!(replayed.item_id, first_receipt.item_id);
            assert_eq!(replayed.version.get(), first_receipt.version.get());
        }
        other => panic!("expected replayed, got {other:?}"),
    }
    assert_eq!(harness.state.read().unwrap().watermark.0, 1);
    assert_eq!(served_body(&read(&harness, "notes/a.md")).0, "hello");
}

#[test]
fn the_same_operation_id_with_another_request_conflicts() {
    let harness = harness();
    put_with(&harness, "notes/a.md", "hello", None, Some("op-1"));
    let conflict = put_with(&harness, "notes/a.md", "different", None, Some("op-1"));
    match conflict {
        SubmitResult::Conflict { code, .. } => assert_eq!(code, ErrorCode::InvalidRequest),
        other => panic!("expected conflict, got {other:?}"),
    }
    assert_eq!(harness.state.read().unwrap().watermark.0, 1);
    assert_eq!(served_body(&read(&harness, "notes/a.md")).0, "hello");
}

#[test]
fn replay_survives_a_restart() {
    let harness = harness();
    put_with(&harness, "notes/a.md", "hello", None, Some("op-1"));
    let (restarted, _) = reopen(&harness);
    let replay = restarted.submit(
        &tenant(TENANT),
        Some(op("op-1")),
        &Batch {
            envelopes: vec![envelope("notes/a.md", "hello", None)],
        },
    );
    match replay {
        SubmitResult::Replayed { receipt } => assert_eq!(receipt.position.0, 1),
        other => panic!("expected replayed, got {other:?}"),
    }
}

#[test]
fn two_tenants_cannot_see_or_overwrite_each_other() {
    let harness = harness();
    put(&harness, "notes/a.md", "tenant-a text", None);

    // A committer is tenant-scoped: a second tenant gets its own coordinator
    // and its own in-memory state.
    let other = tenant("tenant-b");
    let other_state = Arc::new(RwLock::new(
        load(&other, harness.log.as_ref(), harness.states.as_ref()).unwrap(),
    ));
    let other_committer = Committer::new(
        harness.log.clone(),
        harness.states.clone(),
        Arc::new(FileContent::new(harness.dir.path())),
        model(1024),
        other_state.clone(),
        Arc::new(UuidIds),
    );
    let result = other_committer.submit(
        &other,
        None,
        &Batch {
            envelopes: vec![envelope("notes/a.md", "tenant-b text", None)],
        },
    );
    assert_eq!(receipt(&result).position.0, 1, "positions are per tenant");

    assert_eq!(
        served_body(&read_in(
            &harness,
            "tenant-b",
            &other_state,
            "notes/a.md",
            None
        ))
        .0,
        "tenant-b text"
    );

    assert_eq!(
        served_body(&read(&harness, "notes/a.md")).0,
        "tenant-a text",
        "one tenant's write must not reach another tenant"
    );
    assert_eq!(harness.state.read().unwrap().watermark.0, 1);
}

#[test]
fn a_body_over_the_limit_is_named_and_nothing_lands() {
    let harness = harness_with(4);
    match put(&harness, "notes/a.md", "12345", None) {
        SubmitResult::Rejected { violations } => {
            assert_eq!(violations[0].code, ErrorCode::BodyTooLarge);
        }
        other => panic!("expected rejected, got {other:?}"),
    }
    assert_eq!(harness.state.read().unwrap().watermark.0, 0);
    match read(&harness, "notes/a.md") {
        TextReadResult::NotFound { .. } => {}
        other => panic!("expected not_found, got {other:?}"),
    }
}

#[test]
fn the_log_is_the_commit_point_so_the_snapshot_is_only_a_cache() {
    let harness = harness();
    put(&harness, "notes/a.md", "one", None);
    put(&harness, "notes/a.md", "two", None);
    // Delete the snapshot: the log alone must rebuild the same state.
    std::fs::remove_file(harness.dir.path().join(TENANT).join("state.json")).unwrap();
    let (_, state) = reopen(&harness);
    assert_eq!(
        served_body(&read_in(&harness, TENANT, &state, "notes/a.md", None)),
        ("two".to_owned(), 2)
    );
}

#[test]
fn an_empty_batch_is_refused_rather_than_succeeding_emptily() {
    let harness = harness();
    match harness
        .committer
        .submit(&tenant(TENANT), None, &Batch { envelopes: vec![] })
    {
        SubmitResult::NotServable { code, .. } => assert_eq!(code, ErrorCode::InvalidRequest),
        other => panic!("expected not_servable, got {other:?}"),
    }
}

#[test]
fn positions_are_contiguous_across_writers() {
    let harness = harness();
    let first = put(&harness, "notes/a.md", "one", None);
    let second = put(&harness, "notes/b.md", "two", None);
    assert_eq!(receipt(&first).position.0 + 1, receipt(&second).position.0);
    let records = harness
        .log
        .read(&tenant(TENANT), Position::from(0u64), 10)
        .unwrap();
    assert_eq!(records.len(), 2);
    assert!(records.iter().all(LogRecord::checksum_matches));
    assert!(FsPath::new(&harness.dir.path().join(TENANT)).is_dir());
}
