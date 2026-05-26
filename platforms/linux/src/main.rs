//! tinypipe Linux binary. GTK4 tray + dialog windows driven by the shared
//! `tinypipe-core` `Agent`.
//!
//! The crate is built for Linux targets only. On non-Linux hosts the
//! `linux_impl` module isn't compiled in and `main` just prints an error
//! — this lets `cargo build --workspace` from macOS / Windows succeed for
//! the rest of the tree.

use tracing_subscriber::EnvFilter;

#[cfg(target_os = "linux")]
mod discovery;

#[cfg(target_os = "linux")]
mod linux_impl;

#[cfg(target_os = "linux")]
mod pair_window;

#[cfg(target_os = "linux")]
mod settings_window;

fn main() -> anyhow::Result<()> {
    init_tracing();
    #[cfg(target_os = "linux")]
    {
        linux_impl::run()
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!(
            "tinypipe-linux must be built on a Linux host (or cross-compiled with a \
             sysroot). On a Linux box: `cargo run -p tinypipe-linux`."
        );
        std::process::exit(1);
    }
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("tinypipe_core=info,tinypipe_linux=info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}
