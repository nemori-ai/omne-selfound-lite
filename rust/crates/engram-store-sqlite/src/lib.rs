//! SQLite implementations of the log, state and key ports.
//!
//! One database file holds the logs, the writer leases, the current states
//! and the wrapped keys of every tenant. SQLite is compiled into the program, so every
//! build runs the same version.
//!
//! What the ports promise is kept by transactions:
//!
//! - An append is one write transaction that checks the lease, checks the
//!   head, and inserts the records. A lease that is not the tenant's, or a
//!   head that moved, ends the transaction with nothing written.
//! - An apply is one write transaction: the keys and the watermark change
//!   together.
//! - A view is a read transaction on a connection of its own. It reads the
//!   database as it was when the view was opened, whatever is committed
//!   after, and it holds no writer up.
//! - Making keys is one write transaction; destroying one is a write
//!   transaction and then a checkpoint (see [`keys`]).
//!
//! The database runs in write-ahead mode with `synchronous=FULL`: a commit
//! that returned is on disk. Every connection runs with `secure_delete`, so
//! content a write replaces or removes is zeroed in its page. Write-ahead mode needs every process on the
//! same host, so this backend serves several processes on one host and no
//! more. Every write goes through one connection per process; a second
//! process waits for the write lock up to [`BUSY_WAIT`].
//!
//! Every port method runs its database work on the blocking pool.

use std::path::{Path as FsPath, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use engram_contract::{Digest, OperationId, Position, TenantId};
use engram_data::composition::{BackendDeclaration, Guarantee, Role};
use engram_data::ports::{
    AcquireError, Applied, Baseline, BaselineInfo, Direction, KeyRange, Lease, LogError, LogStore,
    StateError, StateStore, StateView, Write,
};
use engram_data::seal::SealedRecord;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

mod keys;

pub use keys::SqliteKeys;

/// What this backend says about itself. It takes the log, the state and the
/// keys, and several processes on one host may share its file.
pub const DECLARATION: BackendDeclaration = BackendDeclaration {
    kind: "sqlite",
    roles: &[Role::Log, Role::State, Role::Keys],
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
        Guarantee::KeysMadeOnce,
        Guarantee::KeysErasedWhenDestroyed,
        Guarantee::KeysThreeStates,
        Guarantee::KeysRewrappedIfUnder,
        Guarantee::KeysOrderedScan,
    ],
    capabilities: &[],
    shared_across_processes: true,
    conformance: &[Role::Log, Role::State, Role::Keys],
    purges: &[Role::State],
    baseline: true,
};

/// How long a statement waits for another process's write lock.
pub const BUSY_WAIT: Duration = Duration::from_secs(5);

/// The layout this program reads and writes, kept in the database's
/// `user_version`. A database with another number was written by another
/// program and is not touched, except one of [`EARLIER_LAYOUTS`].
const LAYOUT: i64 = 3;

/// The layouts before this one: 1 is the tables less `keys`; 2 is the
/// tables less the maintenance mark, the backup hold and the baseline.
/// Opening one adds what is missing and moves the number on; no row is
/// touched.
const EARLIER_LAYOUTS: [i64; 2] = [1, 2];

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS log(
    tenant TEXT NOT NULL,
    position INTEGER NOT NULL,
    format INTEGER NOT NULL,
    operation TEXT,
    bytes BLOB NOT NULL,
    checksum TEXT NOT NULL,
    PRIMARY KEY(tenant, position)
) WITHOUT ROWID;
CREATE UNIQUE INDEX IF NOT EXISTS log_operation
    ON log(tenant, operation) WHERE operation IS NOT NULL;
