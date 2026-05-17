//! Smoke test: open the JetKVM clipboard HID interface, drive the handshake,
//! and bridge the OS clipboard bidirectionally. Caches the pairing token in
//! the OS keychain so subsequent runs don't need `--token`.
//!
//! ```text
//! # First-time pair (token from JetKVM web UI → stored in keychain):
//! cargo run -p tinypipe-core --example smoke -- \
//!     --token AAAAA-BBBBB-CCCCC-DDDDD-...
//!
//! # Subsequent runs reuse the cached token:
//! cargo run -p tinypipe-core --example smoke
//!
//! # Manage autostart:
//! cargo run -p tinypipe-core --example smoke -- --autostart enable
//! cargo run -p tinypipe-core --example smoke -- --autostart status
//! cargo run -p tinypipe-core --example smoke -- --autostart disable
//!
//! # Drop the cached token (e.g. after rotating it on the JetKVM):
//! cargo run -p tinypipe-core --example smoke -- --forget-token
//! ```
//!
//! Set `RUST_LOG=tinypipe_core=debug,smoke=debug` for verbose tracing.

use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use clap::{Parser, ValueEnum};
use crossbeam_channel::unbounded;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use tinypipe_core::{
    autostart, discover_jetkvm, run_blocking, ClipboardBridge, Config, ConnState, JetKvmInfo,
    KeyringStore, RuntimeConfig, RuntimeEvent, RuntimeExitReason, TokenStore, TokenStoreError,
};
use tinypipe_protocol::{
    compression::Encoding,
    decode_token,
    message::{ClipboardWrite, MimeId, Representation},
    TOKEN_LEN,
};

#[derive(Parser, Debug)]
#[command(name = "smoke", about = "tinypipe protocol smoke test")]
struct Args {
    /// Base32 pairing token from the JetKVM web UI. When provided, the token
    /// is stored in the OS keychain (keyed by device serial) for future runs.
    #[arg(long)]
    token: Option<String>,

    /// Also send one CLIPBOARD_WRITE with this text the first time we reach
    /// AUTHENTICATED. Handy for testing without touching the host clipboard.
    #[arg(long)]
    send_text: Option<String>,

    /// Agent protocol version reported in the HELLO frame.
    #[arg(long, default_value_t = 1)]
    agent_version: u16,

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

    // --autostart: act and exit, ignoring everything else.
    if let Some(cmd) = args.autostart {
        return handle_autostart(cmd);
    }

    let store = KeyringStore::new();
    let info = discover_jetkvm().context("discover JetKVM (is it plugged in?)")?;
    info!(
        device.serial = %info.serial,
        device.vid = format!("{:#06x}", info.vendor_id),
        device.pid = format!("{:#06x}", info.product_id),
        "found JetKVM clipboard interface"
    );

    // --forget-token: drop and exit.
    if args.forget_token {
        store
            .forget(&info.serial)
            .context("clear token from keychain")?;
        info!(serial = %info.serial, "token cleared from keychain");
        return Ok(());
    }

    let token = resolve_token(&args, &store, &info)?;

    // Persist token from --token (idempotent — overwrite is fine).
    if args.token.is_some() {
        store
            .store(&info.serial, &token)
            .context("store token in keychain")?;
        info!(serial = %info.serial, "token persisted to keychain");
    }

    let cfg_file = Config::load().context("load config")?;
    info!(autostart = cfg_file.autostart, "config loaded");

    let bridge = Arc::new(ClipboardBridge::new().context("open OS clipboard")?);
    let (outbound_tx, outbound_rx) = unbounded::<ClipboardWrite>();
    let watcher = bridge
        .spawn_watcher(outbound_tx.clone())
        .context("spawn clipboard watcher")?;
    info!("clipboard watcher running");

    // Side thread: inject --send-text on first AUTHENTICATED.
    let (state_tx, state_rx) = unbounded::<ConnState>();
    let send_text = args.send_text.clone();
    let outbound_tx_clone = outbound_tx.clone();
    std::thread::spawn(move || {
        let mut already_sent = false;
        while let Ok(state) = state_rx.recv() {
            if state == ConnState::Authenticated && !already_sent {
                if let Some(text) = &send_text {
                    let cw = ClipboardWrite {
                        formats: vec![Representation {
                            mime_id: MimeId::TEXT_PLAIN_UTF8,
                            mime_literal: String::new(),
                            encoding: Encoding::Identity,
                            data: text.as_bytes().to_vec(),
                        }],
                    };
                    if outbound_tx_clone.send(cw).is_ok() {
                        info!(bytes = text.len(), "queued --send-text CLIPBOARD_WRITE");
                        already_sent = true;
                    }
                }
            }
        }
    });

    let mut cfg = RuntimeConfig::new(token);
    cfg.agent_version = args.agent_version;

    info!("starting runtime");
    let bridge_for_callback = bridge.clone();
    let exit = run_blocking(cfg, outbound_rx, move |evt| match evt {
        RuntimeEvent::StateChanged(s) => {
            info!(?s, "state");
            let _ = state_tx.send(s);
        }
        RuntimeEvent::ClipboardReceived(cw) => {
            if let Err(e) = bridge_for_callback.apply(&cw) {
                warn!(error = %e, "failed to apply inbound clipboard");
            }
        }
        RuntimeEvent::Nack(reason) => {
            warn!(?reason, "NACK from JetKVM");
        }
        RuntimeEvent::Warning(msg) => {
            warn!(msg, "runtime warning");
        }
    });

    drop(outbound_tx);
    watcher.stop();

    match exit {
        RuntimeExitReason::Shutdown => Ok(()),
        RuntimeExitReason::TokenInvalid => {
            // JetKVM rejected the token — the cached value is stale. Clear it
            // so the next run won't infinitely retry the bad token.
            if let Err(e) = store.forget(&info.serial) {
                warn!(error = %e, "failed to clear stale token from keychain");
            } else {
                info!(serial = %info.serial, "cleared stale token from keychain");
            }
            bail!(
                "JetKVM rejected the pairing token (NACK bad-hmac); cleared from keychain.\n\
                 Generate a new token in the JetKVM web UI and rerun with `--token <new>`."
            );
        }
    }
}

fn resolve_token(args: &Args, store: &KeyringStore, info: &JetKvmInfo) -> Result<[u8; TOKEN_LEN]> {
    if let Some(s) = &args.token {
        return decode_token(s).context("decode --token");
    }
    match store.load(&info.serial) {
        Ok(t) => {
            info!(serial = %info.serial, "loaded cached token from keychain");
            Ok(t)
        }
        Err(TokenStoreError::NotFound(_)) => bail!(
            "no token cached for device {:?}. Pair first with `--token <base32>` \
             (use the value from the JetKVM web UI).",
            info.serial
        ),
        Err(e) => Err(anyhow::Error::new(e).context("read token from keychain")),
    }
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
