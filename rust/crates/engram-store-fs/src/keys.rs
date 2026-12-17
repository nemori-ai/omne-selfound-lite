//! The key role on files: one `keys.jsonl` per tenant.
//!
//! A line is a live key or a destroyed key's mark. A group of keys is made
//! by appending its lines and one `sync_all`. The last line of a subject
//! says what is held for it. A destroyed key's mark is appended first, and
//! then every line that still holds that subject's wrapped bytes has them
//! overwritten in place, so the bytes leave the file; a rewrap appends the
//! new key first and then overwrites the old one the same way. An
//! overwritten line keeps its length and stays a JSON line; its bytes no
//! longer read as hex, and it says nothing.
//!
//! A trailing segment with no newline is a torn append that never
//! completed: it is ignored, and cut off before the next append.
//!
//! Per tenant the role keeps a table in memory, built from the file the
//! first time the tenant is asked about, and kept in step with every write
//! made through this handle. One process serves a tenant on this backend,
//! so the handle that writes is the only one that changes the file.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write as _};
use std::os::unix::fs::FileExt as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use engram_contract::{Position, TenantId};
use engram_data::ports::{
    KeyError, KeyState, KeyStore, KeySubject, MasterKeyId, Rewrapped, WrappedKey,
};
use serde::{Deserialize, Serialize};

use crate::{off_thread, tenant_dir_name};

const KEYS_FILE: &str = "keys.jsonl";

/// What an overwritten line's bytes become: not hex, so it reads as nothing.
const ERASED: u8 = b'x';

#[expect(
    clippy::needless_pass_by_value,
    reason = "the signature `map_err` calls with an owned error"
)]
fn key_io(error: std::io::Error) -> KeyError {
    KeyError::Io(error.to_string())
}

/// The key role on files.
#[derive(Clone, Debug)]
pub struct FileKeys {
    files: Arc<KeyFiles>,
}

#[derive(Debug)]
struct KeyFiles {
    root: PathBuf,
    tables: Mutex<HashMap<String, Arc<Mutex<Table>>>>,
}

/// One line as it is written.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Line {
    subject: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    under: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    destroyed: Option<u64>,
}

/// Where in the file a line's wrapped bytes are, as hex.
#[derive(Clone, Copy, Debug)]
struct Span {
    offset: u64,
    len: usize,
}

/// What is held for one subject, and every place its bytes still are.
#[derive(Debug, Default)]
struct Entry {
    state: Option<Held>,
    spans: Vec<Span>,
}

#[derive(Clone, Debug)]
enum Held {
    Live(WrappedKey),
    Destroyed { at: u64, under: Option<MasterKeyId> },
}

impl Held {
    fn state(&self) -> KeyState {
        match self {
            Self::Live(key) => KeyState::Live(key.clone()),
            Self::Destroyed { at, under } => KeyState::Destroyed {
                at: Position::from(*at),
                under: under.clone(),
            },
        }
    }
}

