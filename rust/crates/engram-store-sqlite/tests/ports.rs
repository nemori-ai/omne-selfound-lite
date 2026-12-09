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