CREATE TABLE IF NOT EXISTS lease(
    tenant TEXT PRIMARY KEY,
    epoch INTEGER NOT NULL,
    holder TEXT NOT NULL,
    expires_ms INTEGER NOT NULL,
    released INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS state(
    tenant TEXT NOT NULL,
    key BLOB NOT NULL,
    value BLOB NOT NULL,
    PRIMARY KEY(tenant, key)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS watermark(
    tenant TEXT PRIMARY KEY,
    position INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS keys(
    tenant TEXT NOT NULL,
    subject TEXT NOT NULL,
    wrapped BLOB,
    under TEXT,
    destroyed INTEGER,
    PRIMARY KEY(tenant, subject)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS maintenance(
    tenant TEXT PRIMARY KEY,
    reason TEXT NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS backup_hold(
    tenant TEXT PRIMARY KEY,
    holder TEXT NOT NULL,
    expires_ms INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS baseline(
    tenant TEXT PRIMARY KEY,
    id TEXT NOT NULL,
    through INTEGER NOT NULL,
    digest TEXT NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS baseline_record(
    tenant TEXT NOT NULL,
    position INTEGER NOT NULL,
    format INTEGER NOT NULL,
    operation TEXT,
    bytes BLOB NOT NULL,
    checksum TEXT NOT NULL,
    PRIMARY KEY(tenant, position)
) WITHOUT ROWID;
";

/// Why a database could not be opened.
#[derive(Debug)]
pub enum OpenError {
    Io(String),
    /// The file holds a layout this program does not know.
    Layout {
        found: i64,
    },
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(detail) => write!(f, "the database cannot be opened: {detail}"),
            Self::Layout { found } => write!(
                f,
                "the database has layout {found}; this program reads and writes layout {LAYOUT}"
            ),
        }
    }
}

/// One open database file: a connection for writes, and connections for
/// reads that are opened as they are needed and kept for the next read.
#[derive(Debug)]
pub struct Database {
    path: PathBuf,
    writer: Mutex<Connection>,
    readers: Mutex<Vec<Connection>>,
}

/// Run database work on the blocking pool. `lost` names the failure of a
/// task that was cancelled or panicked, in the port's own error type.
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

fn connect(path: &FsPath) -> rusqlite::Result<Connection> {
    let connection = Connection::open(path)?;
    connection.busy_timeout(BUSY_WAIT)?;
    connection.pragma_update(None, "journal_mode", "WAL")?;
    connection.pragma_update(None, "synchronous", "FULL")?;
    // Where a plain sync does not reach the platter, ask for the one that
    // does. A no-op elsewhere.
    connection.pragma_update(None, "fullfsync", "ON")?;
    // What a write replaces or removes is zeroed in its page, so a destroyed
    // key's bytes do not stay behind in free space.
    connection.pragma_update(None, "secure_delete", "ON")?;
    Ok(connection)
}

/// A position as SQLite stores it. Positions count records, so one past the
/// signed range does not occur; it is refused rather than wrapped.
fn stored(position: u64) -> rusqlite::Result<i64> {
    i64::try_from(position).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, i64::MAX))
}

fn position_from(stored: i64) -> rusqlite::Result<u64> {
    u64::try_from(stored).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, stored))
}

fn millis_since_epoch(time: SystemTime) -> i64 {
    let since = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
}

fn time_from_millis(millis: i64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(u64::try_from(millis).unwrap_or(0))
}

impl Database {
    /// Open the database at `path`, creating the file and its tables when
    /// they are not there.
    pub fn open(path: impl Into<PathBuf>) -> Result<Arc<Self>, OpenError> {
        let path = path.into();
        let io = |error: &dyn std::fmt::Display| OpenError::Io(error.to_string());
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|error| io(&error))?;
        }
        let writer = connect(&path).map_err(|error| io(&error))?;
        let found: i64 = writer
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(|error| io(&error))?;
        let tables: i64 = writer
            .query_row("SELECT count(*) FROM sqlite_schema", [], |row| row.get(0))
            .map_err(|error| io(&error))?;
        let fresh = found == 0 && tables == 0;
        if found != LAYOUT && !EARLIER_LAYOUTS.contains(&found) && !fresh {
            return Err(OpenError::Layout { found });
        }
        // A database of this layout is opened without a write, so a
        // command that only reads changes no file.
        if found != LAYOUT {
            writer
                .execute_batch(&format!(
                    "BEGIN IMMEDIATE; {SCHEMA} PRAGMA user_version = {LAYOUT}; COMMIT;"
                ))
                .map_err(|error| io(&error))?;
        }
        Ok(Arc::new(Self {
            path,
            writer: Mutex::new(writer),
            readers: Mutex::new(Vec::new()),
        }))
    }

    /// The version of the SQLite library compiled in.
    pub fn sqlite_version() -> &'static str {
        rusqlite::version()
    }

    fn writer(&self) -> MutexGuard<'_, Connection> {
        // A transaction a panic left open was rolled back when its guard
        // dropped, so the connection is usable.
        self.writer.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A connection for reading: one kept from an earlier read, or a new one.
    fn reader(self: &Arc<Self>) -> rusqlite::Result<Reader> {
        let kept = self
            .readers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop();
        let connection = match kept {
            Some(connection) => connection,
            None => connect(&self.path)?,
        };
        Ok(Reader {
            database: Arc::clone(self),
            connection: Some(connection),
            in_transaction: false,
        })
    }
}

/// A read connection on loan. It goes back to the database when dropped,
/// with the read transaction it had, if any, ended.
struct Reader {
    database: Arc<Database>,
    connection: Option<Connection>,
    in_transaction: bool,
}

impl Reader {
    fn connection(&self) -> &Connection {
        self.connection
            .as_ref()
            .expect("the connection is there until the reader drops")
    }