/// One tenant's file, as known: what each subject holds, and where the file
/// ends in whole lines.
#[derive(Debug)]
struct Table {
    path: PathBuf,
    entries: BTreeMap<String, Entry>,
    end: u64,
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
    /// The table `path` holds, from its whole lines.
    fn read(path: PathBuf) -> Result<Self, KeyError> {
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(key_io(error)),
        };
        let mut table = Self {
            path,
            entries: BTreeMap::new(),
            end: 0,
        };
        let complete = bytes
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |last| last + 1);
        let mut start = 0;
        for line in bytes[..complete].split_inclusive(|byte| *byte == b'\n') {
            let at = u64::try_from(start).unwrap_or(u64::MAX);
            table.note(line, at)?;
            start += line.len();
        }
        table.end = u64::try_from(complete).unwrap_or(u64::MAX);
        Ok(table)
    }

    /// Take in the line that starts at `at` in the file.
    fn note(&mut self, line: &[u8], at: u64) -> Result<(), KeyError> {
        let parsed: Line = serde_json::from_slice(line)
            .map_err(|error| KeyError::Corrupt(format!("a line at byte {at}: {error}")))?;
        let entry = self.entries.entry(parsed.subject.clone()).or_default();
        if let Some(destroyed) = parsed.destroyed {
            let under = parsed
                .under
                .as_deref()
                .map(|name| {
                    MasterKeyId::new(name).ok_or_else(|| {
                        KeyError::Corrupt(format!("a line at byte {at} names no master key"))
                    })
                })
                .transpose()?;
            entry.state = Some(Held::Destroyed {
                at: destroyed,
                under,
            });
            return Ok(());
        }
        let (Some(key), Some(under)) = (parsed.key, parsed.under) else {
            return Err(KeyError::Corrupt(format!(
                "a line at byte {at} is neither a key nor a mark"
            )));
        };
        let Some(bytes) = unhex(&key) else {
            // Overwritten: it says nothing.
            return Ok(());
        };
        let under = MasterKeyId::new(&under)
            .ok_or_else(|| KeyError::Corrupt(format!("a line at byte {at} names no master key")))?;
        let needle = format!("\"key\":\"{key}\"");
        let offset = line
            .windows(needle.len())
            .position(|window| window == needle.as_bytes())
            .ok_or_else(|| KeyError::Corrupt(format!("a line at byte {at} is not as written")))?;
        entry.spans.push(Span {
            offset: at + u64::try_from(offset + "\"key\":\"".len()).unwrap_or(u64::MAX),
            len: key.len(),
        });
        if !matches!(entry.state, Some(Held::Destroyed { .. })) {
            entry.state = Some(Held::Live(WrappedKey { bytes, under }));
        }
        Ok(())
    }

    fn state(&self, name: &str) -> KeyState {
        self.entries
            .get(name)
            .and_then(|entry| entry.state.as_ref())
            .map_or(KeyState::Absent, Held::state)
    }

    /// Append `lines` after the last whole line and sync, then take them in.
    fn append(&mut self, lines: &[Line]) -> Result<(), KeyError> {
        if lines.is_empty() {
            return Ok(());
        }
        let mut bytes = Vec::new();
        for line in lines {
            serde_json::to_writer(&mut bytes, line)
                .map_err(|error| KeyError::Io(error.to_string()))?;
            bytes.push(b'\n');
        }
        let created = !self.path.exists();
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir).map_err(key_io)?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&self.path)
            .map_err(key_io)?;
        // A torn line after the last whole one never completed: cut it off.
        if file.metadata().map_err(key_io)?.len() != self.end {
            file.set_len(self.end).map_err(key_io)?;
        }
        file.seek(SeekFrom::Start(self.end)).map_err(key_io)?;
        file.write_all(&bytes).map_err(key_io)?;
        file.sync_all().map_err(key_io)?;
        if created {
            sync_dir(&self.path)?;
        }
        let mut at = self.end;
        for line in bytes.split_inclusive(|byte| *byte == b'\n') {
            self.note(line, at)?;
            at += u64::try_from(line.len()).unwrap_or(u64::MAX);
        }
        self.end = at;
        Ok(())
    }

    /// Overwrite in place every place `name`'s wrapped bytes still are,
    /// except the last `keep` of them, and sync.
    fn erase(&mut self, name: &str, keep: usize) -> Result<(), KeyError> {
        let Some(entry) = self.entries.get_mut(name) else {
            return Ok(());
        };
        let erase_up_to = entry.spans.len().saturating_sub(keep);
        if erase_up_to == 0 {
            return Ok(());
        }
        let file = OpenOptions::new()
            .write(true)
            .open(&self.path)
            .map_err(key_io)?;
        for span in &entry.spans[..erase_up_to] {
            file.write_all_at(&vec![ERASED; span.len], span.offset)
                .map_err(key_io)?;
        }
        file.sync_all().map_err(key_io)?;
        entry.spans.drain(..erase_up_to);
        Ok(())
    }
}

fn sync_dir(path: &std::path::Path) -> Result<(), KeyError> {
    if let Some(dir) = path.parent() {
        File::open(dir)
            .and_then(|dir| dir.sync_all())
            .map_err(key_io)?;
    }
    Ok(())
}

impl FileKeys {
    /// The key role of the tenants under `root`.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            files: Arc::new(KeyFiles {
                root: root.into(),
                tables: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// Run `work` on the tenant's table, off the caller's thread.
    async fn with<T: Send + 'static>(
        &self,
        tenant: &TenantId,
        work: impl FnOnce(&mut Table) -> Result<T, KeyError> + Send + 'static,
    ) -> Result<T, KeyError> {
        let files = Arc::clone(&self.files);
        let name = tenant_dir_name(tenant).map_err(KeyError::Io)?;
        off_thread(KeyError::Io, move || {
            let table = {
                let mut tables = files.tables.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(table) = tables.get(&name) {
                    Arc::clone(table)
                } else {
                    let table = Arc::new(Mutex::new(Table::read(
                        files.root.join(&name).join(KEYS_FILE),
                    )?));
                    tables.insert(name, Arc::clone(&table));
                    table
                }
            };
            let mut table = table.lock().unwrap_or_else(PoisonError::into_inner);
            work(&mut table)
        })
        .await
    }
}

fn live_line(subject: &KeySubject, key: &WrappedKey) -> Line {
    Line {
        subject: subject.name(),
        key: Some(hex(&key.bytes)),
        under: Some(key.under.as_str().to_owned()),
        destroyed: None,
    }
}

