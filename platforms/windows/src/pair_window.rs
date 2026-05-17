//! Pair-with-JetKVM window.
//!
//! Placeholder for step 8 of the build plan. Final implementation: a small
//! Win32 dialog with an `nwg::TextInput` that captures the 52-char base32
//! token (with hyphens, the JetKVM web UI types one per click) plus a
//! Submit button. The text field MUST have keyboard focus while the
//! JetKVM types its token, otherwise the keystrokes land in the wrong
//! window — same constraint as the macOS PairView.

use native_windows_gui as nwg;

use tinypipe_core::Agent;

pub fn show(_agent: &Agent) {
    // TODO(step 8 follow-up): build the real Win32 dialog with an EDIT
    // control + Submit + on-success agent.submit_token(). For now keep
    // a stub so the menu entry is wired and clickable.
    nwg::simple_message(
        "tinypipe — pair",
        "Pair window — implementation pending in a follow-up commit.",
    );
}
