//! Smoke test for the JetKVM clipboard relay.
//!
//! ```text
//! # First-time pair (token from JetKVM web UI → stored in OS keychain):
//! cargo run -p tinypipe-core --example smoke -- \
//!     --token AAAAA-BBBBB-CCCCC-DDDDD-...
//!
//! # Subsequent runs reuse the cached token from the keychain.
//! cargo run -p tinypipe-core --example smoke
//!
//! # Skip discovery and point at one specific JetKVM:
//! cargo run -p tinypipe-core --example smoke -- \
//!     --target fe80::02ab:cdff:fe12:3456%en7
//!
//! # Drive a clipboard write through the agent (text, html, or PNG):
//! cargo run -p tinypipe-core --example smoke -- --send-text "hello relay"
//! cargo run -p tinypipe-core --example smoke -- --send-html "<b>x</b>"
//! cargo run -p tinypipe-core --example smoke -- --send-image-png path/to/img.png
//!
//! # Manage autostart:
//! cargo run -p tinypipe-core --example smoke -- --autostart enable
//! cargo run -p tinypipe-core --example smoke -- --autostart status
//! cargo run -p tinypipe-core --example smoke -- --autostart disable
//!
//! # Drop the cached token from the OS keychain and exit:
//! cargo run -p tinypipe-core --example smoke -- --forget-token
//! ```
//!
//! Set `RUST_LOG=tinypipe_core=debug,smoke=debug` for verbose tracing.
//!
//! TLS verification is intentionally disabled — USB is point-to-point and
//! the pairing token authenticates the JetKVM.

use std::net::Ipv6Addr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::{Parser, ValueEnum};
use tracing::info;
use tracing_subscriber::EnvFilter;

use tinypipe_core::{
    autostart, Agent, AgentStateKind, Candidate, KeyringStore, MIME_IMAGE_PNG, MIME_TEXT_HTML,
    MIME_TEXT_PLAIN,
};

/// Look up the kernel scope_id for a named interface — needed to build a
/// zoned `SocketAddrV6` for the `--target` connect. A link-local IPv6
/// `connect()` fails with `EHOSTUNREACH` without the scope id telling the
/// kernel which NIC to route through. Only the `--target` path uses this;
/// real discovery surfaces the scope id directly off the mDNS resolution.
fn scope_id_for(interface: &str) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        let name = CString::new(interface).ok()?;
        // SAFETY: `libc::if_nametoindex` reads a NUL-terminated C string and
        // returns a u32. Zero is the "no such interface" sentinel. No memory
        // is allocated by libc; `name` outlives the call.
        let idx = unsafe { libc::if_nametoindex(name.as_ptr()) };
        (idx != 0).then_some(idx)
    }
    #[cfg(not(unix))]
    {
        // Windows: single-NIC IPv6 setups still work with scope_id=0.
        let _ = interface;
        None
    }
}

#[derive(Parser, Debug)]
#[command(name = "smoke", about = "tinypipe JetKVM relay smoke test")]
struct Args {
    /// Base32 pairing token from the JetKVM web UI. Stored in the OS
    /// keychain for future runs.
    #[arg(long)]
    token: Option<String>,

    /// On first AUTHENTICATED, copy this text to the OS clipboard so the
    /// agent offers it to the JetKVM.
    #[arg(long)]
    send_text: Option<String>,

    /// On first AUTHENTICATED, copy this HTML fragment to the OS clipboard.
    #[arg(long)]
    send_html: Option<String>,

    /// On first AUTHENTICATED, copy the PNG at this path to the OS clipboard.
    #[arg(long)]
    send_image_png: Option<PathBuf>,

    /// Bypass beacon discovery: connect directly to this
    /// `fe80::…%iface[:port]` address. Port defaults to 7782 if omitted.
    #[arg(long, value_parser = parse_target)]
    target: Option<(String, Ipv6Addr, u16)>,

