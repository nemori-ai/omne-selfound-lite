//! Contract tests for the file backend behind the real commit path.
//!
//! Everything here uses a real temporary directory and the real ports: the
//! only test double the design allows (`Supplied`) lives inside the kernel
//! and is not reachable from this layer.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use std::path::Path as FsPath;
use std::sync::Arc;

use engram_conformance::writes::{
    CitationClaim, DerivationClaim, MutationKind, Payload, Typed, data,
};
use engram_contract::{
    ErrorCode, OperationId, Path, Position, SubmitResult, TenantId, TextReadResult,
};
use engram_data::media::Media;
use engram_data::ports::{
    AcquireError, ContentStore, LogError, LogStore, StateStore, UploadLimits,
};
use engram_data::seal::{SealedRecord, read_opened};
use engram_data::{
    Address, ItemKind, Source, StartError, Stores, UuidIds, Writer, WriterLimits, catch_up,
    read_text,
};
use engram_kernel::{ActiveModel, Attribution, Batch, Envelope, Limits, RangeUnit, SourceRange};
use engram_store_fs::{FileContent, FileKeys, FileLog, FileState};
use tempfile::TempDir;

#[path = "../../engram-data/tests/common/picture.rs"]
mod picture;

use picture::{Picture, picture};

const TENANT: &str = "tenant-a";

/// Run a future to its end on this thread. The tests stay synchronous; only
/// the ports are awaited.
fn wait<F: Future>(future: F) -> F::Output {
    thread_local! {
        static RUNTIME: tokio::runtime::Runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("a current-thread runtime builds");
    }
    RUNTIME.with(|runtime| runtime.block_on(future))
}

struct Harness {
    dir: TempDir,
    log: Arc<FileLog>,
    states: Arc<FileState>,
    writer: Writer,
}

fn model(text_bytes: u64) -> ActiveModel {
    ActiveModel {
        domain: "default".to_owned(),
        limits: Limits {
            text_body_bytes: text_bytes,
            media_bytes: 1024,
            sources_per_item: 1024,
        },
        policy: engram_kernel::policy::Policy::default(),
        covenant: engram_kernel::constraint::Covenant::default(),
    }
}

fn harness_with(text_bytes: u64) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let log = Arc::new(FileLog::new(dir.path()));
    let states = Arc::new(FileState::new(dir.path()));
    let writer = start(dir.path(), TENANT, &log, &states, text_bytes);
    Harness {
        dir,
        log,
        states,
        writer,
    }
}

fn harness() -> Harness {
    harness_with(1024)
}

/// The keyring of the files under `root`: their key role and the tests'
/// one master key, as every writer here takes it.
fn keyring_at(root: &FsPath) -> Arc<engram_data::keyring::Keyring> {
    engram_conformance::master::keyring(Arc::new(FileKeys::new(root)))
}

/// The content face a writer at `root` takes: sealed runs over the files.
fn content_at(root: &FsPath, states: Arc<FileState>) -> Arc<dyn ContentStore> {
    Arc::new(Media::new(
        Arc::new(FileContent::new(root)),
        keyring_at(root),
        states,
        UploadLimits::default(),
    ))
}

/// Start a tenant the way a process does: its writer first, which takes the
/// lease and mends the log's tail, then the state caught up with the log.
fn start(
    root: &FsPath,
    tenant_name: &str,
    log: &Arc<FileLog>,
    states: &Arc<FileState>,
    text_bytes: u64,
) -> Writer {
    wait(async {
        let writer = Writer::start(
            tenant(tenant_name),
            Stores {
                log: Arc::<FileLog>::clone(log),
                states: Arc::<FileState>::clone(states),
                content: Some(content_at(root, Arc::clone(states))),
                projector: None,
                keyring: engram_conformance::master::keyring(Arc::new(FileKeys::new(root))),
            },
            model(text_bytes),
            Arc::new(UuidIds),
            WriterLimits::default(),
        )
        .await
        .unwrap();
        catch_up(
            &tenant(tenant_name),
            log.as_ref(),
            states.as_ref(),
            &keyring_at(root),
        )
        .await
        .unwrap();
        writer
    })
}

