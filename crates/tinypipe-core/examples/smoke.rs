//! Smoke test: open the JetKVM clipboard HID interface, drive the handshake
//! using a token from `--token`, then loop reading frames until interrupted.
//!
//! Optional `--send-text "..."` emits one CLIPBOARD_WRITE after the handshake.
//! Set `RUST_LOG=tinypipe_core=debug,smoke=debug` for verbose tracing.
//!
//! ```text
//! cargo run -p tinypipe-core --example smoke -- \
//!     --token AAAAA-BBBBB-CCCCC-DDDDD-EEEEE-FFFFF-GGGGG-HHHHH-IIIIIB \
//!     --send-text "hello from the agent"
//! ```

use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use clap::Parser;
use tracing::{debug, info, warn};
use tracing_subscriber::EnvFilter;

use tinypipe_core::{handshake, open_jetkvm};
use tinypipe_protocol::{
    compression::Encoding,
    decode_token, fragment,
    message::{ClipboardWrite, MimeId, Representation},
    Direction, Frame, Opcode, Reassembled, Reassembler,
};

/// Liveness PING cadence — send a PING after this much outbound silence.
const PING_EVERY: Duration = Duration::from_secs(5);
/// Liveness deadline — close the session after this much inbound silence.
const LIVENESS_DEADLINE: Duration = Duration::from_secs(15);
/// Read-poll interval — short enough to service timers, long enough to avoid
/// busy-looping. hidapi `read_timeout` blocks for this long if no frame.
const READ_TIMEOUT_MS: i32 = 500;

#[derive(Parser, Debug)]
#[command(name = "smoke", about = "tinypipe protocol smoke test")]
struct Args {
    /// Base32 pairing token from the JetKVM web UI (hyphens optional,
    /// case-insensitive).
    #[arg(long)]
    token: String,

    /// If set, send one CLIPBOARD_WRITE with this text after the handshake.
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

    let hid = open_jetkvm().context("open JetKVM clipboard HID interface")?;
    info!("HID device opened, starting handshake");

    let (mut session, nonce) =
        handshake(&hid, &token, args.agent_version).context("handshake")?;
    info!(nonce = %hex_short(&nonce), "AUTH established");

    if let Some(text) = &args.send_text {
        send_text(&hid, &mut session, text).context("send CLIPBOARD_WRITE")?;
        info!("CLIPBOARD_WRITE(text/plain;charset=utf-8) sent: {} bytes plaintext", text.len());
    }

    run_loop(&hid, &mut session).context("main loop")
}

fn run_loop(hid: &tinypipe_core::HidConn, session: &mut tinypipe_protocol::Session) -> Result<()> {
    let mut last_outbound = Instant::now();
    let mut last_inbound = Instant::now();
    let mut reassembler = Reassembler::new();

    loop {
        let now = Instant::now();

        // Liveness deadline: peer absent.
        if now.duration_since(last_inbound) > LIVENESS_DEADLINE {
            bail!(
                "liveness deadline expired ({} s without inbound traffic)",
                LIVENESS_DEADLINE.as_secs()
            );
        }

        // Outbound PING cadence.
        if now.duration_since(last_outbound) >= PING_EVERY {
            hid.write_frame(&Frame {
                opcode: Opcode::PING,
                last_fragment: true,
                ack_req: false,
                payload: Vec::new(),
            })?;
            debug!("sent PING");
            last_outbound = Instant::now();
        }

        let frame = match hid.read_frame(READ_TIMEOUT_MS)? {
            Some(f) => f,
            None => continue,
        };
        last_inbound = Instant::now();

        match frame.opcode {
            Opcode::PING => {
                hid.write_frame(&Frame {
                    opcode: Opcode::PONG,
                    last_fragment: true,
                    ack_req: false,
                    payload: Vec::new(),
                })?;
                debug!("PING → PONG");
                last_outbound = Instant::now();
            }
            Opcode::PONG => {
                debug!("PONG");
            }
            Opcode::CLIPBOARD_WRITE | Opcode::ACK | Opcode::NACK => {
                match reassembler.accept(frame)? {
                    Reassembled::Incomplete => {}
                    Reassembled::Complete { opcode, sealed } => {
                        handle_message(session, opcode, &sealed)?;
                    }
                }
            }
            other => {
                warn!(opcode = other.as_byte(), "ignoring unexpected opcode");
            }
        }
    }
}

fn handle_message(
    session: &mut tinypipe_protocol::Session,
    opcode: Opcode,
    sealed: &[u8],
) -> Result<()> {
    let plaintext = session
        .open(Direction::DeviceToHost, opcode, sealed)
        .with_context(|| format!("AEAD-Open opcode={:?}", opcode))?;

    match opcode {
        Opcode::ACK => {
            info!(plaintext_len = plaintext.len(), "received ACK (sealed)");
        }
        Opcode::NACK => {
            let reason = plaintext.first().copied();
            warn!(reason, "received NACK (sealed)");
        }
        Opcode::CLIPBOARD_WRITE => {
            let cw = ClipboardWrite::unmarshal(&plaintext)?;
            for rep in &cw.formats {
                info!(
                    mime_id = format!("{:#04x}", rep.mime_id.as_u8()),
                    encoding = format!("{:#04x}", rep.encoding.as_u8()),
                    data_len = rep.data.len(),
                    "received CLIPBOARD_WRITE format"
                );
                if rep.mime_id == MimeId::TEXT_PLAIN_UTF8
                    && rep.encoding == Encoding::Identity
                    && rep.data.len() < 4096
                {
                    if let Ok(s) = std::str::from_utf8(&rep.data) {
                        println!("[clipboard] {}", s);
                    }
                }
            }
        }
        _ => unreachable!(),
    }
    Ok(())
}

fn send_text(
    hid: &tinypipe_core::HidConn,
    session: &mut tinypipe_protocol::Session,
    text: &str,
) -> Result<()> {
    let cw = ClipboardWrite {
        formats: vec![Representation {
            mime_id: MimeId::TEXT_PLAIN_UTF8,
            mime_literal: String::new(),
            encoding: Encoding::Identity,
            data: text.as_bytes().to_vec(),
        }],
    };
    let plaintext = cw.marshal()?;
    let sealed = session.seal(Direction::HostToDevice, Opcode::CLIPBOARD_WRITE, &plaintext)?;
    for frame in fragment(Opcode::CLIPBOARD_WRITE, &sealed) {
        hid.write_frame(&frame)?;
    }
    Ok(())
}

fn hex_short(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join("")
}
