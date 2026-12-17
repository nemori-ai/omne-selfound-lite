//! The reference key role, in memory, and the defects a test can put into
//! it to see the key role's conformance cases notice.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use std::collections::BTreeMap;
use std::sync::Mutex;

use async_trait::async_trait;
use engram_contract::{Position, TenantId};
use engram_data::ports::{
    KeyError, KeyState, KeyStore, KeySubject, MasterKeyId, Rewrapped, WrappedKey,
};

/// One way a key role can break its contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyFault {
    /// Making a key replaces a live one.
    MakeOverwrites,
    /// Making a destroyed key makes it again.
    DestroyedRemade,
    /// Destroying a key forgets it instead of leaving a mark.
    DestroyForgets,
    /// A rewrap replaces a live key whichever master it is under.
    RewrapIgnoresMaster,
}

/// The reference key role: per tenant, a map from subject name to what is
/// held for it, ordered by name.
#[derive(Debug, Default)]
pub(crate) struct MemKeys {
    tenants: Mutex<BTreeMap<String, BTreeMap<String, Held>>>,
    fault: Option<KeyFault>,
    /// How many pages were read: what a reader that should not read the
    /// whole role is held to.
    scans: std::sync::atomic::AtomicUsize,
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

impl MemKeys {
    pub(crate) fn faulty(fault: KeyFault) -> Self {
        Self {
            fault: Some(fault),
            ..Self::default()
        }
    }

    /// How many pages of the role have been read.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn scans(&self) -> usize {
        self.scans.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Remove a subject's key without leaving a destroyed mark, as a
    /// lost key store row would.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn forget(&self, tenant: &TenantId, subject: &KeySubject) {
        self.with(tenant, |held| {
            held.remove(&subject.name());
        });
    }

    fn with<T>(&self, tenant: &TenantId, work: impl FnOnce(&mut BTreeMap<String, Held>) -> T) -> T {
        let mut tenants = self.tenants.lock().unwrap();
        work(tenants.entry(tenant.to_string()).or_default())
    }
}

#[async_trait]
impl KeyStore for MemKeys {
    async fn make(
        &self,
        tenant: &TenantId,
        wanted: &[(KeySubject, WrappedKey)],
    ) -> Result<Vec<WrappedKey>, KeyError> {
        let fault = self.fault;
        self.with(tenant, |held| {
            if fault != Some(KeyFault::DestroyedRemade) {
                for (subject, _) in wanted {
                    if let Some(Held::Destroyed { at, .. }) = held.get(&subject.name()) {
                        return Err(KeyError::Destroyed {
                            subject: subject.clone(),
                            at: Position::from(*at),
                        });
                    }
                }
            }
            let mut made = Vec::with_capacity(wanted.len());
            for (subject, key) in wanted {
                let name = subject.name();
                let keep = matches!(held.get(&name), Some(Held::Live(_)))
                    && fault != Some(KeyFault::MakeOverwrites);
                if !keep {
                    held.insert(name.clone(), Held::Live(key.clone()));
                }
                let Some(Held::Live(now)) = held.get(&name) else {
                    unreachable!("the subject was just made live");
                };
                made.push(now.clone());
            }
            Ok(made)
        })
    }

    async fn get(&self, tenant: &TenantId, subject: &KeySubject) -> Result<KeyState, KeyError> {
        Ok(self.with(tenant, |held| {
            held.get(&subject.name())
                .map_or(KeyState::Absent, Held::state)
        }))
    }

    async fn destroy(
        &self,
        tenant: &TenantId,
        subjects: &[KeySubject],
        at: Position,
    ) -> Result<(), KeyError> {
        let fault = self.fault;
        self.with(tenant, |held| {
            for subject in subjects {
                let name = subject.name();
                if fault == Some(KeyFault::DestroyForgets) {
                    held.remove(&name);
                    continue;
                }
                if !matches!(held.get(&name), Some(Held::Destroyed { .. })) {
                    let under = match held.get(&name) {
                        Some(Held::Live(key)) => Some(key.under.clone()),
                        Some(Held::Destroyed { .. }) | None => None,
                    };
                    held.insert(name, Held::Destroyed { at: at.0, under });
                }
            }
        });
        Ok(())
    }

    async fn mark_destroyed(
        &self,
        tenant: &TenantId,
        subject: &KeySubject,
        at: Position,
        under: Option<&MasterKeyId>,
    ) -> Result<(), KeyError> {
        let fault = self.fault;
        self.with(tenant, |held| {
            let name = subject.name();
            if matches!(held.get(&name), Some(Held::Destroyed { .. })) {
                return;
            }
            let under = if fault == Some(KeyFault::DestroyForgets) {
                None
            } else {
                under.cloned()
            };
            held.insert(name, Held::Destroyed { at: at.0, under });
        });
        Ok(())
    }

    async fn rewrap(
        &self,
        tenant: &TenantId,
        subject: &KeySubject,
        from: &MasterKeyId,
        to: WrappedKey,
    ) -> Result<Rewrapped, KeyError> {
        let fault = self.fault;
        Ok(self.with(tenant, |held| {
            let name = subject.name();
            match held.get(&name) {
                Some(Held::Live(key))
                    if &key.under == from || fault == Some(KeyFault::RewrapIgnoresMaster) =>
                {
                    held.insert(name, Held::Live(to));
                    Rewrapped::Rewrapped
                }
                _ => Rewrapped::Unchanged,
            }
        }))
    }

    async fn scan(
        &self,
        tenant: &TenantId,
        after: Option<&KeySubject>,
        limit: usize,
    ) -> Result<Vec<(KeySubject, KeyState)>, KeyError> {
        self.scans
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let after = after.map(KeySubject::name);
        Ok(self.with(tenant, |held| {
            held.iter()
                .filter(|(name, _)| after.as_ref().is_none_or(|after| *name > after))
                .take(limit)
                .map(|(name, held)| (KeySubject::from_name(name).unwrap(), held.state()))
                .collect()
        }))
    }
}
