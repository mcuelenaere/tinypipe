//! Smoke test: open the JetKVM clipboard HID interface, drive the handshake,
//! and bridge the OS clipboard bidirectionally. Optional `--send-text "..."`
//! emits one CLIPBOARD_WRITE once we're authenticated (handy for testing
//! without touching the host clipboard).
//!
//! Set `RUST_LOG=tinypipe_core=debug,smoke=debug` for verbose tracing.
//!
//! ```text
//! cargo run -p tinypipe-core --example smoke -- \
//!     --token AAAAA-BBBBB-CCCCC-DDDDD-...
//! ```

use std::sync::Arc;

use anyhow::{Context, Result};
use clap::Parser;
use crossbeam_channel::unbounded;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use tinypipe_core::{run_blocking, ClipboardBridge, ConnState, RuntimeConfig, RuntimeEvent};
use tinypipe_protocol::{
    compression::Encoding,
    decode_token,
    message::{ClipboardWrite, MimeId, Representation},
};

#[derive(Parser, Debug)]
#[command(name = "smoke", about = "tinypipe protocol smoke test")]
struct Args {
    /// Base32 pairing token from the JetKVM web UI (hyphens optional,
    /// case-insensitive).
    #[arg(long)]
    token: String,

    /// If set, also send one CLIPBOARD_WRITE with this text the first time
    /// we reach AUTHENTICATED. Useful for testing without touching the host
    /// clipboard.
    #[arg(long)]
    send_text: Option<String>,

    /// Agent protocol version reported in the HELLO frame.
    #[arg(long, default_value_t = 1)]
    agent_version: u16,
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("tinypipe_core=info,smoke=info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let args = Args::parse();
    let token = decode_token(&args.token).context("decode --token")?;

    let bridge = Arc::new(ClipboardBridge::new().context("open OS clipboard")?);

    let (outbound_tx, outbound_rx) = unbounded::<ClipboardWrite>();

    // Watcher thread: pushes local clipboard changes to the runtime.
    let watcher = bridge
        .spawn_watcher(outbound_tx.clone())
        .context("spawn clipboard watcher")?;
    info!("clipboard watcher running");

    // Side thread to inject --send-text on first AUTHENTICATED transition.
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
                        info!(bytes = text.len(), "queued one --send-text CLIPBOARD_WRITE");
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
    run_blocking(cfg, outbound_rx, move |evt| match evt {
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

    // run_blocking only returns when the caller drops outbound_tx. We keep it
    // alive for the duration of the process; this is reachable only on a
    // future graceful-shutdown path (Ctrl-C handler etc.).
    drop(outbound_tx);
    watcher.stop();
    Ok(())
}
