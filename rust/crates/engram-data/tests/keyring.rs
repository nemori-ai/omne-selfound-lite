//! The keyring: the one place the data plane takes keys from.
//!
//! Property guarded: a key that was never made is a named failure, never an
//! erasure; a destroyed key answers with the erasure's position; the
//! tenant's key is made once and the same key comes back, from the cache
//! and from a keyring started afresh over the same key role; a key wrapped
//! by a master key the source does not hold is named as such; the census
//! counts live keys per master key and destroyed ones.
//!
//! Negative control: a keyring that answered "destroyed" for an absent key
//! (the mistake that turns a lost key into a silent erasure) fails
//! `an_absent_key_is_missing_not_erased`.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

mod common;

use std::sync::Arc;

use common::keys::MemKeys;
use common::mem::wait;
use engram_contract::{ItemId, Position, TenantId};
use engram_data::cipher::{ContentKey, MasterKey};
use engram_data::keyring::{Census, Keyring, KeyringError, census};
use engram_data::ports::{
    KeyState, KeyStore, KeySubject, MasterKeyError, MasterKeyId, MasterKeys, WrappedKey,
};

fn tenant() -> TenantId {
    TenantId::try_from("tenant-a").unwrap()
}

fn item(name: &str) -> KeySubject {
    KeySubject::Item(ItemId::try_from(name).unwrap())
}

/// A master-key source with one key, named as asked.
struct Source {
    id: MasterKeyId,
    key: MasterKey,
}

impl Source {
    fn named(name: &str) -> Arc<Self> {
        Arc::new(Self {
            id: MasterKeyId::new(name).unwrap(),
            key: MasterKey::generate(),
        })
    }
}

#[async_trait::async_trait]
impl MasterKeys for Source {
    fn current(&self) -> MasterKeyId {
        self.id.clone()
    }

    async fn wrap(&self, key: &ContentKey) -> Result<WrappedKey, MasterKeyError> {
        Ok(WrappedKey {
            bytes: self.key.wrap(key),
            under: self.id.clone(),
        })
    }

    async fn unwrap(&self, wrapped: &WrappedKey) -> Result<ContentKey, MasterKeyError> {
        if wrapped.under != self.id {
            return Err(MasterKeyError::Missing(wrapped.under.clone()));
        }
        self.key
            .unwrap(&wrapped.bytes)
            .map_err(|_| MasterKeyError::Unwrap(wrapped.under.clone()))
    }
}

/// A master-key source that holds several keys: what a rotation leaves
/// behind, and what a report on it has to answer from.
struct Holding {
    current: std::sync::RwLock<MasterKeyId>,
    keys: Vec<(MasterKeyId, MasterKey)>,
    /// What a refresh makes current, when it is there: a source another
    /// process changed underneath a long lived reader.
    after_refresh: Option<MasterKeyId>,
    /// When the first current master was made; no other key's time is kept.
    made_unix: Option<(MasterKeyId, u64)>,
}

impl Holding {
    fn with(current: &str, held: &[&str]) -> Arc<Self> {
        Self::built(current, held, None, None)
    }

    fn built(
        current: &str,
        held: &[&str],
        after_refresh: Option<&str>,
        made_unix: Option<u64>,
    ) -> Arc<Self> {
        Arc::new(Self {
            current: std::sync::RwLock::new(MasterKeyId::new(current).unwrap()),
            keys: held
                .iter()
                .map(|name| (MasterKeyId::new(name).unwrap(), MasterKey::generate()))
                .collect(),
            after_refresh: after_refresh.map(|name| MasterKeyId::new(name).unwrap()),
            made_unix: made_unix.map(|at| (MasterKeyId::new(current).unwrap(), at)),
        })
    }

    fn now(&self) -> MasterKeyId {
        self.current.read().unwrap().clone()
    }

    fn key(&self, id: &MasterKeyId) -> Option<&MasterKey> {
        self.keys
            .iter()
            .find_map(|(held, key)| (held == id).then_some(key))
    }

    /// `key` wrapped by the master named `under`, current or not.
    fn wrap_under(&self, under: &str, key: &ContentKey) -> WrappedKey {
        let id = MasterKeyId::new(under).unwrap();
        WrappedKey {
            bytes: self.key(&id).unwrap().wrap(key),
            under: id,
        }
    }
}

