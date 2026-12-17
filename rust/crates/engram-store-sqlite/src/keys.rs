//! The key role on a [`Database`]: the `keys` table.
//!
//! A row is a live key (its wrapped bytes and the master key that wrapped
//! them) or a destroyed key's mark (the position of the erasure). Making a
//! group of keys is one write transaction. Destroying one sets the row to
//! the mark in a transaction and then checkpoints the write-ahead log: the
//! connection runs with `secure_delete`, so the old bytes are zeroed in the
//! page that the checkpoint writes over the database file, and the
//! truncated log keeps no frame of them.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use engram_contract::{Position, TenantId};
use engram_data::ports::{
    KeyError, KeyState, KeyStore, KeySubject, MasterKeyId, Rewrapped, WrappedKey,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::{Database, off_thread, position_from, stored};

/// How many times a checkpoint that readers held up is tried again, and how
/// long apart.
const CHECKPOINT_TRIES: u32 = 100;
const CHECKPOINT_PAUSE: Duration = Duration::from_millis(50);

/// The key role on a [`Database`].
#[derive(Clone, Debug)]
pub struct SqliteKeys {
    database: Arc<Database>,
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "the signature `map_err` calls with an owned error"
)]
fn key_io(error: rusqlite::Error) -> KeyError {
    KeyError::Io(error.to_string())
}

/// What one row holds.
fn state_of(
    wrapped: Option<Vec<u8>>,
    under: Option<String>,
    destroyed: Option<i64>,
) -> Result<KeyState, KeyError> {
    match (wrapped, under, destroyed) {
        (None, under, Some(at)) => Ok(KeyState::Destroyed {
            at: Position::from(position_from(at).map_err(key_io)?),
            under: under
                .map(|name| {
                    MasterKeyId::new(&name)
                        .ok_or_else(|| KeyError::Corrupt(format!("a key under `{name}`")))
                })
                .transpose()?,
        }),
        (Some(bytes), Some(under), None) => {
            let under = MasterKeyId::new(&under)
                .ok_or_else(|| KeyError::Corrupt(format!("a key under `{under}`")))?;
            Ok(KeyState::Live(WrappedKey { bytes, under }))
        }
        _ => Err(KeyError::Corrupt(
            "a key row that is neither live nor destroyed".to_owned(),
        )),
    }
}

fn read_state(connection: &Connection, tenant: &str, subject: &str) -> Result<KeyState, KeyError> {
    let row = connection
        .query_row(
            "SELECT wrapped, under, destroyed FROM keys WHERE tenant = ?1 AND subject = ?2",
            params![tenant, subject],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(key_io)?;
    row.map_or(Ok(KeyState::Absent), |(wrapped, under, destroyed)| {
        state_of(wrapped, under, destroyed)
    })
}

impl SqliteKeys {
    pub fn new(database: Arc<Database>) -> Self {
        Self { database }
    }

    /// Run one write transaction; `work` answers `Ok` to commit.
    async fn write_with<T: Send + 'static>(
        &self,
        tenant: &TenantId,
        work: impl FnOnce(&Connection, &str) -> Result<T, KeyError> + Send + 'static,
    ) -> Result<T, KeyError> {
        let database = Arc::clone(&self.database);
        let tenant = tenant.to_string();
        off_thread(KeyError::Io, move || {
            let mut writer = database.writer();
            let transaction = writer
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(key_io)?;
            let outcome = work(&transaction, &tenant)?;
            transaction.commit().map_err(key_io)?;
            Ok(outcome)
        })
        .await
    }

    async fn read_with<T: Send + 'static>(
        &self,
        tenant: &TenantId,
        work: impl FnOnce(&Connection, &str) -> Result<T, KeyError> + Send + 'static,
    ) -> Result<T, KeyError> {
        let database = Arc::clone(&self.database);
        let tenant = tenant.to_string();
        off_thread(KeyError::Io, move || {
            let reader = database.reader().map_err(key_io)?;
            work(reader.connection(), &tenant)
        })
        .await
    }

    /// Fold the write-ahead log into the database file and truncate it, so
    /// neither file keeps a page as it was before the last write. Readers
    /// that hold an old snapshot hold the checkpoint up; it is tried again
    /// until they let go, for a bounded time.
    async fn checkpoint(&self) -> Result<(), KeyError> {
        let database = Arc::clone(&self.database);
        off_thread(KeyError::Io, move || {
            for _ in 0..CHECKPOINT_TRIES {
                let busy: i64 = database
                    .writer()
                    .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
                    .map_err(key_io)?;
                if busy == 0 {
                    return Ok(());
                }
                std::thread::sleep(CHECKPOINT_PAUSE);
            }
            Err(KeyError::Io(
                "readers held the write-ahead log; the destroyed keys' old pages are not \
                 folded out yet"
                    .to_owned(),
            ))
        })
        .await
    }
}

#[async_trait]
impl KeyStore for SqliteKeys {
    async fn make(
        &self,
        tenant: &TenantId,
        wanted: &[(KeySubject, WrappedKey)],
    ) -> Result<Vec<WrappedKey>, KeyError> {
        let wanted = wanted.to_vec();
        self.write_with(tenant, move |connection, tenant| {
            for (subject, _) in &wanted {
                if let KeyState::Destroyed { at, .. } =
                    read_state(connection, tenant, &subject.name())?
                {
                    return Err(KeyError::Destroyed {
                        subject: subject.clone(),
                        at,
                    });
                }
            }
            let mut insert = connection
                .prepare_cached(
                    "INSERT OR IGNORE INTO keys(tenant, subject, wrapped, under, destroyed)
                     VALUES(?1, ?2, ?3, ?4, NULL)",
                )
                .map_err(key_io)?;
            for (subject, key) in &wanted {
                insert
                    .execute(params![
                        tenant,
                        subject.name(),
                        key.bytes,
                        key.under.as_str()
                    ])
                    .map_err(key_io)?;
            }
            wanted
                .iter()
                .map(
                    |(subject, _)| match read_state(connection, tenant, &subject.name())? {
                        KeyState::Live(key) => Ok(key),
                        other => Err(KeyError::Corrupt(format!(
                            "{} was made and reads back as {other:?}",
                            subject.name()
                        ))),
                    },
                )
                .collect()
        })
        .await
    }

