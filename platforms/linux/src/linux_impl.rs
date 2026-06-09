//! GTK4 application bootstrap + tray icon plumbing.
//!
//! Strategy:
//!   - A `gtk4::Application` provides the GLib main loop. We `hold()` it
//!     during `setup()` and stash the returned `ApplicationHoldGuard` in
//!     `AppState` so the loop stays alive even though we never show a
//!     primary window (this is a tray app). Dropping the guard would let
//!     the window-less app quit, so it must live for the whole run.
//!   - `tray-icon` provides the system tray. On Linux it talks to a
//!     `libayatana-appindicator3` daemon — see README for the GNOME caveat
//!     where the AppIndicator extension must be installed.
//!   - `tinypipe_core::Agent` runs on its own worker thread; we poll
//!     `state()` from a 500 ms GLib timer to refresh the tray tooltip.
//!   - Menu events arrive on a `crossbeam_channel` exposed by tray-icon's
//!     `MenuEvent::receiver()`. We drain it from a GLib idle handler so all
//!     menu work stays on the GTK main thread.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use anyhow::{anyhow, Result};
use glib::{ControlFlow, MainContext};
use gtk4::prelude::*;
use gtk4::Application;
use tracing::{info, warn};
use tray_icon::{
    menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
    TrayIcon, TrayIconBuilder,
};

use tinypipe_core::{Agent, AgentStateKind, AgentStateView, KeyringStore};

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

/// Bundle of process-wide state. Lives in the GLib timer / idle closures
/// via `Rc<RefCell<…>>`. Single-threaded — all access from the GTK main
/// thread.
struct AppState {
    agent: Rc<Agent>,
    tray: TrayIcon,
    pair_id: tray_icon::menu::MenuId,
    settings_id: tray_icon::menu::MenuId,
    forget_id: tray_icon::menu::MenuId,
    quit_id: tray_icon::menu::MenuId,
    forget_item: MenuItem,
    pair_item: MenuItem,
    // Keeps the GApplication alive while no window is visible. Dropping
    // this guard releases the hold and lets the (window-less) tray app
    // quit, so it must live as long as the process — `AppState` does,
    // via the `Rc<RefCell<…>>` captured in the GLib timer/idle closures.
    _hold: gtk4::gio::ApplicationHoldGuard,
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

    // Build the menu. The tray-icon crate wants ownership; we keep the
    // `MenuItem` handles separately so we can toggle their enabled state.
    let menu = Menu::new();
    let pair_item = MenuItem::new("Pair…", true, None);
    let forget_item = MenuItem::new("Forget token", false, None);
    let settings_item = MenuItem::new("Settings…", true, None);
    let quit_item = MenuItem::new("Quit", true, None);

    menu.append(&pair_item)
        .map_err(|e| anyhow!("menu.append(pair): {e}"))?;
    menu.append(&forget_item)
        .map_err(|e| anyhow!("menu.append(forget): {e}"))?;
    menu.append(&settings_item)
        .map_err(|e| anyhow!("menu.append(settings): {e}"))?;
    menu.append(&PredefinedMenuItem::separator())
        .map_err(|e| anyhow!("menu.append(separator): {e}"))?;
    menu.append(&quit_item)
        .map_err(|e| anyhow!("menu.append(quit): {e}"))?;

    let pair_id = pair_item.id().clone();
    let forget_id = forget_item.id().clone();
    let settings_id = settings_item.id().clone();
    let quit_id = quit_item.id().clone();

    let mut tray_builder = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("tinypipe — starting…");
    match load_tray_icon() {
        Some(icon) => tray_builder = tray_builder.with_icon(icon),
        // Non-fatal: tray-icon falls back to its built-in placeholder.
        None => warn!("tray icon asset failed to decode; using placeholder"),
    }
    let tray = tray_builder
        .build()
        .map_err(|e| anyhow!("TrayIconBuilder::build: {e}"))?;

    let state = Rc::new(RefCell::new(AppState {
        agent,
        tray,
        pair_id,
        settings_id,
        forget_id,
        quit_id,
        forget_item,
        pair_item,
        // Hold a reference so the app doesn't quit when no windows are
        // visible — this is a tray-resident process. The guard is kept
        // alive for the process lifetime by `AppState`.
        _hold: app.hold(),
    }));

    // Drain tray-icon's menu-event channel from a GLib idle handler so
    // menu actions run on the GTK main thread.
    let receiver = MenuEvent::receiver().clone();
    let state_for_idle = Rc::clone(&state);
    let app_for_idle = app.clone();
    glib::idle_add_local(move || {
        while let Ok(event) = receiver.try_recv() {
            let s = state_for_idle.borrow();
            let id = event.id();
            if *id == s.pair_id {
                crate::pair_window::show(&app_for_idle, Rc::clone(&s.agent));
            } else if *id == s.settings_id {
                crate::settings_window::show(&app_for_idle, Rc::clone(&s.agent));
            } else if *id == s.forget_id {
                if let Err(e) = s.agent.forget_token() {
                    warn!(error = %e, "forget_token failed");
                }
            } else if *id == s.quit_id {
                app_for_idle.quit();
            }
        }
        ControlFlow::Continue
    });

    // 500 ms tray refresh — tooltip + which menu items are enabled.
    let state_for_timer = Rc::clone(&state);
    glib::timeout_add_local(Duration::from_millis(500), move || {
        let s = state_for_timer.borrow();
        let view = s.agent.state();
        s.tray.set_tooltip(Some(&status_tip(&view))).ok();
        // tray-icon's set_enabled lives on MenuItem.
        s.pair_item
            .set_enabled(view.kind == AgentStateKind::Pairing);
        s.forget_item
            .set_enabled(view.kind == AgentStateKind::Authenticated);
        ControlFlow::Continue
    });

    Ok(())
}

fn status_label(state: &AgentStateView) -> &'static str {
    match state.kind {
        AgentStateKind::Absent => "JetKVM not detected",
        AgentStateKind::Pairing => "Waiting for pairing",
        AgentStateKind::Connecting => "Connecting…",
        AgentStateKind::Authenticated => "Connected",
        AgentStateKind::Transient => "Reconnecting…",
    }
}

fn status_tip(state: &AgentStateView) -> String {
    format!("tinypipe — {}", status_label(state))
}

/// Decode the 64×64 tray icon baked in at compile time. The PNG is generated
/// by `assets/generate-icons.sh` as straight 8-bit RGBA, so a plain decode
/// hands `Icon::from_rgba` exactly the buffer it wants. Returns `None` on any
/// decode surprise so the caller can fall back to tray-icon's placeholder.
fn load_tray_icon() -> Option<tray_icon::Icon> {
    const PNG: &[u8] = include_bytes!("../../../assets/icons/hicolor/64x64/apps/app.tinypipe.png");

    let mut reader = png::Decoder::new(PNG).read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    if info.color_type != png::ColorType::Rgba || info.bit_depth != png::BitDepth::Eight {
        return None;
    }
    buf.truncate(info.line_size * info.height as usize);
    tray_icon::Icon::from_rgba(buf, info.width, info.height).ok()
}

// Tray icon + agent need to outlive `setup()` since the closures captured
// in idle_add_local / timeout_add_local hold the Rc and keep them alive.
// Suppress the warning for unused values in `setup`'s return path.
#[allow(dead_code)]
fn _keepalive_anchor() {
    // No-op; documentation point.
}

// We intentionally don't drop `MainContext` here; GTK manages its lifetime.
fn _glib_context() -> MainContext {
    MainContext::default()
}
