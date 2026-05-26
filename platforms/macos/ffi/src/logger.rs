//! Route Rust `tracing` events into Apple's unified logging system
//! (`os_log` / OSLog), with a live-reloadable filter.
//!
//! The macOS TinypipeApp is an `LSUIElement` (menu-bar / accessory) app
//! — when launched from Finder or Launchpad it has no controlling
//! terminal, so logs written to stdout/stderr disappear. `tinypipe-core`
//! installs a `tracing-subscriber::fmt` subscriber by default that writes
//! to stderr (visible only when launched from the CLI). On macOS we want
//! those events to instead flow into the unified logging system so the
//! user (and we) can read them via:
//!
//! - `Console.app`, filter by `subsystem == app.tinypipe`
//! - `log stream --predicate 'subsystem == "app.tinypipe"'`
//! - `log show --predicate 'subsystem == "app.tinypipe"' --info --last 5m`
//!
//! Install the global subscriber **before** anything that calls into
//! `tinypipe-core`. The core uses `try_init`, so once we've installed
//! ours its no-op call leaves us in charge of all tracing output.
//!
//! The filter is wrapped in a [`tracing_subscriber::reload::Layer`] so
//! the UI can change verbosity at runtime — see [`set_filter`]. The
//! reload handle is stashed in a `OnceLock` set from inside [`install`]'s
//! `Once::call_once`, so it's safe to call `set_filter` any time after
//! the first `install()`.

use std::sync::{Once, OnceLock};

use tracing_oslog::OsLogger;
use tracing_subscriber::filter::EnvFilter;
use tracing_subscriber::prelude::*;
use tracing_subscriber::reload;
use tracing_subscriber::Registry;

/// The os_log subsystem identifier the agent's events show up under.
/// Mirrors the bundle id (`platforms/macos/project.yml`).
const SUBSYSTEM: &str = "app.tinypipe";

/// Default category — the agent is one logical thing from the user's
/// perspective. Per-module categories could come later if log volume
/// makes filtering useful.
const CATEGORY: &str = "agent";

/// Default EnvFilter when neither `RUST_LOG` nor [`set_filter`] supplies
/// one. Mirrored by the Swift `LogLevel.info` case so toggling back to
/// Info in the UI produces the same observable behaviour as a fresh
/// install.
pub const DEFAULT_FILTER: &str = "tinypipe_core=info,tinypipe_macos_ffi=info";

/// Handle for live-reloading the [`EnvFilter`] layer. Set exactly once
/// inside [`install`]'s `Once::call_once`; read by [`set_filter`] to
/// swap in a new filter without restarting the subscriber.
///
/// `S = Registry` because that's the subscriber the filter layer is
/// attached to (`tracing_subscriber::registry().with(filter_layer)…`).
static RELOAD_HANDLE: OnceLock<reload::Handle<EnvFilter, Registry>> = OnceLock::new();

/// Install the os_log-routed `tracing` subscriber. Idempotent — safe
/// to call multiple times; only the first install wins.
///
/// Filter priority:
///
/// 1. `spec_override` if non-empty (Swift passes the persisted UI
///    selection here so the very first log lines from `Agent::start`
///    already come out at the right verbosity).
/// 2. `RUST_LOG` env var (dev escape hatch).
/// 3. [`DEFAULT_FILTER`] (`tinypipe_core=info,tinypipe_macos_ffi=info`).
///
/// A malformed `spec_override` falls back silently to (3) — the
/// subscriber isn't installed yet, so there's nowhere to log the parse
/// error. The visible degradation (logs at default level) is the
/// signal.
///
/// Once installed, the filter can be swapped at runtime via
/// [`set_filter`].
pub fn install(spec_override: &str) {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let initial = if !spec_override.is_empty() {
            EnvFilter::try_new(spec_override).unwrap_or_else(|_| EnvFilter::new(DEFAULT_FILTER))
        } else {
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(DEFAULT_FILTER))
        };
        let (filter_layer, handle) = reload::Layer::new(initial);
        // OnceLock::set inside Once::call_once is guaranteed first-and-
        // only-write, so the Err arm is unreachable; ignore it.
        let _ = RELOAD_HANDLE.set(handle);
        let _ = tracing_subscriber::registry()
            .with(filter_layer)
            .with(OsLogger::new(SUBSYSTEM, CATEGORY))
            .try_init();
    });
}

/// Swap the live `EnvFilter` for a new one parsed from `spec`. Returns
/// `Err(msg)` if the spec doesn't parse or if [`install`] hasn't been
/// called yet — the FFI calls `install` from `AgentHandle::new()` before
/// anything else, so the latter is just defensive.
///
/// `spec` is the standard `tracing-subscriber` directives format, e.g.:
///
/// - `tinypipe_core=debug,tinypipe_macos_ffi=debug` — our crates at debug
/// - `debug,tokio=info,rustls=info` — everything at debug except the loud deps
/// - `trace` — absolutely everything (very noisy)
pub fn set_filter(spec: &str) -> Result<(), String> {
    let filter = EnvFilter::try_new(spec).map_err(|e| format!("bad filter spec: {e}"))?;
    let handle = RELOAD_HANDLE
        .get()
        .ok_or_else(|| "logger not installed yet".to_string())?;
    handle
        .reload(filter)
        .map_err(|e| format!("reload failed: {e}"))
}
