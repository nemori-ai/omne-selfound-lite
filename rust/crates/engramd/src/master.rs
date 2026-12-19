//! The master keys of a deployment, kept in a file beside the data root.
//!
//! The file is the one implementation of the master-key source this
//! program carries: a list of master keys, each with its name and when it
//! was made, and which one is current. It lives outside the data root, so
//! a copy of the data root carries no master key. It is made the first
//! time a deployment starts with no key anywhere, owner-only, and the way
//! the token file is made: written whole to a private temporary file, then
//! linked into place, so when several processes start at once one file
//! wins and the others read it. A file that is there and cannot be read is
//! never written over.
//!
//! The wrapping itself is done by the data plane's cipher; this module only
//! keeps the keys.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use engram_contract::TenantId;
use engram_data::cipher::{ContentKey, MasterKey};
use engram_data::keyring::{Keyring, holds_keys};
use engram_data::ports::{KeyStore, MasterKeyError, MasterKeyId, MasterKeys, WrappedKey};
use engram_data::{IdSource, UuidIds};
use serde::{Deserialize, Serialize};

use crate::home::Env;

/// The variable that names the key file.
pub const KEY_FILE_VARIABLE: &str = "ENGRAM_MASTER_KEYS";

/// The layout of the key file this program reads and writes.
const KEY_FILE_FORMAT: u32 = 1;

const PRIVATE_FILE: u32 = 0o600;

/// Why the master keys could not be had.
#[derive(Debug)]
pub enum MasterKeyStartError {
    /// Keys are in the key role and the key file is not there. Nothing was
    /// generated: a new master key could not unwrap them.
    Missing {
        path: PathBuf,
    },
    /// The key file is there and cannot be used. It was left as it is.
    Unreadable {
        path: PathBuf,
        reason: String,
    },
    /// The key file would lie inside the data root.
    InsideDataRoot {
        path: PathBuf,
    },
    /// There is no place beside the data root for the file, and none is
    /// named.
    NoPlace {
        data_root: PathBuf,
    },
    Io {
        path: PathBuf,
        error: io::Error,
    },
}

impl fmt::Display for MasterKeyStartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing { path } => write!(
                f,
                "MasterKeyMissing: the key role holds keys and the master key file {} is not \
                 there; nothing was generated. Put the key file back, or name it with \
                 {KEY_FILE_VARIABLE}",
                path.display()
            ),
            Self::Unreadable { path, reason } => write!(
                f,
                "the master key file {} cannot be used ({reason}); it was left as it is",
                path.display()
            ),
            Self::InsideDataRoot { path } => write!(
                f,
                "the master key file {} lies inside the data root; it must be kept outside it",
                path.display()
            ),
            Self::NoPlace { data_root } => write!(
                f,
                "the data root {} has no directory beside it for the master key file; name the \
                 file with {KEY_FILE_VARIABLE}",
                data_root.display()
            ),
            Self::Io { path, error } => write!(f, "cannot use {}: {error}", path.display()),
        }
    }
}

impl std::error::Error for MasterKeyStartError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { error, .. } => Some(error),
            Self::Missing { .. }
            | Self::Unreadable { .. }
            | Self::InsideDataRoot { .. }
            | Self::NoPlace { .. } => None,
        }
    }
}

fn io_error(path: &Path, error: io::Error) -> MasterKeyStartError {
    MasterKeyStartError::Io {
        path: path.to_path_buf(),
        error,
    }
}

