//! The one place the data plane takes keys from, and the only place the key
//! role and the master-key source are called.
//!
//! A key is asked for by subject. A tenant's key is made when it is absent
//! and the caller may make one (the tenant's writer); any other absence is
//! a named failure, never "erased". The unwrapped key is kept for a while:
//! reading one old version of a text otherwise asks the key role for the
//! same key once per record it replays. The cache is bounded, and a key
//! leaves it by being dropped, which clears its bytes.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};

use engram_contract::{Position, TenantId};

use crate::cipher::ContentKey;
use crate::ports::{
    KeyError, KeyState, KeyStore, KeySubject, MasterKeyError, MasterKeyId, MasterKeys, WrappedKey,
};

/// How many unwrapped keys one process keeps. The bound the spec declares.
pub const KEY_CACHE: usize = 4096;

/// Why a key could not be taken.
#[derive(Debug)]
pub enum KeyringError {
    /// No key was ever made for the subject. This is not an erasure: only a
    /// destruction mark says a key was destroyed.
    Missing(KeySubject),
    /// The subject's key was destroyed by the erasure at `at`.
    Destroyed {
        subject: KeySubject,
        at: Position,
    },
    /// The master key that wrapped a key is not held by the source.
    MasterMissing(MasterKeyId),
    /// The wrapped bytes do not unwrap under the master key they name.
    MasterUnwrap(MasterKeyId),
    Store(KeyError),
}

impl std::fmt::Display for KeyringError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing(subject) => {
                write!(f, "KeyMissing: no key was made for {}", subject.name())
            }
            Self::Destroyed { subject, at } => write!(
                f,
                "the key of {} was destroyed by the erasure at position {}",
                subject.name(),
                at.0
            ),
            Self::MasterMissing(master) => write!(
                f,
                "MasterKeyMissing: the master key `{master}` that wraps this tenant's keys is not \
                 held by this deployment"
            ),
            Self::MasterUnwrap(master) => {
                write!(
                    f,
                    "a key names master key `{master}` and does not unwrap under it"
                )
            }
            Self::Store(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for KeyringError {}

impl From<KeyError> for KeyringError {
    fn from(error: KeyError) -> Self {
        Self::Store(error)
    }
}

impl From<MasterKeyError> for KeyringError {
    fn from(error: MasterKeyError) -> Self {
        match error {
            MasterKeyError::Missing(master) => Self::MasterMissing(master),
            MasterKeyError::Unwrap(master) => Self::MasterUnwrap(master),
        }
    }
}

/// The content keys one group of records takes, by subject: what sealing a
/// group gets from one call, so a batch of new items writes its keys once.
#[derive(Default)]
pub struct Keys(BTreeMap<String, ContentKey>);

// The keys are never shown: whose they are is.
impl std::fmt::Debug for Keys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Keys")
            .field(&self.0.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl Keys {
    /// The key that seals `subject`, when it is among these.
    pub fn get(&self, subject: &KeySubject) -> Option<&ContentKey> {
        self.0.get(&subject.name())
    }

    /// Hold `key` as the key of `subject`: for a test that seals records
    /// with keys no key role keeps.
    pub fn insert(&mut self, subject: &KeySubject, key: ContentKey) {
        self.0.insert(subject.name(), key);
    }
}

/// What one tenant's keys are, by the master key that wraps them: for the
/// self-description and for the rotation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Census {
    /// Live keys per master key.
    pub under: Vec<(MasterKeyId, u64)>,
    /// Keys destroyed.
    pub destroyed: u64,
}

/// What the tenant's keys are, by master key: taken from the key role
/// alone, so it is known with or without the master keys.
///
/// # Errors
/// The key role's failure.
pub async fn census(keys: &dyn KeyStore, tenant: &TenantId) -> Result<Census, KeyError> {
    let mut census = Census::default();
    let mut after: Option<KeySubject> = None;
    loop {
        let page = keys.scan(tenant, after.as_ref(), 256).await?;
        let Some((last, _)) = page.last() else {
            break;
        };
        after = Some(last.clone());
        for (_, state) in &page {
            match state {
                KeyState::Live(WrappedKey { under, .. }) => {
                    match census.under.iter_mut().find(|(master, _)| master == under) {
                        Some((_, count)) => *count += 1,
                        None => census.under.push((under.clone(), 1)),
                    }
                }
                KeyState::Destroyed { .. } => census.destroyed += 1,
                KeyState::Absent => {}
            }
        }
    }
    census.under.sort();
    Ok(census)
}

/// Whether the tenant's key role holds anything at all: asked before there
/// is a master key, to decide whether one may be made.
///
/// # Errors
/// The key role's failure.
pub async fn holds_keys(keys: &dyn KeyStore, tenant: &TenantId) -> Result<bool, KeyError> {
    Ok(!keys.scan(tenant, None, 1).await?.is_empty())
}

/// The one place the data plane takes keys from.
pub struct Keyring {
    keys: Arc<dyn KeyStore>,
    master: Arc<dyn MasterKeys>,
    cache: Mutex<Cache>,
}

// The ports are trait objects with no Debug of their own, and the cache
// holds keys, which are never shown.
impl std::fmt::Debug for Keyring {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let cached = self.cache.lock().map_or(0, |cache| cache.entries.len());
        f.debug_struct("Keyring")
            .field("master", &self.master.current())
            .field("cached", &cached)
            .finish_non_exhaustive()
    }
}

#[derive(Default)]
struct Cache {
    entries: HashMap<(String, String), ContentKey>,
    order: VecDeque<(String, String)>,
}

impl Keyring {
    pub fn new(keys: Arc<dyn KeyStore>, master: Arc<dyn MasterKeys>) -> Self {
        Self {
            keys,
            master,
            cache: Mutex::new(Cache::default()),
        }
    }