    async fn get(&self, tenant: &TenantId, subject: &KeySubject) -> Result<KeyState, KeyError> {
        let name = subject.name();
        self.read_with(tenant, move |connection, tenant| {
            read_state(connection, tenant, &name)
        })
        .await
    }

    async fn destroy(
        &self,
        tenant: &TenantId,
        subjects: &[KeySubject],
        at: Position,
    ) -> Result<(), KeyError> {
        let names: Vec<String> = subjects.iter().map(KeySubject::name).collect();
        self.write_with(tenant, move |connection, tenant| {
            let at = stored(at.0).map_err(key_io)?;
            for name in &names {
                // The row's `under` says which master the bytes were under:
                // for a destroyed key that is what a key-role backup still
                // holds them by.
                let under: Option<String> = match read_state(connection, tenant, name)? {
                    KeyState::Live(key) => Some(key.under.to_string()),
                    KeyState::Absent | KeyState::Destroyed { .. } => None,
                };
                connection
                    .execute(
                        "UPDATE keys SET wrapped = NULL, under = ?4, destroyed = ?3
                         WHERE tenant = ?1 AND subject = ?2 AND destroyed IS NULL",
                        params![tenant, name, at, under],
                    )
                    .map_err(key_io)?;
                connection
                    .execute(
                        "INSERT OR IGNORE INTO keys(tenant, subject, wrapped, under, destroyed)
                         VALUES(?1, ?2, NULL, ?4, ?3)",
                        params![tenant, name, at, under],
                    )
                    .map_err(key_io)?;
            }
            Ok(())
        })
        .await?;
        self.checkpoint().await
    }

    async fn mark_destroyed(
        &self,
        tenant: &TenantId,
        subject: &KeySubject,
        at: Position,
        under: Option<&MasterKeyId>,
    ) -> Result<(), KeyError> {
        let name = subject.name();
        let under = under.map(ToString::to_string);
        self.write_with(tenant, move |connection, tenant| {
            let at = stored(at.0).map_err(key_io)?;
            if let KeyState::Destroyed { .. } = read_state(connection, tenant, &name)? {
                return Ok(());
            }
            connection
                .execute(
                    "UPDATE keys SET wrapped = NULL, under = ?4, destroyed = ?3
                     WHERE tenant = ?1 AND subject = ?2 AND destroyed IS NULL",
                    params![tenant, name, at, under],
                )
                .map_err(key_io)?;
            connection
                .execute(
                    "INSERT OR IGNORE INTO keys(tenant, subject, wrapped, under, destroyed)
                     VALUES(?1, ?2, NULL, ?4, ?3)",
                    params![tenant, name, at, under],
                )
                .map_err(key_io)?;
            Ok(())
        })
        .await?;
        self.checkpoint().await
    }

    async fn rewrap(
        &self,
        tenant: &TenantId,
        subject: &KeySubject,
        from: &MasterKeyId,
        to: WrappedKey,
    ) -> Result<Rewrapped, KeyError> {
        let name = subject.name();
        let from = from.clone();
        let rewrapped = self
            .write_with(tenant, move |connection, tenant| {
                let changed = connection
                    .execute(
                        "UPDATE keys SET wrapped = ?3, under = ?4
                         WHERE tenant = ?1 AND subject = ?2 AND destroyed IS NULL AND under = ?5",
                        params![tenant, name, to.bytes, to.under.as_str(), from.as_str()],
                    )
                    .map_err(key_io)?;
                Ok(if changed == 0 {
                    Rewrapped::Unchanged
                } else {
                    Rewrapped::Rewrapped
                })
            })
            .await?;
        if matches!(rewrapped, Rewrapped::Rewrapped) {
            self.checkpoint().await?;
        }
        Ok(rewrapped)
    }

    async fn scan(
        &self,
        tenant: &TenantId,
        after: Option<&KeySubject>,
        limit: usize,
    ) -> Result<Vec<(KeySubject, KeyState)>, KeyError> {
        let after = after.map(KeySubject::name);
        self.read_with(tenant, move |connection, tenant| {
            let limit = i64::try_from(limit).unwrap_or(i64::MAX);
            let mut select = connection
                .prepare_cached(
                    "SELECT subject, wrapped, under, destroyed FROM keys
                     WHERE tenant = ?1 AND (?2 IS NULL OR subject > ?2)
                     ORDER BY subject LIMIT ?3",
                )
                .map_err(key_io)?;
            let rows = select
                .query_map(params![tenant, after, limit], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<Vec<u8>>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<i64>>(3)?,
                    ))
                })
                .map_err(key_io)?;
            let mut page = Vec::new();
            for row in rows {
                let (name, wrapped, under, destroyed) = row.map_err(key_io)?;
                let subject = KeySubject::from_name(&name)
                    .ok_or_else(|| KeyError::Corrupt(format!("a subject named `{name}`")))?;
                page.push((subject, state_of(wrapped, under, destroyed)?));
            }
            Ok(page)
        })
        .await
    }
}