/// Where the key file is: the one `ENGRAM_MASTER_KEYS` names, or the
/// sibling of the data root named after it with `.keys` added.
///
/// # Errors
/// [`MasterKeyStartError::InsideDataRoot`] when the file would lie inside
/// the data root; [`MasterKeyStartError::NoPlace`] when the data root has
/// no name to take one from.
pub fn key_file(env: &dyn Env, data_root: &Path) -> Result<PathBuf, MasterKeyStartError> {
    let root = std::path::absolute(data_root).map_err(|error| io_error(data_root, error))?;
    let path = if let Some(named) = env.var(KEY_FILE_VARIABLE).filter(|value| !value.is_empty()) {
        let named = PathBuf::from(named);
        std::path::absolute(&named).map_err(|error| io_error(&named, error))?
    } else {
        let (Some(parent), Some(name)) = (root.parent(), root.file_name()) else {
            return Err(MasterKeyStartError::NoPlace {
                data_root: data_root.to_path_buf(),
            });
        };
        let mut file = name.to_os_string();
        file.push(".keys");
        parent.join(file)
    };
    if path.starts_with(&root) {
        return Err(MasterKeyStartError::InsideDataRoot { path });
    }
    Ok(path)
}

/// The key file as it is written.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyFile {
    format: u32,
    current: String,
    keys: Vec<KeyEntry>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyEntry {
    id: String,
    /// When the key was made, in seconds since the Unix epoch.
    created_unix: u64,
    /// The key's 32 bytes, as hex.
    secret: String,
}

/// One master key the file holds, as the status shows it: never its bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Held {
    pub id: MasterKeyId,
    pub created_unix: u64,
}

/// Whether the key role already holds keys: what decides whether a start
/// may make a master key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnyKeys {
    /// No key is in the key role yet.
    None,
    /// Keys are in the key role, and their master key must be found.
    Some,
}

/// The master keys a key file holds.
pub struct LocalMasterKeys {
    path: PathBuf,
    /// What the file holds now. An operator's command changes it under a
    /// running process, so an unwrap of a key naming a master the process
    /// does not know reads the file again before it gives up.
    held: RwLock<HeldKeys>,
    /// Which file `held` was last read from, so a wrap can tell that an
    /// operator's rotation replaced it.
    seen: Mutex<Option<Stamp>>,
}

/// What tells one key file from the file that replaced it: a rename puts a
/// new file in place, with its own inode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    device: u64,
    inode: u64,
    modified: (i64, i64),
    length: u64,
}

impl Stamp {
    fn of(path: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt as _;
        let meta = fs::metadata(path).ok()?;
        Some(Self {
            device: meta.dev(),
            inode: meta.ino(),
            modified: (meta.mtime(), meta.mtime_nsec()),
            length: meta.len(),
        })
    }
}

struct HeldKeys {
    current: MasterKeyId,
    keys: BTreeMap<MasterKeyId, (MasterKey, u64)>,
}

// The keys are never shown: their names and the file are.
impl fmt::Debug for LocalMasterKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let held = self.held.read().unwrap_or_else(PoisonError::into_inner);
        f.debug_struct("LocalMasterKeys")
            .field("path", &self.path)
            .field("current", &held.current)
            .field("held", &held.keys.len())
            .field("seen", &self.seen.lock().map(|seen| *seen).ok().flatten())
            .finish()
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

pub(crate) fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(text.get(at..at + 2)?, 16).ok())
        .collect()
}

impl LocalMasterKeys {
    /// The master keys at `path`, or new ones when there is no file and
    /// `held` says no key exists anywhere.
    ///
    /// # Errors
    /// [`MasterKeyStartError::Missing`] when there is no file and keys
    /// exist; [`MasterKeyStartError::Unreadable`] when the file cannot be
    /// used; [`MasterKeyStartError::Io`] when it cannot be read or placed.
    pub fn open(path: &Path, held: AnyKeys) -> Result<Self, MasterKeyStartError> {
        if let Some(found) = Self::open_or_absent(path, held)? {
            return Ok(found);
        }
        place_new(path, &generated())?;
        let bytes = fs::read(path).map_err(|error| io_error(path, error))?;
        Self::parse(path, &bytes)
    }

