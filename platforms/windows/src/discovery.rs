//! WinRT-backed mDNS browser for `_jetkvm-agent._tcp.local`.
//!
//! Windows-specific because the `windows` crate dep lives in this
//! crate's manifest only — `tinypipe-core` deliberately doesn't pull in
//! any platform-specific discovery code.
//!
//! Why WinRT instead of a pure-Rust `mdns-sd` browser like the Linux
//! side: Windows Defender Firewall (in stricter / corporate-managed
//! configurations) can block raw multicast UDP receive on non-system
//! services, mirroring the macOS Application Firewall behaviour that
//! pushed us off the original UDP beacon. The WinRT
//! `DeviceInformation::CreateWatcher` path goes through the system's
//! mDNS service, which is firewall-whitelisted the same way
//! `mDNSResponder` is on macOS.
//!
//! The browse API is **not** `DnssdServiceWatcher` (that's the advertise
//! path). The documented browse pattern is
//! `Windows.Devices.Enumeration.DeviceInformation.CreateWatcher(...)`
//! with an AQS query filtering on
//! `System.Devices.AepService.ProtocolId={...DNS-SD GUID...} AND
//! System.Devices.Dnssd.ServiceName="_jetkvm-agent._tcp"`. Each
//! discovered `DeviceInformation` carries the requested DNS-SD
//! property set (host, port, TXT, IP list, adapter GUID), pulled out
//! via `IPropertyValue` casts.
//!
//! Runs on a dedicated `std::thread` that:
//! 1. `CoInitializeEx` for the multi-threaded apartment.
//! 2. Creates the watcher + registers `Added` / `Stopped` handlers.
//! 3. `Start()`s it.
//! 4. Parks forever — events fire on the WinRT thread pool and the
//!    watcher keeps itself alive via its registered handlers.
//!
//! NOTE: untested at runtime on a real Windows box at the time of
//! commit. Cross-compiles cleanly via
//! `cargo check --target x86_64-pc-windows-gnu`; runtime verification
//! is a follow-up.

use std::collections::HashMap;
use std::thread;

use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use tinypipe_core::{is_usb_link_local, Candidate};

use windows::{
    core::{Interface, Result as WinResult, GUID, HSTRING},
    Devices::Enumeration::{DeviceInformation, DeviceInformationKind, DeviceWatcher},
    Foundation::{Collections::IIterable, IPropertyValue, IReference, TypedEventHandler},
    Win32::{
        NetworkManagement::IpHelper::{ConvertInterfaceGuidToLuid, ConvertInterfaceLuidToIndex},
        NetworkManagement::Ndis::NET_LUID_LH,
        System::Com::{CoInitializeEx, COINIT_MULTITHREADED},
    },
};

/// AQS filter targeting `_jetkvm-agent._tcp.local` mDNS services.
///
/// The GUID `{4526e8c1-8aac-4153-9b16-55e86ada0e54}` is the well-known
/// `System.Devices.AepService.ProtocolId` for DNS-SD over mDNS — see
/// the Microsoft docs for the AEP (Association Endpoint) protocol IDs.
const AQS_FILTER: &str = "System.Devices.AepService.ProtocolId:=\
    {4526e8c1-8aac-4153-9b16-55e86ada0e54} \
    AND System.Devices.Dnssd.Domain:=\"local\" \
    AND System.Devices.Dnssd.ServiceName:=\"_jetkvm-agent._tcp\"";

/// Additional properties the watcher fetches alongside each discovered
/// service. Without explicitly requesting these, `DeviceInformation`
/// only carries the default identity properties.
const PROPERTY_KEYS: &[&str] = &[
    "System.Devices.Dnssd.PortNumber",
    "System.Devices.Dnssd.TextAttributes",
    "System.Devices.IpAddress",
    "System.Devices.Dnssd.NetworkAdapterId",
    "System.Devices.Dnssd.InstanceName",
];

const CHANNEL_CAPACITY: usize = 32;

/// Spawn the WinRT browser thread and return the receiver end of the
/// candidate channel. Drop the receiver to cancel — the thread is
/// detached and will continue running until the process exits, but
/// `try_send` returning Closed makes its work no-ops.
pub fn start_browser() -> mpsc::Receiver<Candidate> {
    let (tx, rx) = mpsc::channel::<Candidate>(CHANNEL_CAPACITY);
    thread::Builder::new()
        .name("tinypipe-mdns-winrt".into())
        .spawn(move || {
            if let Err(e) = run(tx) {
                warn!(error = ?e, "WinRT mDNS browser exited with error");
            }
        })
        .expect("spawn WinRT mDNS browser thread");
    rx
}

