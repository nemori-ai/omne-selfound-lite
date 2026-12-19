//! The one place the data plane takes keys from, and the only place the key
//! role and the master-key source are called.
//!
//! A key is asked for by subject. A tenant's key is made when it is absent
//! and the caller may make one (the tenant's writer); any other absence is
//! a named failure, never "erased". The unwrapped key is kept for a while:
//! reading one old version of a text otherwise asks the key role for the
//! same key once per record it replays. The cache is bounded, and a key
//! leaves it by being dropped, which clears its bytes.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};

use engram_contract::{Position, TenantId};

use crate::cipher::ContentKey;
use crate::ports::{
    KeyError, KeyState, KeyStore, KeySubject, MasterKeyError, MasterKeyId, MasterKeys, Rewrapped,
    WrappedKey,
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

/// How many keys one read of the key role takes.
const PAGE: usize = 256;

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
    each_key(keys, tenant, |_, state| match state {
        KeyState::Live(WrappedKey { under, .. }) => {
            match census.under.iter_mut().find(|(master, _)| master == under) {
                Some((_, count)) => *count += 1,
                None => census.under.push((under.clone(), 1)),
            }
        }
        KeyState::Destroyed { .. } => census.destroyed += 1,
        KeyState::Absent => {}
    })
    .await?;
    census.under.sort();
    Ok(census)
}

/// Visit every key the tenant's key role holds, in subject order, a page at
/// a time: what each report on the whole role and the backup read.
///
/// # Errors
/// The key role's failure.
pub async fn each_key(
    keys: &dyn KeyStore,
    tenant: &TenantId,
    mut visit: impl FnMut(&KeySubject, &KeyState),
) -> Result<(), KeyError> {
    let mut after: Option<KeySubject> = None;
    loop {
        let page = keys.scan(tenant, after.as_ref(), PAGE).await?;
        let Some((last, _)) = page.last() else {
            return Ok(());
        };
        after = Some(last.clone());
        for (subject, state) in &page {
            visit(subject, state);
        }
    }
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
    marks: Mutex<HashMap<String, Marks>>,
}