    /// The master keys at `path`; `None` when there is no file and `held`
    /// says no key exists anywhere, so one may be made. Nothing is made here.
    ///
    /// # Errors
    /// As [`LocalMasterKeys::open`].
    pub fn open_or_absent(path: &Path, held: AnyKeys) -> Result<Option<Self>, MasterKeyStartError> {
        match fs::read(path) {
            Ok(bytes) => return Self::parse(path, &bytes).map(Some),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error(path, error)),
        }
        if held == AnyKeys::Some {
            return Err(MasterKeyStartError::Missing {
                path: path.to_path_buf(),
            });
        }
        Ok(None)
    }

    fn parse(path: &Path, bytes: &[u8]) -> Result<Self, MasterKeyStartError> {
        let unreadable = |reason: String| MasterKeyStartError::Unreadable {
            path: path.to_path_buf(),
            reason,
        };
        let file: KeyFile = serde_json::from_slice(bytes)
            .map_err(|error| unreadable(format!("it does not parse: {error}")))?;
        if file.format != KEY_FILE_FORMAT {
            return Err(unreadable(format!(
                "it is of format {}; this program reads format {KEY_FILE_FORMAT}",
                file.format
            )));
        }
        let mut keys = BTreeMap::new();
        for entry in file.keys {
            let id = MasterKeyId::new(&entry.id)
                .ok_or_else(|| unreadable(format!("`{}` is not a master key name", entry.id)))?;
            let key = unhex(&entry.secret)
                .and_then(|bytes| MasterKey::from_bytes(&bytes).ok())
                .ok_or_else(|| unreadable(format!("the key `{id}` is not 32 bytes of hex")))?;
            if keys.insert(id.clone(), (key, entry.created_unix)).is_some() {
                return Err(unreadable(format!("the key `{id}` is there twice")));
            }
        }
        let current = MasterKeyId::new(&file.current)
            .filter(|current| keys.contains_key(current))
            .ok_or_else(|| {
                unreadable(format!("its current key `{}` is not in it", file.current))
            })?;
        Ok(Self {
            path: path.to_path_buf(),
            held: RwLock::new(HeldKeys { current, keys }),
            seen: Mutex::new(None),
        })
    }

    /// Where the file is.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The master key new wrappings are made under, as the file names it.
    pub fn current_id(&self) -> MasterKeyId {
        self.held
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .current
            .clone()
    }

    /// The master keys held, current first, without their bytes.
    pub fn listing(&self) -> Vec<Held> {
        let held = self.held.read().unwrap_or_else(PoisonError::into_inner);
        let mut listing: Vec<Held> = held
            .keys
            .iter()
            .map(|(id, (_, created_unix))| Held {
                id: id.clone(),
                created_unix: *created_unix,
            })
            .collect();
        listing.sort_by_key(|entry| entry.id != held.current);
        listing
    }

    /// Read the file again when it is not the file last read: an operator's
    /// rotation or retirement replaces it under a running process. A file
    /// that cannot be read leaves what is held alone, and is tried again
    /// next time.
    pub fn follow(&self) {
        let stamp = Stamp::of(&self.path);
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        if stamp.is_some() && *seen != stamp && self.reload().is_ok() {
            *seen = stamp;
        }
    }

    /// The file as it stands, read whole, in place of what is held.
    fn reload(&self) -> Result<(), MasterKeyStartError> {
        let bytes = fs::read(&self.path).map_err(|error| io_error(&self.path, error))?;
        let fresh = Self::parse(&self.path, &bytes)?;
        let keys = fresh
            .held
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        *self.held.write().unwrap_or_else(PoisonError::into_inner) = keys;
        Ok(())
    }

    /// Make a new master key current, keeping the one that was: what a
    /// rotation starts with. The keys wrapped by the earlier one are
    /// rewrapped by the caller, one compared replace at a time.
    ///
    /// # Errors
    /// [`MasterKeyStartError`] when the file cannot be written.
    pub fn rotate(&self) -> Result<Held, MasterKeyStartError> {
        let mut current = self.held.write().unwrap_or_else(PoisonError::into_inner);
        let _lock = self.lock_file()?;
        let mut held = self.read_file()?;
        let text = format!("mk-{}", &UuidIds.item_id().replace('-', "")[..16]);
        let id = MasterKeyId::new(&text).expect("a minted master key name is valid");
        let master = MasterKey::generate();
        let created_unix = now_unix();
        held.keys.insert(id.clone(), (master, created_unix));
        held.current = id.clone();
        self.save(&held)?;
        *current = held;
        Ok(Held { id, created_unix })
    }

    /// Take an earlier master key out of the file for good. The current one
    /// cannot go: nothing would wrap a new key.
    ///
    /// # Errors
    /// [`RetireError`] by its name.
    pub fn retire(&self, id: &MasterKeyId) -> Result<(), RetireError> {
        let mut current = self.held.write().unwrap_or_else(PoisonError::into_inner);
        let _lock = self.lock_file().map_err(RetireError::Write)?;
        let mut held = self.read_file().map_err(RetireError::Write)?;
        if &held.current == id {
            return Err(RetireError::Current);
        }
        if held.keys.remove(id).is_none() {
            return Err(RetireError::Unknown);
        }
        self.save(&held).map_err(RetireError::Write)?;
        *current = held;
        Ok(())
    }

    /// The file as it stands now, read fresh from disk.
    fn read_file(&self) -> Result<HeldKeys, MasterKeyStartError> {
        let bytes = fs::read(&self.path).map_err(|error| io_error(&self.path, error))?;
        let fresh = Self::parse(&self.path, &bytes)?;
        Ok(fresh
            .held
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner))
    }

    /// Take the lock beside the file that serializes operator commands from
    /// different processes on it; released when the returned file is
    /// dropped.
    fn lock_file(&self) -> Result<fs::File, MasterKeyStartError> {
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|error| io_error(parent, error))?;
        let name = self
            .path
            .file_name()
            .map_or_else(|| "keys".into(), |name| name.to_string_lossy().into_owned());
        let path = parent.join(format!(".{name}.lock"));
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .mode(PRIVATE_FILE)
            .open(&path)
            .map_err(|error| io_error(&path, error))?;
        file.lock().map_err(|error| io_error(&path, error))?;
        Ok(file)
    }

    /// Write what is held to the file whole: a private temporary file
    /// beside it, then a rename over it.
    fn save(&self, held: &HeldKeys) -> Result<(), MasterKeyStartError> {
        let file = KeyFile {
            format: KEY_FILE_FORMAT,
            current: held.current.to_string(),
            keys: held
                .keys
                .iter()
                .map(|(id, (key, created_unix))| KeyEntry {
                    id: id.to_string(),
                    created_unix: *created_unix,
                    secret: hex(key.secret_bytes()),
                })
                .collect(),
        };
        let text = serde_json::to_string(&file).expect("a key file is serializable");
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|error| io_error(parent, error))?;
        let name = self
            .path
            .file_name()
            .map_or_else(|| "keys".into(), |name| name.to_string_lossy().into_owned());
        let temporary = parent.join(format!(".{name}.{}.tmp", UuidIds.item_id()));
        let written = (|| -> io::Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(PRIVATE_FILE)
                .open(&temporary)?;
            file.write_all(text.as_bytes())?;
            file.sync_all()
        })();
        if let Err(error) = written {
            let _ = fs::remove_file(&temporary);
            return Err(io_error(&temporary, error));
        }
        let renamed = fs::rename(&temporary, &self.path);
        if let Ok(dir) = fs::File::open(parent) {
            let _ = dir.sync_all();
        }
        renamed.map_err(|error| io_error(&self.path, error))
    }
}