    /// Begin a read transaction and pin what it sees: in write-ahead mode a
    /// transaction sees the database as of its first read, so the first
    /// read is made here.
    fn pin(&mut self, tenant: &str) -> rusqlite::Result<u64> {
        self.connection().execute_batch("BEGIN")?;
        self.in_transaction = true;
        watermark_of(self.connection(), tenant)
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        let Some(connection) = self.connection.take() else {
            return;
        };
        if self.in_transaction && connection.execute_batch("ROLLBACK").is_err() {
            // A connection that cannot end its transaction is not kept.
            return;
        }
        self.database
            .readers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(connection);
    }
}

fn watermark_of(connection: &Connection, tenant: &str) -> rusqlite::Result<u64> {
    let stored: Option<i64> = connection
        .query_row(
            "SELECT position FROM watermark WHERE tenant = ?1",
            [tenant],
            |row| row.get(0),
        )
        .optional()?;
    stored.map_or(Ok(0), position_from)
}

// --- the log ------------------------------------------------------------------

/// The log role on a [`Database`].
#[derive(Clone, Debug)]
pub struct SqliteLog {
    database: Arc<Database>,
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "the signature `map_err` calls with an owned error"
)]
fn log_io(error: rusqlite::Error) -> LogError {
    LogError::Io(error.to_string())
}

/// The tenant's lease row.
struct LeaseRow {
    epoch: i64,
    holder: String,
    expires_ms: i64,
    released: bool,
}

impl LeaseRow {
    fn read(connection: &Connection, tenant: &str) -> rusqlite::Result<Option<Self>> {
        connection
            .query_row(
                "SELECT epoch, holder, expires_ms, released FROM lease WHERE tenant = ?1",
                [tenant],
                |row| {
                    Ok(Self {
                        epoch: row.get(0)?,
                        holder: row.get(1)?,
                        expires_ms: row.get(2)?,
                        released: row.get(3)?,
                    })
                },
            )
            .optional()
    }

    /// Whether `lease` is the grant this row stands for, still held.
    fn stands_for(&self, lease: &Lease) -> bool {
        !self.released
            && self.holder == lease.holder()
            && u64::try_from(self.epoch).is_ok_and(|epoch| epoch == lease.epoch())
    }
}

/// Whether `lease` is the grant the tenant stands under.
fn stands(connection: &Connection, tenant: &str, lease: &Lease) -> rusqlite::Result<bool> {
    Ok(LeaseRow::read(connection, tenant)?.is_some_and(|row| row.stands_for(lease)))
}

/// Whether a lease row is held or was given up.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Standing {
    Held,
    Released,
}

fn write_lease(
    connection: &Connection,
    tenant: &str,
    lease: &Lease,
    standing: Standing,
) -> rusqlite::Result<()> {
    connection.execute(
        "INSERT INTO lease(tenant, epoch, holder, expires_ms, released)
         VALUES(?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(tenant) DO UPDATE SET
            epoch = excluded.epoch, holder = excluded.holder,
            expires_ms = excluded.expires_ms, released = excluded.released",
        params![
            tenant,
            stored(lease.epoch())?,
            lease.holder(),
            millis_since_epoch(lease.expires()),
            standing == Standing::Released
        ],
    )?;
    Ok(())
}

fn head_of(connection: &Connection, tenant: &str) -> rusqlite::Result<u64> {
    let head: i64 = connection.query_row(
        "SELECT max(
            COALESCE((SELECT max(position) FROM log WHERE tenant = ?1), 0),
            COALESCE((SELECT through FROM baseline WHERE tenant = ?1), 0)
         )",
        [tenant],
        |row| row.get(0),
    )?;
    position_from(head)
}

