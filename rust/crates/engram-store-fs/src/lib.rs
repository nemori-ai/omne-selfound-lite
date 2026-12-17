//! File-directory implementations of the log, state, content and key ports.
//!
//! Layout per tenant: `<root>/<tenant>/log.jsonl`, `log.lock`, `log.lease`,
//! `state.json`, `keys.jsonl`. Appends are whole lines plus one `sync_all`; the tail is
//! repaired by the lease holder. Current state lives in memory; `state.json`
//! is its checkpoint, written to a temporary file and renamed, never on the
//! commit path.
//!
//! The writer's lease is an exclusive lock on `log.lock`, held for as long
//! as the lease is, plus the epoch in `log.lease`. The lock is what keeps a
//! second process out, and the operating system drops it when its holder
//! dies; the epoch only grows, across holders and across restarts. A lease
//! another process holds cannot be taken over while that process lives,
//! whatever its expiry says: this backend serves one process.
//!
//! A record is a complete line: a trailing segment with no newline is a torn
//! append that never committed, and no read counts it. A format-1 line is the
//! record's own bytes with nothing beside them, so the line is handed to the
//! data plane to be framed; the log never looks inside a record.
//!
//! When this backend takes the log role it also keeps the texts as files a
//! person can open, under `<root>/<tenant>/files/` (see [`mirror`]). That
//! copy is folded from the records as they are appended and caught up when
//! the lease is taken. It is the one part of this crate that reads what a
//! record did; nothing is ever read back from it.
//!
//! Per tenant the log keeps a table in memory: where each line starts, which
//! position each operation id was appended at, and how many lines have been
//! checked. The table follows the file as it grows. It is a cache of the
//! file: whenever the file stops agreeing with it, it is built again from the
//! file, so a file changed behind its back costs a rescan, never a wrong
//! answer.
//!
//! Every port method runs its file work on the blocking pool.

mod content;
mod keys;
mod log;
pub mod mirror;
mod state;

use engram_contract::TenantId;
use engram_data::composition::{BackendDeclaration, Guarantee, Role};

pub use content::FileContent;
pub use keys::FileKeys;
pub use log::FileLog;
pub use mirror::{Case, Drift, Mirror, Skipped, Unplaced, folded, placement};
pub use state::FileState;

/// What this backend says about itself. It takes the log, the state, the
/// content and the keys of a deployment that lives in one directory and one
/// process.
pub const DECLARATION: BackendDeclaration = BackendDeclaration {
    kind: "file",
    roles: &[Role::Log, Role::State, Role::Content, Role::Keys],
    guarantees: &[
        Guarantee::AtomicAppend,
        Guarantee::TotalOrder,
        Guarantee::UniquePosition,
        Guarantee::EpochLease,
        Guarantee::RecordsVerbatim,
        Guarantee::AtomicApply,
        Guarantee::ConsistentView,
        Guarantee::OrderedScan,
        Guarantee::Resettable,
        Guarantee::WriteOnceByDigest,
        Guarantee::VerifiedRead,
        Guarantee::MissingAndCorruptDistinct,
        Guarantee::RangeRead,
        Guarantee::KeysMadeOnce,
        Guarantee::KeysErasedWhenDestroyed,
        Guarantee::KeysThreeStates,
        Guarantee::KeysRewrappedIfUnder,
        Guarantee::KeysOrderedScan,
    ],
    capabilities: &[],
    // The state is a table in this process's memory, and the lease is a
    // lock a second process cannot take over.
    shared_across_processes: false,
    conformance: &[Role::Log, Role::State, Role::Content, Role::Keys],
    purges: &[Role::State, Role::Content],
    baseline: false,
};

/// Run file work on the blocking pool. `lost` names the failure of a task
/// that was cancelled or panicked, in the port's own error type.
async fn off_thread<T, E>(
    lost: fn(String) -> E,
    work: impl FnOnce() -> Result<T, E> + Send + 'static,
) -> Result<T, E>
where
    T: Send + 'static,
    E: Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or_else(|error| Err(lost(format!("the storage task did not finish: {error}"))))
}

/// A tenant id as a directory name, or why it cannot be one.
fn tenant_dir_name(tenant: &TenantId) -> Result<String, String> {
    let name = tenant.to_string();
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!("tenant id `{name}` is not a safe directory name"));
    }
    Ok(name)
}