#[async_trait::async_trait]
impl MasterKeys for Holding {
    fn current(&self) -> MasterKeyId {
        self.now()
    }

    fn held(&self) -> Vec<MasterKeyId> {
        self.keys.iter().map(|(id, _)| id.clone()).collect()
    }

    fn made_unix(&self, id: &MasterKeyId) -> Option<u64> {
        self.made_unix
            .as_ref()
            .and_then(|(made, at)| (made == id).then_some(*at))
    }

    fn refresh(&self) {
        if let Some(next) = &self.after_refresh {
            *self.current.write().unwrap() = next.clone();
        }
    }

    async fn wrap(&self, key: &ContentKey) -> Result<WrappedKey, MasterKeyError> {
        let current = self.now();
        let master = self
            .key(&current)
            .ok_or_else(|| MasterKeyError::Missing(current.clone()))?;
        Ok(WrappedKey {
            bytes: master.wrap(key),
            under: current,
        })
    }

    async fn unwrap(&self, wrapped: &WrappedKey) -> Result<ContentKey, MasterKeyError> {
        self.key(&wrapped.under)
            .ok_or_else(|| MasterKeyError::Missing(wrapped.under.clone()))?
            .unwrap(&wrapped.bytes)
            .map_err(|_| MasterKeyError::Unwrap(wrapped.under.clone()))
    }
}

/// Two keys are the same key: each wraps the same bytes the same way.
fn same(one: &ContentKey, other: &ContentKey, source: &Source) -> bool {
    source.key.wrap(one) == source.key.wrap(other)
}

#[test]
fn the_tenant_key_is_made_once_and_comes_back() {
    let keys = Arc::new(MemKeys::default());
    let source = Source::named("mk-a");
    let keyring = Keyring::new(Arc::<MemKeys>::clone(&keys), Arc::<Source>::clone(&source));
    let made = wait(keyring.ensure_tenant_key(&tenant())).unwrap();
    let again = wait(keyring.ensure_tenant_key(&tenant())).unwrap();
    assert!(same(&made, &again, &source), "the cache gives the same key");
    let fresh = Keyring::new(Arc::<MemKeys>::clone(&keys), Arc::<Source>::clone(&source));
    let reread = wait(fresh.ensure_tenant_key(&tenant())).unwrap();
    assert!(
        same(&made, &reread, &source),
        "a fresh keyring reads the same key"
    );
    let held = wait(keys.scan(&tenant(), None, 10)).unwrap();
    assert_eq!(held.len(), 1, "one key was made: {held:?}");
}

#[test]
fn an_absent_key_is_missing_not_erased() {
    let keyring = Keyring::new(Arc::new(MemKeys::default()), Source::named("mk-a"));
    let missing = wait(keyring.content_key(&tenant(), &item("never-made")));
    assert!(
        matches!(&missing, Err(KeyringError::Missing(subject)) if *subject == item("never-made")),
        "{missing:?}"
    );
}

#[test]
fn a_destroyed_key_answers_with_the_erasure() {
    let keys = Arc::new(MemKeys::default());
    let keyring = Keyring::new(Arc::<MemKeys>::clone(&keys), Source::named("mk-a"));
    wait(keys.destroy(
        &tenant(),
        &[item("gone"), KeySubject::Tenant],
        Position::from(7),
    ))
    .unwrap();
    let gone = wait(keyring.content_key(&tenant(), &item("gone")));
    assert!(
        matches!(&gone, Err(KeyringError::Destroyed { at, .. }) if at.0 == 7),
        "{gone:?}"
    );
    let tenant_key = wait(keyring.ensure_tenant_key(&tenant()));
    assert!(
        matches!(&tenant_key, Err(KeyringError::Destroyed { .. })),
        "a destroyed tenant key is not made again: {tenant_key:?}"
    );
}

#[test]
fn a_key_under_a_master_the_source_does_not_hold_is_named() {
    let keys = Arc::new(MemKeys::default());
    let first = Keyring::new(Arc::<MemKeys>::clone(&keys), Source::named("mk-a"));
    wait(first.ensure_tenant_key(&tenant())).unwrap();
    let other = Keyring::new(Arc::<MemKeys>::clone(&keys), Source::named("mk-b"));
    let refused = wait(other.ensure_tenant_key(&tenant()));
    assert!(
        matches!(&refused, Err(KeyringError::MasterMissing(master)) if master.as_str() == "mk-a"),
        "{refused:?}"
    );
    let said = refused.unwrap_err().to_string();
    assert!(said.starts_with("MasterKeyMissing"), "{said}");
}