/// Why a master key could not be taken out of the file.
#[derive(Debug)]
pub enum RetireError {
    /// The key is the current one.
    Current,
    /// The file does not hold it.
    Unknown,
    /// The file could not be written.
    Write(MasterKeyStartError),
}

/// A new key file with one master key, current.
fn generated() -> String {
    let id = format!("mk-{}", &UuidIds.item_id().replace('-', "")[..16]);
    let key = MasterKey::generate();
    let file = KeyFile {
        format: KEY_FILE_FORMAT,
        current: id.clone(),
        keys: vec![KeyEntry {
            id,
            created_unix: now_unix(),
            secret: hex(key.secret_bytes()),
        }],
    };
    serde_json::to_string(&file).expect("a key file is serializable")
}

/// Write `text` to a private temporary file beside `path`, then link it to
/// `path`. The link fails when `path` exists, so the first process wins
/// whole and a later one reads the winner's file.
fn place_new(path: &Path, text: &str) -> Result<(), MasterKeyStartError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|error| io_error(parent, error))?;
    let name = path
        .file_name()
        .map_or_else(|| "keys".into(), |name| name.to_string_lossy().into_owned());
    let temporary = parent.join(format!(".{name}.{}.tmp", UuidIds.item_id()));
    let written = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(PRIVATE_FILE)
            .open(&temporary)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()
    })();
    let linked = written.and_then(|()| fs::hard_link(&temporary, path));
    let removed = fs::remove_file(&temporary);
    match linked {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(io_error(path, error)),
    }
    if let Ok(dir) = fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    removed.map_err(|error| io_error(&temporary, error))
}