#[async_trait]
impl KeyStore for FileKeys {
    async fn make(
        &self,
        tenant: &TenantId,
        wanted: &[(KeySubject, WrappedKey)],
    ) -> Result<Vec<WrappedKey>, KeyError> {
        let wanted = wanted.to_vec();
        self.with(tenant, move |table| {
            for (subject, _) in &wanted {
                if let KeyState::Destroyed { at, .. } = table.state(&subject.name()) {
                    return Err(KeyError::Destroyed {
                        subject: subject.clone(),
                        at,
                    });
                }
            }
            let mut lines = Vec::new();
            let mut named = std::collections::BTreeSet::new();
            for (subject, key) in &wanted {
                let name = subject.name();
                if table.state(&name) == KeyState::Absent && named.insert(name) {
                    lines.push(live_line(subject, key));
                }
            }
            table.append(&lines)?;
            wanted
                .iter()
                .map(|(subject, _)| match table.state(&subject.name()) {
                    KeyState::Live(key) => Ok(key),
                    other => Err(KeyError::Corrupt(format!(
                        "{} was made and reads back as {other:?}",
                        subject.name()
                    ))),
                })
                .collect()
        })
        .await
    }

    async fn get(&self, tenant: &TenantId, subject: &KeySubject) -> Result<KeyState, KeyError> {
        let name = subject.name();
        self.with(tenant, move |table| Ok(table.state(&name))).await
    }

    async fn destroy(
        &self,
        tenant: &TenantId,
        subjects: &[KeySubject],
        at: Position,
    ) -> Result<(), KeyError> {
        let names: Vec<String> = subjects.iter().map(KeySubject::name).collect();
        self.with(tenant, move |table| {
            let marks: Vec<Line> = names
                .iter()
                .filter(|name| !matches!(table.state(name), KeyState::Destroyed { .. }))
                .map(|name| {
                    // The master the bytes were wrapped under is what a
                    // key-role backup still holds them by.
                    let under = match table.state(name) {
                        KeyState::Live(key) => Some(key.under.to_string()),
                        KeyState::Absent | KeyState::Destroyed { .. } => None,
                    };
                    Line {
                        subject: name.clone(),
                        key: None,
                        under,
                        destroyed: Some(at.0),
                    }
                })
                .collect();
            // The mark first: once it is down, what was destroyed reads as
            // destroyed, whatever is left to overwrite.
            table.append(&marks)?;
            for name in &names {
                table.erase(name, 0)?;
            }
            Ok(())
        })
        .await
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
        self.with(tenant, move |table| {
            if matches!(table.state(&name), KeyState::Destroyed { .. }) {
                return Ok(());
            }
            table.append(&[Line {
                subject: name.clone(),
                key: None,
                under,
                destroyed: Some(at.0),
            }])?;
            table.erase(&name, 0)?;
            Ok(())
        })
        .await
    }

    async fn rewrap(
        &self,
        tenant: &TenantId,
        subject: &KeySubject,
        from: &MasterKeyId,
        to: WrappedKey,
    ) -> Result<Rewrapped, KeyError> {
        let subject = subject.clone();
        let from = from.clone();
        self.with(tenant, move |table| {
            let name = subject.name();
            match table.state(&name) {
                KeyState::Live(key) if key.under == from => {
                    // The new key first, then the old bytes go.
                    table.append(&[live_line(&subject, &to)])?;
                    table.erase(&name, 1)?;
                    Ok(Rewrapped::Rewrapped)
                }
                KeyState::Live(_) => {
                    // A rewrap cut short leaves the old bytes behind the new
                    // key: asked again, they go now.
                    table.erase(&name, 1)?;
                    Ok(Rewrapped::Unchanged)
                }
                KeyState::Absent | KeyState::Destroyed { .. } => Ok(Rewrapped::Unchanged),
            }
        })
        .await
    }

    async fn scan(
        &self,
        tenant: &TenantId,
        after: Option<&KeySubject>,
        limit: usize,
    ) -> Result<Vec<(KeySubject, KeyState)>, KeyError> {
        let after = after.map(KeySubject::name);
        self.with(tenant, move |table| {
            let lower = after.map_or(std::ops::Bound::Unbounded, std::ops::Bound::Excluded);
            table
                .entries
                .range::<String, _>((lower, std::ops::Bound::Unbounded))
                .filter_map(|(name, entry)| Some((name, entry.state.as_ref()?)))
                .take(limit)
                .map(|(name, held)| {
                    let subject = KeySubject::from_name(name)
                        .ok_or_else(|| KeyError::Corrupt(format!("a subject named `{name}`")))?;
                    Ok((subject, held.state()))
                })
                .collect()
        })
        .await
    }
}
