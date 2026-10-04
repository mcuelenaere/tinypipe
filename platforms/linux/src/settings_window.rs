//! Settings window: status read-out, autostart checkbox, forget-device.
//!
//! Status values are read once on open via `Agent::state()`. The window is
//! transient — the user re-opens it to see fresh values. The live state
//! changes are reflected in the tray tooltip via `linux_impl`'s 500 ms
//! timer.

use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{
    Align, Application, ApplicationWindow, Box as GtkBox, Button, CheckButton, Label, Orientation,
};
use tracing::warn;

use tinypipe_core::{Agent, AgentStateKind, AgentStateView};

pub fn show(app: &Application, agent: Rc<Agent>) {
    let state = agent.state();
    let window = ApplicationWindow::builder()
        .application(app)
        .title("tinypipe — settings")
        .default_width(480)
        .default_height(360)
        .resizable(false)
        .build();

    let vbox = GtkBox::new(Orientation::Vertical, 16);
    vbox.set_margin_top(20);
    vbox.set_margin_bottom(20);
    vbox.set_margin_start(20);
    vbox.set_margin_end(20);

    // -------- Status section --------
    vbox.append(&section_header("Status"));
    vbox.append(&label_line(&format!("State: {}", state_label(&state))));
    if !state.device_serial.is_empty() {
        vbox.append(&label_line(&format!(
            "Device serial: {}",
            state.device_serial
        )));
    }
    if let Some(msg) = state.last_message.as_ref() {
        vbox.append(&label_line(&format!("Last message: {msg}")));
    }

    // -------- Startup section --------
    vbox.append(&section_header("Startup"));
    let autostart_check = CheckButton::with_label("Launch tinypipe on login");
    autostart_check.set_active(agent.is_autostart_enabled().unwrap_or(false));
    {
        let agent = Rc::clone(&agent);
        autostart_check.connect_toggled(move |check| {
            let want = check.is_active();
            if let Err(e) = agent.set_autostart(want) {
                warn!(error = %e, "set_autostart failed");
                // Roll the checkbox back to the actual state.
                check.set_active(!want);
            }
        });
    }
    vbox.append(&autostart_check);

    // -------- Pairing section --------
    vbox.append(&section_header("Pairing"));
    let forget_btn = Button::with_label("Forget this device");
    forget_btn.set_sensitive(state.kind == AgentStateKind::Authenticated);
    {
        let agent = Rc::clone(&agent);
        let window = window.clone();
        forget_btn.connect_clicked(move |_| {
            if let Err(e) = agent.forget_device() {
                warn!(error = %e, "forget_device failed");
            } else {
                window.close();
            }
        });
    }
    let forget_row = GtkBox::new(Orientation::Horizontal, 8);
    forget_row.set_halign(Align::Start);
    forget_row.append(&forget_btn);
    vbox.append(&forget_row);

    window.set_child(Some(&vbox));
    window.present();
}

fn section_header(text: &str) -> Label {
    let lbl = Label::builder().label(text).xalign(0.0).build();
    lbl.add_css_class("title-4");
    lbl
}

fn label_line(text: &str) -> Label {
    Label::builder().label(text).xalign(0.0).build()
}

fn state_label(state: &AgentStateView) -> &'static str {
    match state.kind {
        AgentStateKind::Absent => "KVM device not detected",
        AgentStateKind::Pairing => "Waiting for approval",
        AgentStateKind::Connecting => "Connecting…",
        AgentStateKind::Authenticated => "Connected",
        AgentStateKind::Transient => "Reconnecting…",
    }
}