/// The baseline the log holds now, its name and reach, and the checksum
/// over its records.
fn baseline_of(connection: &Connection, tenant: &str) -> rusqlite::Result<Option<BaselineInfo>> {
    let row: Option<(String, i64, String)> = connection
        .query_row(
            "SELECT id, through, digest FROM baseline WHERE tenant = ?1",
            [tenant],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((id, through, digest)) = row else {
        return Ok(None);
    };
    let through = position_from(through)?;
    let digest = Digest::try_from(digest).map_err(|_| {
        rusqlite::Error::FromSqlConversionFailure(
            2,
            rusqlite::types::Type::Text,
            "a stored baseline digest is not one".into(),
        )
    })?;
    Ok(Some(BaselineInfo {
        id,
        through: Position::from(through),
        digest,
    }))
}

impl SqliteLog {
    pub fn new(database: Arc<Database>) -> Self {
        Self { database }
    }

    /// Run one read on a read connection.
    async fn read_with<T: Send + 'static>(
        &self,
        tenant: &TenantId,
        work: impl FnOnce(&Connection, &str) -> rusqlite::Result<T> + Send + 'static,
    ) -> Result<T, LogError> {
        let database = Arc::clone(&self.database);
        let tenant = tenant.to_string();
        off_thread(LogError::Io, move || {
            let reader = database.reader().map_err(log_io)?;
            work(reader.connection(), &tenant).map_err(log_io)
        })
        .await
    }

    /// Run one write transaction on the write connection. `work` answers
    /// `Ok(Ok(..))` to commit and `Ok(Err(..))` to end the transaction with
    /// nothing written and that refusal.
    async fn write_with<T: Send + 'static, E: Send + 'static>(
        &self,
        tenant: &TenantId,
        failed: fn(LogError) -> E,
        work: impl FnOnce(&Connection, &str) -> rusqlite::Result<Result<T, E>> + Send + 'static,
    ) -> Result<T, E> {
        let database = Arc::clone(&self.database);
        let tenant = tenant.to_string();
        let done = tokio::task::spawn_blocking(move || {
            let mut writer = database.writer();
            // Immediate: the write lock is taken at once, so what the
            // transaction reads cannot change under it.
            let transaction = writer.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let outcome = work(&transaction, &tenant)?;
            if outcome.is_ok() {
                transaction.commit()?;
            }
            Ok::<_, rusqlite::Error>(outcome)
        })
        .await;
        match done {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(error)) => Err(failed(log_io(error))),
            Err(error) => Err(failed(LogError::Io(format!(
                "the storage task did not finish: {error}"
            )))),
        }
    }
}

fn restored(row: &rusqlite::Row<'_>) -> rusqlite::Result<SealedRecord> {
    let corrupt = |column: usize, what: &str| {
        rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Text,
            format!("a stored {what} is not one").into(),
        )
    };
    let format: u32 = row.get(0)?;
    let position = position_from(row.get(1)?)?;
    let operation: Option<String> = row.get(2)?;
    let operation = operation
        .map(|operation| OperationId::try_from(operation).map_err(|_| corrupt(2, "operation id")))
        .transpose()?;
    let checksum: String = row.get(4)?;
    Ok(SealedRecord::restore(
        format,
        Position::from(position),
        operation,
        row.get(3)?,
        Digest::try_from(checksum).map_err(|_| corrupt(4, "checksum"))?,
    ))
}

#[async_trait]
impl LogStore for SqliteLog {
    async fn head(&self, tenant: &TenantId) -> Result<Position, LogError> {
        self.read_with(tenant, head_of).await.map(Position::from)
    }

    async fn acquire(
        &self,
        tenant: &TenantId,
        holder: &str,
        ttl: Duration,
    ) -> Result<Lease, AcquireError> {
        let holder = holder.to_owned();
        self.write_with(tenant, AcquireError::Log, move |connection, tenant| {
            let now = SystemTime::now();
            let current = LeaseRow::read(connection, tenant)?;
            let mut epoch = 0;
            if let Some(row) = &current {
                epoch = position_from(row.epoch)?;
                let expires = time_from_millis(row.expires_ms);
                if !row.released && expires > now {
                    // Unexpired: the holder's own lease as it is, a refusal
                    // to anyone else.
                    return Ok(if row.holder == holder {
                        Ok(Lease::granted(&holder, epoch, expires))
                    } else {
                        Err(AcquireError::Held { expires })
                    });
                }
            }
            // The expiry is kept to the millisecond the row can hold, so
            // the lease handed out is the lease read back.
            let expires = time_from_millis(millis_since_epoch(now + ttl));
            let lease = Lease::granted(&holder, epoch + 1, expires);
            write_lease(connection, tenant, &lease, Standing::Held)?;
            Ok(Ok(lease))
        })
        .await
    }

    async fn renew(
        &self,
        tenant: &TenantId,
        lease: &Lease,
        ttl: Duration,
    ) -> Result<Lease, LogError> {
        let lease = lease.clone();
        self.write_with(tenant, std::convert::identity, move |connection, tenant| {
            if !stands(connection, tenant, &lease)? {
                return Ok(Err(LogError::NotWriter));
            }
            let expires = time_from_millis(millis_since_epoch(SystemTime::now() + ttl));
            let renewed = Lease::granted(lease.holder(), lease.epoch(), expires);
            write_lease(connection, tenant, &renewed, Standing::Held)?;
            Ok(Ok(renewed))
        })
        .await
    }