fn run(tx: mpsc::Sender<Candidate>) -> WinResult<()> {
    // SAFETY: required setup for WinRT use on this thread. We don't
    // pair with `CoUninitialize` because we never exit the thread.
    #[allow(unsafe_code)]
    unsafe {
        // Ignore the HRESULT — `RPC_E_CHANGED_MODE` is fine if some
        // other code on this thread already initialised COM with a
        // different apartment model.
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }

    // Build the additional-properties iterable. The windows crate 0.58
    // exposes a `TryFrom<Vec<T::Default>>` impl on `IIterable<T>`; for
    // `HSTRING` (which is a `CloneType`), `T::Default == T`, so a plain
    // `Vec<HSTRING>` round-trips. The impl never actually returns Err
    // (just wraps the Vec in a stock `IVectorView`); `.unwrap()` is
    // safe.
    let prop_hstrings: Vec<HSTRING> = PROPERTY_KEYS.iter().map(|s| HSTRING::from(*s)).collect();
    let prop_iter: IIterable<HSTRING> = IIterable::<HSTRING>::try_from(prop_hstrings).unwrap();

    let watcher = DeviceInformation::CreateWatcherWithKindAqsFilterAndAdditionalProperties(
        &HSTRING::from(AQS_FILTER),
        &prop_iter,
        DeviceInformationKind::AssociationEndpointService,
    )?;

    let tx_for_added = tx.clone();
    watcher.Added(&TypedEventHandler::new(
        move |_: &Option<DeviceWatcher>, info: &Option<DeviceInformation>| -> WinResult<()> {
            if let Some(info) = info {
                if let Err(e) = handle_added(info, &tx_for_added) {
                    warn!(error = ?e, "WinRT mDNS handle_added failed");
                }
            }
            Ok(())
        },
    ))?;

    watcher.Stopped(&TypedEventHandler::new(
        |_: &Option<DeviceWatcher>, _: &Option<windows::core::IInspectable>| -> WinResult<()> {
            info!("WinRT mDNS watcher stopped");
            Ok(())
        },
    ))?;

    watcher.Start()?;
    info!(service = "_jetkvm-agent._tcp", "WinRT mDNS watcher started");

    // Park forever. The WinRT runtime delivers `Added` events on its
    // own thread pool; the watcher keeps itself alive through its
    // registered handlers as long as `watcher` (held below) stays in
    // scope.
    let _keep = watcher;
    loop {
        thread::park();
    }
}

/// Pull TXT + IPv6 + interface index out of one discovered service.
fn handle_added(info: &DeviceInformation, tx: &mpsc::Sender<Candidate>) -> WinResult<()> {
    let props = info.Properties()?;

    let port = match lookup_uint16(&props, "System.Devices.Dnssd.PortNumber")? {
        Some(p) => p,
        None => {
            debug!("mDNS instance missing port; skipping");
            return Ok(());
        }
    };

    let txt_entries = lookup_string_array(&props, "System.Devices.Dnssd.TextAttributes")?;
    let txt = parse_txt(&txt_entries);
    let device_id = match txt.get("device_id").filter(|s| !s.is_empty()) {
        Some(d) => d.clone(),
        None => {
            debug!("mDNS instance missing device_id; skipping");
            return Ok(());
        }
    };
    if txt.get("protocol_version").map(String::as_str) != Some("1") {
        debug!(version = ?txt.get("protocol_version"), "unsupported protocol_version; skipping");
        return Ok(());
    }

    // Resolve a scope id from the adapter GUID. Absent / unmappable
    // → fall back to 0, which lets the kernel pick a route. Won't
    // matter when there's exactly one interface carrying fe80::/10.
    let scope_id = match lookup_guid(&props, "System.Devices.Dnssd.NetworkAdapterId")? {
        Some(guid) => adapter_guid_to_index(&guid).unwrap_or(0),
        None => 0,
    };

    let ip_strings = lookup_string_array(&props, "System.Devices.IpAddress")?;
    let peer = match ip_strings.iter().find_map(|s| {
        // WinRT may format IPv6 link-local with a `%adapter-id` zone
        // suffix; strip it before parsing.
        let bare = s.split('%').next().unwrap_or(s);
        bare.parse::<std::net::Ipv6Addr>()
            .ok()
            .filter(is_usb_link_local)
    }) {
        Some(p) => p,
        None => {
            debug!("mDNS instance has no link-local IPv6 address; skipping");
            return Ok(());
        }
    };

    let candidate = Candidate {
        scope_id,
        peer,
        device_id,
        tcp_port: port,
    };
    debug!(
        scope_id = candidate.scope_id,
        peer = %candidate.peer,
        device_id = %candidate.device_id,
        tcp_port = candidate.tcp_port,
        "WinRT mDNS candidate resolved"
    );

    // Drop on overflow; the next watcher event will retry. Closed →
    // supervisor went away, we just give up sending (the thread
    // keeps running but its sends become no-ops).
    let _ = tx.try_send(candidate);
    Ok(())
}

