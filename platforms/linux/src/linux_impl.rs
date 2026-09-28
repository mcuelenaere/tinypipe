//! GTK4 application bootstrap + tray icon plumbing.
//!
//! Strategy:
//!   - A `gtk4::Application` provides the GLib main loop. We `hold()` it
//!     during `setup()` and keep the returned `ApplicationHoldGuard` alive
//!     for the whole run (this is a tray app with no primary window —
//!     dropping the guard would let the window-less app quit).
//!   - `ksni` provides the system tray: a pure-Rust StatusNotifierItem
//!     implementation that speaks the SNI/DBusMenu protocols directly over
//!     zbus. No libayatana-appindicator, no GTK3. The desktop still needs
//!     an SNI host — see README for the GNOME caveat where the
//!     AppIndicator extension must be installed.
//!   - The tray glyph is the 64×64 PNG embedded at compile time, served
//!     through the SNI `IconPixmap` property (decoded once in `setup()`).
//!   - The ksni service runs on its own thread; menu callbacks fire there
//!     and only forward a `MenuAction` over an `async_channel` that the
//!     GTK main thread drains via `glib::spawn_future_local`, so all menu
//!     work (windows, agent calls) stays on the GTK main thread.
//!   - `tinypipe_core::Agent` runs on its own worker thread; we poll
//!     `state()` from a 500 ms GLib timer and push changes to the tray via
//!     `ksni::blocking::Handle::update` (tooltip + menu enabled flags).

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use anyhow::{anyhow, Result};
use glib::ControlFlow;
use gtk4::prelude::*;
// Explicit: `gio::File::path` comes from this trait, and gtk4's prelude doesn't
// reliably chain gio's — naming it keeps the folder callback compiling.
use gtk4::gio::prelude::FileExt;
use gtk4::Application;
use ksni::blocking::TrayMethods;
use ksni::menu::StandardItem;
use ksni::{Icon, MenuItem, ToolTip};
use tracing::{debug, info, warn};

use tinypipe_core::{Agent, AgentStateKind, AgentStateView, KeyringStore, PendingDrop};

use crate::discovery;

const APP_ID: &str = "app.tinypipe";

pub fn run() -> Result<()> {
    let app = Application::builder().application_id(APP_ID).build();

    // Activate fires when the GApplication starts. We use it to construct
    // the tray + start the agent.
    app.connect_activate(|app| match setup(app) {
        Ok(()) => info!("tray initialised"),
        Err(e) => {
            warn!(error = %e, "tray setup failed; quitting");
            app.quit();
        }
    });

    let code = app.run();
    if code == glib::ExitCode::SUCCESS {
        Ok(())
    } else {
        Err(anyhow!("gtk application exited with failure: {code:?}"))
    }
}

/// Menu actions forwarded from the ksni service thread to the GTK main
/// thread. The `Agent` lives behind an `Rc` on the GTK thread, so tray
/// callbacks only signal intent — they never touch the agent directly.
enum MenuAction {
    /// Allow the waiting device — the way back after "Don't Allow".
    Connect,
    Settings,
    Forget,
    Quit,
}

/// The StatusNotifierItem. Owned by ksni's service thread (hence `Send`),
/// so it holds a cached copy of the agent state for rendering rather than
/// the agent itself. The GTK side refreshes the cache through
/// `Handle::update` from the 500 ms poll.
struct TinypipeTray {
    state: AgentStateKind,
    icons: Vec<Icon>,
    actions: async_channel::Sender<MenuAction>,
}

impl TinypipeTray {
    fn send(&self, action: MenuAction) {
        // Unbounded channel: try_send only fails if the GTK side dropped
        // the receiver, which means the app is shutting down anyway.
        if self.actions.try_send(action).is_err() {
            warn!("menu action dropped; GTK receiver gone");
        }
    }
}

impl ksni::Tray for TinypipeTray {
    // AppIndicator showed the menu on left-click too; keep that behavior
    // instead of SNI's default Activate request (which we'd ignore).
    const MENU_ON_ACTIVATE: bool = true;

    fn id(&self) -> String {
        APP_ID.into()
    }

    fn title(&self) -> String {
        "tinypipe".into()
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        self.icons.clone()
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            title: status_tip(&self.state),
            ..Default::default()
        }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        vec![
            StandardItem {
                label: "Connect to KVM device".into(),
                enabled: self.state == AgentStateKind::Pairing,
                activate: Box::new(|t: &mut Self| t.send(MenuAction::Connect)),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Forget this device".into(),
                enabled: self.state == AgentStateKind::Authenticated,
                activate: Box::new(|t: &mut Self| t.send(MenuAction::Forget)),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Settings…".into(),
                activate: Box::new(|t: &mut Self| t.send(MenuAction::Settings)),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Quit".into(),
                activate: Box::new(|t: &mut Self| t.send(MenuAction::Quit)),
                ..Default::default()
            }
            .into(),
        ]
    }
}

