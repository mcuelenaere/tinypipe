//! Per-device secrets in the OS keychain: this agent's Ed25519 key seed for
//! each KVM device, and the pin of that device's relay certificate.
//!
//! Service identifier: `app.tinypipe.token`. Account identifier: the KVM
//! device's `device_id` for the key seed, and [`pin_account`] of it for the
//! relay pin. Both values are 32 raw bytes, stored as their RFC 4648 base32
//! encoding (52 ASCII chars without padding).
//!
//! A device counts as allowed on this computer exactly when its key seed
//! exists — there is no separate allow list.
//!
//! Backend: `keyring-core`'s [`Entry`](keyring_core::Entry) API over one
//! native store crate per platform — macOS legacy Keychain
//! (`apple-native-keyring-store`), Windows Credential Manager
//! (`windows-native-keyring-store`), Secret Service over zbus on Linux
//! (`zbus-secret-service-keyring-store`). The store is installed as the
//! process-wide keyring-core default, lazily, on first use — see
//! [`ensure_default_store`].
//!
//! Keychain-only by design. On Linux this requires a running D-Bus session +
//! a Secret Service provider (gnome-keyring / kwallet). Headless /
//! containerised Linux without one is intentionally unsupported — the
//! alternative (writing the key to disk) would degrade security with no user
//! opt-in.

use std::sync::{Arc, Mutex};

use data_encoding::BASE32_NOPAD;
use keyring_core::CredentialStore;
use thiserror::Error;

/// Length of every stored secret: an Ed25519 seed, or a SHA-256 pin.
pub const SEED_LEN: usize = 32;

/// Default keychain service identifier. Bundled apps may want to override
/// (e.g. `dev.tinypipe.token` for an unsigned dev build vs. the signed prod
/// build) so they don't share secrets.
pub const DEFAULT_SERVICE: &str = "app.tinypipe.token";

/// Account holding `device_id`'s relay pin, next to its key seed. `/` can't
/// appear in a device id (see [`crate::discovery::valid_device_id`]), so the
/// two never collide.
pub fn pin_account(device_id: &str) -> String {
    format!("{device_id}/relay-pin")
}

