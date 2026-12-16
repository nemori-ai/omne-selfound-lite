//! A master-key source for tests: one fixed master key, the same in every
//! test and never written anywhere. A test that stops a writer and starts
//! another over the same files finds the keys it made still unwrap. Tests
//! that build the data plane on real or in-memory backends take their
//! keyring from here.

use std::sync::Arc;

use async_trait::async_trait;
use engram_data::cipher::{ContentKey, MasterKey};
use engram_data::keyring::Keyring;
use engram_data::ports::{KeyStore, MasterKeyError, MasterKeyId, MasterKeys, WrappedKey};

/// The one fixed master key of the tests.
#[derive(Debug)]
pub struct OneMasterKey {
    id: MasterKeyId,
    key: MasterKey,
}

impl Default for OneMasterKey {
    fn default() -> Self {
        Self {
            id: MasterKeyId::new("mk-test").expect("a valid master key name"),
            key: MasterKey::from_bytes(&[0x5a; 32]).expect("32 bytes"),
        }
    }
}

#[async_trait]
impl MasterKeys for OneMasterKey {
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

/// A keyring over `keys` with a master key of its own.
pub fn keyring(keys: Arc<dyn KeyStore>) -> Arc<Keyring> {
    Arc::new(Keyring::new(keys, Arc::new(OneMasterKey::default())))
}
