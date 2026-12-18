//! The SQLite backend takes the log and the current-state roles: it runs
//! the conformance suite of each.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use std::sync::Arc;

use engram_conformance::wait;
use engram_contract::{Position, TenantId};
use engram_data::ports::{Applied, StateStore, Write};
use engram_store_sqlite::{Database, SqliteLog, SqliteState};
use tempfile::TempDir;

/// A database in a directory of its own, removed when the test ends.
fn database() -> (Arc<Database>, TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let database = Database::open(dir.path().join("engram.db")).unwrap();
    (database, dir)
}

fn fresh_state() -> (SqliteState, TempDir) {
    let (database, dir) = database();
    (SqliteState::new(database), dir)
}

fn fresh_log() -> (SqliteLog, TempDir) {
    let (database, dir) = database();
    (SqliteLog::new(database), dir)
}

mod state {
    use super::fresh_state;

    engram_conformance::state_port!(tests; fresh_state());
}

mod log {
    use super::fresh_log;

    engram_conformance::log_port!(tests; fresh_log());
}

mod service {
    use super::fresh_log;
    use engram_data::ports::LogStore;
    use engram_store_sqlite::{Database, SqliteLog};
    use tempfile::TempDir;

    engram_conformance::log_service_port!(tests; fresh_log(); |_: &SqliteLog, dir: &TempDir| {
        let database = Database::open(dir.path().join("engram.db")).unwrap();
        let log: Box<dyn LogStore> = Box::new(SqliteLog::new(database));
        log
    });
}

/// Whether the database file or its write-ahead log holds `needle`.
fn found(file: &std::path::Path, needle: &[u8]) -> bool {
    let mut paths = vec![file.to_path_buf()];
    let mut wal = file.as_os_str().to_owned();
    wal.push("-wal");
    paths.push(wal.into());
    for path in paths {
        if path.exists() {
            let held = std::fs::read(&path).unwrap();
            if held.windows(needle.len()).any(|window| window == needle) {
                return true;
            }
        }
    }
    false
}

/// A state that has kept a value and then committed deleting it while a
/// reader held the write-ahead log: the delete landed, the checkpoint did
/// not. Returns what a retry needs beside the secret the log still holds.
fn a_blocked_erasure() -> (
    SqliteState,
    TempDir,
    std::path::PathBuf,
    TenantId,
    &'static [u8],
) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("engram.db");
    let state = SqliteState::new(Database::open(&file).unwrap());
    let tenant = TenantId::try_from("tenant-a").unwrap();
    let secret: &'static [u8] = b"a value that must leave the log";
    wait(state.apply(
        &tenant,
        Position::from(1u64),
        Position::from(1u64),
        &[Write::Put(b"k".to_vec(), secret.to_vec())],
    ))
    .unwrap();
    let reader = rusqlite::Connection::open(&file).unwrap();
    reader
        .execute_batch("BEGIN; SELECT count(*) FROM state;")
        .unwrap();
    let failed = wait(state.apply(
        &tenant,
        Position::from(2u64),
        Position::from(2u64),
        &[Write::Delete(b"k".to_vec())],
    ));
    assert!(failed.is_err(), "a reader holds the log: {failed:?}");
    assert!(
        found(&file, secret),
        "the old page image is still in the log"
    );
    drop(reader);
    (state, dir, file, tenant, secret)
}

#[test]
fn a_blocked_erasure_checkpoint_is_retried_by_the_next_apply() {
    let (state, _dir, file, tenant, secret) = a_blocked_erasure();
    let retried = wait(state.apply(
        &tenant,
        Position::from(2u64),
        Position::from(2u64),
        &[Write::Delete(b"k".to_vec())],
    ))
    .unwrap();
    assert!(
        matches!(retried, Applied::Before),
        "the state already holds the delete: {retried:?}"
    );
    assert!(
        !found(&file, secret),
        "the retry folds the log out of its files"
    );
}

#[test]
fn a_blocked_erasure_checkpoint_is_retried_by_settle() {
    let (state, _dir, file, tenant, secret) = a_blocked_erasure();
    wait(state.settle(&tenant)).unwrap();
    assert!(
        !found(&file, secret),
        "settle folds the log out of its files"
    );
}

#[test]
fn the_database_names_the_sqlite_it_runs() {
    assert!(Database::sqlite_version().starts_with("3."));
}

// --- what the database file adds ----------------------------------------------
//
// Two handles on one file are two processes on one host: each has its own
// connections, and only the file is shared.

mod two_handles {
    use std::time::Duration;

    use engram_conformance::wait;
    use engram_contract::{ItemId, Position, TenantId, Version};
    use engram_data::ports::{
        AcquireError, Direction, KeyRange, LogError, LogStore, StateStore, Write,
    };
    use engram_data::record::LogRecord;
    use engram_data::seal::SealedRecord;
    use engram_store_sqlite::{Database, OpenError, SqliteLog, SqliteState};

    fn tenant() -> TenantId {
        TenantId::try_from("tenant-a").unwrap()
    }

