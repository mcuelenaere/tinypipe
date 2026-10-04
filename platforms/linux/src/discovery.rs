//! In-process mDNS browser for `_tinypipe-relay._tcp.local`.
//!
//! Linux-specific because the dep (`mdns-sd`) lives in this crate's
//! Cargo manifest only — `tinypipe-core` deliberately doesn't pull in
//! any platform-specific discovery code. macOS has its own Swift
//! `Discovery` driving `DNSServiceBrowse`; Windows will have a WinRT
//! browser in `platforms/windows/`.
//!
//! Why an in-process browser instead of e.g. talking to `avahi-daemon`:
//! one less moving part, no D-Bus dance, no requirement that the user
//! have Avahi installed. The cost is a duplicate UDP 5353 multicast
//! socket — fine on Linux where the firewall is permissive about
//! local-network mDNS (unlike macOS, where the Application Firewall
//! whitelists `mDNSResponder` but blocks raw multicast UDP receive).
//!
//! Runs on a dedicated `std::thread` (no tokio runtime needed — the
//! `mdns-sd` crate uses internal threads + `flume` channels). Each
//! browsed `_tinypipe-relay._tcp` service that resolves with a valid TXT
//! schema and a link-local IPv6 address gets pushed into a
//! `tokio::sync::mpsc::Sender<Candidate>` for the agent supervisor.

use std::thread;

use mdns_sd::{ScopedIp, ServiceDaemon, ServiceEvent};
use tokio::sync::mpsc;
use tracing::{debug, info, trace, warn};

use tinypipe_core::{is_usb_link_local, Candidate};

/// The Bonjour service type the KVM device advertises for its relay
/// endpoint. Mirrors the macOS Swift browser's string.
const SERVICE_TYPE: &str = "_tinypipe-relay._tcp.local.";

/// Channel capacity into the supervisor. Per-iteration browser bursts
/// shouldn't exceed this; `try_send` drops on overflow rather than
/// blocking the discovery thread.
const CHANNEL_CAPACITY: usize = 32;

/// Spawn the mDNS browser thread and return the receiver end of the
/// candidate channel. Drop the receiver to cancel (the daemon detects
/// it on its next event-send attempt and exits).
pub fn start_browser() -> mpsc::Receiver<Candidate> {
    let (tx, rx) = mpsc::channel::<Candidate>(CHANNEL_CAPACITY);
    thread::Builder::new()
        .name("tinypipe-mdns".into())
        .spawn(move || {
            if let Err(e) = run(tx) {
                warn!(error = %e, "mDNS browser exited with error");
            } else {
                info!("mDNS browser exited cleanly");
            }
        })
        .expect("spawn tinypipe-mdns thread");
    rx
}

fn run(tx: mpsc::Sender<Candidate>) -> Result<(), mdns_sd::Error> {
    let mdns = ServiceDaemon::new()?;
    let events = mdns.browse(SERVICE_TYPE)?;
    info!(service_type = SERVICE_TYPE, "mDNS browser started");

    while let Ok(event) = events.recv() {
        match event {
            ServiceEvent::ServiceResolved(resolved) => {
                if !handle_resolved(&resolved, &tx) {
                    // Channel closed → supervisor went away.
                    break;
                }
            }
            // The daemon emits SearchStarted/SearchStopped/ServiceFound/
            // ServiceRemoved too; we don't need any of those — the
            // resolved-event already carries everything we want, and
            // removed events are handled implicitly by the supervisor
            // reconnecting on WS failure.
            other => trace!(?other, "mDNS event ignored"),
        }
    }
    Ok(())
}

/// Pull TXT + IPv6 + interface index out of one resolved service and
/// push a [`Candidate`] into the supervisor. Returns `false` only when
/// the channel is closed — that's the browser's signal to exit.
fn handle_resolved(resolved: &mdns_sd::ResolvedService, tx: &mpsc::Sender<Candidate>) -> bool {
    let port = resolved.get_port();

    // Find the first link-local IPv6 address among the resolved set.
    // Each `ScopedIp::V6` carries the interface index it was learnt on,
    // which is exactly what `transport::open` wants for the outbound
    // TCP connect to `fe80::xxx`.
    let (peer, scope_id, interface) =
        match resolved.get_addresses().iter().find_map(|ip| match ip {
            ScopedIp::V6(v6) if is_usb_link_local(v6.addr()) => {
                let scope = v6.scope_id();
                Some((*v6.addr(), scope.index, scope.name.clone()))
            }
            _ => None,
        }) {
            Some(p) => p,
            None => {
                debug!(
                    host = %resolved.get_hostname(),
                    "dropping mDNS instance — no link-local IPv6 in resolved address set"
                );
                return true;
            }
        };

    // TXT records: device_id (required) + protocol_version (required, "1").
    let txt = resolved.get_properties();
    let device_id = match txt.get_property_val_str("device_id") {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => {
            debug!(
                host = %resolved.get_hostname(),
                "dropping mDNS instance — missing or empty device_id TXT"
            );
            return true;
        }
    };
    let version = txt.get_property_val_str("protocol_version");
    if version != Some("1") {
        debug!(
            host = %resolved.get_hostname(),
            protocol_version = ?version,
            "dropping mDNS instance — unsupported protocol_version"
        );
        return true;
    }

    let candidate = Candidate {
        scope_id,
        peer,
        device_id,
        tcp_port: port,
        interface,
    };
    debug!(
        scope_id = candidate.scope_id,
        peer = %candidate.peer,
        device_id = %candidate.device_id,
        tcp_port = candidate.tcp_port,
        "mDNS candidate resolved"
    );

    match tx.try_send(candidate) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Full(_)) => {
            trace!("candidate channel full; supervisor will pick up the next browse update");
            true
        }
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    }
}