#[async_trait]
impl MasterKeys for LocalMasterKeys {
    fn refresh(&self) {
        self.follow();
    }

    fn current(&self) -> MasterKeyId {
        self.current_id()
    }

    fn held(&self) -> Vec<MasterKeyId> {
        let held = self.held.read().unwrap_or_else(PoisonError::into_inner);
        let mut ids: Vec<MasterKeyId> = held.keys.keys().cloned().collect();
        ids.sort_by_key(|id| *id != held.current);
        ids
    }

    fn made_unix(&self, id: &MasterKeyId) -> Option<u64> {
        self.held
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys
            .get(id)
            .map(|(_, created_unix)| *created_unix)
    }

    async fn wrap(&self, key: &ContentKey) -> Result<WrappedKey, MasterKeyError> {
        // A new key goes under the master the file names now, never under
        // one an operator has since rotated away from and may destroy.
        self.follow();
        let held = self.held.read().unwrap_or_else(PoisonError::into_inner);
        let (master, _) = held
            .keys
            .get(&held.current)
            .ok_or_else(|| MasterKeyError::Missing(held.current.clone()))?;
        Ok(WrappedKey {
            bytes: master.wrap(key),
            under: held.current.clone(),
        })
    }

    async fn unwrap(&self, wrapped: &WrappedKey) -> Result<ContentKey, MasterKeyError> {
        {
            let held = self.held.read().unwrap_or_else(PoisonError::into_inner);
            if let Some((master, _)) = held.keys.get(&wrapped.under) {
                return master
                    .unwrap(&wrapped.bytes)
                    .map_err(|_| MasterKeyError::Unwrap(wrapped.under.clone()));
            }
        }
        // An operator's rotation may have added the master this key names
        // since the file was read: read it again before giving up.
        let _ = self.reload();
        let held = self.held.read().unwrap_or_else(PoisonError::into_inner);
        let (master, _) = held
            .keys
            .get(&wrapped.under)
            .ok_or_else(|| MasterKeyError::Missing(wrapped.under.clone()))?;
        master
            .unwrap(&wrapped.bytes)
            .map_err(|_| MasterKeyError::Unwrap(wrapped.under.clone()))
    }
}

/// Whether taking the keyring may make the master key file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Making {
    /// A start: the file is made when no tenant holds a key.
    MayMake,
    /// An operator's command: it never makes the file. With no file and no
    /// key anywhere there is nothing sealed to open, and a key asked for
    /// answers that no master key is held.
    Never,
}