    fn record(position: u64) -> SealedRecord {
        let record = LogRecord {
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
                ItemId::try_from("item").unwrap(),
                Version::from(std::num::NonZeroU64::new(1).unwrap()),
            ),
            reclaim: None,
        };
        engram_conformance::master::sealed(&record, &tenant())
    }

    fn put(key: &[u8], value: &[u8]) -> Write {
        Write::Put(key.to_vec(), value.to_vec())
    }

    fn everything() -> KeyRange {
        KeyRange {
            start: Vec::new(),
            end: vec![u8::MAX; 4],
        }
    }

    /// A writer that slept past its lease while another process took the
    /// tenant over cannot append: the epoch is checked in the transaction
    /// that would land the record, on whatever connection it runs. Checking
    /// the lease before the transaction, or in memory, turns this red.
    #[test]
    fn a_writer_taken_over_through_another_handle_cannot_append() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("engram.db");
        let first = SqliteLog::new(Database::open(&file).unwrap());
        let second = SqliteLog::new(Database::open(&file).unwrap());
        wait(async {
            let stale = first
                .acquire(&tenant(), "first", Duration::ZERO)
                .await
                .unwrap();
            let landed = first
                .append(&tenant(), &stale, Position::from(0u64), &[record(1)])
                .await
                .unwrap();
            assert_eq!(landed.0, 1, "run out but not taken over");

            let taken = second
                .acquire(&tenant(), "second", Duration::from_secs(600))
                .await
                .unwrap();
            assert_eq!(taken.epoch(), 2, "the epoch is in the file");
            let refused = first
                .append(&tenant(), &stale, Position::from(1u64), &[record(2)])
                .await;
            assert!(matches!(refused, Err(LogError::NotWriter)), "{refused:?}");
            assert_eq!(second.head(&tenant()).await.unwrap().0, 1, "nothing landed");
            let back = first
                .acquire(&tenant(), "first", Duration::from_secs(600))
                .await;
            assert!(matches!(back, Err(AcquireError::Held { .. })), "{back:?}");

            let landed = second
                .append(&tenant(), &taken, Position::from(1u64), &[record(2)])
                .await
                .unwrap();
            assert_eq!(landed.0, 2);
            assert_eq!(
                first.head(&tenant()).await.unwrap().0,
                2,
                "the first reads it"
            );
        });
    }

    /// What one process applies, another reads; and a view either of them
    /// opened earlier keeps the moment it was opened at, while the apply
    /// goes through without waiting for it. Reading the live table through
    /// a view, or blocking the writer on a reader, turns this red.
    #[test]
    fn a_view_keeps_its_moment_while_another_handle_applies() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("engram.db");
        let writing = SqliteState::new(Database::open(&file).unwrap());
        let reading = SqliteState::new(Database::open(&file).unwrap());
        wait(async {
            let apply = |position: u64, writes: Vec<Write>| {
                let writing = writing.clone();
                async move {
                    writing
                        .apply(
                            &tenant(),
                            Position::from(position),
                            Position::from(position),
                            &writes,
                        )
                        .await
                        .unwrap();
                }
            };
            apply(1, vec![put(b"a", b"old")]).await;
            let before = reading.view(&tenant()).await.unwrap();
            apply(2, vec![put(b"a", b"new"), put(b"b", b"2")]).await;

            assert_eq!(before.watermark().0, 1);
            assert_eq!(
                before.get(b"a").await.unwrap().as_deref(),
                Some(&b"old"[..])
            );
            assert_eq!(before.get(b"b").await.unwrap(), None);
            let seen = before
                .scan(&everything(), Direction::Ascending, 10)
                .await
                .unwrap();
            assert_eq!(seen.len(), 1);

            let after = reading.view(&tenant()).await.unwrap();
            assert_eq!(after.watermark().0, 2);
            assert_eq!(after.get(b"a").await.unwrap().as_deref(), Some(&b"new"[..]));
            // The old view is still the old moment, beside the new one.
            assert_eq!(
                before.get(b"a").await.unwrap().as_deref(),
                Some(&b"old"[..])
            );
        });
    }

    /// A database is reopened as it was left, and a file this program did
    /// not lay out is not touched: one with another layout number, or one
    /// that already holds someone else's tables, is refused by name. Laying
    /// the tables over whatever is there turns this red.
    #[test]
    fn a_file_with_another_layout_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let ours = dir.path().join("ours.db");
        wait(async {
            let states = SqliteState::new(Database::open(&ours).unwrap());
            states
                .apply(
                    &tenant(),
                    Position::from(1u64),
                    Position::from(1u64),
                    &[put(b"a", b"1")],
                )
                .await
                .unwrap();
        });
        let reopened = SqliteState::new(Database::open(&ours).unwrap());
        let kept = wait(async {
            let view = reopened.view(&tenant()).await.unwrap();
            (view.watermark().0, view.get(b"a").await.unwrap())
        });
        assert_eq!(kept, (1, Some(b"1".to_vec())));

        // The same file, marked as a later program's.
        let raw = rusqlite::Connection::open(&ours).unwrap();
        raw.pragma_update(None, "user_version", 7).unwrap();
        drop(raw);
        let refused = Database::open(&ours).map(|_| ()).unwrap_err();
        assert!(
            matches!(refused, OpenError::Layout { found: 7 }),
            "{refused:?}"
        );
        let said = refused.to_string();
        assert!(
            said.contains("layout 7") && said.contains("layout 3"),
            "{said}"
        );

        // A file that holds someone else's tables and no layout number.
        let theirs = dir.path().join("theirs.db");
        let raw = rusqlite::Connection::open(&theirs).unwrap();
        raw.execute_batch("CREATE TABLE notes(body TEXT)").unwrap();
        drop(raw);
        let refused = Database::open(&theirs).map(|_| ()).unwrap_err();
        assert!(
            matches!(refused, OpenError::Layout { found: 0 }),
            "{refused:?}"
        );
        let raw = rusqlite::Connection::open(&theirs).unwrap();
        let tables: i64 = raw
            .query_row("SELECT count(*) FROM sqlite_schema", [], |row| row.get(0))
            .unwrap();
        assert_eq!(tables, 1, "nothing was added to it");
    }
}
