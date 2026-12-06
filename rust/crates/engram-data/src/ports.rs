//! The three storage roles this slice uses, as ports.
//!
//! The commit coordinator owns a log port, a state port and (from the media
//! slice) a content port. Every method takes the tenant first.

use engram_contract::{OperationId, Position, Receipt, TenantId};

use crate::record::LogRecord;

/// SHA-256 over the canonical batch, as lowercase hex.
pub type Fingerprint = String;

#[derive(Debug)]
pub enum LogError {
    Io(String),
    Corrupt(String),
    Maintenance(String),
}

#[derive(Debug)]
pub enum StateError {
    Io(String),
    Corrupt(String),
}

#[derive(Debug)]
pub enum LoadError {
    Log(LogError),
    State(StateError),
    Maintenance(String),
}

/// A held writer lock. Releasing is the implementation's business; dropping
/// the guard must release it.
pub trait WriteLock: Send {}

/// The append-only log. Appending is the commit point.
pub trait LogStore: Send + Sync {
    fn head(&self, tenant: &TenantId) -> Result<Position, LogError>;
    fn append(
        &self,
        tenant: &TenantId,
        expected: Position,
        record: &LogRecord,
    ) -> Result<Position, LogError>;
    fn read(
        &self,
        tenant: &TenantId,
        from: Position,
        limit: usize,
    ) -> Result<Vec<LogRecord>, LogError>;
    fn receipt(
        &self,
        tenant: &TenantId,
        operation: &OperationId,
    ) -> Result<Option<(Fingerprint, Receipt)>, LogError>;
    fn repair_tail(&self, tenant: &TenantId) -> Result<Position, LogError>;
    /// Take the per-tenant writer lock. Held across the whole submit.
    fn write_lock(&self, tenant: &TenantId) -> Result<Box<dyn WriteLock>, LogError>;
}

/// The current-state snapshot. It is a cache of the log's fold, never the
/// authority.
pub trait StateStore: Send + Sync {
    fn load(&self, tenant: &TenantId) -> Result<Option<crate::current::CurrentState>, StateError>;
    fn save(
        &self,
        tenant: &TenantId,
        snapshot: &crate::current::CurrentState,
    ) -> Result<(), StateError>;
}
