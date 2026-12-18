//! The current-state role in memory, with its checkpoint in `state.json`.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::Write as _;
use std::ops::Bound;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use engram_contract::{Position, TenantId};
use engram_data::ports::{Applied, Direction, KeyRange, StateError, StateStore, StateView, Write};
use serde::{Deserialize, Serialize};
use tokio::sync::{OwnedRwLockReadGuard, RwLock};

use crate::{off_thread, tenant_dir_name};

/// The checkpoint format. 5 is current state as an ordered map of keys to
/// values, written by a program that folds the families of record format 5;
/// a checkpoint of any other format is discarded and the state is folded
/// again from the log.
const CHECKPOINT_FORMAT: u32 = 5;
/// The least time between two checkpoints written in the background.
const CHECKPOINT_EVERY: Duration = Duration::from_secs(5);

/// Current state in memory: an ordered map per tenant, rebuilt at startup
/// from the checkpoint in `state.json` and the log records after it.
///
/// The checkpoint is a cache of the map and never the authority. It is not
/// written on the commit path: an apply changes the map and, when a
/// checkpoint is due, hands a copy to the blocking pool. A view holds the
/// tenant's read lock, so an apply waits for the views opened before it.
#[derive(Clone, Debug)]
pub struct FileState {
    files: Arc<StateFiles>,
}

#[derive(Debug)]
struct StateFiles {
    root: PathBuf,
    tenants: Mutex<HashMap<String, Arc<TenantState>>>,
}

#[derive(Debug)]
struct TenantState {
    /// Where the tenant's checkpoint is kept.
    checkpoint: PathBuf,
    table: Arc<RwLock<Table>>,
    /// What the checkpoint on disk holds. Locked across a write, so two
    /// checkpoints never interleave.
    saved: Mutex<Saved>,
}

/// The map and the log position it has been folded through. Values are
/// shared, so a copy for a checkpoint costs the keys, not the values.
#[derive(Clone, Debug, Default)]
struct Table {
    watermark: u64,
    entries: BTreeMap<Vec<u8>, Arc<[u8]>>,
}

#[derive(Debug, Default)]
struct Saved {
    /// The watermark of the checkpoint on disk, when there is one this
    /// program can use.
    watermark: Option<u64>,
    /// When this process last wrote the checkpoint; `None` before it has.
    at: Option<Instant>,
}

/// Whether a checkpoint is written whatever was written before, or only when
/// one is due.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Checkpoint {
    Now,
    WhenDue,
}

/// `state.json` as it is written.
#[derive(Serialize, Deserialize)]
struct CheckpointFile {
    format: u32,
    watermark: u64,
    /// Every key and its value, both in hexadecimal, in key order.
    entries: Vec<(String, String)>,
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "the signature `map_err` takes, so call sites pass it by name"
)]
fn state_io(error: std::io::Error) -> StateError {
    StateError::Io(error.to_string())
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push(char::from(DIGITS[usize::from(byte >> 4)]));
        text.push(char::from(DIGITS[usize::from(byte & 15)]));
    }
    text
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    let digit = |byte: u8| char::from(byte).to_digit(16);
    let (pairs, odd) = text.as_bytes().as_chunks::<2>();
    if !odd.is_empty() {
        return None;
    }
    pairs
        .iter()
        .map(|[high, low]| u8::try_from(digit(*high)? * 16 + digit(*low)?).ok())
        .collect()
}

impl Table {
    /// The table a checkpoint file holds, when this program can use it: one
    /// in another format, or one that does not parse, is no table.
    fn from_checkpoint(bytes: &[u8]) -> Option<Self> {
        #[derive(Deserialize)]
        struct Format {
            format: u32,
        }
        let format: Format = serde_json::from_slice(bytes).ok()?;
        if format.format != CHECKPOINT_FORMAT {
            return None;
        }
        let file: CheckpointFile = serde_json::from_slice(bytes).ok()?;
        let entries = file
            .entries
            .iter()
            .map(|(key, value)| Some((unhex(key)?, Arc::from(unhex(value)?))))
            .collect::<Option<BTreeMap<Vec<u8>, Arc<[u8]>>>>()?;
        Some(Self {
            watermark: file.watermark,
            entries,
        })
    }

