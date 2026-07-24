//! Settings window.
//!
//! Status read-out, autostart checkbox, and a "Forget pairing token" button.
//! Status / device fields refresh from `Agent::state()` once on open;
//! they're informational only — the live state changes in the tray tooltip.

use std::cell::RefCell;
use std::rc::Rc;

use native_windows_derive::NwgUi;
use native_windows_gui as nwg;
use nwg::NativeUi;
use tracing::warn;

use tinypipe_core::{Agent, AgentStateKind, AgentStateView};

#[derive(Default, NwgUi)]
pub struct SettingsUi {
    #[nwg_control(
        size: (480, 280),
        position: (380, 220),
        title: "tinypipe — settings",
        flags: "WINDOW|VISIBLE",
    )]
    #[nwg_events(OnWindowClose: [SettingsUi::on_close])]
    window: nwg::Window,

    // ---- Status section ----
    #[nwg_control(
        text: "Status",
        position: (20, 15),
        size: (200, 22),
        font: Some(&data.bold),
    )]
    status_header: nwg::Label,

    #[nwg_resource(family: "Segoe UI", size: 14, weight: 700)]
    bold: nwg::Font,

    #[nwg_control(text: "State: …", position: (20, 40), size: (440, 18))]
    state_label: nwg::Label,

    #[nwg_control(text: "Device serial: —", position: (20, 60), size: (440, 18))]
    device_label: nwg::Label,

    #[nwg_control(text: "Last message: —", position: (20, 80), size: (440, 18))]
    message_label: nwg::Label,

    // ---- Startup section ----
    #[nwg_control(
        text: "Startup",
        position: (20, 120),
        size: (200, 22),
        font: Some(&data.bold),
    )]
    startup_header: nwg::Label,

    #[nwg_control(text: "Launch tinypipe on login", position: (20, 145), size: (300, 22))]
    #[nwg_events(OnButtonClick: [SettingsUi::on_autostart_toggle])]
    autostart_checkbox: nwg::CheckBox,

    // ---- Pairing section ----
    #[nwg_control(
        text: "Pairing",
        position: (20, 185),
        size: (200, 22),
        font: Some(&data.bold),
    )]
    pairing_header: nwg::Label,

    #[nwg_control(text: "Forget pairing token", position: (20, 210), size: (180, 28))]
    #[nwg_events(OnButtonClick: [SettingsUi::on_forget])]
    forget_button: nwg::Button,

    #[nwg_control(text: "", position: (210, 215), size: (250, 20))]
    error_label: nwg::Label,

    // ----- non-control state -----
    agent: RefCell<Option<Rc<Agent>>>,
}

impl SettingsUi {
    /// Paint state into the read-out labels and sync the autostart checkbox.
    fn refresh(&self) {
        let borrow = self.agent.borrow();
        let Some(agent) = borrow.as_ref() else { return };
        let state = agent.state();

        self.state_label
            .set_text(&format!("State: {}", state_label(&state)));
        if state.device_serial.is_empty() {
            self.device_label.set_text("Device serial: —");
        } else {
            self.device_label
                .set_text(&format!("Device serial: {}", state.device_serial));
        }
        if let Some(msg) = state.last_message.as_ref() {
            self.message_label.set_text(&format!("Last message: {msg}"));
        } else {
            self.message_label.set_text("Last message: —");
        }

        match agent.is_autostart_enabled() {
            Ok(enabled) => self.autostart_checkbox.set_check_state(if enabled {
                nwg::CheckBoxState::Checked
            } else {
                nwg::CheckBoxState::Unchecked
            }),
            Err(e) => warn!(error = %e, "is_autostart_enabled failed"),
        }

        // Forget is only useful when there's a paired device.
        self.forget_button
            .set_enabled(state.kind == AgentStateKind::Authenticated);
    }

    fn on_autostart_toggle(&self) {
        let want_on = self.autostart_checkbox.check_state() == nwg::CheckBoxState::Checked;
        let borrow = self.agent.borrow();
        let Some(agent) = borrow.as_ref() else { return };
        if let Err(e) = agent.set_autostart(want_on) {
            warn!(error = %e, "set_autostart failed");
            self.error_label.set_text(&format!("{e}"));
            // Roll the checkbox back to the real state.
            self.refresh();
        } else {
            self.error_label.set_text("");
        }
    }

    fn on_forget(&self) {
        let borrow = self.agent.borrow();
        let Some(agent) = borrow.as_ref() else { return };
        if let Err(e) = agent.forget_token() {
            warn!(error = %e, "forget_token failed");
            self.error_label.set_text(&format!("{e}"));
        } else {
            self.error_label.set_text("");
            self.refresh();
        }
    }

    fn on_close(&self) {
        self.window.set_visible(false);
    }
}

fn state_label(state: &AgentStateView) -> &'static str {
    match state.kind {
        AgentStateKind::Absent => "KVM device not detected",
        AgentStateKind::Pairing => "Waiting for pairing",
        AgentStateKind::Connecting => "Connecting…",
        AgentStateKind::Authenticated => "Connected",
        AgentStateKind::Transient => "Reconnecting…",
    }
}

pub fn show(agent: Rc<Agent>) {
    let data = SettingsUi::default();
    let ui = SettingsUi::build_ui(data).expect("SettingsUi build_ui");
    *ui.agent.borrow_mut() = Some(agent);
    ui.refresh();
    Box::leak(Box::new(ui));
}
