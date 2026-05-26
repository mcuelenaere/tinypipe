//! tinypipe Windows binary. Tray icon + native Win32 dialogs via
//! `native-windows-gui`, all driven by the shared `tinypipe-core` `Agent`.
//!
//! The crate is built for Windows targets only. On non-Windows hosts the
//! `windows_impl` module isn't compiled in and `main` just prints an error
//! — this lets `cargo build --workspace` from macOS / Linux succeed for
//! the rest of the tree.

use tracing_subscriber::EnvFilter;

#[cfg(target_os = "windows")]
mod discovery;

#[cfg(target_os = "windows")]
mod windows_impl;

#[cfg(target_os = "windows")]
mod pair_window;

#[cfg(target_os = "windows")]
mod settings_window;

fn main() -> anyhow::Result<()> {
    init_tracing();
    #[cfg(target_os = "windows")]
    {
        windows_impl::run()
    }
    #[cfg(not(target_os = "windows"))]
    {
        eprintln!(
            "tinypipe-windows must be built for a Windows target, e.g.:\n  \
             cargo build -p tinypipe-windows --target x86_64-pc-windows-msvc"
        );
        std::process::exit(1);
    }
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("tinypipe_core=info,tinypipe_windows=info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}
