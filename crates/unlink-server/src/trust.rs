//! Persistent trust record for the paired headset, stored only in per-user
//! protected storage: Windows Credential Manager (DPAPI-protected) or the
//! Linux Secret Service via the `keyring` crate. Nothing here is ever written
//! to the repository, logs or CI artifacts.
//!
//! Headless fallback: a `0600` file in the user's state directory, used only
//! when the operator explicitly sets `UNLINK_STORE=file` (Unix only). It is
//! access-controlled but **not encrypted**; the choice is never made silently.
//! If protected storage is unavailable and the fallback is not requested, the
//! operation fails with guidance instead of degrading.

use std::path::PathBuf;
use std::sync::Mutex;

use thiserror::Error;

use crate::pairing_machine::{PairedOutcome, Secret64};

const SERVICE: &str = "unlink";
const ACCOUNT: &str = "paired-headset";
const MAGIC: &[u8; 4] = b"ULTR";
const VERSION: u8 = 1;
const ENCODED_LEN: usize = 4 + 1 + 32 + 64 + 8;

/// What is remembered about the paired headset.
#[derive(Clone, PartialEq, Eq)]
pub struct TrustRecord {
    pub client_fingerprint: [u8; 32],
    pub streaming_secret: Secret64,
    /// Seconds since the Unix epoch when pairing completed.
    pub paired_at_unix: u64,
}

impl std::fmt::Debug for TrustRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TrustRecord(<redacted>)")
    }
}

impl TrustRecord {
    pub fn from_outcome(outcome: &PairedOutcome, paired_at_unix: u64) -> Self {
        Self {
            client_fingerprint: outcome.client_fingerprint,
            streaming_secret: outcome.streaming_secret.clone(),
            paired_at_unix,
        }
    }

    /// First eight hex digits of the fingerprint: enough to tell two pairings
    /// apart on screen without printing the full identifier.
    pub fn short_fingerprint(&self) -> String {
        self.client_fingerprint[..4]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(ENCODED_LEN);
        out.extend_from_slice(MAGIC);
        out.push(VERSION);
        out.extend_from_slice(&self.client_fingerprint);
        out.extend_from_slice(&self.streaming_secret.0);
        out.extend_from_slice(&self.paired_at_unix.to_le_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, StoreError> {
        if bytes.len() != ENCODED_LEN || &bytes[..4] != MAGIC {
            return Err(StoreError::Corrupt("unrecognized record".into()));
        }
        if bytes[4] != VERSION {
            return Err(StoreError::Corrupt(format!(
                "unsupported record version {}",
                bytes[4]
            )));
        }
        let arr = |r: std::ops::Range<usize>| &bytes[r];
        Ok(Self {
            client_fingerprint: arr(5..37).try_into().expect("32 bytes"),
            streaming_secret: Secret64(arr(37..101).try_into().expect("64 bytes")),
            paired_at_unix: u64::from_le_bytes(arr(101..109).try_into().expect("8 bytes")),
        })
    }
}

#[derive(Debug, Error)]
pub enum StoreError {
    /// Protected storage cannot be used; the message says what to do.
    #[error("{0}")]
    Unavailable(String),
    #[error("stored pairing is unreadable ({0}); run `unlink forget` and pair again")]
    Corrupt(String),
    #[error("credential storage failed: {0}")]
    Io(String),
}

/// Which secret a store slot holds. Each slot is a separate OS credential or file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    /// The paired headset's trust record.
    Trust,
    /// The server's TLS private key.
    ServerKey,
}

impl Slot {
    fn account(self) -> &'static str {
        match self {
            Slot::Trust => ACCOUNT,
            Slot::ServerKey => "server-identity",
        }
    }

    fn file_name(self) -> &'static str {
        match self {
            Slot::Trust => "trust",
            Slot::ServerKey => "identity",
        }
    }
}

/// Raw protected storage for one opaque secret.
pub trait RawStore {
    fn get(&self) -> Result<Option<Vec<u8>>, StoreError>;
    fn put(&self, bytes: &[u8]) -> Result<(), StoreError>;
    /// Returns whether a secret existed.
    fn remove(&self) -> Result<bool, StoreError>;
}

/// Storage for the single paired-headset record.
pub trait SecretStore {
    fn load(&self) -> Result<Option<TrustRecord>, StoreError>;
    fn save(&self, record: &TrustRecord) -> Result<(), StoreError>;
    /// Returns whether a record existed.
    fn delete(&self) -> Result<bool, StoreError>;
}

impl<T: RawStore> SecretStore for T {
    fn load(&self) -> Result<Option<TrustRecord>, StoreError> {
        self.get()?.as_deref().map(TrustRecord::decode).transpose()
    }
    fn save(&self, record: &TrustRecord) -> Result<(), StoreError> {
        self.put(&record.encode())
    }
    fn delete(&self) -> Result<bool, StoreError> {
        self.remove()
    }
}

/// Adapts a boxed raw store into a trust-record store.
pub struct TrustStore(pub Box<dyn RawStore>);

impl std::fmt::Debug for TrustStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TrustStore")
    }
}