fn setup(app: &Application) -> Result<()> {
    // Start the in-process mDNS browser FIRST so the receiver is ready
    // by the time the supervisor starts pulling from it. Browser runs
    // on its own thread; pushes Candidates into the channel below.
    let candidates_rx = discovery::start_browser();
    // Start the Rust agent. The Agent owns its worker thread; we poll
    // its state from the GLib timer. `Agent::start_with` takes the
    // receiver — without this the supervisor would sit in Absent
    // forever (no internal discovery in tinypipe-core anymore).
    let agent = Rc::new(Agent::start_with(
        Box::new(KeyringStore::new()),
        Some(candidates_rx),
    ));
    info!("agent started");

    let (action_tx, action_rx) = async_channel::unbounded();

    let icons = match load_tray_icon() {
        Some(icon) => vec![icon],
        // Non-fatal: the tray still works, just without a glyph.
        None => {
            warn!("tray icon asset failed to decode; tray will have no icon");
            Vec::new()
        }
    };
    let tray = TinypipeTray {
        state: AgentStateKind::Absent,
        icons,
        actions: action_tx,
    };
    // assume_sni_available: without it, spawn() errors out when no
    // StatusNotifierWatcher is on the bus (GNOME without the AppIndicator
    // extension). The agent must keep running in that case — the icon
    // appears whenever a watcher comes online.
    let handle = tray
        .assume_sni_available(true)
        .spawn()
        .map_err(|e| anyhow!("ksni tray spawn: {e}"))?;

    // Drain menu actions on the GTK main thread. This future also owns
    // the ApplicationHoldGuard: it lives until the tray service drops the
    // sender (i.e. the whole process), keeping the window-less app alive.
    let agent_for_actions = Rc::clone(&agent);
    let app_for_actions = app.clone();
    let hold = app.hold();
    glib::spawn_future_local(async move {
        let _hold = hold;
        while let Ok(action) = action_rx.recv().await {
            match action {
                MenuAction::Connect => {
                    let device_id = agent_for_actions.state().device_serial;
                    if let Err(e) = agent_for_actions.allow_device(&device_id) {
                        warn!(error = %e, "allow_device failed");
                    }
                }
                MenuAction::Settings => {
                    crate::settings_window::show(&app_for_actions, Rc::clone(&agent_for_actions));
                }
                MenuAction::Forget => {
                    if let Err(e) = agent_for_actions.forget_device() {
                        warn!(error = %e, "forget_device failed");
                    }
                }
                MenuAction::Quit => app_for_actions.quit(),
            }
        }
    });

    // 500 ms tray refresh — tooltip + which menu items are enabled. Only
    // push over to the ksni thread when the state actually changed; every
    // Handle::update re-renders the menu and re-emits DBus signals.
    let mut last_pushed: Option<AgentStateKind> = None;
    let prompting_destination = Rc::new(Cell::new(false));
    // The device we last saw waiting for approval: ask once per edge into
    // `Pairing` (or per new device), so "Don't Allow" sticks until the device
    // is forgotten or tinypipe restarts.
    let mut last_pairing: Option<String> = None;
    glib::timeout_add_local(Duration::from_millis(500), move || {
        let view = agent.state();

        let pairing = (view.kind == AgentStateKind::Pairing).then(|| view.device_serial.clone());
        if pairing.is_some() && pairing != last_pairing {
            ask_allow_device(&agent, &view);
        }
        last_pairing = pairing;

        // A dropped drag is waiting to be told where its files go. Checked
        // before the tray early-return below, because a drop arrives without
        // the connection state changing — the agent stays Authenticated.
        if let Some(drop) = view.pending_destination.clone() {
            ask_drop_destination(&agent, &prompting_destination, drop);
        }

        if last_pushed.as_ref() == Some(&view.kind) {
            return ControlFlow::Continue;
        }
        let pushed = handle.update(|tray| tray.state = view.kind.clone());
        if pushed.is_none() {
            // Tray service has shut down; nothing left to refresh.
            return ControlFlow::Break;
        }
        last_pushed = Some(view.kind);
        ControlFlow::Continue
    });

    Ok(())
}