/// The keyring of a deployment: its key role and its master keys. A key
/// without its master key stops the caller, by name.
///
/// # Errors
/// What [`key_file`] and [`LocalMasterKeys::open`] refuse with, and a key
/// role that cannot be read.
pub async fn keyring(
    env: &dyn Env,
    data_root: &Path,
    tenants: &[TenantId],
    keys: &Arc<dyn KeyStore>,
    making: Making,
) -> Result<Arc<Keyring>, String> {
    let path = key_file(env, data_root).map_err(|error| error.to_string())?;
    let mut holds = false;
    for tenant in tenants {
        holds |= holds_keys(keys.as_ref(), tenant)
            .await
            .map_err(|error| error.to_string())?;
    }
    let held = if holds { AnyKeys::Some } else { AnyKeys::None };
    let master: Arc<dyn MasterKeys> = match (making, LocalMasterKeys::open_or_absent(&path, held)) {
        (_, Ok(Some(master))) => Arc::new(master),
        (Making::MayMake, Ok(None)) => {
            Arc::new(LocalMasterKeys::open(&path, held).map_err(|error| error.to_string())?)
        }
        (Making::Never, Ok(None)) => Arc::new(NoMasterKeys),
        (_, Err(error)) => return Err(error.to_string()),
    };
    Ok(Arc::new(Keyring::new(Arc::clone(keys), master)))
}

/// The master-key source of a deployment that has none yet: every key it
/// is asked to wrap or unwrap is refused by name.
#[derive(Debug)]
struct NoMasterKeys;

#[async_trait]
impl MasterKeys for NoMasterKeys {
    fn current(&self) -> MasterKeyId {
        MasterKeyId::new("none").expect("a valid master key name")
    }

    async fn wrap(&self, _: &ContentKey) -> Result<WrappedKey, MasterKeyError> {
        Err(MasterKeyError::Missing(self.current()))
    }

    async fn unwrap(&self, wrapped: &WrappedKey) -> Result<ContentKey, MasterKeyError> {
        Err(MasterKeyError::Missing(wrapped.under.clone()))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use engram_data::ports::MasterKeys as _;

    use super::{
        AnyKeys, LocalMasterKeys, MasterKeyId, MasterKeyStartError, RetireError, key_file,
        place_new,
    };

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn the_key_file_sits_beside_the_data_root_unless_named() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let root = dir.path().join("data");
        let beside = key_file(&env(&[]), &root).expect("a place beside the root");
        assert_eq!(beside, dir.path().join("data.keys"), "named after the root");
        let named = dir.path().join("elsewhere.keys");
        let chosen = key_file(
            &env(&[("ENGRAM_MASTER_KEYS", named.to_str().expect("utf-8"))]),
            &root,
        )
        .expect("the named place");
        assert_eq!(chosen, named, "the variable wins");
        let inside = root.join("keys");
        let refused = key_file(
            &env(&[("ENGRAM_MASTER_KEYS", inside.to_str().expect("utf-8"))]),
            &root,
        );
        assert!(
            matches!(refused, Err(MasterKeyStartError::InsideDataRoot { .. })),
            "a file inside the data root is refused: {refused:?}"
        );
    }