impl SecretStore for TrustStore {
    fn load(&self) -> Result<Option<TrustRecord>, StoreError> {
        self.0
            .get()?
            .as_deref()
            .map(TrustRecord::decode)
            .transpose()
    }
    fn save(&self, record: &TrustRecord) -> Result<(), StoreError> {
        self.0.put(&record.encode())
    }
    fn delete(&self) -> Result<bool, StoreError> {
        self.0.remove()
    }
}

/// OS-protected storage.
#[derive(Debug, Default)]
pub struct KeyringStore {
    account: Option<String>,
}

impl KeyringStore {
    /// Use a specific account name (a slot, or a test-only name that never touches a real pairing).
    pub fn with_account(account: impl Into<String>) -> Self {
        Self {
            account: Some(account.into()),
        }
    }

    fn entry(&self) -> Result<keyring::Entry, StoreError> {
        keyring::Entry::new(SERVICE, self.account.as_deref().unwrap_or(ACCOUNT))
            .map_err(map_keyring)
    }
}

fn map_keyring(e: keyring::Error) -> StoreError {
    match e {
        keyring::Error::NoDefaultStore | keyring::Error::NoStorageAccess(_) => StoreError::Unavailable(
            "Protected credential storage is unavailable. On Linux, start a Secret Service provider \
             (for example GNOME Keyring or KWallet) and unlock it. On a headless machine you can \
             opt in to a user-only file with UNLINK_STORE=file; it is not encrypted."
                .into(),
        ),
        other => StoreError::Io(other.to_string()),
    }
}

impl RawStore for KeyringStore {
    fn get(&self) -> Result<Option<Vec<u8>>, StoreError> {
        match self.entry()?.get_secret() {
            Ok(bytes) => Ok(Some(bytes)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(map_keyring(e)),
        }
    }

    fn put(&self, bytes: &[u8]) -> Result<(), StoreError> {
        self.entry()?.set_secret(bytes).map_err(map_keyring)
    }

    fn remove(&self) -> Result<bool, StoreError> {
        match self.entry()?.delete_credential() {
            Ok(()) => Ok(true),
            Err(keyring::Error::NoEntry) => Ok(false),
            Err(e) => Err(map_keyring(e)),
        }
    }
}

/// Opt-in, unencrypted, owner-only file store (Unix).
#[derive(Debug)]
pub struct FileStore {
    #[cfg_attr(not(unix), allow(dead_code))]
    path: PathBuf,
}

impl FileStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// Default location: `$XDG_STATE_HOME/unlink/<slot file>` or `$HOME/.local/state/unlink/<slot file>`.
    pub fn default_path(slot: Slot) -> Option<PathBuf> {
        let base = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))?;
        Some(base.join("unlink").join(slot.file_name()))
    }
}

#[cfg(unix)]
impl RawStore for FileStore {
    fn get(&self) -> Result<Option<Vec<u8>>, StoreError> {
        use std::os::unix::fs::PermissionsExt;
        match std::fs::read(&self.path) {
            Ok(bytes) => {
                let mode = std::fs::metadata(&self.path)
                    .map_err(io)?
                    .permissions()
                    .mode();
                if mode & 0o077 != 0 {
                    return Err(StoreError::Unavailable(format!(
                        "the secret file is accessible to other users (mode {:o}); fix its permissions or run `unlink forget`",
                        mode & 0o777
                    )));
                }
                Ok(Some(bytes))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io(e)),
        }
    }

    fn put(&self, bytes: &[u8]) -> Result<(), StoreError> {
        use std::io::Write;
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        let dir = self
            .path
            .parent()
            .ok_or_else(|| StoreError::Io("no parent directory".into()))?;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(io)?;
        // Write a sibling temp file with owner-only mode, then rename: never a partial or world-readable secret.
        let tmp = self.path.with_extension("tmp");
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(io)?;
        f.write_all(bytes).and_then(|()| f.sync_all()).map_err(io)?;
        std::fs::rename(&tmp, &self.path).map_err(io)
    }

    fn remove(&self) -> Result<bool, StoreError> {
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(io(e)),
        }
    }
}

#[cfg(not(unix))]
impl RawStore for FileStore {
    fn get(&self) -> Result<Option<Vec<u8>>, StoreError> {
        Err(non_unix())
    }
    fn put(&self, _: &[u8]) -> Result<(), StoreError> {
        Err(non_unix())
    }
    fn remove(&self) -> Result<bool, StoreError> {
        Err(non_unix())
    }
}

#[cfg(not(unix))]
fn non_unix() -> StoreError {
    StoreError::Unavailable(
        "UNLINK_STORE=file is only supported on Unix; use the Windows Credential Manager store"
            .into(),
    )
}

#[cfg(unix)]
fn io(e: std::io::Error) -> StoreError {
    StoreError::Io(e.kind().to_string())
}

/// In-memory store for tests and fakes.
#[derive(Debug, Default)]
pub struct MemoryStore {
    slot: Mutex<Option<Vec<u8>>>,
}