    fn to_checkpoint(&self) -> Vec<u8> {
        let file = CheckpointFile {
            format: CHECKPOINT_FORMAT,
            watermark: self.watermark,
            entries: self
                .entries
                .iter()
                .map(|(key, value)| (hex(key), hex(value)))
                .collect(),
        };
        serde_json::to_vec(&file).expect("a checkpoint is serializable")
    }
}

impl TenantState {
    /// Whether a background checkpoint is due: none is being written, and
    /// the last one is old enough.
    fn due(&self) -> bool {
        self.saved
            .try_lock()
            .is_ok_and(|saved| saved.at.is_none_or(|at| at.elapsed() >= CHECKPOINT_EVERY))
    }

    /// Write `table` as the checkpoint: to a temporary file, synced, then
    /// renamed over `state.json`. A table no newer than the checkpoint on
    /// disk is skipped, and so is one that is not due yet.
    fn write_checkpoint(&self, table: &Table, urgency: Checkpoint) -> Result<(), StateError> {
        let mut saved = self.saved.lock().unwrap_or_else(PoisonError::into_inner);
        let stale = saved
            .watermark
            .is_some_and(|on_disk| on_disk >= table.watermark);
        let early = urgency == Checkpoint::WhenDue
            && saved.at.is_some_and(|at| at.elapsed() < CHECKPOINT_EVERY);
        if stale || early {
            return Ok(());
        }
        let dir = self
            .checkpoint
            .parent()
            .ok_or_else(|| StateError::Io("the checkpoint has no directory".to_owned()))?;
        fs::create_dir_all(dir).map_err(state_io)?;
        let staging = dir.join(format!("state.json.tmp-{}", uuid::Uuid::new_v4()));
        {
            let mut file = File::create(&staging).map_err(state_io)?;
            file.write_all(&table.to_checkpoint()).map_err(state_io)?;
            file.sync_all().map_err(state_io)?;
        }
        fs::rename(&staging, &self.checkpoint).map_err(state_io)?;
        // Make the rename durable.
        if let Ok(dir_handle) = File::open(dir) {
            let _ = dir_handle.sync_all();
        }
        *saved = Saved {
            watermark: Some(table.watermark),
            at: Some(Instant::now()),
        };
        Ok(())
    }

    fn forget_checkpoint(&self) -> Result<(), StateError> {
        let mut saved = self.saved.lock().unwrap_or_else(PoisonError::into_inner);
        match fs::remove_file(&self.checkpoint) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(state_io(error)),
        }
        *saved = Saved::default();
        Ok(())
    }
}

impl StateFiles {
    fn known(&self, tenant: &TenantId) -> Option<Arc<TenantState>> {
        self.tenants
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(tenant.as_str())
            .cloned()
    }

    /// The tenant's state, read from its checkpoint the first time it is
    /// asked for. A checkpoint this program cannot use leaves an empty table
    /// at watermark 0, for the log to be folded into again.
    fn open(&self, tenant: &TenantId) -> Result<Arc<TenantState>, StateError> {
        let name = tenant_dir_name(tenant).map_err(StateError::Io)?;
        let mut tenants = self.tenants.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(state) = tenants.get(&name) {
            return Ok(Arc::clone(state));
        }
        let checkpoint = self.root.join(&name).join("state.json");
        let usable = match fs::read(&checkpoint) {
            Ok(bytes) => Table::from_checkpoint(&bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(state_io(error)),
        };
        let saved = Saved {
            watermark: usable.as_ref().map(|table| table.watermark),
            at: None,
        };
        let state = Arc::new(TenantState {
            checkpoint,
            table: Arc::new(RwLock::new(usable.unwrap_or_default())),
            saved: Mutex::new(saved),
        });
        tenants.insert(name, Arc::clone(&state));
        Ok(state)
    }
}

impl FileState {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            files: Arc::new(StateFiles {
                root: root.into(),
                tenants: Mutex::new(HashMap::new()),
            }),
        }
    }

    async fn tenant(&self, tenant: &TenantId) -> Result<Arc<TenantState>, StateError> {
        if let Some(state) = self.files.known(tenant) {
            return Ok(state);
        }
        let files = Arc::clone(&self.files);
        let tenant = tenant.clone();
        off_thread(StateError::Io, move || files.open(&tenant)).await
    }

    /// Write the tenant's checkpoint now, unless the one on disk already
    /// stands at the state's watermark. A process calls this once its state
    /// has caught up with the log and before it serves, so a start always
    /// leaves a checkpoint the next one can start from.
    pub async fn checkpoint(&self, tenant: &TenantId) -> Result<(), StateError> {
        let state = self.tenant(tenant).await?;
        let table = state.table.read().await.clone();
        off_thread(StateError::Io, move || {
            state.write_checkpoint(&table, Checkpoint::Now)
        })
        .await
    }
}

