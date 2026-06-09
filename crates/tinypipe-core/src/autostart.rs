//! Cross-platform "launch tinypipe on user login" toggle via the
//! [`auto-launch`] crate.
//!
//! - macOS: AppleScript Login Items (defaults to non-SMAppService for v1; a
//!   later step may layer [`smappservice-rs`] for a polished System Settings →
//!   Login Items entry on macOS 13+).
//! - Linux: an XDG autostart `.desktop` file under `~/.config/autostart/`.
//! - Windows: an entry under `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
//!
//! Always references the **current executable** ([`std::env::current_exe`]) at
//! the moment `enable()` is called. If the binary later moves, the user must
//! re-enable.

use std::env;
use std::path::PathBuf;

use auto_launch::{AutoLaunch, AutoLaunchBuilder, MacOSLaunchMode};
use thiserror::Error;

/// Display name registered with the OS. Shows up in macOS Login Items / Linux
/// autostart entry / Windows Run-key value name.
pub const APP_NAME: &str = "tinypipe";

#[derive(Error, Debug)]
pub enum AutostartError {
    #[error("could not resolve current executable path: {0}")]
    NoExePath(#[from] std::io::Error),

    #[error("executable path is not valid UTF-8: {0:?}")]
    NonUtf8Path(PathBuf),

    #[error("auto-launch backend: {0}")]
    Backend(String),
}

impl From<auto_launch::Error> for AutostartError {
    fn from(e: auto_launch::Error) -> Self {
        AutostartError::Backend(e.to_string())
    }
}

/// Build an [`AutoLaunch`] descriptor pinned to the current executable path,
/// using the cross-platform builder so we don't have to care about each
/// platform's `AutoLaunch::new` signature.
fn descriptor() -> Result<AutoLaunch, AutostartError> {
    let exe = env::current_exe()?;
    let exe_str = exe
        .to_str()
        .ok_or_else(|| AutostartError::NonUtf8Path(exe.clone()))?;
    AutoLaunchBuilder::new()
        .set_app_name(APP_NAME)
        .set_app_path(exe_str)
        // macOS: use a LaunchAgent (persistent, survives reboots) instead of
        // an AppleScript Login Item. auto-launch 0.6 also offers
        // MacOSLaunchMode::SMAppService (macOS 13+) — the polished System
        // Settings entry mentioned in the module docs — if we want it later.
        .set_macos_launch_mode(MacOSLaunchMode::LaunchAgent)
        .set_args(&[] as &[&str])
        .build()
        .map_err(AutostartError::from)
}

/// Register the current executable to start on login. Idempotent — repeated
/// `enable()` calls just refresh the path.
pub fn enable() -> Result<(), AutostartError> {
    descriptor()?.enable()?;
    Ok(())
}

/// Remove the autostart entry, if any. Idempotent.
pub fn disable() -> Result<(), AutostartError> {
    descriptor()?.disable()?;
    Ok(())
}

/// Returns whether the current executable is currently registered to start on
/// login. Note: a `true` here doesn't guarantee that *this* binary is the one
/// the OS will run — the OS only stores a path. If the binary moved, the path
/// is stale; the entry returns `true` but launch fails.
pub fn is_enabled() -> Result<bool, AutostartError> {
    Ok(descriptor()?.is_enabled()?)
}
