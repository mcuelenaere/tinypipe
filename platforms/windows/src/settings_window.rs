//! Settings window.
//!
//! Placeholder for step 8 of the build plan. Final implementation: a small
//! Win32 dialog with a status read-out (state, device serial, last
//! message), an "Launch on login" checkbox driving `agent.set_autostart`,
//! and a "Forget pairing token" button.

use native_windows_gui as nwg;

use tinypipe_core::Agent;

pub fn show(_agent: &Agent) {
    // TODO(step 8 follow-up): build the real settings dialog. For now we
    // stub the menu entry so the tray is fully wired and clickable.
    nwg::simple_message(
        "tinypipe — settings",
        "Settings window — implementation pending in a follow-up commit.",
    );
}