    async fn release(&self, tenant: &TenantId, lease: &Lease) -> Result<(), LogError> {
        let lease = lease.clone();
        self.write_with(tenant, std::convert::identity, move |connection, tenant| {
            Ok(match LeaseRow::read(connection, tenant)? {
                // Nobody holds a lease: nothing to release.
                None => Ok(()),
                Some(row) if row.released => Ok(()),
                Some(row) if row.stands_for(&lease) => {
                    write_lease(connection, tenant, &lease, Standing::Released)?;
                    Ok(())
                }
                Some(_) => Err(LogError::NotWriter),
            })
        })
        .await
    }

    async fn append(
        &self,
        tenant: &TenantId,
        lease: &Lease,
        expected: Position,
        records: &[SealedRecord],
    ) -> Result<Position, LogError> {
        let lease = lease.clone();
        let records = records.to_vec();
        self.write_with(tenant, std::convert::identity, move |connection, tenant| {
            // The lease is checked inside the transaction that lands the
            // records: a writer that was taken over lands nothing.
            if !stands(connection, tenant, &lease)? {
                return Ok(Err(LogError::NotWriter));
            }
            let head = head_of(connection, tenant)?;
            if head != expected.0 {
                return Ok(Err(LogError::Corrupt(format!(
                    "expected head {}, found {head}",
                    expected.0
                ))));
            }
            let mut insert = connection.prepare_cached(
                "INSERT INTO log(tenant, position, format, operation, bytes, checksum)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            for (record, position) in records.iter().zip(head + 1..) {
                if record.position().0 != position {
                    return Ok(Err(LogError::Corrupt(format!(
                        "record position {} does not follow head {head}",
                        record.position().0
                    ))));
                }
                insert.execute(params![
                    tenant,
                    stored(position)?,
                    record.format(),
                    record.operation().map(|operation| operation.to_string()),
                    record.bytes(),
                    record.checksum().to_string(),
                ])?;
            }
            let landed = u64::try_from(records.len()).unwrap_or(u64::MAX);
            Ok(Ok(Position::from(head + landed)))
        })
        .await
    }

    async fn read(
        &self,
        tenant: &TenantId,
        from: Position,
        limit: usize,
    ) -> Result<Vec<SealedRecord>, LogError> {
        self.read_with(tenant, move |connection, tenant| {
            let limit = i64::try_from(limit).unwrap_or(i64::MAX);
            let mut select_tail = connection.prepare_cached(
                "SELECT format, position, operation, bytes, checksum FROM log
                 WHERE tenant = ?1 AND position >= ?2 ORDER BY position LIMIT ?3",
            )?;
            let Some(baseline) = baseline_of(connection, tenant)? else {
                return select_tail
                    .query_map(params![tenant, stored(from.0)?, limit], restored)?
                    .collect();
            };
            let mut select_base = connection.prepare_cached(
                "SELECT format, position, operation, bytes, checksum FROM baseline_record
                 WHERE tenant = ?1 AND position >= ?2 ORDER BY position LIMIT ?3",
            )?;
            let mut read: Vec<SealedRecord> = select_base
                .query_map(params![tenant, stored(from.0)?, limit], restored)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if i64::try_from(read.len()).unwrap_or(i64::MAX) < limit {
                let after = from.0.max(baseline.through.0 + 1);
                let remaining = limit - i64::try_from(read.len()).unwrap_or(0);
                read.extend(
                    select_tail
                        .query_map(params![tenant, stored(after)?, remaining], restored)?
                        .collect::<rusqlite::Result<Vec<_>>>()?,
                );
            }
            Ok(read)
        })
        .await
    }

    async fn position_of(
        &self,
        tenant: &TenantId,
        operation: &OperationId,
    ) -> Result<Option<Position>, LogError> {
        let operation = operation.to_string();
        self.read_with(tenant, move |connection, tenant| {
            let position: Option<i64> = connection
                .query_row(
                    "SELECT position FROM log WHERE tenant = ?1 AND operation = ?2
                     UNION ALL
                     SELECT position FROM baseline_record WHERE tenant = ?1 AND operation = ?2
                     LIMIT 1",
                    params![tenant, operation],
                    |row| row.get(0),
                )
                .optional()?;
            position
                .map(|position| position_from(position).map(Position::from))
                .transpose()
        })
        .await
    }

    async fn maintenance(&self, tenant: &TenantId) -> Result<Option<String>, LogError> {
        self.read_with(tenant, |connection, tenant| {
            connection
                .query_row(
                    "SELECT reason FROM maintenance WHERE tenant = ?1",
                    [tenant],
                    |row| row.get(0),
                )
                .optional()
        })
        .await
    }