/// A tenant's destruction marks counted by the master that wrapped each
/// key, and the erasure the count was taken after. Marks are made only by
/// erasures, so the count stands until a later erasure is committed.
#[derive(Clone)]
struct Marks {
    after: u64,
    under: Vec<(Option<MasterKeyId>, u64)>,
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
            marks: Mutex::new(HashMap::new()),
        }
    }

    /// The master key new wrappings are made under.
    pub fn current_master(&self) -> MasterKeyId {
        self.master.current()
    }

    /// The master keys the source holds.
    pub fn held_masters(&self) -> Vec<MasterKeyId> {
        self.master.held()
    }

    /// Read the master key source again, for a report to a caller of a
    /// long lived process.
    pub fn refresh(&self) {
        self.master.refresh();
    }

    /// When the current master key was made, when the source keeps the
    /// time: the last rotation, as the description reports it.
    pub fn rotated_unix(&self) -> Option<u64> {
        self.master.made_unix(&self.master.current())
    }

    /// Keys destroyed under a master the source still holds: a backup of
    /// the key role still holds their wrapped bytes by that master, so the
    /// erasure is not permanent until that master is gone. A mark that
    /// names no master counts as not permanent: it cannot be shown either
    /// way.
    ///
    /// `last_erasure` is the position of the tenant's last committed
    /// erasure, as its current state says. With none there are no marks
    /// and the key role is not read. The marks are counted once per
    /// erasure, by reading the whole role, and the count is kept until a
    /// later erasure moves the position; rotating and retiring masters
    /// change which marks count, not the marks.
    ///
    /// # Errors
    /// The key role's failure.
    pub async fn not_permanent(
        &self,
        tenant: &TenantId,
        last_erasure: Option<&Position>,
    ) -> Result<u64, KeyringError> {
        let Some(after) = last_erasure else {
            return Ok(0);
        };
        let name = tenant.to_string();
        let kept = self
            .marks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&name)
            .filter(|marks| marks.after == after.0)
            .cloned();
        let marks = match kept {
            Some(marks) => marks,
            None => self.recount(tenant, after.0).await?,
        };
        let held = self.master.held();
        Ok(marks
            .under
            .iter()
            .filter(|(master, _)| master.as_ref().is_none_or(|master| held.contains(master)))
            .map(|(_, count)| count)
            .sum())
    }

    /// Count the tenant's marks by master, reading the whole key role, and
    /// keep the count as taken after the erasure at `after`.
    async fn recount(&self, tenant: &TenantId, after: u64) -> Result<Marks, KeyError> {
        let mut under: Vec<(Option<MasterKeyId>, u64)> = Vec::new();
        each_key(self.keys.as_ref(), tenant, |_, state| {
            if let KeyState::Destroyed { under: master, .. } = state {
                match under.iter_mut().find(|(held, _)| held == master) {
                    Some((_, count)) => *count += 1,
                    None => under.push((master.clone(), 1)),
                }
            }
        })
        .await?;
        let marks = Marks { after, under };
        self.marks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(tenant.to_string(), marks.clone());
        Ok(marks)
    }

    /// Rewrap every live key not under the current master under it: one
    /// compared replace per key, idempotent, and a run that stops continues
    /// from where it got to. Answers how many it replaced. It pages the role
    /// itself rather than through [`each_key`], because each key it visits
    /// is written back before the next page is read.
    ///
    /// # Errors
    /// [`KeyringError::Store`] when the key role refuses or fails, and
    /// [`KeyringError::Missing`] when a key names a master the source does
    /// not hold.
    pub async fn rewrap_all(&self, tenant: &TenantId) -> Result<u64, KeyringError> {
        let current = self.master.current();
        let mut after: Option<KeySubject> = None;
        let mut done = 0;
        loop {
            let page = self.keys.scan(tenant, after.as_ref(), PAGE).await?;
            let Some((last, _)) = page.last() else {
                break;
            };
            after = Some(last.clone());
            for (subject, state) in &page {
                let KeyState::Live(key) = state else {
                    continue;
                };
                if key.under == current {
                    continue;
                }
                let opened = self.unwrap(tenant, subject, key).await?;
                let to = self.master.wrap(&opened).await?;
                if self.keys.rewrap(tenant, subject, &key.under, to).await? == Rewrapped::Rewrapped
                {
                    done += 1;
                }
            }
        }
        Ok(done)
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
            KeyState::Destroyed { at, .. } => return Err(KeyringError::Destroyed { subject, at }),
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
        let mut wanted: Vec<KeySubject> = Vec::new();
        let mut asked_names: BTreeSet<String> = BTreeSet::new();
        {
            let owner = tenant.to_string();
            let cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
            for subject in subjects {
                let name = subject.name();
                match cache.entries.get(&(owner.clone(), name.clone())) {
                    Some(key) => {
                        found.insert(name, key.copy());
                    }
                    None if asked_names.insert(name) => {
                        wanted.push(subject.clone());
                    }
                    None => {}
                }
            }
        }
        if wanted.is_empty() {
            return Ok(Keys(found));
        }
        // One group on the key role: a key already there stays as it is,
        // an absent one is made, and one destroyed is refused by name. A
        // key kept from before is unwrapped; one made here opens the key
        // made for it.
        let mut offered: Vec<(KeySubject, ContentKey, WrappedKey)> =
            Vec::with_capacity(wanted.len());
        for subject in wanted {
            let key = ContentKey::generate();
            let wrapped = self.master.wrap(&key).await?;
            offered.push((subject, key, wrapped));
        }
        let asked: Vec<(KeySubject, WrappedKey)> = offered
            .iter()
            .map(|(subject, _, wrapped)| (subject.clone(), wrapped.clone()))
            .collect();
        let answered = self
            .keys
            .make(tenant, &asked)
            .await
            .map_err(|error| match error {
                KeyError::Destroyed { subject, at } => KeyringError::Destroyed { subject, at },
                other => KeyringError::Store(other),
            })?;
        if answered.len() != offered.len() {
            return Err(KeyringError::Store(KeyError::Corrupt(format!(
                "the key role answered {} of {} keys",
                answered.len(),
                offered.len()
            ))));
        }
        let mut opened_now: Vec<(KeySubject, ContentKey)> = Vec::with_capacity(offered.len());
        for ((subject, key, wrapped), returned) in offered.into_iter().zip(answered) {
            let opened = if returned == wrapped {
                key
            } else {
                self.master.unwrap(&returned).await?
            };
            found.insert(subject.name(), opened.copy());
            opened_now.push((subject, opened));
        }
        {
            let owner = tenant.to_string();
            let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
            for (subject, opened) in &opened_now {
                let key = (owner.clone(), subject.name());
                if cache.entries.insert(key.clone(), opened.copy()).is_none() {
                    cache.order.push_back(key);
                }
            }
            while cache.entries.len() > KEY_CACHE {
                let Some(oldest) = cache.order.pop_front() else {
                    break;
                };
                cache.entries.remove(&oldest);
            }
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
            KeyState::Destroyed { at, .. } => Err(KeyringError::Destroyed {
                subject: subject.clone(),
                at,
            }),
            KeyState::Absent => Err(KeyringError::Missing(subject.clone())),
        }
    }

    /// `key` wrapped by the current master key, for a key that is kept
    /// outside the key role: the one a key-role backup is sealed under.
    ///
    /// # Errors
    /// The master key source's failure.
    pub async fn wrap_outside(&self, key: &ContentKey) -> Result<WrappedKey, KeyringError> {
        Ok(self.master.wrap(key).await?)
    }

    /// The key `wrapped` holds, for a key kept outside the key role: the
    /// one a key-role backup is sealed under.
    ///
    /// # Errors
    /// [`KeyringError::MasterMissing`] when the source does not hold the
    /// master key that wrapped it; [`KeyringError::MasterUnwrap`] when it
    /// does not unwrap.
    pub async fn unwrap_outside(&self, wrapped: &WrappedKey) -> Result<ContentKey, KeyringError> {
        Ok(self.master.unwrap(wrapped).await?)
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

#[cfg(test)]
mod tests {
    use super::Keys;
    use crate::cipher::ContentKey;
    use crate::ports::KeySubject;
    use engram_contract::ItemId;

    #[test]
    fn keys_debug_names_their_subjects_and_never_the_bytes() {
        let mut keys = Keys::default();
        let subject = KeySubject::Item(ItemId::try_from("0190aaaa-item").unwrap());
        keys.insert(&subject, ContentKey::generate());
        let shown = format!("{keys:?}");
        assert!(
            shown.contains("Keys") && shown.contains("item:0190aaaa-item"),
            "{shown}"
        );
        assert!(!shown.contains("bytes"), "{shown}");
    }
}