// ─── Property accessors ────────────────────────────────────────────────────

/// Look up a `uint16` property from the `DeviceInformation`'s
/// `IMapView<HSTRING, IInspectable>`. Returns `None` if the key is
/// missing OR present-but-not-a-uint16.
fn lookup_uint16(
    props: &windows::Foundation::Collections::IMapView<HSTRING, windows::core::IInspectable>,
    key: &str,
) -> WinResult<Option<u16>> {
    let key_hstring = HSTRING::from(key);
    if !props.HasKey(&key_hstring)? {
        return Ok(None);
    }
    let value = props.Lookup(&key_hstring)?;
    // Some WinRT properties report uint16 as a u32 IReference; try both.
    if let Ok(r) = value.cast::<IReference<u16>>() {
        return Ok(Some(r.Value()?));
    }
    if let Ok(r) = value.cast::<IReference<u32>>() {
        return Ok(Some(r.Value()? as u16));
    }
    // Fall back to IPropertyValue (handles boxed primitives).
    if let Ok(pv) = value.cast::<IPropertyValue>() {
        if let Ok(v) = pv.GetUInt16() {
            return Ok(Some(v));
        }
        if let Ok(v) = pv.GetUInt32() {
            return Ok(Some(v as u16));
        }
    }
    Ok(None)
}

/// Look up a `string[]` property. Returns an empty vec on missing key,
/// non-string-array property, or empty array.
fn lookup_string_array(
    props: &windows::Foundation::Collections::IMapView<HSTRING, windows::core::IInspectable>,
    key: &str,
) -> WinResult<Vec<String>> {
    let key_hstring = HSTRING::from(key);
    if !props.HasKey(&key_hstring)? {
        return Ok(Vec::new());
    }
    let value = props.Lookup(&key_hstring)?;
    // IPropertyValue::GetStringArray writes into a windows::core::Array.
    if let Ok(pv) = value.cast::<IPropertyValue>() {
        let mut arr: windows::core::Array<HSTRING> = windows::core::Array::new();
        if pv.GetStringArray(&mut arr).is_ok() {
            return Ok(arr.iter().map(|h| h.to_string()).collect());
        }
    }
    Ok(Vec::new())
}

/// Look up a GUID property (e.g. `System.Devices.Dnssd.NetworkAdapterId`).
fn lookup_guid(
    props: &windows::Foundation::Collections::IMapView<HSTRING, windows::core::IInspectable>,
    key: &str,
) -> WinResult<Option<GUID>> {
    let key_hstring = HSTRING::from(key);
    if !props.HasKey(&key_hstring)? {
        return Ok(None);
    }
    let value = props.Lookup(&key_hstring)?;
    if let Ok(r) = value.cast::<IReference<GUID>>() {
        return Ok(Some(r.Value()?));
    }
    if let Ok(pv) = value.cast::<IPropertyValue>() {
        if let Ok(g) = pv.GetGuid() {
            return Ok(Some(g));
        }
    }
    Ok(None)
}

// ─── TXT parsing ───────────────────────────────────────────────────────────

/// Parse a `["key=value", "key2=value2"]` style WinRT TXT array into a
/// dictionary. Entries without `=` are stored with an empty value.
fn parse_txt(entries: &[String]) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for entry in entries {
        if let Some(eq_idx) = entry.find('=') {
            let key = entry[..eq_idx].to_string();
            let value = entry[eq_idx + 1..].to_string();
            out.insert(key, value);
        } else {
            out.insert(entry.clone(), String::new());
        }
    }
    out
}

// ─── GUID → interface-index plumbing ───────────────────────────────────────

/// Convert a network adapter GUID (as WinRT reports it) to a POSIX-
/// style interface index (the scope id we need for the outbound
/// `connect()` to a `fe80::xxx` address).
///
/// Two Win32 hops: `ConvertInterfaceGuidToLuid` → `ConvertInterfaceLuidToIndex`.
/// Returns `None` if either lookup fails (e.g. the adapter just went
/// away).
fn adapter_guid_to_index(guid: &GUID) -> Option<u32> {
    let mut luid = NET_LUID_LH::default();
    // SAFETY: both Win32 calls take `&GUID` / `&NET_LUID_LH` / `&mut u32`
    // pointers; we own all three locals. The functions return a
    // `WIN32_ERROR` newtype around `DWORD`; zero == NO_ERROR.
    #[allow(unsafe_code)]
    unsafe {
        if ConvertInterfaceGuidToLuid(guid, &mut luid).0 != 0 {
            return None;
        }
        let mut index: u32 = 0;
        if ConvertInterfaceLuidToIndex(&luid, &mut index).0 != 0 {
            return None;
        }
        Some(index)
    }
}
