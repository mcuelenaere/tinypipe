//! Pair-with-KVM window: a GTK4 `Entry` for the 52-char base32 token
//! plus Submit / Cancel. The entry MUST have keyboard focus while the
//! KVM device types its token; we `grab_focus()` on show.

use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{
    Align, Application, ApplicationWindow, Box as GtkBox, Button, Entry, Label, Orientation,
};
use tracing::warn;

use tinypipe_core::Agent;

pub fn show(app: &Application, agent: Rc<Agent>) {
    let window = ApplicationWindow::builder()
        .application(app)
        .title("tinypipe — pair")
        .default_width(460)
        .default_height(220)
        .resizable(false)
        .build();

    let vbox = GtkBox::new(Orientation::Vertical, 12);
    vbox.set_margin_top(20);
    vbox.set_margin_bottom(20);
    vbox.set_margin_start(20);
    vbox.set_margin_end(20);

    let title = Label::builder()
        .label("Pair with KVM device")
        .xalign(0.0)
        .build();
    title.add_css_class("title-2");
    vbox.append(&title);

    let instruction = Label::builder()
        .label(
            "Click \"Type token to host\" on your KVM device's web UI, or paste the 52-character token below.",
        )
        .xalign(0.0)
        .wrap(true)
        .build();
    vbox.append(&instruction);

    let entry = Entry::builder()
        .placeholder_text("AAAAA-BBBBB-CCCCC-DDDDD-EEEEE-FFFFF-GGGGG-HHHHH-IIIIIB")
        .build();
    vbox.append(&entry);

    let error_label = Label::builder().label("").xalign(0.0).build();
    error_label.add_css_class("error");
    vbox.append(&error_label);

    let button_row = GtkBox::new(Orientation::Horizontal, 8);
    button_row.set_halign(Align::End);
    let cancel_btn = Button::with_label("Cancel");
    let submit_btn = Button::with_label("Submit");
    submit_btn.add_css_class("suggested-action");
    button_row.append(&cancel_btn);
    button_row.append(&submit_btn);
    vbox.append(&button_row);

    window.set_child(Some(&vbox));

    // Hook up actions. Clone refs for each closure since GTK4's `connect_*`
    // takes `FnMut(&Self)` and we can't move the originals.
    {
        let window = window.clone();
        cancel_btn.connect_clicked(move |_| window.close());
    }

    {
        let window = window.clone();
        let entry = entry.clone();
        let error_label = error_label.clone();
        let agent = Rc::clone(&agent);
        submit_btn.connect_clicked(move |_| {
            let text = entry.text().to_string();
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return;
            }
            match agent.submit_token(trimmed) {
                Ok(()) => window.close(),
                Err(e) => {
                    warn!(error = %e, "submit_token failed");
                    error_label.set_label(&format!("{e}"));
                    entry.set_text("");
                }
            }
        });
    }

    // Pressing Enter inside the Entry should activate Submit.
    {
        let submit_btn = submit_btn.clone();
        entry.connect_activate(move |_| {
            submit_btn.activate();
        });
    }

    // Focus the entry on first show so device-typed keystrokes land here.
    {
        let entry = entry.clone();
        window.connect_show(move |_| {
            entry.grab_focus();
        });
    }

    window.present();
}