    #[test]
    fn a_first_open_makes_one_owner_only_file_and_a_second_reads_it() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("data.keys");
        let first = LocalMasterKeys::open(&path, AnyKeys::None).expect("made");
        let mode = std::os::unix::fs::PermissionsExt::mode(
            &std::fs::metadata(&path)
                .expect("the file is there")
                .permissions(),
        );
        assert_eq!(mode & 0o777, 0o600, "owner only");
        let second = LocalMasterKeys::open(&path, AnyKeys::Some).expect("read back");
        let held = first.listing();
        assert_eq!(held.len(), 1, "one key: {held:?}");
        assert_eq!(held, second.listing(), "the same key");
        assert!(
            held[0].created_unix > 1_700_000_000,
            "made now: {}",
            held[0].created_unix
        );
        let shown = format!("{first:?}");
        assert!(
            shown.contains("data.keys") && shown.contains("held: 1") && !shown.contains("secret"),
            "Debug shows the file and the count, no key: {shown}"
        );
    }

    #[test]
    fn a_rotation_makes_a_new_master_current_and_keeps_the_earlier_one() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("data.keys");
        let keys = LocalMasterKeys::open(&path, AnyKeys::None).expect("made");
        let earlier = keys.current();
        let made = keys.rotate().expect("rotated");
        assert_eq!(keys.current(), made.id, "the new one is current");
        assert_eq!(
            keys.listing()
                .iter()
                .map(|held| held.id.as_str().to_owned())
                .collect::<Vec<_>>(),
            [made.id.as_str().to_owned(), earlier.as_str().to_owned()],
            "the current one first, the earlier one kept"
        );
        let written = LocalMasterKeys::open(&path, AnyKeys::Some).expect("read back");
        assert_eq!(written.current(), made.id, "the file names the new one");
        assert_eq!(written.listing().len(), 2, "both are in the file");
    }

    #[test]
    fn only_an_earlier_master_that_is_held_can_be_retired() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("data.keys");
        let keys = LocalMasterKeys::open(&path, AnyKeys::None).expect("made");
        let earlier = keys.current();
        let made = keys.rotate().expect("rotated");
        assert!(
            matches!(keys.retire(&made.id), Err(RetireError::Current)),
            "the current master cannot go"
        );
        assert!(
            matches!(
                keys.retire(&MasterKeyId::new("mk-nope").expect("a name")),
                Err(RetireError::Unknown)
            ),
            "a name the file does not hold cannot go"
        );
        keys.retire(&earlier).expect("an earlier one goes");
        let written = LocalMasterKeys::open(&path, AnyKeys::Some).expect("read back");
        assert_eq!(written.listing().len(), 1, "one master is left");
        assert_eq!(written.current(), made.id, "the current one is kept");
    }

    /// Two operator commands started from the same file must not drop each
    /// other's master key: the second merges with the file as it now stands.
    #[test]
    fn a_rotation_from_a_stale_handle_keeps_the_master_another_process_added() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("data.keys");
        let first = LocalMasterKeys::open(&path, AnyKeys::None).expect("made");
        let stale = LocalMasterKeys::open(&path, AnyKeys::Some).expect("read");
        let added = first.rotate().expect("rotated");
        let later = stale.rotate().expect("rotated from the stale handle");
        let written = LocalMasterKeys::open(&path, AnyKeys::Some).expect("read back");
        let names: Vec<String> = written
            .listing()
            .into_iter()
            .map(|held| held.id.to_string())
            .collect();
        assert!(
            names.contains(&added.id.to_string()),
            "the first new master stays: {names:?}"
        );
        assert!(
            names.contains(&later.id.to_string()),
            "the second new master is there: {names:?}"
        );
        assert_eq!(
            names.len(),
            3,
            "the first master and both rotations: {names:?}"
        );
        assert_eq!(written.current(), later.id);
    }

    #[test]
    fn a_refresh_takes_in_a_master_another_process_wrote() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("data.keys");
        let serving = LocalMasterKeys::open(&path, AnyKeys::None).expect("made");
        let command = LocalMasterKeys::open(&path, AnyKeys::Some).expect("read");
        let made = command.rotate().expect("rotated");
        assert_ne!(serving.current(), made.id, "the serving process is behind");
        let source: &dyn engram_data::ports::MasterKeys = &serving;
        source.refresh();
        assert_eq!(
            source.current(),
            made.id,
            "a refresh through the port sees the new file"
        );
        assert_eq!(source.made_unix(&made.id), Some(made.created_unix));
        assert_eq!(source.held().len(), 2, "and holds both masters");
    }

    #[test]
    fn a_wrap_after_another_process_rotated_goes_under_the_new_master() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("data.keys");
        let serving = LocalMasterKeys::open(&path, AnyKeys::None).expect("made");
        let command = LocalMasterKeys::open(&path, AnyKeys::Some).expect("read");
        let made = command.rotate().expect("rotated");
        let wrapped =
            wait(serving.wrap(&engram_data::cipher::ContentKey::generate())).expect("wrapped");
        assert_eq!(
            wrapped.under, made.id,
            "a key made after the rotation is under the new master"
        );
    }

    fn wait<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a runtime")
            .block_on(future)
    }

    #[test]
    fn the_current_key_is_listed_first() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("data.keys");
        let secret = "ab".repeat(32);
        std::fs::write(
            &path,
            format!(
                r#"{{"format":1,"current":"mk-z","keys":[{{"id":"mk-a","created_unix":1,"secret":"{secret}"}},{{"id":"mk-z","created_unix":2,"secret":"{secret}"}}]}}"#
            ),
        )
        .expect("written");
        let keys = LocalMasterKeys::open(&path, AnyKeys::Some).expect("read");
        let names: Vec<String> = keys
            .listing()
            .iter()
            .map(|held| held.id.as_str().to_owned())
            .collect();
        assert_eq!(names, ["mk-z", "mk-a"], "current first");
    }

    #[test]
    fn a_key_file_that_is_there_and_cannot_be_read_is_never_missing() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("data.keys");
        std::fs::create_dir(&path).expect("a directory where the file goes");
        let refused = LocalMasterKeys::open(&path, AnyKeys::Some);
        assert!(
            matches!(&refused, Err(MasterKeyStartError::Io { path: named, .. }) if *named == path),
            "{refused:?}"
        );
    }

    #[test]
    fn a_process_that_loses_the_race_keeps_the_winners_file() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("data.keys");
        std::fs::write(&path, "the winner").expect("written");
        place_new(&path, "the loser").expect("losing is not an error");
        assert_eq!(
            std::fs::read_to_string(&path).expect("there"),
            "the winner",
            "the winner's file is kept"
        );
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .expect("listed")
            .map(|entry| entry.expect("an entry").file_name())
            .collect();
        assert_eq!(left.len(), 1, "no temporary file is left: {left:?}");
    }

    #[test]
    fn a_key_file_that_cannot_be_written_names_the_key_file() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("a temporary directory");
        let shut = dir.path().join("shut");
        std::fs::create_dir(&shut).expect("made");
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o500)).expect("shut");
        let path = shut.join("data.keys");
        let refused = LocalMasterKeys::open(&path, AnyKeys::None);
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o700)).expect("opened");
        assert!(
            matches!(&refused, Err(MasterKeyStartError::Io { path: named, .. }) if *named == path),
            "{refused:?}"
        );
    }

    #[test]
    fn each_refusal_says_what_it_is() {
        let path = std::path::PathBuf::from("/somewhere/data.keys");
        let said = |error: MasterKeyStartError| error.to_string();
        assert!(
            said(MasterKeyStartError::Missing { path: path.clone() })
                .starts_with("MasterKeyMissing")
        );
        assert!(
            said(MasterKeyStartError::Unreadable {
                path: path.clone(),
                reason: "why".to_owned()
            })
            .contains("left as it is")
        );
        assert!(
            said(MasterKeyStartError::InsideDataRoot { path: path.clone() })
                .contains("inside the data root")
        );
        assert!(
            said(MasterKeyStartError::NoPlace {
                data_root: path.clone()
            })
            .contains("ENGRAM_MASTER_KEYS")
        );
        let io = MasterKeyStartError::Io {
            path,
            error: std::io::Error::other("the disk"),
        };
        assert!(
            std::error::Error::source(&io).is_some(),
            "the cause is kept"
        );
        assert!(said(io).contains("the disk"));
    }

    #[test]
    fn no_file_with_keys_present_is_missing_and_makes_nothing() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("data.keys");
        let refused = LocalMasterKeys::open(&path, AnyKeys::Some);
        assert!(
            matches!(refused, Err(MasterKeyStartError::Missing { .. })),
            "{refused:?}"
        );
        assert!(!path.exists(), "no file was generated");
    }

    #[test]
    fn an_unreadable_file_is_refused_and_left_as_it_is() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("data.keys");
        std::fs::write(&path, b"not a key file").expect("written");
        let refused = LocalMasterKeys::open(&path, AnyKeys::None);
        assert!(
            matches!(refused, Err(MasterKeyStartError::Unreadable { .. })),
            "{refused:?}"
        );
        assert_eq!(
            std::fs::read(&path).expect("still there"),
            b"not a key file",
            "untouched"
        );
    }
}
