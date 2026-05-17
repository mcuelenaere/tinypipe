//! Smoke test: open the JetKVM clipboard HID interface, drive the handshake,
//! and run the full §5 state machine — including PING/PONG, liveness, and
//! reconnect-on-rebind. Optional `--send-text "..."` emits one CLIPBOARD_WRITE
//! once we're authenticated.
//!
//! Set `RUST_LOG=tinypipe_core=debug,smoke=debug` for verbose tracing.
//!
//! ```text
//! cargo run -p tinypipe-core --example smoke -- \
//!     --token AAAAA-BBBBB-CCCCC-DDDDD-EEEEE-FFFFF-GGGGG-HHHHH-IIIIIB \
//!     --send-text "hello from the agent"
//! ```

use anyhow::{Context, Result};
use clap::Parser;
use crossbeam_channel::unbounded;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use tinypipe_core::{run_blocking, ConnState, RuntimeConfig, RuntimeEvent};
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

    /// If set, send one CLIPBOARD_WRITE with this text after the first
    /// successful handshake.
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

    let (outbound_tx, outbound_rx) = unbounded::<ClipboardWrite>();

    // Side-thread: when we reach Authenticated, fire the one-shot --send-text
    // if requested. We do this from a thread because run_blocking takes the
    // main thread.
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
                        info!(bytes = text.len(), "queued one CLIPBOARD_WRITE");
                        already_sent = true;
                    }
                }
            }
        }
    });

    let mut cfg = RuntimeConfig::new(token);
    cfg.agent_version = args.agent_version;

    // Drop our extra outbound_tx clones inside main so the runtime sees
    // disconnect when the side thread exits / smoke is Ctrl-C'd. (Side
    // thread's clone keeps the channel alive until it exits naturally.)
    info!("starting runtime");
    run_blocking(cfg, outbound_rx, move |evt| match evt {
        RuntimeEvent::StateChanged(s) => {
            info!(?s, "state");
            let _ = state_tx.send(s);
        }
        RuntimeEvent::ClipboardReceived(cw) => {
            for rep in &cw.formats {
                if rep.mime_id == MimeId::TEXT_PLAIN_UTF8 && rep.encoding == Encoding::Identity {
                    if let Ok(s) = std::str::from_utf8(&rep.data) {
                        println!("[clipboard] {s}");
                        continue;
                    }
                }
                info!(
                    mime_id = format!("{:#04x}", rep.mime_id.as_u8()),
                    encoding = format!("{:#04x}", rep.encoding.as_u8()),
                    data_len = rep.data.len(),
                    "received non-text representation; skipping"
                );
            }
        }
        RuntimeEvent::Nack(reason) => {
            warn!(?reason, "NACK from JetKVM");
        }
        RuntimeEvent::Warning(msg) => {
            warn!(msg, "runtime warning");
        }
    });

    // run_blocking returns when outbound_tx is fully dropped — i.e. never, in
    // this example. Keep the variable alive until then.
    drop(outbound_tx);
    Ok(())
}