/// Reopen the tenant exactly as a restarted process would: the old writer
/// is gone and its lease with it; same directory, a fresh log handle, state
/// rebuilt from the checkpoint and the log.
fn reopen(harness: &Harness) -> (Writer, Arc<FileState>) {
    wait(harness.writer.shutdown());
    let log = Arc::new(FileLog::new(harness.dir.path()));
    let states = Arc::new(FileState::new(harness.dir.path()));
    let writer = start(harness.dir.path(), TENANT, &log, &states, 1024);
    (writer, states)
}

/// The log position the tenant's current state stands at.
fn watermark_of(states: &FileState, tenant_name: &str) -> u64 {
    wait(states.view(&tenant(tenant_name)))
        .unwrap()
        .watermark()
        .0
}

fn watermark(harness: &Harness) -> u64 {
    watermark_of(&harness.states, TENANT)
}

/// The tenant's whole current state, as any reader would see it.
fn whole(states: &FileState) -> Picture {
    let view = wait(states.view(&tenant(TENANT))).unwrap();
    wait(picture(view.as_ref()))
}

/// Write the checkpoint now, the way a start does before it serves.
fn checkpoint(harness: &Harness) -> std::path::PathBuf {
    wait(harness.states.checkpoint(&tenant(TENANT))).unwrap();
    let file = harness.dir.path().join(TENANT).join("state.json");
    assert!(file.is_file(), "the checkpoint is on disk");
    file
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
    Envelope::from(Typed {
        kind: MutationKind::TextPut,
        item_id: engram_contract::ItemId::try_from(uuid_like()).unwrap(),
        path: path(path_value),
        payload: Payload::Text {
            body: body.to_owned(),
            derivation: None,
        },
        based_on: based_on
            .map(|value| engram_contract::Version::from(std::num::NonZeroU64::new(value).unwrap())),
        attribution: Attribution {
            initiated_by: "agent-a".to_owned(),
            intent: "contract test".to_owned(),
            occurred_at: "2026-01-01T00:00:00Z".to_owned(),
            parent_tx: None,
        },
    })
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
    wait(harness.writer.submit(
        operation.map(op),
        &Batch {
            envelopes: vec![envelope(path_value, body, based_on)],
        },
        &owner(),
    ))
}

fn append(harness: &Harness, path_value: &str, addition: &str) -> SubmitResult {
    let mut base = envelope(path_value, "", None);
    MutationKind::TextAppend.name().clone_into(&mut base.kind);
    base.payload = data(&Payload::TextAppend {
        addition: addition.to_owned(),
        derivation: None,
    });
    wait(harness.writer.submit(
        None,
        &Batch {
            envelopes: vec![base],
        },
        &owner(),
    ))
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
    states: &FileState,
    path_value: &str,
    at_least: Option<&Position>,
) -> TextReadResult {
    let log = FileLog::new(harness.dir.path());
    let tenant = tenant(tenant_name);
    let view = wait(states.view(&tenant)).unwrap();
    let keyring = keyring_at(harness.dir.path());
    let source = Source {
        tenant: &tenant,
        view: view.as_ref(),
        log: &log,
        keyring: &keyring,
        scope: everything(),
    };
    wait(read_text(
        &source,
        &Address::Path(path(path_value)),
        at_least,
    ))
    .unwrap()
}