    async fn mark_maintenance(&self, tenant: &TenantId, reason: &str) -> Result<(), LogError> {
        let reason = reason.to_owned();
        self.write_with(tenant, std::convert::identity, move |connection, tenant| {
            connection.execute(
                "INSERT INTO maintenance(tenant, reason) VALUES(?1, ?2)
                 ON CONFLICT(tenant) DO UPDATE SET reason = excluded.reason",
                params![tenant, reason],
            )?;
            Ok(Ok(()))
        })
        .await
    }

    async fn clear_maintenance(&self, tenant: &TenantId) -> Result<(), LogError> {
        self.write_with(tenant, std::convert::identity, |connection, tenant| {
            connection.execute("DELETE FROM maintenance WHERE tenant = ?1", [tenant])?;
            Ok(Ok(()))
        })
        .await
    }

    async fn hold_backup(
        &self,
        tenant: &TenantId,
        holder: &str,
        ttl: Duration,
    ) -> Result<(), LogError> {
        let holder = holder.to_owned();
        let expires_ms = millis_since_epoch(SystemTime::now() + ttl);
        self.write_with(tenant, std::convert::identity, move |connection, tenant| {
            connection.execute(
                "INSERT INTO backup_hold(tenant, holder, expires_ms) VALUES(?1, ?2, ?3)
                 ON CONFLICT(tenant) DO UPDATE SET
                    holder = excluded.holder, expires_ms = excluded.expires_ms",
                params![tenant, holder, expires_ms],
            )?;
            Ok(Ok(()))
        })
        .await
    }

    async fn release_backup(&self, tenant: &TenantId, holder: &str) -> Result<(), LogError> {
        let holder = holder.to_owned();
        self.write_with(tenant, std::convert::identity, move |connection, tenant| {
            connection.execute(
                "DELETE FROM backup_hold WHERE tenant = ?1 AND holder = ?2",
                params![tenant, holder],
            )?;
            Ok(Ok(()))
        })
        .await
    }

    async fn backup_held(&self, tenant: &TenantId) -> Result<bool, LogError> {
        self.read_with(tenant, |connection, tenant| {
            let expires: Option<i64> = connection
                .query_row(
                    "SELECT expires_ms FROM backup_hold WHERE tenant = ?1",
                    [tenant],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(expires.is_some_and(|expires| expires > millis_since_epoch(SystemTime::now())))
        })
        .await
    }

    async fn install_baseline(
        &self,
        tenant: &TenantId,
        baseline: &Baseline,
    ) -> Result<(), LogError> {
        let baseline = baseline.clone();
        self.write_with(tenant, std::convert::identity, move |connection, tenant| {
            if baseline
                .records
                .windows(2)
                .any(|pair| pair[0].position().0 >= pair[1].position().0)
            {
                return Ok(Err(LogError::Corrupt(
                    "the baseline's records are not in ascending position order".to_owned(),
                )));
            }
            if baseline
                .records
                .iter()
                .any(|record| record.position().0 > baseline.through.0)
            {
                return Ok(Err(LogError::Corrupt(
                    "a baseline record stands past the baseline's reach".to_owned(),
                )));
            }
            let head = head_of(connection, tenant)?;
            // A baseline may carry the record after the head, which becomes
            // the head with it. An empty log takes one of any reach: a
            // restore puts a log back from its baseline.
            let carries_next = baseline.through.0 == head + 1
                && baseline
                    .records
                    .last()
                    .is_some_and(|record| record.position().0 == head + 1);
            if baseline.through.0 > head && !carries_next && head > 0 {
                return Ok(Err(LogError::Corrupt(format!(
                    "the baseline reaches {} past the head {head}",
                    baseline.through.0
                ))));
            }
            connection.execute("DELETE FROM baseline_record WHERE tenant = ?1", [tenant])?;
            connection.execute("DELETE FROM baseline WHERE tenant = ?1", [tenant])?;
            connection.execute(
                "INSERT INTO baseline(tenant, id, through, digest) VALUES(?1, ?2, ?3, ?4)",
                params![
                    tenant,
                    baseline.id,
                    stored(baseline.through.0)?,
                    baseline.digest.to_string()
                ],
            )?;
            let mut insert = connection.prepare_cached(
                "INSERT INTO baseline_record(tenant, position, format, operation, bytes, checksum)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            for record in &baseline.records {
                insert.execute(params![
                    tenant,
                    stored(record.position().0)?,
                    record.format(),
                    record.operation().map(|operation| operation.to_string()),
                    record.bytes(),
                    record.checksum().to_string(),
                ])?;
            }
            Ok(Ok(()))
        })
        .await
    }

    async fn baseline(&self, tenant: &TenantId) -> Result<Option<BaselineInfo>, LogError> {
        self.read_with(tenant, baseline_of).await
    }

    async fn baseline_records(
        &self,
        tenant: &TenantId,
        id: &str,
    ) -> Result<Option<Vec<SealedRecord>>, LogError> {
        let id = id.to_owned();
        self.read_with(tenant, move |connection, tenant| {
            let stored_id: Option<String> = connection
                .query_row(
                    "SELECT id FROM baseline WHERE tenant = ?1",
                    [tenant],
                    |row| row.get(0),
                )
                .optional()?;
            if stored_id.as_deref() != Some(id.as_str()) {
                return Ok(None);
            }
            let mut select = connection.prepare_cached(
                "SELECT format, position, operation, bytes, checksum FROM baseline_record
                 WHERE tenant = ?1 ORDER BY position",
            )?;
            let records: Vec<SealedRecord> = select
                .query_map([tenant], restored)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(Some(records))
        })
        .await
    }

    async fn delete_prefix(&self, tenant: &TenantId, through: Position) -> Result<(), LogError> {
        self.write_with(tenant, std::convert::identity, move |connection, tenant| {
            let Some(baseline) = baseline_of(connection, tenant)? else {
                return Ok(Err(LogError::Corrupt(
                    "no baseline reaches there, so nothing is deleted".to_owned(),
                )));
            };
            if through.0 > baseline.through.0 {
                return Ok(Err(LogError::Corrupt(format!(
                    "the baseline reaches {} and not {through}",
                    baseline.through.0
                ))));
            }
            connection.execute(
                "DELETE FROM log WHERE tenant = ?1 AND position <= ?2",
                params![tenant, stored(through.0)?],
            )?;
            Ok(Ok(()))
        })
        .await
    }
}

// --- current state ------------------------------------------------------------

/// The current-state role on a [`Database`].
#[derive(Clone, Debug)]
pub struct SqliteState {
    database: Arc<Database>,
    /// Whether a delete committed while the write-ahead log was not yet
    /// folded into the database file: the next apply or settle tries again.
    checkpoint_pending: Arc<AtomicBool>,
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "the signature `map_err` calls with an owned error"
)]
fn state_io(error: rusqlite::Error) -> StateError {
    StateError::Io(error.to_string())
}

