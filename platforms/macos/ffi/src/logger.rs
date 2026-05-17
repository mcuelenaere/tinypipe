//! Route Rust `tracing` events into Apple's unified logging system
//! (`os_log` / OSLog).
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

use std::sync::Once;

use tracing_oslog::OsLogger;
use tracing_subscriber::filter::EnvFilter;
use tracing_subscriber::prelude::*;

/// The os_log subsystem identifier the agent's events show up under.
/// Mirrors the bundle id (`platforms/macos/project.yml`).
const SUBSYSTEM: &str = "app.tinypipe";

/// Default category — the agent is one logical thing from the user's
/// perspective. Per-module categories could come later if log volume
/// makes filtering useful.
const CATEGORY: &str = "agent";

/// Install the os_log-routed `tracing` subscriber. Idempotent — safe
/// to call multiple times; only the first install wins.
///
/// Filter: defaults to `tinypipe_core=info,tinypipe_macos_ffi=info`,
/// overridable via `RUST_LOG` for ad-hoc debugging from a developer
/// shell. Note that for installed `.app` bundles the user typically
/// doesn't set `RUST_LOG`; the default-info level is what they see.
pub fn install() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
            EnvFilter::new("tinypipe_core=info,tinypipe_macos_ffi=info")
        });
        let _ = tracing_subscriber::registry()
            .with(filter)
            .with(OsLogger::new(SUBSYSTEM, CATEGORY))
            .try_init();
    });
}
