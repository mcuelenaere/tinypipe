//! Windows-only nwg app: tray icon + popup menu + state-driven refresh.
//!
//! All real work happens inside `tinypipe_core::Agent` (HID + clipboard +
//! state machine + keychain + autostart); this file just paints the tray
//! and wires menu clicks to Agent methods or sub-windows.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use anyhow::{anyhow, Result};
use native_windows_derive::NwgUi;
use native_windows_gui as nwg;
use nwg::NativeUi;
use tracing::{info, warn};

use tinypipe_core::{Agent, AgentStateKind, AgentStateView, KeyringStore};

use crate::discovery;

pub fn run() -> Result<()> {
    nwg::init().map_err(|e| anyhow!("nwg::init: {e:?}"))?;
    nwg::Font::set_global_family("Segoe UI").map_err(|e| anyhow!("set_global_family: {e:?}"))?;

    let app_data = TinypipeApp::default();
    let app = TinypipeApp::build_ui(app_data).map_err(|e| anyhow!("build_ui: {e:?}"))?;

    // Start the WinRT mDNS browser FIRST so the receiver is ready by
    // the time the supervisor starts pulling from it. Browser parks on
    // its own thread and pushes Candidates into the channel below via
    // WinRT event callbacks fired off the system thread pool.
    let candidates_rx = discovery::start_browser();
    // Start the Rust agent. The Agent owns its own worker thread; we just
    // poll its state from the UI thread's 500 ms timer. Wrap in Rc so the
    // pair / settings sub-windows can share a reference. `start_with`
    // takes the candidate receiver — without this the supervisor would
    // sit in Absent forever.
    *app.agent.borrow_mut() = Some(Rc::new(Agent::start_with(
        Box::new(KeyringStore::new()),
        Some(candidates_rx),
    )));
    info!("agent started");
    app.refresh();

    nwg::dispatch_thread_events();
    Ok(())
}

#[derive(Default, NwgUi)]
pub struct TinypipeApp {
    /// Reads resources already linked into the running .exe (the current
    /// module). build.rs + resources/tinypipe.rc embed the icon as id 1.
    #[nwg_resource]
    embed: nwg::EmbedResource,

    /// Default tray icon, loaded from embedded resource id 1.
    #[nwg_resource(source_embed: Some(&data.embed), source_embed_id: 1)]
    icon_default: nwg::Icon,

    /// Hidden message-only window that hosts the tray + timer + popup menu.
    #[nwg_control]
    window: nwg::MessageWindow,

    #[nwg_control(icon: Some(&data.icon_default), tip: Some("tinypipe"))]
    #[nwg_events(
        MousePressLeftUp: [TinypipeApp::show_tray_menu],
        OnContextMenu: [TinypipeApp::show_tray_menu]
    )]
    tray: nwg::TrayNotification,

    #[nwg_control(parent: window, popup: true)]
    tray_menu: nwg::Menu,

    // The connection state + device serial live in the tray tooltip
    // (hover the icon to see them) — nwg::MenuItem doesn't support
    // runtime text changes, so a "Status: foo" menu row would freeze
    // on whatever it was created with.
    #[nwg_control(parent: tray_menu, text: "Pair…")]
    #[nwg_events(OnMenuItemSelected: [TinypipeApp::open_pair])]
    pair_item: nwg::MenuItem,

    #[nwg_control(parent: tray_menu, text: "Forget token")]
    #[nwg_events(OnMenuItemSelected: [TinypipeApp::forget_token])]
    forget_item: nwg::MenuItem,

    #[nwg_control(parent: tray_menu, text: "Settings…")]
    #[nwg_events(OnMenuItemSelected: [TinypipeApp::open_settings])]
    settings_item: nwg::MenuItem,

    #[nwg_control(parent: tray_menu)]
    sep2: nwg::MenuSeparator,

    #[nwg_control(parent: tray_menu, text: "Quit")]
    #[nwg_events(OnMenuItemSelected: [TinypipeApp::quit])]
    quit_item: nwg::MenuItem,

    /// Polls Agent state every 500 ms to refresh the tray tooltip and the
    /// enabled/disabled state of menu items.
    #[nwg_control(parent: window, interval: Duration::from_millis(500), active: true)]
    #[nwg_events(OnTimerTick: [TinypipeApp::refresh])]
    refresh_timer: nwg::AnimationTimer,

    // ----- non-control state -----
    agent: RefCell<Option<Rc<Agent>>>,
}

impl TinypipeApp {
    fn show_tray_menu(&self) {
        let (x, y) = nwg::GlobalCursor::position();
        self.tray_menu.popup(x, y);
    }

    fn refresh(&self) {
        let borrow = self.agent.borrow();
        let Some(agent) = borrow.as_ref() else { return };
        let state = agent.state();

        self.tray.set_tip(&status_tip(&state));

        // Surface state-appropriate actions in the menu.
        self.pair_item
            .set_enabled(state.kind == AgentStateKind::Pairing);
        self.forget_item
            .set_enabled(state.kind == AgentStateKind::Authenticated);
    }

    fn open_pair(&self) {
        if let Some(agent) = self.agent.borrow().as_ref() {
            crate::pair_window::show(Rc::clone(agent));
        }
    }

    fn open_settings(&self) {
        if let Some(agent) = self.agent.borrow().as_ref() {
            crate::settings_window::show(Rc::clone(agent));
        }
    }

    fn forget_token(&self) {
        if let Some(agent) = self.agent.borrow().as_ref() {
            if let Err(e) = agent.forget_token() {
                warn!(error = %e, "forget_token failed");
                let params = nwg::MessageParams {
                    title: "tinypipe — forget token",
                    content: &format!("{e}"),
                    buttons: nwg::MessageButtons::Ok,
                    icons: nwg::MessageIcons::Warning,
                };
                nwg::modal_message(&self.window, &params);
            }
        }
        self.refresh();
    }

    fn quit(&self) {
        nwg::stop_thread_dispatch();
    }
}

fn status_label(state: &AgentStateView) -> &'static str {
    match state.kind {
        AgentStateKind::Absent => "KVM device not detected",
        AgentStateKind::Pairing => "Waiting for pairing",
        AgentStateKind::Connecting => "Connecting…",
        AgentStateKind::Authenticated => "Connected",
        AgentStateKind::Transient => "Reconnecting…",
    }
}

fn status_tip(state: &AgentStateView) -> String {
    format!("tinypipe — {}", status_label(state))
}
