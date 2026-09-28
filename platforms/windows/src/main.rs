//! tinypipe Windows binary. Tray icon + native Win32 dialogs via
//! `native-windows-gui`, all driven by the shared `tinypipe-core` `Agent`.
//!
//! The crate is built for Windows targets only. On non-Windows hosts the
//! `windows_impl` module isn't compiled in and `main` just prints an error
//! — this lets `cargo build --workspace` from macOS / Linux succeed for
//! the rest of the tree.

#[cfg(target_os = "windows")]
mod discovery;

#[cfg(target_os = "windows")]
mod windows_impl;

#[cfg(target_os = "windows")]
mod pair_window;

#[cfg(target_os = "windows")]
mod settings_window;

fn main() -> anyhow::Result<()> {
    tinypipe_core::init_tracing("tinypipe_core=info,tinypipe_windows=info");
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
