//! The SQLite backend takes the log and the current-state roles: it runs
//! the conformance suite of each.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use std::sync::Arc;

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
    use engram_contract::{ItemId, Position, Receipt, TenantId, Version};
    use engram_data::ports::{
        AcquireError, Direction, KeyRange, LogError, LogStore, StateStore, Write,
    };
    use engram_data::record::LogRecord;
    use engram_data::seal::{SealedRecord, seal};
    use engram_store_sqlite::{Database, OpenError, SqliteLog, SqliteState};

    fn tenant() -> TenantId {
        TenantId::try_from("tenant-a").unwrap()
    }

    fn record(position: u64) -> SealedRecord {
        let mut record = LogRecord {
            position,
            operation_id: None,
            fingerprint: String::new(),
            batch: Vec::new(),
            attribution: Vec::new(),
            effects: Vec::new(),
            receipt: Receipt {
                position: Position::from(position),
                operation_id: None,
                item_id: ItemId::try_from("item").unwrap(),
                version: Version::from(std::num::NonZeroU64::new(1).unwrap()),
                warnings: Vec::new(),
            },
            checksum: String::new(),
        };
        record.checksum = record.computed_checksum();
        seal(&record)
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
            said.contains("layout 7") && said.contains("layout 1"),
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