fn read(harness: &Harness, path_value: &str) -> TextReadResult {
    read_in(harness, TENANT, &harness.states, path_value, None)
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
            assert_eq!(path.unwrap().to_string(), "notes/none.md");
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
        SubmitResult::Rejected { violations, .. } => {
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
        SubmitResult::Rejected { violations, .. } => {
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
        &harness.states,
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
        &harness.states,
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
    let view = wait(harness.states.view(&tenant(TENANT))).unwrap();
    let state = view.as_ref();
    let first = wait(engram_data::list_items(
        state,
        everything(),
        "notes/",
        None,
        None,
        Some(2),
        None,
    ))
    .unwrap();
    let (items, total, partial, next) = match first {
        engram_contract::ItemListResult::Served {
            items,
            total,
            partial,
            next,
            ..
        } => (items, total, partial, next),
        other @ engram_contract::ItemListResult::NotCaughtUp { .. } => {
            panic!("expected served, got {other:?}")
        }
    };
    assert_eq!(items.len(), 2);
    assert_eq!(total, 5);
    assert!(partial);
    let cursor = next.unwrap();
    assert_eq!(cursor.to_string(), "notes/b.md");

    let second = wait(engram_data::list_items(
        state,
        everything(),
        "notes/",
        None,
        Some(&cursor),
        Some(2),
        None,
    ))
    .unwrap();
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
        other @ engram_contract::ItemListResult::NotCaughtUp { .. } => {
            panic!("expected served, got {other:?}")
        }
    }
}

#[test]
fn a_limit_over_the_ceiling_is_refused_not_truncated() {
    let harness = harness();
    put(&harness, "notes/a.md", "x", None);
    let view = wait(harness.states.view(&tenant(TENANT))).unwrap();
    let state = view.as_ref();
    let error = wait(engram_data::list_items(
        state,
        everything(),
        "notes/",
        None,
        None,
        Some(201),
        None,
    ))
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::LimitTooLarge);
}

#[test]
fn listing_filters_by_kind() {
    let harness = harness();
    put(&harness, "notes/a.md", "x", None);
    let view = wait(harness.states.view(&tenant(TENANT))).unwrap();
    let state = view.as_ref();
    match wait(engram_data::list_items(
        state,
        everything(),
        "notes/",
        Some(ItemKind::Media),
        None,
        None,
        None,
    ))
    .unwrap()
    {
        engram_contract::ItemListResult::Served { items, total, .. } => {
            assert!(items.is_empty());
            assert_eq!(total, 0);
        }
        other @ engram_contract::ItemListResult::NotCaughtUp { .. } => {
            panic!("expected served, got {other:?}")
        }
    }
}

#[test]
fn restart_reads_the_same_text_back() {
    let harness = harness();
    put(&harness, "notes/a.md", "persisted", None);
    put(&harness, "notes/b.md", "second", None);
    let (restarted, state) = reopen(&harness);
    assert_eq!(watermark_of(&state, TENANT), 2);
    let read_back = read_in(&harness, TENANT, &state, "notes/a.md", None);
    assert_eq!(served_body(&read_back).0, "persisted");
    // The restarted coordinator keeps writing at the right position.
    let result = wait(restarted.submit(
        None,
        &Batch {
            envelopes: vec![envelope("notes/c.md", "third", None)],
        },
        &owner(),
    ));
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
    assert_eq!(watermark_of(&state, TENANT), 2);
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
    // Damage the checksum kept beside the first record, leaving a line that
    // still parses.
    let marker = "\"checksum\":\"sha256:";
    let at = lines[0].find(marker).unwrap() + marker.len();
    lines[0].replace_range(at..at + 64, &"0".repeat(64));
    std::fs::write(&log_path, format!("{}\n", lines.join("\n"))).unwrap();

    // The process that wrote the log is gone, and its lease with it.
    wait(harness.writer.shutdown());
    // A non-tail corrupt record is not skipped and not cut off: the lease
    // is not granted over a log that cannot be mended, so no writer starts.
    let log = Arc::new(FileLog::new(harness.dir.path()));
    let head = wait(log.head(&tenant(TENANT)));
    assert!(head.is_ok(), "head still counts lines; taking over refuses");
    let refused = wait(log.acquire(
        &tenant(TENANT),
        "next-writer",
        WriterLimits::default().lease,
    ));
    assert!(
        matches!(refused, Err(AcquireError::Log(LogError::Maintenance(_)))),
        "{refused:?}"
    );
    let started = wait(Writer::start(
        tenant(TENANT),
        Stores {
            log: Arc::<FileLog>::clone(&log),
            states: Arc::new(FileState::new(harness.dir.path())),
            content: Some(content_at(
                harness.dir.path(),
                Arc::new(FileState::new(harness.dir.path())),
            )),
            projector: None,
            keyring: engram_conformance::master::keyring(Arc::new(FileKeys::new(
                harness.dir.path(),
            ))),
        },
        model(1024),
        Arc::new(UuidIds),
        WriterLimits::default(),
    ));
    assert!(
        matches!(started, Err(StartError::Log(LogError::Maintenance(_)))),
        "a writer must not start over a damaged log"
    );
    // And a state folded from the log does not guess past the damage
    // either. (A checkpoint already past the record does not read it again.)
    let _ = std::fs::remove_file(harness.dir.path().join(TENANT).join("state.json"));
    let states = FileState::new(harness.dir.path());
    assert!(
        wait(catch_up(
            &tenant(TENANT),
            log.as_ref(),
            &states,
            &keyring_at(harness.dir.path()),
        ))
        .is_err(),
        "a non-tail corrupt record must not be skipped"
    );
    assert_eq!(
        std::fs::read_to_string(&log_path).unwrap().lines().count(),
        2,
        "nothing is cut off"
    );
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
    assert_eq!(watermark(&harness), 1);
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
    assert_eq!(watermark(&harness), 1);
    assert_eq!(served_body(&read(&harness, "notes/a.md")).0, "hello");
}