#[test]
fn a_live_key_is_unwrapped_for_a_reader() {
    let keys = Arc::new(MemKeys::default());
    let source = Source::named("mk-a");
    let key = ContentKey::generate();
    let wrapped = wait(source.wrap(&key)).unwrap();
    wait(keys.make(&tenant(), &[(item("one"), wrapped)])).unwrap();
    let keyring = Keyring::new(Arc::<MemKeys>::clone(&keys), Arc::<Source>::clone(&source));
    let read = wait(keyring.content_key(&tenant(), &item("one"))).unwrap();
    assert!(
        same(&read, &key, &source),
        "the reader gets the key that was made"
    );
}

#[test]
fn the_census_counts_keys_per_master_and_destroyed() {
    let keys = Arc::new(MemKeys::default());
    let wrapped = |fill: u8, under: &str| WrappedKey {
        bytes: vec![fill; 40],
        under: MasterKeyId::new(under).unwrap(),
    };
    let mut group: Vec<(KeySubject, WrappedKey)> = (0..300)
        .map(|index| (item(&format!("a-{index:03}")), wrapped(1, "mk-a")))
        .collect();
    group.push((item("b-1"), wrapped(2, "mk-b")));
    wait(keys.make(&tenant(), &group)).unwrap();
    wait(keys.destroy(
        &tenant(),
        &[item("a-000"), item("never")],
        Position::from(3),
    ))
    .unwrap();
    let counted = wait(census(keys.as_ref(), &tenant())).unwrap();
    assert_eq!(
        counted,
        Census {
            under: vec![
                (MasterKeyId::new("mk-a").unwrap(), 299),
                (MasterKeyId::new("mk-b").unwrap(), 1)
            ],
            destroyed: 2,
        },
        "300 under mk-a less the destroyed one, one under mk-b, two marks; more than one page"
    );
    assert_eq!(
        wait(keys.get(&tenant(), &item("never"))).unwrap(),
        KeyState::Destroyed {
            at: Position::from(3),
            under: None,
        }
    );
}