    /// The tenant's key, made when there is none: what its writer's batches
    /// take. A destroyed key is a refusal, not a new key.
    ///
    /// # Errors
    /// [`KeyringError::Destroyed`] when the key was destroyed;
    /// [`KeyringError::Store`] when the key role refuses or fails.
    pub async fn ensure_tenant_key(&self, tenant: &TenantId) -> Result<ContentKey, KeyringError> {
        let subject = KeySubject::Tenant;
        if let Some(cached) = self.cached(tenant, &subject) {
            return Ok(cached);
        }
        let wrapped = match self.keys.get(tenant, &subject).await? {
            KeyState::Live(key) => key,
            KeyState::Destroyed { at } => return Err(KeyringError::Destroyed { subject, at }),
            KeyState::Absent => {
                let made = self.master.wrap(&ContentKey::generate()).await?;
                let answered = self.keys.make(tenant, &[(subject.clone(), made)]).await?;
                answered.into_iter().next().ok_or_else(|| {
                    KeyringError::Store(KeyError::Corrupt(
                        "a group of one key answered with none".to_owned(),
                    ))
                })?
            }
        };
        self.unwrap(tenant, &subject, &wrapped).await
    }

    /// The keys that seal the parts of the subjects, made when a subject has
    /// none: a group of records that writes an item for the first time makes
    /// its key, in one call on the key role. Only sealing asks for keys this
    /// way; opening never makes one. A destroyed key is a refusal.
    ///
    /// # Errors
    /// [`KeyringError::Destroyed`] for a subject whose key was destroyed;
    /// [`KeyringError::Store`] when the key role refuses or fails.
    pub async fn keys(
        &self,
        tenant: &TenantId,
        subjects: &[KeySubject],
    ) -> Result<Keys, KeyringError> {
        let mut found: BTreeMap<String, ContentKey> = BTreeMap::new();
        let mut wanted: BTreeMap<String, KeySubject> = BTreeMap::new();
        for subject in subjects {
            let name = subject.name();
            match self.cached(tenant, subject) {
                Some(key) => {
                    found.insert(name, key);
                }
                None => {
                    wanted.insert(name, subject.clone());
                }
            }
        }
        let mut missing: Vec<KeySubject> = Vec::new();
        for (name, subject) in wanted {
            match self.keys.get(tenant, &subject).await? {
                KeyState::Live(key) => {
                    let opened = self.unwrap(tenant, &subject, &key).await?;
                    found.insert(name, opened);
                }
                KeyState::Destroyed { at } => return Err(KeyringError::Destroyed { subject, at }),
                KeyState::Absent => missing.push(subject),
            }
        }
        if missing.is_empty() {
            return Ok(Keys(found));
        }
        let mut made: Vec<(KeySubject, WrappedKey)> = Vec::new();
        for subject in missing {
            made.push((subject, self.master.wrap(&ContentKey::generate()).await?));
        }
        let answered = self.keys.make(tenant, &made).await?;
        for ((subject, _), wrapped) in made.into_iter().zip(answered) {
            let opened = self.unwrap(tenant, &subject, &wrapped).await?;
            found.insert(subject.name(), opened);
        }
        Ok(Keys(found))
    }

    /// Destroy the keys of `subjects` for the erasure recorded at `at`,
    /// and forget any of them the cache held. The key role keeps a mark for
    /// each; destroying one again changes nothing.
    ///
    /// # Errors
    /// [`KeyringError::Store`] when the key role refuses or fails.
    pub async fn destroy(
        &self,
        tenant: &TenantId,
        subjects: &[KeySubject],
        at: Position,
    ) -> Result<(), KeyringError> {
        self.keys.destroy(tenant, subjects, at).await?;
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        for subject in subjects {
            let name = (tenant.to_string(), subject.name());
            cache.entries.remove(&name);
        }
        Ok(())
    }

    /// The live key of a subject; no key is made here.
    ///
    /// # Errors
    /// [`KeyringError::Missing`] when the subject has no key;
    /// [`KeyringError::Destroyed`] when its key was destroyed.
    pub async fn content_key(
        &self,
        tenant: &TenantId,
        subject: &KeySubject,
    ) -> Result<ContentKey, KeyringError> {
        if let Some(cached) = self.cached(tenant, subject) {
            return Ok(cached);
        }
        match self.keys.get(tenant, subject).await? {
            KeyState::Live(key) => self.unwrap(tenant, subject, &key).await,
            KeyState::Destroyed { at } => Err(KeyringError::Destroyed {
                subject: subject.clone(),
                at,
            }),
            KeyState::Absent => Err(KeyringError::Missing(subject.clone())),
        }
    }

    async fn unwrap(
        &self,
        tenant: &TenantId,
        subject: &KeySubject,
        wrapped: &WrappedKey,
    ) -> Result<ContentKey, KeyringError> {
        let opened = self.master.unwrap(wrapped).await?;
        self.remember(tenant, subject, &opened);
        Ok(opened)
    }

    fn cached(&self, tenant: &TenantId, subject: &KeySubject) -> Option<ContentKey> {
        let cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        cache
            .entries
            .get(&(tenant.to_string(), subject.name()))
            .map(ContentKey::copy)
    }

    /// Keep `content` for the next use; past the bound, the key kept
    /// longest goes.
    fn remember(&self, tenant: &TenantId, subject: &KeySubject, content: &ContentKey) {
        let key = (tenant.to_string(), subject.name());
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        if cache.entries.insert(key.clone(), content.copy()).is_none() {
            cache.order.push_back(key);
        }
        while cache.entries.len() > KEY_CACHE {
            let Some(oldest) = cache.order.pop_front() else {
                break;
            };
            cache.entries.remove(&oldest);
        }
    }
}
