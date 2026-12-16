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
            at: Position::from(3)
        }
    );
}

/// A key role that counts how often a key is asked for.
#[derive(Default)]
struct Counted {
    keys: MemKeys,
    gets: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl KeyStore for Counted {
    async fn make(
        &self,
        tenant: &TenantId,
        wanted: &[(KeySubject, WrappedKey)],
    ) -> Result<Vec<WrappedKey>, engram_data::ports::KeyError> {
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