impl SqliteState {
    /// Write the write-ahead log into the database and empty it. The first
    /// column says a checkpoint was blocked: with TRUNCATE that is a reader
    /// holding the log, and it is reported rather than left behind.
    async fn checkpoint(&self) -> Result<(), StateError> {
        let database = Arc::clone(&self.database);
        off_thread(StateError::Io, move || {
            let writer = database.writer();
            let busy: i64 = writer
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
                .map_err(state_io)?;
            if busy != 0 {
                return Err(StateError::Io(
                    "the write-ahead log was not emptied: a reader holds it".to_owned(),
                ));
            }
            Ok(())
        })
        .await
    }

    pub fn new(database: Arc<Database>) -> Self {
        Self {
            database,
            checkpoint_pending: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Run one write transaction on the write connection, as
    /// [`SqliteLog::write_with`] does.
    async fn write_with<T: Send + 'static>(
        &self,
        tenant: &TenantId,
        work: impl FnOnce(&Connection, &str) -> rusqlite::Result<Result<T, StateError>> + Send + 'static,
    ) -> Result<T, StateError> {
        let database = Arc::clone(&self.database);
        let tenant = tenant.to_string();
        off_thread(StateError::Io, move || {
            let mut writer = database.writer();
            let transaction = writer
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(state_io)?;
            let outcome = work(&transaction, &tenant).map_err(state_io)?;
            if outcome.is_ok() {
                transaction.commit().map_err(state_io)?;
            }
            outcome
        })
        .await
    }
}

/// One tenant's state inside a read transaction: the database as it was
/// when the view was opened.
struct SqliteView {
    tenant: String,
    watermark: u64,
    reader: Arc<Mutex<Reader>>,
}

impl SqliteView {
    async fn read_with<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Connection, &str) -> rusqlite::Result<T> + Send + 'static,
    ) -> Result<T, StateError> {
        let reader = Arc::clone(&self.reader);
        let tenant = self.tenant.clone();
        off_thread(StateError::Io, move || {
            let reader = reader.lock().unwrap_or_else(PoisonError::into_inner);
            work(reader.connection(), &tenant).map_err(state_io)
        })
        .await
    }
}

#[async_trait]
impl StateView for SqliteView {
    fn watermark(&self) -> Position {
        Position::from(self.watermark)
    }

    async fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StateError> {
        let key = key.to_vec();
        self.read_with(move |connection, tenant| {
            connection
                .prepare_cached("SELECT value FROM state WHERE tenant = ?1 AND key = ?2")?
                .query_row(params![tenant, key], |row| row.get(0))
                .optional()
        })
        .await
    }