#[test]
fn replay_survives_a_restart() {
    let harness = harness();
    put_with(&harness, "notes/a.md", "hello", None, Some("op-1"));
    let (restarted, _) = reopen(&harness);
    let replay = wait(restarted.submit(
        Some(op("op-1")),
        &Batch {
            envelopes: vec![envelope("notes/a.md", "hello", None)],
        },
        &owner(),
    ));
    match replay {
        SubmitResult::Replayed { receipt } => assert_eq!(receipt.position.0, 1),
        other => panic!("expected replayed, got {other:?}"),
    }
}

#[test]
fn two_tenants_cannot_see_or_overwrite_each_other() {
    let harness = harness();
    put(&harness, "notes/a.md", "tenant-a text", None);

    // A second tenant through the same ports: its own log, its own state.
    let other_writer = start(
        harness.dir.path(),
        "tenant-b",
        &harness.log,
        &harness.states,
        1024,
    );
    let result = wait(other_writer.submit(
        None,
        &Batch {
            envelopes: vec![envelope("notes/a.md", "tenant-b text", None)],
        },
        &owner(),
    ));
    assert_eq!(receipt(&result).position.0, 1, "positions are per tenant");

    assert_eq!(
        served_body(&read_in(
            &harness,
            "tenant-b",
            &harness.states,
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
    assert_eq!(watermark(&harness), 1);
}

#[test]
fn a_body_over_the_limit_is_named_and_nothing_lands() {
    let harness = harness_with(4);
    match put(&harness, "notes/a.md", "12345", None) {
        SubmitResult::Rejected { violations, .. } => {
            assert_eq!(violations[0].code, ErrorCode::BodyTooLarge);
        }
        other => panic!("expected rejected, got {other:?}"),
    }
    assert_eq!(watermark(&harness), 0);
    match read(&harness, "notes/a.md") {
        TextReadResult::NotFound { .. } => {}
        other => panic!("expected not_found, got {other:?}"),
    }
}

#[test]
fn the_log_is_the_commit_point_so_the_checkpoint_is_only_a_cache() {
    let harness = harness();
    put(&harness, "notes/a.md", "one", None);
    put(&harness, "notes/a.md", "two", None);
    // Delete the checkpoint: the log alone must rebuild the same state.
    std::fs::remove_file(checkpoint(&harness)).unwrap();
    let (_, state) = reopen(&harness);
    assert_eq!(
        served_body(&read_in(&harness, TENANT, &state, "notes/a.md", None)),
        ("two".to_owned(), 2)
    );
}

#[test]
fn an_empty_batch_is_refused_rather_than_succeeding_emptily() {
    let harness = harness();
    match wait(
        harness
            .writer
            .submit(None, &Batch { envelopes: vec![] }, &owner()),
    ) {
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
    let records = wait(harness.log.read(&tenant(TENANT), Position::from(0u64), 10)).unwrap();
    assert_eq!(records.len(), 2);
    assert!(records.iter().all(SealedRecord::intact));
    assert!(FsPath::new(&harness.dir.path().join(TENANT)).is_dir());
}

// --- move, delete and the already-in-target-state outcome --------------------
//
// V-9: a request whose state already holds is answered as unchanged and
// leaves no trace: no record, no checkpoint write, no version. V-3, V-2: a
// move and a delete land in the log and in the fold of a restarted tenant.

fn item_envelope(
    kind: MutationKind,
    path_value: &str,
    payload: &Payload,
    based_on: Option<u64>,
) -> Envelope {
    let mut base = envelope(path_value, "", based_on);
    kind.name().clone_into(&mut base.kind);
    base.payload = data(payload);
    base
}

fn submit_one(harness: &Harness, envelope: Envelope, operation: Option<&str>) -> SubmitResult {
    wait(harness.writer.submit(
        operation.map(op),
        &Batch {
            envelopes: vec![envelope],
        },
        &owner(),
    ))
}

fn move_to(harness: &Harness, from: &str, to: &str, operation: Option<&str>) -> SubmitResult {
    submit_one(
        harness,
        item_envelope(
            MutationKind::ItemMove,
            from,
            &Payload::Move { to: path(to) },
            None,
        ),
        operation,
    )
}

/// Moving an item onto its own path is unchanged: the log, its head and the
/// checkpoint on disk stay byte for byte, and the reply names the item, its
/// version and the position the state stands at. Appending the empty
/// verdict as a record, or applying it to the state, turns this red.
#[test]
fn already_in_the_target_state_writes_nothing() {
    let harness = harness();
    let written = receipt(&put(&harness, "notes/a.md", "body", None)).clone();
    let tenant_dir = harness.dir.path().join(TENANT);
    let log_before = std::fs::read(tenant_dir.join("log.jsonl")).unwrap();
    let state_before = std::fs::read(checkpoint(&harness)).unwrap();
    let modified_before = std::fs::metadata(tenant_dir.join("state.json"))
        .unwrap()
        .modified()
        .unwrap();

    for operation in [None, Some("same-place")] {
        match move_to(&harness, "notes/a.md", "notes/a.md", operation) {
            SubmitResult::Unchanged {
                item_id,
                version,
                position,
            } => {
                assert_eq!(item_id, written.item_id);
                assert_eq!(version.get(), 1);
                assert_eq!(position.0, written.position.0);
            }
            other => panic!("expected unchanged, got {other:?}"),
        }
    }
    assert_eq!(
        std::fs::read(tenant_dir.join("log.jsonl")).unwrap(),
        log_before
    );
    assert_eq!(
        std::fs::read(tenant_dir.join("state.json")).unwrap(),
        state_before
    );
    assert_eq!(
        std::fs::metadata(tenant_dir.join("state.json"))
            .unwrap()
            .modified()
            .unwrap(),
        modified_before
    );
    assert_eq!(wait(harness.log.head(&tenant(TENANT))).unwrap().0, 1);
    assert_eq!(watermark(&harness), 1);
    // The operation id of an unchanged request is not on the books.
    assert!(
        wait(harness.log.position_of(&tenant(TENANT), &op("same-place")))
            .unwrap()
            .is_none()
    );
}

/// A move and a delete each append one record, reach the current state at
/// once, and come back from a restart. Leaving the old path mapped, or the
/// deleted item current, turns this red.
#[test]
fn a_move_and_a_delete_land_and_survive_a_restart() {
    let harness = harness();
    let first = receipt(&put(&harness, "notes/a.md", "moved body", None)).clone();
    let second = receipt(&put(&harness, "notes/b.md", "deleted body", None)).clone();

    let moved = receipt(&move_to(&harness, "notes/a.md", "archive/a.md", None)).clone();
    assert_eq!(
        (moved.item_id.clone(), moved.version.get()),
        (first.item_id.clone(), 2)
    );
    let deleted = receipt(&submit_one(
        &harness,
        item_envelope(
            MutationKind::ItemDelete,
            "notes/b.md",
            &Payload::Delete,
            None,
        ),
        None,
    ))
    .clone();
    assert_eq!(
        (deleted.item_id.clone(), deleted.version.get()),
        (second.item_id.clone(), 2)
    );
    assert_eq!(wait(harness.log.head(&tenant(TENANT))).unwrap().0, 4);

    let records = wait(read_opened(
        harness.log.as_ref(),
        &tenant(TENANT),
        Position::from(3u64),
        2,
        &keyring_at(harness.dir.path()),
    ))
    .unwrap();
    assert_eq!(records[0].record.batch[0].kind, "item_move");
    assert_eq!(records[1].record.batch[0].kind, "item_delete");
    assert!(matches!(
        records[1].record.effects.as_slice(),
        [engram_data::RecordedEffect::DeleteNode { .. }]
    ));

    for states in [Arc::clone(&harness.states), reopen(&harness).1] {
        let current = whole(&states);
        assert!(current.item_at(&path("notes/a.md")).is_none());
        assert!(current.item_at(&path("notes/b.md")).is_none());
        let (reference, _) = current.item_at(&path("archive/a.md")).unwrap();
        assert_eq!(reference.item_id, first.item_id);
        assert!(!current.items.contains_key(&second.item_id));
        assert_eq!(current.history[&second.item_id].rows.len(), 2);
    }
}

/// The same operation id replays a move's original receipt even though the
/// source path is empty now; reused for another move it conflicts.
#[test]
fn a_move_replays_its_receipt_by_operation_id() {
    let harness = harness();
    put(&harness, "notes/a.md", "body", None);
    put(&harness, "notes/c.md", "other", None);
    let first = receipt(&move_to(&harness, "notes/a.md", "notes/b.md", Some("mv"))).clone();
    match move_to(&harness, "notes/a.md", "notes/b.md", Some("mv")) {
        SubmitResult::Replayed { receipt } => assert_eq!(receipt.position.0, first.position.0),
        other => panic!("expected replayed, got {other:?}"),
    }
    assert!(matches!(
        move_to(&harness, "notes/c.md", "notes/d.md", Some("mv")),
        SubmitResult::Conflict { .. }
    ));
    assert_eq!(wait(harness.log.head(&tenant(TENANT))).unwrap().0, 3);
}

/// A claim citing `item` at `version`, optionally narrowed to bytes.
fn claim(
    item: &engram_contract::ItemId,
    version: u64,
    bytes: Option<(u64, u64)>,
) -> DerivationClaim {
    DerivationClaim {
        kind: "summary".to_owned(),
        processor: "agent-a".to_owned(),
        sources: vec![CitationClaim {
            item_id: item.clone(),
            version: engram_contract::Version::from(std::num::NonZeroU64::new(version).unwrap()),
            range: bytes
                .map(|(start, end)| SourceRange::new(RangeUnit::Bytes, start, end).unwrap()),
            at: None,
        }],
    }
}

fn put_claimed(
    harness: &Harness,
    path_value: &str,
    body: &str,
    derivation: DerivationClaim,
    operation: Option<&str>,
) -> SubmitResult {
    let mut claimed = envelope(path_value, body, None);
    claimed.payload = data(&Payload::Text {
        body: body.to_owned(),
        derivation: Some(derivation),
    });
    wait(harness.writer.submit(
        operation.map(op),
        &Batch {
            envelopes: vec![claimed],
        },
        &owner(),
    ))
}

/// Two versions of a source: version 1 is ten bytes, version 2 three.
fn source_with_two_versions(harness: &Harness) -> engram_contract::ItemId {
    let first = put(harness, "notes/source.md", "first body", None);
    put(harness, "notes/source.md", "two", None);
    receipt(&first).item_id.clone()
}

// Property guarded: P-1 through the file backend's supply. A citation of a
// past version is grounded in that version's value, read from the log
// by the writer task: the range fits version 1 and not version 2, so
// answering from the current value, or deadlocking on the log, turns it red.
#[test]
fn a_claim_citing_a_past_version_is_grounded_in_the_log() {
    let harness = harness();
    let source = source_with_two_versions(&harness);

    let past = put_claimed(
        &harness,
        "notes/d.md",
        "derived",
        claim(&source, 1, Some((0, 9))),
        None,
    );
    assert!(matches!(past, SubmitResult::Applied { .. }), "{past:?}");

    let current = put_claimed(
        &harness,
        "notes/e.md",
        "derived",
        claim(&source, 2, Some((0, 9))),
        None,
    );
    match current {
        SubmitResult::Rejected { violations, .. } => {
            assert_eq!(violations[0].code, ErrorCode::RangeInvalid);
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
}

// Property guarded: P-2 and P-6 across a restart. The provenance and the
// index of citers come back from checkpoint and log alike.
#[test]
fn provenance_and_its_index_survive_a_restart() {
    let harness = harness();
    let source = source_with_two_versions(&harness);
    let derived = put_claimed(
        &harness,
        "notes/d.md",
        "derived",
        claim(&source, 1, None),
        None,
    );
    let derived_id = receipt(&derived).item_id.clone();
    let before = whole(&harness.states).raw;
    let saved = checkpoint(&harness);

    let (_, restarted) = reopen(&harness);
    let after = whole(&restarted);
    assert_eq!(after.raw, before);
    assert_eq!(after.items[&derived_id].derivations.len(), 1);
    assert!(after.derived_by[&source].contains(&derived_id));

    // Without the checkpoint, the log alone folds to the same state.
    std::fs::remove_file(saved).unwrap();
    let (_, refolded) = reopen(&harness);
    assert_eq!(whole(&refolded).raw, before);
}

// Property guarded: P-12 with provenance. The claim is part of the request:
// the same request replays, a changed citation conflicts, and neither
// appends a record. A fingerprint without the claim turns the second red.
#[test]
fn a_claimed_write_replays_and_a_changed_citation_conflicts() {
    let harness = harness();
    let source = source_with_two_versions(&harness);
    let first = put_claimed(
        &harness,
        "notes/d.md",
        "derived",
        claim(&source, 1, None),
        Some("op-d"),
    );
    let original = receipt(&first).clone();

    let again = put_claimed(
        &harness,
        "notes/d.md",
        "derived",
        claim(&source, 1, None),
        Some("op-d"),
    );
    match again {
        SubmitResult::Replayed { receipt } => assert_eq!(receipt.position.0, original.position.0),
        other => panic!("expected replayed, got {other:?}"),
    }
    let changed = put_claimed(
        &harness,
        "notes/d.md",
        "derived",
        claim(&source, 2, None),
        Some("op-d"),
    );
    assert!(
        matches!(changed, SubmitResult::Conflict { .. }),
        "{changed:?}"
    );
    assert_eq!(watermark(&harness), original.position.0);
}

// Property guarded: table one's last row, on the file backend. A record
// damaged after it was checked is caught when the write needs it: the supply
// opens the sealed record, the checksum fails, and the caller sees
// `maintenance` with nothing landed. Serving the damaged value turns this
// red. (A log damaged before this process first reads it is refused by the
// tail repair instead: `corruption_before_the_tail_is_maintenance_not_a_guess`.)
#[test]
fn a_damaged_log_refuses_a_claimed_write_as_maintenance() {
    let harness = harness();
    let source = source_with_two_versions(&harness);
    let log_path = harness.dir.path().join(TENANT).join("log.jsonl");
    // A byte of a sealed piece changed: the line still parses, and only the
    // tag of the piece tells, when the write needs what it holds.
    let intact = std::fs::read_to_string(&log_path).unwrap();
    let at = intact.find("\"sealed\":[\"").expect("a sealed record") + "\"sealed\":[\"".len();
    let damaged = format!(
        "{}{}{}",
        &intact[..at],
        if intact[at..].starts_with('A') {
            'B'
        } else {
            'A'
        },
        &intact[at + 1..]
    );
    std::fs::write(&log_path, damaged).unwrap();
    let log_before = std::fs::read(&log_path).unwrap();

    let refused = put_claimed(
        &harness,
        "notes/d.md",
        "derived",
        claim(&source, 1, None),
        None,
    );
    let code = match refused {
        SubmitResult::Rejected { violations, .. } => violations[0].code,
        SubmitResult::NotServable { code, .. } => code,
        other => panic!("expected a maintenance refusal, got {other:?}"),
    };
    assert_eq!(code, ErrorCode::Maintenance);
    assert_eq!(
        std::fs::read(&log_path).unwrap(),
        log_before,
        "nothing lands"
    );
}

/// The tenant's owner: every verb on the whole tenant.
fn owner() -> engram_data::authorize::Caller {
    engram_data::authorize::Caller::owner(
        engram_contract::TenantId::try_from("owner").expect("a tenant id"),
    )
}

/// What the tenant's owner reads: every item, through the deployment's
/// grants alone.
fn everything() -> &'static engram_data::scope::ReadScope {
    static EVERYTHING: std::sync::LazyLock<engram_data::scope::ReadScope> =
        std::sync::LazyLock::new(|| {
            engram_data::scope::ReadScope::initial(
                &engram_data::authorize::Caller::owner(
                    engram_contract::TenantId::try_from("owner").expect("a tenant id"),
                ),
                "default",
            )
        });
    &EVERYTHING
}

/// A media record names the run that holds its bytes: the commit resolves
/// the digest to the run the content role keeps it in, writes that name
/// into the record and into current state. Dropping the name or writing
/// another one turns this red.
#[test]
fn a_media_record_names_the_run_that_holds_its_bytes() {
    let harness = harness_with(1024);
    let bytes = b"the bytes of one uploaded original";
    let digest = engram_contract::Digest::try_from(format!(
        "sha256:{}",
        engram_data::record::sha256_hex(bytes)
    ))
    .unwrap();
    let media = Media::new(
        Arc::new(FileContent::new(harness.dir.path())),
        keyring_at(harness.dir.path()),
        Arc::new(FileState::new(harness.dir.path())),
        UploadLimits::default(),
    );
    wait(media.put(&tenant(TENANT), &digest, bytes)).unwrap();
    let blob = wait(media.blob_of(&tenant(TENANT), &digest))
        .unwrap()
        .unwrap();

    let envelope = Envelope::from(Typed {
        kind: MutationKind::MediaPut,
        item_id: engram_contract::ItemId::try_from(uuid_like()).unwrap(),
        path: path("media/one.bin"),
        payload: Payload::Media {
            media_type: "application/octet-stream".to_owned(),
            size: u64::try_from(bytes.len()).unwrap(),
            digest: digest.clone(),
            title: None,
        },
        based_on: None,
        attribution: Attribution {
            initiated_by: "agent-a".to_owned(),
            intent: "contract test".to_owned(),
            occurred_at: "2026-01-01T00:00:00Z".to_owned(),
            parent_tx: None,
        },
    });
    let result = wait(harness.writer.submit(
        None,
        &Batch {
            envelopes: vec![envelope],
        },
        &owner(),
    ));
    assert!(matches!(result, SubmitResult::Applied { .. }), "{result:?}");

    let state = whole(&harness.states);
    let held: Vec<_> = state
        .raw
        .iter()
        .filter(|(key, _)| key == &engram_data::keys::raw(digest.as_str()))
        .collect();
    assert_eq!(held.len(), 1, "one run is named for the digest");
    let text = String::from_utf8(held[0].1.clone()).unwrap();
    assert!(text.contains(blob.as_str()), "{text}");
}
