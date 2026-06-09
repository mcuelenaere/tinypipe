//! Persistent pairing-token storage backed by the OS keychain.
//!
//! Service identifier: `app.tinypipe.token`. Account identifier: the
//! JetKVM device serial (from USB iSerialNumber). The 32 raw token bytes
//! are stored as their RFC 4648 base32 encoding (52 ASCII chars without
//! padding) — same canonical form the JetKVM web UI displays.
//!
//! Backend: `keyring-core`'s [`Entry`](keyring_core::Entry) API over one
//! native store crate per platform — macOS legacy Keychain
//! (`apple-native-keyring-store`), Windows Credential Manager
//! (`windows-native-keyring-store`), Secret Service over zbus on Linux
//! (`zbus-secret-service-keyring-store`). The store is installed as the
//! process-wide keyring-core default, lazily, on first use — see
//! [`ensure_default_store`].
//!
//! Per the v1 scope decision (HID protocol agent plan): keychain-only.
//! On Linux this requires a running D-Bus session + a Secret Service provider
//! (gnome-keyring / kwallet). Headless / containerised Linux without one is
//! intentionally unsupported in v1 — the alternative (writing the 32-byte
//! secret to disk) would degrade security with no user opt-in.

use std::sync::{Arc, Mutex};

use data_encoding::BASE32_NOPAD;
use keyring_core::CredentialStore;
use thiserror::Error;

use tinypipe_protocol::TOKEN_LEN;

/// Default keychain service identifier. Bundled apps may want to override
/// (e.g. `dev.tinypipe.token` for an unsigned dev build vs. the signed prod
/// build) so they don't share secrets.
pub const DEFAULT_SERVICE: &str = "app.tinypipe.token";

/// Account identifier used by the Phase-0 stub before discovery is wired up.
/// Phase 5 (Agent rebuild) rewrites the keychain account to be the JetKVM
/// device id surfaced by `/info`; this constant disappears at that point.
pub const PENDING_SERIAL_PLACEHOLDER: &str = "pending";

#[derive(Error, Debug)]
pub enum TokenStoreError {
    #[error("keyring backend: {0}")]
    Backend(#[from] keyring_core::Error),

    #[error("credential store unavailable: {0}")]
    StoreInit(String),

    #[error("no token stored for device {0:?}")]
    NotFound(String),

    #[error("stored token is not valid base32 ({0})")]
    BadEncoding(&'static str),

    #[error("stored token decoded to {got} bytes; expected {TOKEN_LEN}")]
    BadLength { got: usize },
}

/// Persistent token storage keyed by device serial.
pub trait TokenStore {
    fn load(&self, device_serial: &str) -> Result<[u8; TOKEN_LEN], TokenStoreError>;
    fn store(&self, device_serial: &str, token: &[u8; TOKEN_LEN]) -> Result<(), TokenStoreError>;
    fn forget(&self, device_serial: &str) -> Result<(), TokenStoreError>;
}

/// OS-keychain-backed token store (Keychain on macOS / Credential Manager on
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

    fn entry(&self, device_serial: &str) -> Result<keyring_core::Entry, TokenStoreError> {
        ensure_default_store()?;
        Ok(keyring_core::Entry::new(&self.service, device_serial)?)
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
    fn load(&self, device_serial: &str) -> Result<[u8; TOKEN_LEN], TokenStoreError> {
        let entry = self.entry(device_serial)?;
        let base32 = match entry.get_password() {
            Ok(s) => s,
            Err(keyring_core::Error::NoEntry) => {
                return Err(TokenStoreError::NotFound(device_serial.to_string()))
            }
            Err(e) => return Err(TokenStoreError::Backend(e)),
        };
        let bytes = BASE32_NOPAD
            .decode(base32.trim().as_bytes())
            .map_err(|_| TokenStoreError::BadEncoding("base32 decode failed"))?;
        if bytes.len() != TOKEN_LEN {
            return Err(TokenStoreError::BadLength { got: bytes.len() });
        }
        let mut out = [0u8; TOKEN_LEN];
        out.copy_from_slice(&bytes);
        Ok(out)
    }

    fn store(&self, device_serial: &str, token: &[u8; TOKEN_LEN]) -> Result<(), TokenStoreError> {
        let entry = self.entry(device_serial)?;
        let base32 = BASE32_NOPAD.encode(token);
        entry.set_password(&base32)?;
        Ok(())
    }

    fn forget(&self, device_serial: &str) -> Result<(), TokenStoreError> {
        let entry = self.entry(device_serial)?;
        match entry.delete_credential() {
            Ok(()) => Ok(()),
            // Already gone — treat as success.
            Err(keyring_core::Error::NoEntry) => Ok(()),
            Err(e) => Err(TokenStoreError::Backend(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// Pure in-memory store for use in tests / examples that don't want to
    /// touch the real keychain. Behaves identically to the real one except
    /// nothing persists across process restarts.
    pub struct InMemoryStore {
        inner: Mutex<HashMap<String, [u8; TOKEN_LEN]>>,
    }

    impl InMemoryStore {
        pub fn new() -> Self {
            Self {
                inner: Mutex::new(HashMap::new()),
            }
        }
    }

    impl TokenStore for InMemoryStore {
        fn load(&self, device_serial: &str) -> Result<[u8; TOKEN_LEN], TokenStoreError> {
            self.inner
                .lock()
                .unwrap()
                .get(device_serial)
                .copied()
                .ok_or_else(|| TokenStoreError::NotFound(device_serial.to_string()))
        }
        fn store(
            &self,
            device_serial: &str,
            token: &[u8; TOKEN_LEN],
        ) -> Result<(), TokenStoreError> {
            self.inner
                .lock()
                .unwrap()
                .insert(device_serial.to_string(), *token);
            Ok(())
        }
        fn forget(&self, device_serial: &str) -> Result<(), TokenStoreError> {
            self.inner.lock().unwrap().remove(device_serial);
            Ok(())
        }
    }

    #[test]
    fn in_memory_load_after_store_returns_same_bytes() {
        let s = InMemoryStore::new();
        let token = [0xABu8; TOKEN_LEN];
        s.store("dev-1", &token).unwrap();
        assert_eq!(s.load("dev-1").unwrap(), token);
    }

    #[test]
    fn in_memory_load_unknown_serial_returns_not_found() {
        let s = InMemoryStore::new();
        let err = s.load("dev-1").unwrap_err();
        assert!(matches!(err, TokenStoreError::NotFound(_)));
    }

    #[test]
    fn in_memory_forget_is_idempotent() {
        let s = InMemoryStore::new();
        s.forget("missing").unwrap();
        s.store("dev-1", &[0u8; TOKEN_LEN]).unwrap();
        s.forget("dev-1").unwrap();
        assert!(matches!(
            s.load("dev-1").unwrap_err(),
            TokenStoreError::NotFound(_)
        ));
        s.forget("dev-1").unwrap(); // second forget is also OK
    }

    /// Verify base32 round-trip independent of the keyring backend, so we
    /// catch encoding bugs even when no OS keychain is available (CI).
    #[test]
    fn base32_roundtrip_matches_protocol_decode() {
        let token = [0x42u8; TOKEN_LEN];
        let encoded = BASE32_NOPAD.encode(&token);
        let decoded = BASE32_NOPAD.decode(encoded.as_bytes()).unwrap();
        assert_eq!(decoded, token);
        // Also exercise the protocol crate's decode (hyphens / case).
        let with_hyphens = tinypipe_protocol::format_token_for_display(&encoded);
        let back = tinypipe_protocol::decode_token(&with_hyphens).unwrap();
        assert_eq!(back, token);
    }
}
