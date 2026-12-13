//! The server's TLS identity: generated once, key kept in protected storage.
//!
//! Only the private key is stored; the certificate is regenerated from it at
//! startup, so the certificate's validity window never goes stale and no
//! certificate file exists to leak or mismatch. A stored key that cannot be
//! parsed is an error, not a silent regeneration: replacing the key would
//! change the server's identity to every headset.

use unlink_tls::{IdentityError, ServerIdentity, generate_identity, identity_from_key};

use crate::trust::{RawStore, StoreError};

#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(
        "the stored server key is unreadable; remove it from credential storage to create a new identity (headsets will need to pair again)"
    )]
    CorruptKey,
    #[error("cannot create the server identity: {0}")]
    Create(#[from] IdentityError),
}

/// Rebuild an identity from key bytes already read from storage.
pub fn from_key(pkcs8_der: &[u8], now_unix: i64) -> Result<ServerIdentity, LoadError> {
    identity_from_key(pkcs8_der, now_unix).map_err(|_| LoadError::CorruptKey)
}

/// Load the identity, creating and storing it on first use.
pub fn load_or_create(store: &dyn RawStore, now_unix: i64) -> Result<ServerIdentity, LoadError> {
    match store.get()? {
        Some(der) => identity_from_key(&der, now_unix).map_err(|_| LoadError::CorruptKey),
        None => {
            let generated = generate_identity(now_unix)?;
            store.put(&generated.private_key_pkcs8_der)?;
            Ok(generated.identity)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trust::MemoryStore;

    #[test]
    fn creates_once_then_reuses_the_same_key() {
        let store = MemoryStore::default();
        assert!(store.get().unwrap().is_none());
        let first = load_or_create(&store, 1_700_000_000).unwrap();
        assert!(store.get().unwrap().is_some(), "the key was persisted");
        let second = load_or_create(&store, 1_700_000_000).unwrap();
        assert_eq!(
            first.certificate_der, second.certificate_der,
            "same key, same certificate"
        );
    }

    #[test]
    fn corrupt_key_is_an_error_and_is_left_in_place() {
        let store = MemoryStore::default();
        store.put_raw(vec![1, 2, 3]);
        assert!(matches!(
            load_or_create(&store, 0),
            Err(LoadError::CorruptKey)
        ));
        assert_eq!(
            store.get().unwrap(),
            Some(vec![1, 2, 3]),
            "never overwritten silently"
        );
    }

    #[test]
    fn storage_failure_is_reported() {
        struct Broken;
        impl RawStore for Broken {
            fn get(&self) -> Result<Option<Vec<u8>>, StoreError> {
                Err(StoreError::Unavailable("no keyring".into()))
            }
            fn put(&self, _: &[u8]) -> Result<(), StoreError> {
                Err(StoreError::Unavailable("no keyring".into()))
            }
            fn remove(&self) -> Result<bool, StoreError> {
                Ok(false)
            }
        }
        assert!(matches!(
            load_or_create(&Broken, 0),
            Err(LoadError::Store(_))
        ));
    }
}