/// A key role that counts how often a key is asked for.
#[derive(Default)]
struct Counted {
    keys: MemKeys,
    gets: std::sync::atomic::AtomicUsize,
    asked: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl KeyStore for Counted {
    async fn make(
        &self,
        tenant: &TenantId,
        wanted: &[(KeySubject, WrappedKey)],
    ) -> Result<Vec<WrappedKey>, engram_data::ports::KeyError> {
        self.asked
            .fetch_add(wanted.len(), std::sync::atomic::Ordering::SeqCst);
        self.keys.make(tenant, wanted).await
    }
    async fn get(
        &self,
        tenant: &TenantId,
        subject: &KeySubject,
    ) -> Result<KeyState, engram_data::ports::KeyError> {
        self.gets.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.keys.get(tenant, subject).await
    }
    async fn destroy(
        &self,
        tenant: &TenantId,
        subjects: &[KeySubject],
        at: Position,
    ) -> Result<(), engram_data::ports::KeyError> {
        self.keys.destroy(tenant, subjects, at).await
    }
    async fn mark_destroyed(
        &self,
        tenant: &TenantId,
        subject: &KeySubject,
        at: Position,
        under: Option<&MasterKeyId>,
    ) -> Result<(), engram_data::ports::KeyError> {
        self.keys.mark_destroyed(tenant, subject, at, under).await
    }
    async fn rewrap(
        &self,
        tenant: &TenantId,
        subject: &KeySubject,
        from: &MasterKeyId,
        to: WrappedKey,
    ) -> Result<engram_data::ports::Rewrapped, engram_data::ports::KeyError> {
        self.keys.rewrap(tenant, subject, from, to).await
    }
    async fn scan(
        &self,
        tenant: &TenantId,
        after: Option<&KeySubject>,
        limit: usize,
    ) -> Result<Vec<(KeySubject, KeyState)>, engram_data::ports::KeyError> {
        self.keys.scan(tenant, after, limit).await
    }
}

impl Counted {
    fn gets(&self) -> usize {
        self.gets.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn asked(&self) -> usize {
        self.asked.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// A key once unwrapped is not asked of the key role again, up to the bound
/// the spec declares (4,096 keys); past it, the key kept longest goes first.
/// A keyring without the cache, or with another bound, turns this red.
#[test]
fn unwrapped_keys_are_kept_up_to_the_bound() {
    let counted = Arc::new(Counted::default());
    let source = Source::named("mk-a");
    let keyring = Keyring::new(
        Arc::<Counted>::clone(&counted),
        Arc::<Source>::clone(&source),
    );
    wait(keyring.ensure_tenant_key(&tenant())).unwrap();
    let asked = counted.gets();
    wait(keyring.ensure_tenant_key(&tenant())).unwrap();
    assert_eq!(
        counted.gets(),
        asked,
        "the second request is served from the cache"
    );

    let bound = engram_data::keyring::KEY_CACHE;
    let subjects: Vec<KeySubject> = (0..bound)
        .map(|index| item(&format!("k-{index:05}")))
        .collect();
    let group: Vec<(KeySubject, WrappedKey)> = subjects
        .iter()
        .map(|subject| {
            (
                subject.clone(),
                wait(source.wrap(&ContentKey::generate())).unwrap(),
            )
        })
        .collect();
    wait(counted.make(&tenant(), &group)).unwrap();
    // The tenant's key and `bound` item keys: one more than the bound, so
    // the tenant's key, read first, is the one that goes.
    for subject in &subjects {
        wait(keyring.content_key(&tenant(), subject)).unwrap();
    }
    let before = counted.gets();
    wait(keyring.content_key(&tenant(), &subjects[0])).unwrap();
    wait(keyring.content_key(&tenant(), &subjects[bound - 1])).unwrap();
    assert_eq!(
        counted.gets(),
        before,
        "the latest {bound} keys are all kept"
    );
    wait(keyring.ensure_tenant_key(&tenant())).unwrap();
    assert_eq!(counted.gets(), before + 1, "the key kept longest went");
}

/// A key role that answers one key fewer than it was asked for.
struct Short(Arc<MemKeys>);

#[async_trait::async_trait]
impl KeyStore for Short {
    async fn make(
        &self,
        tenant: &TenantId,
        wanted: &[(KeySubject, WrappedKey)],
    ) -> Result<Vec<WrappedKey>, engram_data::ports::KeyError> {
        let mut answered = self.0.make(tenant, wanted).await?;
        answered.pop();
        Ok(answered)
    }
    async fn get(
        &self,
        tenant: &TenantId,
        subject: &KeySubject,
    ) -> Result<KeyState, engram_data::ports::KeyError> {
        self.0.get(tenant, subject).await
    }
    async fn destroy(
        &self,
        tenant: &TenantId,
        subjects: &[KeySubject],
        at: Position,
    ) -> Result<(), engram_data::ports::KeyError> {
        self.0.destroy(tenant, subjects, at).await
    }
    async fn mark_destroyed(
        &self,
        tenant: &TenantId,
        subject: &KeySubject,
        at: Position,
        under: Option<&MasterKeyId>,
    ) -> Result<(), engram_data::ports::KeyError> {
        self.0.mark_destroyed(tenant, subject, at, under).await
    }
    async fn rewrap(
        &self,
        tenant: &TenantId,
        subject: &KeySubject,
        from: &MasterKeyId,
        to: WrappedKey,
    ) -> Result<engram_data::ports::Rewrapped, engram_data::ports::KeyError> {
        self.0.rewrap(tenant, subject, from, to).await
    }
    async fn scan(
        &self,
        tenant: &TenantId,
        after: Option<&KeySubject>,
        limit: usize,
    ) -> Result<Vec<(KeySubject, KeyState)>, engram_data::ports::KeyError> {
        self.0.scan(tenant, after, limit).await
    }
}

/// A key role that answers fewer keys than a group asked for is named, not
/// zipped short and left to fail later at sealing.
#[test]
fn a_short_group_reply_is_a_named_corrupt_store() {
    let keys = Arc::new(MemKeys::default());
    let source: Arc<dyn MasterKeys> = Source::named("mk-a");
    let keyring = Keyring::new(Arc::new(Short(Arc::clone(&keys))), Arc::clone(&source));
    let refused = wait(keyring.keys(&tenant(), &[item("i1"), item("i2")])).unwrap_err();
    match refused {
        KeyringError::Store(engram_data::ports::KeyError::Corrupt(message)) => {
            assert!(message.contains("answered 1 of 2"), "{message}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn whether_a_tenant_holds_keys_is_told_without_a_master_key() {
    let keys = MemKeys::default();
    assert!(
        !wait(engram_data::keyring::holds_keys(&keys, &tenant())).unwrap(),
        "empty"
    );
    wait(keys.destroy(&tenant(), &[item("gone")], Position::from(1))).unwrap();
    assert!(
        wait(engram_data::keyring::holds_keys(&keys, &tenant())).unwrap(),
        "a mark counts"
    );
}

#[test]
fn the_keyring_shows_its_master_and_never_a_key() {
    let keyring = Keyring::new(Arc::new(MemKeys::default()), Source::named("mk-shown"));
    wait(keyring.ensure_tenant_key(&tenant())).unwrap();
    let shown = format!("{keyring:?}");
    assert!(
        shown.contains("mk-shown") && shown.contains("cached: 1"),
        "{shown}"
    );
}

#[test]
fn an_erasure_is_permanent_only_once_the_master_that_wrapped_it_is_gone() {
    let keys = Arc::new(MemKeys::default());
    let made = Holding::with("mk-b", &["mk-a", "mk-b"]);
    for (name, under) in [("under-a", "mk-a"), ("under-b", "mk-b")] {
        wait(keys.make(
            &tenant(),
            &[(item(name), made.wrap_under(under, &ContentKey::generate()))],
        ))
        .unwrap();
    }
    wait(keys.destroy(
        &tenant(),
        &[item("under-a"), item("under-b"), item("never")],
        Position::from(9),
    ))
    .unwrap();

    let both = Keyring::new(
        Arc::<MemKeys>::clone(&keys),
        Holding::with("mk-b", &["mk-a", "mk-b"]),
    );
    assert_eq!(
        wait(both.not_permanent(&tenant(), Some(&Position::from(9)))).unwrap(),
        3,
        "both masters are held, and a mark that names none cannot be shown either way"
    );
    let one = Keyring::new(
        Arc::<MemKeys>::clone(&keys),
        Holding::with("mk-b", &["mk-b"]),
    );
    assert_eq!(
        wait(one.not_permanent(&tenant(), Some(&Position::from(9)))).unwrap(),
        2,
        "the mark under mk-a is permanent now; the other two are not"
    );
}

#[test]
fn rewrapping_puts_every_live_key_under_the_current_master_and_leaves_marks() {
    let keys = Arc::new(MemKeys::default());
    let source = Holding::with("mk-b", &["mk-a", "mk-b"]);
    for name in ["one", "two"] {
        wait(keys.make(
            &tenant(),
            &[(
                item(name),
                source.wrap_under("mk-a", &ContentKey::generate()),
            )],
        ))
        .unwrap();
    }
    wait(keys.make(
        &tenant(),
        &[(
            item("gone"),
            source.wrap_under("mk-a", &ContentKey::generate()),
        )],
    ))
    .unwrap();
    wait(keys.destroy(&tenant(), &[item("gone")], Position::from(4))).unwrap();

    let keyring = Keyring::new(Arc::<MemKeys>::clone(&keys), Arc::<Holding>::clone(&source));
    assert_eq!(
        wait(keyring.rewrap_all(&tenant())).unwrap(),
        2,
        "two live keys moved; the mark did not"
    );
    let counted = wait(census(keys.as_ref(), &tenant())).unwrap();
    assert_eq!(
        counted.under,
        vec![(MasterKeyId::new("mk-b").unwrap(), 2)],
        "both items lie under the current master"
    );
    assert_eq!(counted.destroyed, 1, "the mark is kept");
    assert_eq!(
        wait(keys.get(&tenant(), &item("gone"))).unwrap(),
        KeyState::Destroyed {
            at: Position::from(4),
            under: Some(MasterKeyId::new("mk-a").unwrap()),
        },
        "a mark keeps the master that wrapped it: that is what makes it permanent later"
    );
    assert_eq!(
        wait(keyring.rewrap_all(&tenant())).unwrap(),
        0,
        "a second pass has nothing to move"
    );
}

#[test]
fn what_the_source_answers_is_what_the_keyring_reports() {
    let keys = Arc::new(MemKeys::default());
    let source = Holding::built("mk-b", &["mk-a", "mk-b"], Some("mk-c"), Some(1_700_000_000));
    let keyring = Keyring::new(Arc::<MemKeys>::clone(&keys), Arc::<Holding>::clone(&source));
    assert_eq!(keyring.current_master(), MasterKeyId::new("mk-b").unwrap());
    assert_eq!(
        keyring.held_masters(),
        vec![
            MasterKeyId::new("mk-a").unwrap(),
            MasterKeyId::new("mk-b").unwrap()
        ],
        "every master the source holds"
    );
    assert_eq!(
        keyring.rotated_unix(),
        Some(1_700_000_000),
        "when it was made"
    );
    keyring.refresh();
    assert_eq!(
        keyring.current_master(),
        MasterKeyId::new("mk-c").unwrap(),
        "a refresh sees what another process wrote"
    );
    assert_eq!(
        keyring.rotated_unix(),
        None,
        "the new current key's time is known only when the source keeps it for it"
    );
}

#[test]
fn the_marks_are_counted_once_per_erasure_not_once_per_report() {
    let keys = Arc::new(MemKeys::default());
    let source = Holding::with("mk-a", &["mk-a"]);
    let keyring = Keyring::new(Arc::<MemKeys>::clone(&keys), Arc::<Holding>::clone(&source));
    for name in ["one", "two", "three"] {
        wait(keys.make(
            &tenant(),
            &[(
                item(name),
                source.wrap_under("mk-a", &ContentKey::generate()),
            )],
        ))
        .unwrap();
    }
    let before = keys.scans();
    assert_eq!(wait(keyring.not_permanent(&tenant(), None)).unwrap(), 0);
    assert_eq!(keys.scans(), before, "with no erasure the role is not read");

    wait(keys.destroy(&tenant(), &[item("one")], Position::from(5))).unwrap();
    let first = Position::from(5);
    assert_eq!(
        wait(keyring.not_permanent(&tenant(), Some(&first))).unwrap(),
        1
    );
    let counted = keys.scans();
    assert_eq!(
        wait(keyring.not_permanent(&tenant(), Some(&first))).unwrap(),
        1
    );
    assert_eq!(keys.scans(), counted, "a second report reads nothing");

    wait(keys.destroy(&tenant(), &[item("two")], Position::from(8))).unwrap();
    assert_eq!(
        wait(keyring.not_permanent(&tenant(), Some(&Position::from(8)))).unwrap(),
        2,
        "a later erasure is counted"
    );
    assert!(
        keys.scans() > counted,
        "the later erasure made it read again"
    );
}

/// A group of keys larger than the cache keeps the latest ones under the
/// bound and lets the oldest go first.
#[test]
fn a_group_larger_than_the_cache_keeps_the_latest_keys() {
    let counted = Arc::new(Counted::default());
    let source = Source::named("mk-a");
    let keyring = Keyring::new(
        Arc::<Counted>::clone(&counted),
        Arc::<Source>::clone(&source),
    );
    let bound = engram_data::keyring::KEY_CACHE;
    let subjects: Vec<KeySubject> = (0..=bound)
        .map(|index| item(&format!("g-{index:05}")))
        .collect();
    let group: Vec<(KeySubject, WrappedKey)> = subjects
        .iter()
        .map(|subject| {
            (
                subject.clone(),
                wait(source.wrap(&ContentKey::generate())).unwrap(),
            )
        })
        .collect();
    wait(counted.make(&tenant(), &group)).unwrap();
    let made = wait(keyring.keys(&tenant(), &subjects)).unwrap();
    assert!(made.get(&subjects[0]).is_some());
    let before = counted.gets();
    wait(keyring.content_key(&tenant(), &subjects[1])).unwrap();
    assert_eq!(counted.gets(), before, "the next-oldest key is still kept");
    wait(keyring.content_key(&tenant(), &subjects[0])).unwrap();
    assert_eq!(counted.gets(), before + 1, "only the oldest key went");
}

/// A group that names one subject twice answers one key.
#[test]
fn a_group_that_names_one_subject_twice_asks_for_it_once() {
    let keys = Arc::new(Counted::default());
    let keyring = Keyring::new(Arc::<Counted>::clone(&keys), Source::named("mk-a"));
    let subject = item("i-once");
    let group = wait(keyring.keys(&tenant(), &[subject.clone(), subject.clone()])).unwrap();
    assert!(group.get(&subject).is_some());
    assert_eq!(
        keys.asked(),
        1,
        "the key role is asked for the subject once, not once per mention"
    );
}
