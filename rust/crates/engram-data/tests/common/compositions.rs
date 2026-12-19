//! The storage compositions a history is committed through, side by side:
//! the in-memory reference, the file directory and the SQLite database,
//! each with a tenant running on it, and the two things every comparison
//! of them needs: an answer in a form that can be compared, and the log as
//! the port gives it back.

#![allow(
    dead_code,
    reason = "each test binary uses a different part of this shared module, so an expectation would fail in some"
)]

use std::any::Any;
use std::sync::Arc;

use engram_contract::Position;
use engram_data::ports::{LogStore, StateStore};
use engram_data::{ReadError, Stores, WriterLimits};
use engram_store_fs::{FileLog, FileState};
use engram_store_sqlite::{Database, SqliteLog, SqliteState};
use serde::Serialize;
use serde_json::{Value, json};

use super::MEDIA_COUNT;
use super::keys::MemKeys;
use super::mem::{Driver, MemContent, MemLog, MemStates, tenant, wait};

/// One set of backends with a tenant running on it.
pub(crate) struct Composition {
    pub name: &'static str,
    pub log: Arc<dyn LogStore>,
    pub states: Arc<dyn StateStore>,
    pub keyring: Arc<engram_data::keyring::Keyring>,
    pub driver: Driver,
    /// What the backends live in, removed when the composition goes.
    _kept: Box<dyn Any>,
}

impl Composition {
    fn start(
        name: &'static str,
        log: Arc<dyn LogStore>,
        states: Arc<dyn StateStore>,
        kept: Box<dyn Any>,
    ) -> Self {
        let keyring = engram_conformance::master::keyring(Arc::new(MemKeys::default()));
        Self::start_with(name, log, states, kept, keyring)
    }

    fn start_with(
        name: &'static str,
        log: Arc<dyn LogStore>,
        states: Arc<dyn StateStore>,
        kept: Box<dyn Any>,
        keyring: Arc<engram_data::keyring::Keyring>,
    ) -> Self {
        let driver = Driver::start(
            Stores {
                log: Arc::clone(&log),
                states: Arc::clone(&states),
                // The media bytes are fixtures; the content role is not what
                // is compared here.
                content: Some(Arc::new(MemContent::with_fixtures(MEDIA_COUNT))),
                projector: None,
                keyring: Arc::clone(&keyring),
            },
            1024,
            WriterLimits::default(),
            0,
        );
        Self {
            name,
            log,
            states,
            keyring,
            driver,
            _kept: kept,
        }
    }

    pub(crate) fn reference() -> Self {
        Self::on_memory("reference", MemStates::default())
    }

    pub(crate) fn on_memory(name: &'static str, states: MemStates) -> Self {
        Self::start(
            name,
            Arc::new(MemLog::default()),
            Arc::new(states),
            Box::new(()),
        )
    }

    pub(crate) fn file() -> Self {
        let dir = tempfile::tempdir().unwrap();
        Self::start(
            "file",
            Arc::new(FileLog::new(dir.path())),
            Arc::new(FileState::new(dir.path())),
            Box::new(dir),
        )
    }

    pub(crate) fn sqlite() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let database = Database::open(dir.path().join("engram.db")).unwrap();
        Self::start(
            "sqlite",
            Arc::new(SqliteLog::new(Arc::clone(&database))),
            Arc::new(SqliteState::new(database)),
            Box::new(dir),
        )
    }

    /// The log in a file directory and current state in SQLite: the roles
    /// of a composition are given apart, so they need not share a backend.
    pub(crate) fn mixed() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let database = Database::open(dir.path().join("engram.db")).unwrap();
        Self::start(
            "mixed",
            Arc::new(FileLog::new(dir.path())),
            Arc::new(SqliteState::new(database)),
            Box::new(dir),
        )
    }

    /// In memory, with current state kept by `states`, sealing with
    /// `keyring`.
    pub(crate) fn on_memory_with(
        name: &'static str,
        states: MemStates,
        keyring: Arc<engram_data::keyring::Keyring>,
    ) -> Self {
        Self::start_with(
            name,
            Arc::new(MemLog::default()),
            Arc::new(states),
            Box::new(()),
            keyring,
        )
    }

    /// The in-memory reference, sealing with `keyring`.
    pub(crate) fn reference_with(keyring: Arc<engram_data::keyring::Keyring>) -> Self {
        Self::start_with(
            "reference",
            Arc::new(MemLog::default()),
            Arc::new(MemStates::default()),
            Box::new(()),
            keyring,
        )
    }

    /// The file directory, sealing with `keyring`.
    pub(crate) fn file_with(keyring: Arc<engram_data::keyring::Keyring>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        Self::start_with(
            "file",
            Arc::new(FileLog::new(dir.path())),
            Arc::new(FileState::new(dir.path())),
            Box::new(dir),
            keyring,
        )
    }

    /// The SQLite database, sealing with `keyring`.
    pub(crate) fn sqlite_with(keyring: Arc<engram_data::keyring::Keyring>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let database = Database::open(dir.path().join("engram.db")).unwrap();
        Self::start_with(
            "sqlite",
            Arc::new(SqliteLog::new(Arc::clone(&database))),
            Arc::new(SqliteState::new(database)),
            Box::new(dir),
            keyring,
        )
    }

    /// A file log beside SQLite's current state, sealing with `keyring`.
    pub(crate) fn mixed_with(keyring: Arc<engram_data::keyring::Keyring>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let database = Database::open(dir.path().join("engram.db")).unwrap();
        Self::start_with(
            "mixed",
            Arc::new(FileLog::new(dir.path())),
            Arc::new(SqliteState::new(database)),
            Box::new(dir),
            keyring,
        )
    }
}

/// An answer in a form two compositions can be compared in.
pub(crate) fn said<T: Serialize>(answer: Result<T, ReadError>) -> Value {
    match answer {
        Ok(answer) => serde_json::to_value(answer).unwrap(),
        Err(error) => json!({ "refused": error.code.to_string() }),
    }
}

/// The log as the port gives it back, opened: each record's position, the
/// format it was written in and what it holds. The bytes differ between
/// compositions, since each seals under keys of its own; the records do not.
pub(crate) fn log_of(composition: &Composition) -> Vec<(u64, u32, Value)> {
    let sealed = wait(
        composition
            .log
            .read(&tenant(), Position::from(1u64), usize::MAX / 2),
    )
    .unwrap();
    sealed
        .iter()
        .map(|record| {
            let opened = wait(record.open(&tenant(), &composition.keyring)).unwrap();
            (
                record.position().0,
                record.format(),
                serde_json::to_value(opened).unwrap(),
            )
        })
        .collect()
}
