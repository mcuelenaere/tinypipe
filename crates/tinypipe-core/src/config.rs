//! Persistent configuration (`tinypipe.toml`) under the platform-appropriate
//! config dir. Holds non-secret preferences only — the pairing token lives
//! in the OS keychain (see [`crate::secrets`]).
//!
//! - macOS: `~/Library/Application Support/tinypipe/tinypipe.toml`
//! - Linux: `~/.config/tinypipe/tinypipe.toml` (XDG_CONFIG_HOME-aware)
//! - Windows: `%APPDATA%\tinypipe\tinypipe.toml`

use std::fs;
use std::path::PathBuf;

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use thiserror::Error;

const QUALIFIER: &str = "app";
const ORGANIZATION: &str = "tinypipe";
const APPLICATION: &str = "tinypipe";
const FILE_NAME: &str = "tinypipe.toml";

#[derive(Error, Debug)]
pub enum ConfigError {
    #[error("could not resolve a platform config directory")]
    NoConfigDir,
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("toml deserialize: {0}")]
    De(#[from] toml::de::Error),
    #[error("toml serialize: {0}")]
    Ser(#[from] toml::ser::Error),
}

/// Top-level config struct. Fields are all optional so the file can stay tiny
/// and forward-compatible — adding a new field defaults to `Default::default()`
/// when older config files are read.
#[derive(Clone, Debug, Default, Deserialize, Serialize, Eq, PartialEq)]
#[serde(default)]
pub struct Config {
    /// Whether to launch tinypipe automatically on user login.
    pub autostart: bool,
    /// `tracing` env-filter directive (e.g. `tinypipe_core=debug,smoke=info`).
    /// When `None`, the binary uses its built-in default.
    pub log_filter: Option<String>,
    /// Last-known JetKVM addressing. Populated on first successful pairing;
    /// subsequent launches connect directly here and only re-enumerate on
    /// failure (see [`crate::discovery`]).
    pub device_cache: Option<DeviceCache>,
}

/// Cached JetKVM addressing, persisted across launches.
#[derive(Clone, Debug, Default, Deserialize, Serialize, Eq, PartialEq)]
pub struct DeviceCache {
    /// `device_id` from the discovery beacon. Stable across reboots;
    /// the keychain account + cache key.
    pub device_id: String,
    /// Host-side interface (e.g. `"en7"`).
    pub interface: String,
    /// JetKVM's IPv6 link-local address.
    pub link_local: String,
    /// TCP port the relay listens on (read from the beacon, almost always
    /// `7782` per the spec but we never hard-code).
    #[serde(default = "default_tcp_port")]
    pub tcp_port: u16,
}

fn default_tcp_port() -> u16 {
    7782
}

impl Config {
    /// Locate the config file, creating its parent directory if needed.
    pub fn path() -> Result<PathBuf, ConfigError> {
        let dirs = ProjectDirs::from(QUALIFIER, ORGANIZATION, APPLICATION)
            .ok_or(ConfigError::NoConfigDir)?;
        let dir = dirs.config_dir();
        if !dir.exists() {
            fs::create_dir_all(dir)?;
        }
        Ok(dir.join(FILE_NAME))
    }

    /// Read config from disk. Returns `Config::default()` if the file is
    /// missing (which is the normal first-run state).
    pub fn load() -> Result<Self, ConfigError> {
        let path = Self::path()?;
        match fs::read_to_string(&path) {
            Ok(s) => Ok(toml::from_str(&s)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(ConfigError::Io(e)),
        }
    }

    /// Atomically write the config to disk via a temp file + rename, so a
    /// crash during write never leaves a half-written TOML.
    pub fn save(&self) -> Result<(), ConfigError> {
        let path = Self::path()?;
        let toml_str = toml::to_string_pretty(self)?;
        let tmp = path.with_extension("toml.tmp");
        fs::write(&tmp, toml_str.as_bytes())?;
        fs::rename(&tmp, &path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_all_off() {
        let c = Config::default();
        assert!(!c.autostart);
        assert!(c.log_filter.is_none());
    }

    #[test]
    fn serde_roundtrip_preserves_fields() {
        let c = Config {
            autostart: true,
            log_filter: Some("tinypipe_core=debug".to_string()),
            device_cache: Some(DeviceCache {
                device_id: "abc123".to_string(),
                interface: "en7".to_string(),
                link_local: "fe80::02ab:cdff:fe12:3456".to_string(),
                tcp_port: 7782,
            }),
        };
        let s = toml::to_string_pretty(&c).unwrap();
        let back: Config = toml::from_str(&s).unwrap();
        assert_eq!(back, c);
    }

    #[test]
    fn missing_fields_default_in() {
        // Empty TOML deserializes to Config::default() (serde(default) on all).
        let c: Config = toml::from_str("").unwrap();
        assert_eq!(c, Config::default());
        // Partial TOML keeps unspecified fields as defaults.
        let c: Config = toml::from_str("autostart = true").unwrap();
        assert!(c.autostart);
        assert!(c.log_filter.is_none());
    }

    #[test]
    fn unknown_keys_are_ignored() {
        let c: Config = toml::from_str("autostart = true\nfuture_field = 42").unwrap();
        assert!(c.autostart);
    }
}
