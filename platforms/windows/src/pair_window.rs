//! Pair-with-KVM window.
//!
//! Small Win32 dialog with a focused `nwg::TextInput` for the 52-character
//! base32 token, plus Submit / Cancel buttons. The input MUST have keyboard
//! focus while the KVM web UI's "Type token to host" feature streams
//! its keystrokes, otherwise they land in the wrong window.

use std::cell::RefCell;
use std::rc::Rc;

use native_windows_derive::NwgUi;
use native_windows_gui as nwg;
use nwg::NativeUi;
use tracing::warn;

use tinypipe_core::Agent;

#[derive(Default, NwgUi)]
pub struct PairUi {
    #[nwg_control(
        size: (460, 220),
        position: (400, 240),
        title: "tinypipe — pair",
        flags: "WINDOW|VISIBLE",
    )]
    #[nwg_events(OnWindowClose: [PairUi::on_close])]
    window: nwg::Window,

    #[nwg_control(
        text: "Pair with KVM device",
        position: (20, 15),
        size: (420, 22),
        font: Some(&data.bold),
    )]
    title_label: nwg::Label,

    #[nwg_resource(family: "Segoe UI", size: 14, weight: 700)]
    bold: nwg::Font,

    #[nwg_control(
        text: "Click \"Type token to host\" on your KVM device's web UI, or paste the 52-character token below.",
        position: (20, 45),
        size: (420, 40),
    )]
    instruction_label: nwg::Label,

    #[nwg_control(position: (20, 100), size: (420, 24), focus: true)]
    #[nwg_events(OnTextInput: [PairUi::on_text_changed])]
    token_input: nwg::TextInput,

    #[nwg_control(text: "", position: (20, 135), size: (420, 20))]
    error_label: nwg::Label,

    #[nwg_control(text: "Cancel", position: (240, 170), size: (100, 28))]
    #[nwg_events(OnButtonClick: [PairUi::on_cancel])]
    cancel_button: nwg::Button,

    #[nwg_control(text: "Submit", position: (350, 170), size: (90, 28))]
    #[nwg_events(OnButtonClick: [PairUi::on_submit])]
    submit_button: nwg::Button,

    // ----- non-control state -----
    agent: RefCell<Option<Rc<Agent>>>,
}

impl PairUi {
    fn on_text_changed(&self) {
        // Clear stale error as soon as the user starts editing again.
        self.error_label.set_text("");
    }

    fn on_submit(&self) {
        let borrow = self.agent.borrow();
        let Some(agent) = borrow.as_ref() else { return };
        let text = self.token_input.text();
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        match agent.submit_token(trimmed) {
            Ok(()) => {
                self.window.set_visible(false);
            }
            Err(e) => {
                warn!(error = %e, "submit_token failed");
                self.error_label.set_text(&format!("{e}"));
                self.token_input.set_text("");
            }
        }
    }

    fn on_cancel(&self) {
        self.window.set_visible(false);
    }

    fn on_close(&self) {
        self.window.set_visible(false);
    }
}

pub fn show(agent: Rc<Agent>) {
    let data = PairUi::default();
    let ui = PairUi::build_ui(data).expect("PairUi build_ui");
    *ui.agent.borrow_mut() = Some(agent);
    // Leak the UI handle so nwg keeps dispatching events to it after this
    // function returns. The leak is a few KB per pair-window open — fine for
    // an app that opens this window maybe once a session. A cleaner lifecycle
    // (thread_local Option that the close handler clears) is the right
    // long-term fix, but the borrow-checker dance with NwgUi-generated types
    // makes that fiddly; revisit if it ever matters.
    Box::leak(Box::new(ui));
}