#[derive(Error, Debug)]
pub enum TokenStoreError {
    #[error("keyring backend: {0}")]
    Backend(#[from] keyring_core::Error),

    #[error("credential store unavailable: {0}")]
    StoreInit(String),

    #[error("nothing stored for {0:?}")]
    NotFound(String),

    #[error("stored secret is not valid base32 ({0})")]
    BadEncoding(&'static str),

    #[error("stored secret decoded to {got} bytes; expected {SEED_LEN}")]
    BadLength { got: usize },
}

/// Persistent 32-byte secrets keyed by account (see the module docs).
pub trait TokenStore {
    fn load(&self, account: &str) -> Result<[u8; SEED_LEN], TokenStoreError>;
    fn store(&self, account: &str, secret: &[u8; SEED_LEN]) -> Result<(), TokenStoreError>;
    fn forget(&self, account: &str) -> Result<(), TokenStoreError>;
}

/// OS-keychain-backed store (Keychain on macOS / Credential Manager on
/// Windows / Secret Service on Linux).
pub struct KeyringStore {
    service: String,
}

impl KeyringStore {
    pub fn new() -> Self {
        Self::with_service(DEFAULT_SERVICE)
    }

    pub fn with_service(service: impl Into<String>) -> Self {
        Self {
            service: service.into(),
        }
    }

    fn entry(&self, account: &str) -> Result<keyring_core::Entry, TokenStoreError> {
        ensure_default_store()?;
        Ok(keyring_core::Entry::new(&self.service, account)?)
    }
}

/// Install the platform credential store as keyring-core's process-wide
/// default, on first use. Failures are NOT cached: if the store can't be
/// opened (e.g. the Secret Service isn't on the session bus yet at login),
/// the next entry operation retries — matching keyring v3's lazy-connect
/// behaviour.
fn ensure_default_store() -> Result<(), TokenStoreError> {
    static INIT: Mutex<()> = Mutex::new(());
    if keyring_core::get_default_store().is_some() {
        return Ok(());
    }
    let _guard = INIT.lock().unwrap();
    // Re-check under the lock: another thread may have won the race.
    if keyring_core::get_default_store().is_some() {
        return Ok(());
    }
    let store = open_platform_store().map_err(|e| TokenStoreError::StoreInit(e.to_string()))?;
    keyring_core::set_default_store(store);
    Ok(())
}

#[cfg(target_os = "macos")]
fn open_platform_store() -> Result<Arc<CredentialStore>, keyring_core::Error> {
    let store: Arc<CredentialStore> = apple_native_keyring_store::keychain::Store::new()?;
    Ok(store)
}

#[cfg(target_os = "windows")]
fn open_platform_store() -> Result<Arc<CredentialStore>, keyring_core::Error> {
    let store: Arc<CredentialStore> = windows_native_keyring_store::Store::new()?;
    Ok(store)
}

#[cfg(target_os = "linux")]
fn open_platform_store() -> Result<Arc<CredentialStore>, keyring_core::Error> {
    let store: Arc<CredentialStore> = zbus_secret_service_keyring_store::Store::new()?;
    Ok(store)
}

impl Default for KeyringStore {
    fn default() -> Self {
        Self::new()
    }
}

impl TokenStore for KeyringStore {
    fn load(&self, account: &str) -> Result<[u8; SEED_LEN], TokenStoreError> {
        let entry = self.entry(account)?;
        let base32 = match entry.get_password() {
            Ok(s) => s,
            Err(keyring_core::Error::NoEntry) => {
                return Err(TokenStoreError::NotFound(account.to_string()))
            }
            Err(e) => return Err(TokenStoreError::Backend(e)),
        };
        let bytes = BASE32_NOPAD
            .decode(base32.trim().as_bytes())
            .map_err(|_| TokenStoreError::BadEncoding("base32 decode failed"))?;
        if bytes.len() != SEED_LEN {
            return Err(TokenStoreError::BadLength { got: bytes.len() });
        }
        let mut out = [0u8; SEED_LEN];
        out.copy_from_slice(&bytes);
        Ok(out)
    }

    fn store(&self, account: &str, secret: &[u8; SEED_LEN]) -> Result<(), TokenStoreError> {
        let entry = self.entry(account)?;
        let base32 = BASE32_NOPAD.encode(secret);
        entry.set_password(&base32)?;
        Ok(())
    }

    fn forget(&self, account: &str) -> Result<(), TokenStoreError> {
        let entry = self.entry(account)?;
        match entry.delete_credential() {
            Ok(()) => Ok(()),
            // Already gone — treat as success.
            Err(keyring_core::Error::NoEntry) => Ok(()),
            Err(e) => Err(TokenStoreError::Backend(e)),
        }
    }
}

/// Pure in-memory store for tests that don't want to touch the real
/// keychain. Behaves identically to the real one except nothing persists
/// across process restarts.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct InMemoryStore {
    inner: Mutex<std::collections::HashMap<String, [u8; SEED_LEN]>>,
}

#[cfg(test)]
impl TokenStore for InMemoryStore {
    fn load(&self, account: &str) -> Result<[u8; SEED_LEN], TokenStoreError> {
        self.inner
            .lock()
            .unwrap()
            .get(account)
            .copied()
            .ok_or_else(|| TokenStoreError::NotFound(account.to_string()))
    }
    fn store(&self, account: &str, secret: &[u8; SEED_LEN]) -> Result<(), TokenStoreError> {
        self.inner
            .lock()
            .unwrap()
            .insert(account.to_string(), *secret);
        Ok(())
    }
    fn forget(&self, account: &str) -> Result<(), TokenStoreError> {
        self.inner.lock().unwrap().remove(account);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_memory_load_after_store_returns_same_bytes() {
        let s = InMemoryStore::default();
        let seed = [0xABu8; SEED_LEN];
        s.store("dev-1", &seed).unwrap();
        assert_eq!(s.load("dev-1").unwrap(), seed);
    }

    #[test]
    fn in_memory_load_unknown_account_returns_not_found() {
        let s = InMemoryStore::default();
        let err = s.load("dev-1").unwrap_err();
        assert!(matches!(err, TokenStoreError::NotFound(_)));
    }

    #[test]
    fn in_memory_forget_is_idempotent() {
        let s = InMemoryStore::default();
        s.forget("missing").unwrap();
        s.store("dev-1", &[0u8; SEED_LEN]).unwrap();
        s.forget("dev-1").unwrap();
        assert!(matches!(
            s.load("dev-1").unwrap_err(),
            TokenStoreError::NotFound(_)
        ));
        s.forget("dev-1").unwrap(); // second forget is also OK
    }
}