    async fn scan(
        &self,
        range: &KeyRange,
        direction: Direction,
        limit: usize,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, StateError> {
        if range.start >= range.end {
            return Ok(Vec::new());
        }
        let range = range.clone();
        self.read_with(move |connection, tenant| {
            // BLOBs compare byte by byte, a shorter one first when it is a
            // prefix: the order the port asks for.
            let mut select = connection.prepare_cached(match direction {
                Direction::Ascending => {
                    "SELECT key, value FROM state
                     WHERE tenant = ?1 AND key >= ?2 AND key < ?3 ORDER BY key ASC LIMIT ?4"
                }
                Direction::Descending => {
                    "SELECT key, value FROM state
                     WHERE tenant = ?1 AND key >= ?2 AND key < ?3 ORDER BY key DESC LIMIT ?4"
                }
            })?;
            let limit = i64::try_from(limit).unwrap_or(i64::MAX);
            select
                .query_map(params![tenant, range.start, range.end, limit], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?
                .collect()
        })
        .await
    }
}

#[async_trait]
impl StateStore for SqliteState {
    async fn view(&self, tenant: &TenantId) -> Result<Box<dyn StateView>, StateError> {
        let database = Arc::clone(&self.database);
        let tenant = tenant.to_string();
        off_thread(StateError::Io, move || {
            let mut reader = database.reader().map_err(state_io)?;
            let watermark = reader.pin(&tenant).map_err(state_io)?;
            let view: Box<dyn StateView> = Box::new(SqliteView {
                tenant,
                watermark,
                reader: Arc::new(Mutex::new(reader)),
            });
            Ok(view)
        })
        .await
    }

    async fn apply(
        &self,
        tenant: &TenantId,
        from: Position,
        through: Position,
        writes: &[Write],
    ) -> Result<Applied, StateError> {
        let sweeping = writes.iter().any(|write| matches!(write, Write::Delete(_)))
            || self.checkpoint_pending.load(Ordering::SeqCst);
        let writes = writes.to_vec();
        let applied = self
            .write_with(tenant, move |connection, tenant| {
                let watermark = watermark_of(connection, tenant)?;
                if through.0 <= watermark {
                    return Ok(Ok(Applied::Before));
                }
                if from.0 > watermark + 1 {
                    return Ok(Err(StateError::Gap {
                        watermark: Position::from(watermark),
                    }));
                }
                if from.0 <= watermark {
                    return Ok(Err(StateError::Straddles {
                        watermark: Position::from(watermark),
                    }));
                }
                let mut put = connection.prepare_cached(
                    "INSERT INTO state(tenant, key, value) VALUES(?1, ?2, ?3)
                 ON CONFLICT(tenant, key) DO UPDATE SET value = excluded.value",
                )?;
                let mut delete = connection
                    .prepare_cached("DELETE FROM state WHERE tenant = ?1 AND key = ?2")?;
                for write in &writes {
                    match write {
                        Write::Put(key, value) => put.execute(params![tenant, key, value])?,
                        Write::Delete(key) => delete.execute(params![tenant, key])?,
                    };
                }
                connection.execute(
                    "INSERT INTO watermark(tenant, position) VALUES(?1, ?2)
                 ON CONFLICT(tenant) DO UPDATE SET position = excluded.position",
                    params![tenant, stored(through.0)?],
                )?;
                Ok(Ok(Applied::Now))
            })
            .await?;
        // A delete zeroes what it frees in its page, but the page images
        // before it are still in the write-ahead log. Checkpointing with
        // TRUNCATE writes the pages out and empties the log, so no copy of
        // the database keeps what was deleted. A reader holding the log
        // makes this fail by name rather than pretend: the state stays
        // where it was and the next apply tries again.
        if sweeping {
            self.checkpoint_pending.store(true, Ordering::SeqCst);
            self.checkpoint().await?;
            self.checkpoint_pending.store(false, Ordering::SeqCst);
        }
        Ok(applied)
    }

    async fn reset(&self, tenant: &TenantId) -> Result<(), StateError> {
        self.write_with(tenant, |connection, tenant| {
            connection.execute("DELETE FROM state WHERE tenant = ?1", [tenant])?;
            connection.execute("DELETE FROM watermark WHERE tenant = ?1", [tenant])?;
            Ok(Ok(()))
        })
        .await
    }

    async fn settle(&self, _tenant: &TenantId) -> Result<(), StateError> {
        // Every apply is a committed transaction with synchronous FULL: the
        // database already holds what the state holds. A delete whose
        // checkpoint a reader held up is tried again here.
        if self.checkpoint_pending.load(Ordering::SeqCst) {
            self.checkpoint().await?;
            self.checkpoint_pending.store(false, Ordering::SeqCst);
        }
        Ok(())
    }
}