    /// Configure autostart-on-login instead of running the agent.
    #[arg(long, value_enum)]
    autostart: Option<AutostartCmd>,

    /// Drop the cached token from the OS keychain and exit.
    #[arg(long)]
    forget_token: bool,

    /// Max seconds to wait for AUTHENTICATED before exiting (0 = forever).
    #[arg(long, default_value_t = 30)]
    timeout_secs: u64,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum AutostartCmd {
    Enable,
    Disable,
    Status,
}

/// Parse `fe80::xxx%iface[:port]` — port defaults to 7782 if omitted.
fn parse_target(s: &str) -> Result<(String, Ipv6Addr, u16), String> {
    // Optional ":port" suffix at the very end (after the iface name).
    // Split on the last `:` only if what follows is all digits, so we
    // don't trip on IPv6 colons.
    let (without_port, port) = match s.rsplit_once(':') {
        Some((head, tail)) if tail.bytes().all(|b| b.is_ascii_digit()) && !tail.is_empty() => {
            let p: u16 = tail.parse().map_err(|e| format!("bad port: {e}"))?;
            (head, p)
        }
        _ => (s, 7782),
    };
    let (addr, iface) = without_port
        .split_once('%')
        .ok_or_else(|| "expected fe80::xxx%iface[:port]".to_string())?;
    let addr = addr
        .parse::<Ipv6Addr>()
        .map_err(|e| format!("bad IPv6: {e}"))?;
    Ok((iface.to_string(), addr, port))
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

    // Build the agent with either the real IPv6 beacon listener (default)
    // or a pre-loaded one-shot beacon receiver pointing at `--target`.
    let store = Box::new(KeyringStore::new());
    let beacon_rx = match &args.target {
        Some((iface, addr, port)) => {
            info!(iface = %iface, %addr, port, "using --target; skipping beacon discovery");
            let scope_id = scope_id_for(iface)
                .ok_or_else(|| anyhow::anyhow!("no interface named {iface:?} on this host"))?;
            // Pre-load the channel with one candidate, then keep re-sending
            // every 5 s (matching the JetKVM beacon cadence) so the
            // supervisor can reconnect after a session drops without us
            // needing to relaunch the smoke binary.
            let (tx, rx) = tokio::sync::mpsc::channel::<Candidate>(2);
            let candidate = Candidate {
                scope_id,
                peer: *addr,
                // device_id of "target" — under --target we're a one-off
                // test, not a paired install; the agent will use this as
                // the keychain account.
                device_id: "target".to_string(),
                tcp_port: *port,
            };
            tx.try_send(candidate.clone())
                .expect("initial static beacon send");
            std::thread::spawn(move || loop {
                std::thread::sleep(std::time::Duration::from_secs(5));
                if tx.blocking_send(candidate.clone()).is_err() {
                    return;
                }
            });
            Some(rx)
        }
        None => None,
    };

    let agent = Agent::start_with(store, beacon_rx);

    // --forget-token: act and exit.
    if args.forget_token {
        agent.forget_token().context("forget token")?;
        info!("token cleared");
        return Ok(());
    }

    // --token: persist and let the supervisor pick it up.
    if let Some(s) = &args.token {
        agent.submit_token(s).context("submit token")?;
        info!("token persisted to keychain");
    }

    // Wait for AUTHENTICATED (or timeout) so the --send-* flags fire after
    // the WS is fully up.
    let deadline = if args.timeout_secs == 0 {
        None
    } else {
        Some(std::time::Instant::now() + Duration::from_secs(args.timeout_secs))
    };
    info!(
        "waiting for AUTHENTICATED (timeout={}s)…",
        args.timeout_secs
    );
    loop {
        let s = agent.state();
        info!(?s.kind, device = %s.device_serial, msg = ?s.last_message, "agent state");
        if s.kind == AgentStateKind::Authenticated {
            break;
        }
        if let Some(d) = deadline {
            if std::time::Instant::now() >= d {
                bail!(
                    "timed out waiting for AUTHENTICATED (state was {:?})",
                    s.kind
                );
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    info!("AUTHENTICATED — proceeding with --send-* if any");

    // The send-* flags drive the OS clipboard; the agent's watcher then
    // builds a ClipboardOfferV1 and sends it. We do NOT make API calls into
    // tinypipe-core for this — by design, the relay sees real OS-clipboard
    // events end-to-end.
    if let Some(text) = args.send_text.as_deref() {
        write_clipboard(MIME_TEXT_PLAIN, text.as_bytes()).context("write text/plain")?;
        info!(bytes = text.len(), "wrote text/plain to clipboard");
    }
    if let Some(html) = args.send_html.as_deref() {
        write_clipboard(MIME_TEXT_HTML, html.as_bytes()).context("write text/html")?;
        info!(bytes = html.len(), "wrote text/html to clipboard");
    }
    if let Some(path) = args.send_image_png.as_deref() {
        let bytes = std::fs::read(path).context("read --send-image-png")?;
        write_clipboard(MIME_IMAGE_PNG, &bytes).context("write image/png")?;
        info!(bytes = bytes.len(), path = ?path, "wrote image/png to clipboard");
    }

    // Park the foreground thread; the agent supervisor runs on its tokio
    // runtime. Ctrl-C ends the example; agent's Drop signals shutdown.
    info!("agent running; press Ctrl-C to exit");
    loop {
        std::thread::sleep(Duration::from_secs(60));
        info!(state = ?agent.state(), "still alive");
    }
}

/// Write one representation to the OS clipboard via clipboard-rs (the same
/// backing the production agent uses). Lives here as a small helper rather
/// than going through the agent's API, so the smoke test exercises the full
/// end-to-end path: write → watcher → ClipboardOfferV1 → relay → web UI.
fn write_clipboard(mime: &str, bytes: &[u8]) -> Result<()> {
    use clipboard_rs::{Clipboard, ClipboardContent, ClipboardContext};
    let ctx = ClipboardContext::new().map_err(|e| anyhow::anyhow!("clipboard: {e}"))?;
    let bare = mime
        .split(';')
        .next()
        .unwrap_or(mime)
        .trim()
        .to_ascii_lowercase();
    match bare.as_str() {
        "text/plain" => {
            let s = std::str::from_utf8(bytes).context("text/plain not UTF-8")?;
            ctx.set_text(s.to_string())
                .map_err(|e| anyhow::anyhow!("set_text: {e}"))?;
        }
        "text/html" => {
            let s = std::str::from_utf8(bytes).context("text/html not UTF-8")?;
            ctx.set_html(s.to_string())
                .map_err(|e| anyhow::anyhow!("set_html: {e}"))?;
        }
        // Anything else writes raw bytes under the platform's preferred
        // native format name (`public.png` on macOS, `"PNG"` on Windows) —
        // writing under the literal MIME string would be invisible to other
        // apps there.
        other => {
            let native = tinypipe_core::format_map::native_for_wire_mime(mime).unwrap_or(other);
            ctx.set_buffer(native, bytes.to_vec())
                .map_err(|e| anyhow::anyhow!("set_buffer {native:?}: {e}"))?;
        }
    }
    let _ = ClipboardContent::Text(String::new()); // keep the import alive
    Ok(())
}

fn handle_autostart(cmd: AutostartCmd) -> Result<()> {
    match cmd {
        AutostartCmd::Enable => {
            autostart::enable().context("enable autostart")?;
            println!("autostart enabled");
        }
        AutostartCmd::Disable => {
            autostart::disable().context("disable autostart")?;
            println!("autostart disabled");
        }
        AutostartCmd::Status => {
            let enabled = autostart::is_enabled().context("read autostart state")?;
            println!(
                "autostart: {}",
                if enabled { "enabled" } else { "disabled" }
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