/// Ask for a folder for `drop`, then answer the agent.
///
/// A dialog every time — no remembered folder, which is the simple, predictable
/// behaviour for a first cut (macOS layers ask-once-then-remember on top).
/// Cancelling declines the drop rather than leaving the sender waiting.
///
/// GTK's folder chooser is asynchronous, so this returns immediately and the
/// answer goes back from the callback; `prompting` keeps the 500 ms poll from
/// opening a second dialog for the same drop in the meantime.
fn ask_drop_destination(agent: &Rc<Agent>, prompting: &Rc<Cell<bool>>, drop: PendingDrop) {
    if prompting.replace(true) {
        return;
    }
    let dialog = gtk4::FileDialog::builder()
        .title(format!(
            "Save {} dropped file(s) — {}",
            drop.file_names.len(),
            human_bytes(drop.total_bytes)
        ))
        .accept_label("Save")
        .build();

    let agent = Rc::clone(agent);
    let prompting = Rc::clone(prompting);
    // No parent: this is a tray-only app with no persistent window.
    dialog.select_folder(
        None::<&gtk4::Window>,
        gtk4::gio::Cancellable::NONE,
        move |result| {
            let chosen = match result {
                Ok(file) => file.path(),
                // Dismissed, or the portal failed — either way, no folder.
                Err(e) => {
                    debug!(error = %e, "folder chooser returned no folder");
                    None
                }
            };
            let outcome = match chosen {
                Some(dir) => agent.set_file_destination(drop.drag_id, dir),
                None => agent.reject_drag(drop.drag_id),
            };
            if let Err(e) = outcome {
                warn!(error = %e, "answering the dropped-files prompt failed");
            }
            prompting.set(false);
        },
    );
}

/// Ask whether the device in `view` may connect, and allow it on "Allow".
///
/// `gtk4::AlertDialog` is asynchronous: this returns at once and the answer
/// arrives in the callback; the poll's edge rule keeps it from asking twice.
/// "Don't Allow" does nothing — the tray's "Connect to KVM device" item is the
/// way back.
fn ask_allow_device(agent: &Rc<Agent>, view: &AgentStateView) {
    let device_id = view.device_serial.clone();
    let dialog = gtk4::AlertDialog::builder()
        .message("Allow KVM device to connect?")
        .detail(device_details(view))
        .buttons(["Don't Allow", "Allow"])
        .cancel_button(0)
        .default_button(1)
        .build();
    let agent = Rc::clone(agent);
    // No parent: this is a tray-only app with no persistent window.
    dialog.choose(
        None::<&gtk4::Window>,
        gtk4::gio::Cancellable::NONE,
        move |choice| {
            if matches!(choice, Ok(1)) {
                if let Err(e) = agent.allow_device(&device_id) {
                    warn!(error = %e, "allowing the device failed");
                }
            }
        },
    );
}

/// What we know about the device, so the user can tell it's theirs — and spot
/// one answering over the wrong interface.
fn device_details(view: &AgentStateView) -> String {
    let mut lines = vec![format!("ID: {}", view.device_serial)];
    if let Some(mac) = &view.device_mac {
        lines.push(format!("MAC: {mac}"));
    }
    if !view.device_interface.is_empty() {
        lines.push(format!("Interface: {}", view.device_interface));
    }
    // Why we're asking again, e.g. the device's identity changed.
    if let Some(note) = &view.last_message {
        lines.push(format!("\n{note}"));
    }
    lines.push(
        "\nIts remote user will be able to share this computer's clipboard and drop files onto it."
            .into(),
    );
    lines.join("\n")
}

/// Rough human-readable size for the folder prompt's title.
fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} {}", UNITS[0])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn status_label(kind: &AgentStateKind) -> &'static str {
    match kind {
        AgentStateKind::Absent => "KVM device not detected",
        AgentStateKind::Pairing => "Waiting for approval",
        AgentStateKind::Connecting => "Connecting…",
        AgentStateKind::Authenticated => "Connected",
        AgentStateKind::Transient => "Reconnecting…",
    }
}

fn status_tip(kind: &AgentStateKind) -> String {
    format!("tinypipe — {}", status_label(kind))
}

/// Decode the 64×64 tray icon baked in at compile time. The PNG is generated
/// by `assets/generate-icons.sh` as straight 8-bit RGBA; SNI wants ARGB32 in
/// network byte order, so each pixel is rotated in place after decoding.
/// Returns `None` on any decode surprise so the caller can fall back to an
/// icon-less tray.
fn load_tray_icon() -> Option<Icon> {
    const PNG: &[u8] = include_bytes!("../../../assets/icons/hicolor/64x64/apps/app.tinypipe.png");

    // png 0.18 wants BufRead + Seek (hence the Cursor) and returns the
    // output size as an Option (overflow guard).
    let mut reader = png::Decoder::new(std::io::Cursor::new(PNG))
        .read_info()
        .ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    if info.color_type != png::ColorType::Rgba || info.bit_depth != png::BitDepth::Eight {
        return None;
    }
    buf.truncate(info.line_size * info.height as usize);
    // `as_chunks_mut` rather than `chunks_exact_mut(4)`: the compiler knows the
    // width statically, so each pixel is a `[u8; 4]` and the rotate needs no
    // bounds checks (clippy::chunks_exact_to_as_chunks).
    for px in buf.as_chunks_mut::<4>().0 {
        px.rotate_right(1); // RGBA → ARGB
    }
    Some(Icon {
        width: info.width as i32,
        height: info.height as i32,
        data: buf,
    })
}
