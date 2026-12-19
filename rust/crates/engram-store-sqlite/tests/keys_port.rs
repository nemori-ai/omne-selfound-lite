//! The SQLite backend takes the key role: it runs that role's conformance
//! suite, and cases about its own file.
//!
//! Property guarded beyond the suite: a destroyed key's wrapped bytes are in
//! neither the database file nor its write-ahead log once the destroy
//! returns; a database of the layout before the key role opens, gains the
//! table, keeps its rows, and says it is at the new layout.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use std::sync::Arc;

use engram_conformance::wait;
use engram_contract::{ItemId, Position, TenantId};
use engram_data::ports::{KeyState, KeyStore, KeySubject, MasterKeyId, Rewrapped, WrappedKey};
use engram_store_sqlite::{Database, SqliteKeys};
use tempfile::TempDir;

fn database() -> (Arc<Database>, TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let database = Database::open(dir.path().join("engram.db")).unwrap();
    (database, dir)
}

fn fresh() -> (SqliteKeys, TempDir) {
    let (database, dir) = database();
    (SqliteKeys::new(database), dir)
}

engram_conformance::keys_port!(tests; fresh());

fn tenant() -> TenantId {
    TenantId::try_from("tenant-a").unwrap()
}

fn item(name: &str) -> KeySubject {
    KeySubject::Item(ItemId::try_from(name).unwrap())
}

fn key(fill: u8, under: &str) -> WrappedKey {
    WrappedKey {
        bytes: (0..40).map(|index| fill ^ index).collect(),
        under: MasterKeyId::new(under).unwrap(),
    }
}

/// Whether the database's file or its write-ahead log holds `bytes`.
fn found(dir: &std::path::Path, bytes: &[u8]) -> bool {
    for name in ["engram.db", "engram.db-wal"] {
        let path = dir.join(name);
        if !path.exists() {
            continue;
        }
        let held = std::fs::read(&path).unwrap();
        if held.windows(bytes.len()).any(|window| window == bytes) {
            return true;
        }
    }
    false
}

#[test]
fn a_destroyed_key_leaves_no_bytes_in_the_database() {
    let (keys, dir) = fresh();
    let gone = key(0x77, "mk-a");
    let kept = key(0x88, "mk-a");
    wait(keys.make(
        &tenant(),
        &[(item("gone"), gone.clone()), (item("kept"), kept.clone())],
    ))
    .unwrap();
    assert!(
        found(dir.path(), &gone.bytes),
        "the made key is in the database"
    );
    wait(keys.destroy(&tenant(), &[item("gone")], Position::from(6))).unwrap();
    assert!(
        !found(dir.path(), &gone.bytes),
        "the destroyed key's bytes are gone"
    );
    assert!(found(dir.path(), &kept.bytes), "another key stays");
    assert_eq!(
        wait(keys.get(&tenant(), &item("gone"))).unwrap(),
        KeyState::Destroyed {
            at: Position::from(6),
            under: Some(gone.under),
        },
        "the mark is read back"
    );
}

/// A rewrap replaces the wrapped bytes and folds the old page images out of
/// the write-ahead log, so the old wrapped bytes leave both files.
#[test]
fn rewrapping_folds_the_old_wrapped_bytes_out_of_the_log() {
    let (keys, dir) = fresh();
    let before = key(0x55, "mk-a");
    wait(keys.make(&tenant(), &[(item("k"), before.clone())])).unwrap();
    assert!(found(dir.path(), &before.bytes), "the made key is on disk");
    let after = key(0x66, "mk-b");
    let changed = wait(keys.rewrap(
        &tenant(),
        &item("k"),
        &MasterKeyId::new("mk-a").unwrap(),
        after.clone(),
    ))
    .unwrap();
    assert!(matches!(changed, Rewrapped::Rewrapped));
    assert!(
        !found(dir.path(), &before.bytes),
        "the old wrapped bytes leave the database's files"
    );
    assert!(
        found(dir.path(), &after.bytes),
        "the new wrapped bytes are kept"
    );
}

#[test]
fn a_database_of_the_earlier_layout_opens_and_keeps_its_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("engram.db");
    {
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE log(
                    tenant TEXT NOT NULL,
                    position INTEGER NOT NULL,
                    format INTEGER NOT NULL,
                    operation TEXT,
                    bytes BLOB NOT NULL,
                    checksum TEXT NOT NULL,
                    PRIMARY KEY(tenant, position)
                ) WITHOUT ROWID;
                CREATE UNIQUE INDEX log_operation
                    ON log(tenant, operation) WHERE operation IS NOT NULL;
                CREATE TABLE lease(
                    tenant TEXT PRIMARY KEY,
                    epoch INTEGER NOT NULL,
                    holder TEXT NOT NULL,
                    expires_ms INTEGER NOT NULL,
                    released INTEGER NOT NULL
                ) WITHOUT ROWID;
                CREATE TABLE state(
                    tenant TEXT NOT NULL,
                    key BLOB NOT NULL,
                    value BLOB NOT NULL,
                    PRIMARY KEY(tenant, key)
                ) WITHOUT ROWID;
                CREATE TABLE watermark(
                    tenant TEXT PRIMARY KEY,
                    position INTEGER NOT NULL
                ) WITHOUT ROWID;
                PRAGMA user_version = 1;
                INSERT INTO log(tenant, position, format, operation, bytes, checksum)
                    VALUES('tenant-a', 1, 4, NULL, x'7b7d', 'sha256:00');",
            )
            .unwrap();
    }
    let database = Database::open(&path).unwrap();
    let keys = SqliteKeys::new(database);
    drop(keys);
    let connection = rusqlite::Connection::open(&path).unwrap();
    let layout: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(layout, 3, "the layout moved on");
    let rows: i64 = connection
        .query_row("SELECT count(*) FROM log", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 1, "the row that was there is untouched");
    let table: i64 = connection
        .query_row(
            "SELECT count(*) FROM sqlite_schema WHERE type = 'table' AND name = 'keys'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(table, 1, "the key table was added in place");
}

#[test]
fn a_database_of_an_unknown_layout_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("engram.db");
    {
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute_batch("CREATE TABLE log(x); PRAGMA user_version = 9;")
            .unwrap();
    }
    assert!(
        Database::open(&path).is_err(),
        "layout 9 is not this program's"
    );
}
