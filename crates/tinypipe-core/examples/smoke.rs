//! Smoke test for the JetKVM clipboard relay.
//!
//! **Phase-0 stub.** The HID-era engine was deleted to clear the deck for the
//! CDC-NCM migration; the new tokio-based supervisor + discovery + transport
//! land in later phases. This example currently prints "not implemented yet"
//! and exits so `cargo build --workspace` keeps passing while the migration
//! is in progress.
//!
//! When the migration completes, the CLI flags below (`--token`,
//! `--send-text`, `--autostart`, `--forget-token`) come back along with new
//! relay-specific flags like `--target <fe80::…%usb0>`.
//!
//! ```text
//! # First-time pair (token from JetKVM web UI → stored in keychain):
//! cargo run -p tinypipe-core --example smoke -- \
//!     --token AAAAA-BBBBB-CCCCC-DDDDD-...
//!
//! # Subsequent runs reuse the cached token:
//! cargo run -p tinypipe-core --example smoke
//! ```

use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::{Parser, ValueEnum};
use tracing::info;
use tracing_subscriber::EnvFilter;

use tinypipe_core::{autostart, Config};

#[derive(Parser, Debug)]
#[command(name = "smoke", about = "tinypipe relay smoke test (stub)")]
struct Args {
    /// Base32 pairing token from the JetKVM web UI. Stored in the OS
    /// keychain for future runs. (Not wired up to a live connection in the
    /// Phase-0 stub — only the keychain write is exercised.)
    #[arg(long)]
    token: Option<String>,

    /// Placeholder — text injection comes back once the relay state machine
    /// lands (Phase 6).
    #[arg(long)]
    send_text: Option<String>,

    /// Configure autostart-on-login instead of running the agent.
    #[arg(long, value_enum)]
    autostart: Option<AutostartCmd>,

    /// Drop the cached token from the OS keychain and exit.
    #[arg(long)]
    forget_token: bool,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum AutostartCmd {
    Enable,
    Disable,
    Status,
}

fn main() -> ExitCode {
    if let Err(e) = real_main() {
        eprintln!("error: {e:#}");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

fn real_main() -> Result<()> {
    let args = Args::parse();
    init_tracing();

    if let Some(cmd) = args.autostart {
        return handle_autostart(cmd);
    }

    let agent = tinypipe_core::Agent::start();

    if args.forget_token {
        agent.forget_token().context("forget token from keychain")?;
        info!("token cleared from keychain");
        return Ok(());
    }

    if let Some(s) = &args.token {
        agent.submit_token(s).context("submit token to keychain")?;
        info!("token persisted to keychain");
    }

    if args.send_text.is_some() {
        eprintln!(
            "warning: --send-text is currently a no-op; the CDC-NCM relay state machine\n\
             has not landed yet (Phase 6 of the migration plan)."
        );
    }

    let state = agent.state();
    info!(?state, "agent state");
    eprintln!(
        "tinypipe smoke: Agent::start() ran (kind={:?}). Connection logic is\n\
         being rewritten on top of the CDC-NCM TLS-WebSocket relay; rerun once\n\
         Phases 2-6 of the migration plan land.",
        state.kind
    );
    Ok(())
}

fn handle_autostart(cmd: AutostartCmd) -> Result<()> {
    match cmd {
        AutostartCmd::Enable => {
            autostart::enable().context("enable autostart")?;
            let mut cfg = Config::load().unwrap_or_default();
            cfg.autostart = true;
            cfg.save().context("save config")?;
            println!("autostart enabled");
        }
        AutostartCmd::Disable => {
            autostart::disable().context("disable autostart")?;
            let mut cfg = Config::load().unwrap_or_default();
            cfg.autostart = false;
            cfg.save().context("save config")?;
            println!("autostart disabled");
        }
        AutostartCmd::Status => {
            let enabled = autostart::is_enabled().context("read autostart state")?;
            let cfg = Config::load().unwrap_or_default();
            println!(
                "autostart: os={} config={}",
                if enabled { "enabled" } else { "disabled" },
                if cfg.autostart { "enabled" } else { "disabled" }
            );
        }
    }
    Ok(())
}

fn init_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("tinypipe_core=info,smoke=info")),
        )
        .with_writer(std::io::stderr)
        .try_init();
}