/// One tenant's table, read-locked for as long as the view lives.
struct FileView {
    table: OwnedRwLockReadGuard<Table>,
}

#[async_trait]
impl StateView for FileView {
    fn watermark(&self) -> Position {
        Position::from(self.table.watermark)
    }

    async fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StateError> {
        Ok(self.table.entries.get(key).map(|value| value.to_vec()))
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
        let within = self.table.entries.range::<[u8], _>((
            Bound::Included(range.start.as_slice()),
            Bound::Excluded(range.end.as_slice()),
        ));
        let entry = |(key, value): (&Vec<u8>, &Arc<[u8]>)| (key.clone(), value.to_vec());
        Ok(match direction {
            Direction::Ascending => within.take(limit).map(entry).collect(),
            Direction::Descending => within.rev().take(limit).map(entry).collect(),
        })
    }
}

#[async_trait]
impl StateStore for FileState {
    async fn view(&self, tenant: &TenantId) -> Result<Box<dyn StateView>, StateError> {
        let state = self.tenant(tenant).await?;
        let table = Arc::clone(&state.table).read_owned().await;
        Ok(Box::new(FileView { table }))
    }

    async fn apply(
        &self,
        tenant: &TenantId,
        from: Position,
        through: Position,
        writes: &[Write],
    ) -> Result<Applied, StateError> {
        let state = self.tenant(tenant).await?;
        let due = {
            let mut table = state.table.write().await;
            let watermark = table.watermark;
            if through.0 <= watermark {
                return Ok(Applied::Before);
            }
            if from.0 > watermark + 1 {
                return Err(StateError::Gap {
                    watermark: Position::from(watermark),
                });
            }
            if from.0 <= watermark {
                return Err(StateError::Straddles {
                    watermark: Position::from(watermark),
                });
            }
            for write in writes {
                match write {
                    Write::Put(key, value) => {
                        table
                            .entries
                            .insert(key.clone(), Arc::from(value.as_slice()));
                    }
                    Write::Delete(key) => {
                        table.entries.remove(key);
                    }
                }
            }
            table.watermark = through.0;
            state.due().then(|| table.clone())
        };
        if let Some(table) = due {
            // Off the commit path, and not waited for. The checkpoint is a
            // cache: one that fails to write is made up for by the next one,
            // or by the redo of the next start.
            tokio::task::spawn_blocking(move || {
                let _ = state.write_checkpoint(&table, Checkpoint::WhenDue);
            });
        }
        Ok(Applied::Now)
    }

    async fn settle(&self, tenant: &TenantId) -> Result<(), StateError> {
        self.checkpoint(tenant).await
    }

    async fn reset(&self, tenant: &TenantId) -> Result<(), StateError> {
        let state = self.tenant(tenant).await?;
        // The table stays write-locked until the checkpoint is gone, so no
        // view can see an empty table beside an old checkpoint.
        let mut table = Arc::clone(&state.table).write_owned().await;
        *table = Table::default();
        off_thread(StateError::Io, move || state.forget_checkpoint()).await
    }
}