impl RawStore for MemoryStore {
    fn get(&self) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(self.slot.lock().expect("lock").clone())
    }
    fn put(&self, bytes: &[u8]) -> Result<(), StoreError> {
        *self.slot.lock().expect("lock") = Some(bytes.to_vec());
        Ok(())
    }
    fn remove(&self) -> Result<bool, StoreError> {
        Ok(self.slot.lock().expect("lock").take().is_some())
    }
}

impl MemoryStore {
    /// Test hook: place raw bytes (for corruption tests).
    pub fn put_raw(&self, bytes: Vec<u8>) {
        *self.slot.lock().expect("lock") = Some(bytes);
    }
}

/// Open the raw store for a slot: protected storage unless the operator
/// explicitly asked for the file fallback.
pub fn open_raw_store(slot: Slot) -> Result<Box<dyn RawStore>, StoreError> {
    match std::env::var("UNLINK_STORE").as_deref() {
        Ok("file") => {
            let path = FileStore::default_path(slot).ok_or_else(|| {
                StoreError::Unavailable(
                    "cannot locate a state directory: set HOME or XDG_STATE_HOME".into(),
                )
            })?;
            Ok(Box::new(FileStore::new(path)))
        }
        Ok("") | Err(_) => Ok(Box::new(KeyringStore::with_account(slot.account()))),
        Ok(other) => Err(StoreError::Unavailable(format!(
            "UNLINK_STORE={other} is not recognized; use `file` or leave it unset"
        ))),
    }
}

/// The trust-record store.
pub fn open_default_store() -> Result<Box<dyn SecretStore>, StoreError> {
    Ok(Box::new(TrustStore(open_raw_store(Slot::Trust)?)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record() -> TrustRecord {
        TrustRecord {
            client_fingerprint: [0xab; 32],
            streaming_secret: Secret64([3; 64]),
            paired_at_unix: 1_700_000_000,
        }
    }

    #[test]
    fn codec_round_trips_and_is_fixed_size() {
        let bytes = record().encode();
        assert_eq!(bytes.len(), ENCODED_LEN);
        assert_eq!(TrustRecord::decode(&bytes).unwrap(), record());
    }

    #[test]
    fn decode_rejects_damage() {
        let good = record().encode();
        for bad in [
            vec![],
            good[..good.len() - 1].to_vec(),
            [good.clone(), vec![0]].concat(),
        ] {
            assert!(matches!(
                TrustRecord::decode(&bad),
                Err(StoreError::Corrupt(_))
            ));
        }
        let mut wrong_magic = good.clone();
        wrong_magic[0] = b'X';
        assert!(TrustRecord::decode(&wrong_magic).is_err());
        let mut wrong_version = good;
        wrong_version[4] = 9;
        assert!(
            matches!(TrustRecord::decode(&wrong_version), Err(StoreError::Corrupt(m)) if m.contains("version"))
        );
    }

    #[test]
    fn debug_and_short_fingerprint_do_not_expose_secrets() {
        let r = record();
        assert_eq!(format!("{r:?}"), "TrustRecord(<redacted>)");
        assert_eq!(r.short_fingerprint(), "abababab");
    }

    #[test]
    fn memory_store_lifecycle_survives_a_simulated_restart() {
        let s = MemoryStore::default();
        assert!(s.load().unwrap().is_none());
        s.save(&record()).unwrap();
        assert_eq!(s.load().unwrap(), Some(record())); // a new process would read the same bytes
        assert!(s.delete().unwrap());
        assert!(!s.delete().unwrap());
        assert!(s.load().unwrap().is_none());
        s.put_raw(vec![1, 2, 3]);
        assert!(matches!(s.load(), Err(StoreError::Corrupt(_))));
        assert!(s.delete().unwrap(), "forget recovers from a corrupt record");
    }

    #[cfg(unix)]
    #[test]
    fn file_store_is_owner_only_atomic_and_rejects_loose_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("unlink-test-{}", std::process::id()));
        let store = FileStore::new(dir.join("nested").join("trust"));
        assert!(store.load().unwrap().is_none());
        store.save(&record()).unwrap();
        assert_eq!(
            std::fs::metadata(&store.path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(store.path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(store.load().unwrap(), Some(record()));
        std::fs::set_permissions(&store.path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(store.load(), Err(StoreError::Unavailable(_))));
        assert!(store.delete().unwrap());
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Exercises the real OS store. Ignored by default (CI runners may lack one);
/// run with `cargo test -p unlink-server -- --ignored os_store`.
#[cfg(test)]
mod os_store_tests {
    use super::*;

    #[test]
    #[ignore = "touches the real OS credential store"]
    fn os_store_round_trip() {
        let store = KeyringStore::with_account(format!("test-{}", std::process::id()));
        let rec = TrustRecord {
            client_fingerprint: [7; 32],
            streaming_secret: Secret64([9; 64]),
            paired_at_unix: 42,
        };
        assert!(store.load().unwrap().is_none());
        store.save(&rec).unwrap();
        assert_eq!(store.load().unwrap(), Some(rec));
        assert!(store.delete().unwrap());
        assert!(!store.delete().unwrap());
        assert!(store.load().unwrap().is_none());
    }
}
