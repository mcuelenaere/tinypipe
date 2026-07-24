//
//  PairWindow.swift
//  Single focused text field that captures the 52-char base32 token the
//  KVM device types via its USB HID keyboard. This is the highest-stakes
//  window in the app — the TextField MUST have keyboard focus when the KVM
//  web UI's "Type token to host" button is clicked, otherwise keystrokes
//  land in the wrong place.
//

import AppKit
import SwiftUI
import TinypipeCore

struct PairWindow: View {
    let agent: AgentObservable
    @Environment(\.dismissWindow) private var dismissWindow

    @State private var input: String = ""
    @State private var errorMessage: String? = nil
    @FocusState private var fieldIsFocused: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            Text("Pair with KVM device")
                .font(.title2)
                .bold()

            Text(
                "Click \"Type token to host\" on your KVM device's web UI now. "
                    + "The device will type the 52-character pairing code into "
                    + "the field below. You can also paste it manually."
            )
            .foregroundStyle(.secondary)
            .fixedSize(horizontal: false, vertical: true)

            TextField(
                "Pairing token",
                text: $input,
                prompt: Text("AAAAA-BBBBB-CCCCC-DDDDD-EEEEE-FFFFF-GGGGG-HHHHH-IIIIIB")
            )
            .textFieldStyle(.roundedBorder)
            .focused($fieldIsFocused)
            .onAppear { fieldIsFocused = true }
            // Cocoa unfocuses fields when the window loses key state; refocus
            // when the user clicks back in.
            .onChange(of: fieldIsFocused) { _, focused in
                if !focused && !looksDone(input) {
                    DispatchQueue.main.async { fieldIsFocused = true }
                }
            }

            if let error = errorMessage {
                Text(error)
                    .foregroundStyle(.red)
                    .font(.callout)
            }

            HStack {
                Button("Cancel") {
                    dismissWindow(id: WindowID.pair)
                }
                .keyboardShortcut(.cancelAction)
                Spacer()
                Button("Submit") {
                    submit()
                }
                .keyboardShortcut(.defaultAction)
                .disabled(input.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            }
        }
        .padding(24)
        .frame(width: 460)
        .onAppear { errorMessage = nil }
        // Pin the underlying NSWindow above other apps and make it follow
        // the user across Spaces — the pairing flow is the user's whole
        // current focus, it shouldn't get buried.
        .background(
            WindowConfigurator { window in
                window.level = .floating
                window.collectionBehavior.insert(.canJoinAllSpaces)
                window.collectionBehavior.insert(.fullScreenAuxiliary)
                window.hidesOnDeactivate = false
                // Keep the window's title bar visible but compact, and don't
                // let macOS animate it into / out of fullscreen with another
                // app — `.fullScreenAuxiliary` keeps it as an overlay.
            }
        )
    }

    /// Heuristic: "the KVM device probably finished typing" — 52 base32
    /// chars, or 52+ once hyphens are stripped.
    private func looksDone(_ text: String) -> Bool {
        let stripped = text.replacingOccurrences(of: "-", with: "")
        return stripped.count >= 52
    }

    private func submit() {
        let trimmed = input.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        if let err = agent.submitToken(trimmed) {
            errorMessage = err
            return
        }
        errorMessage = nil
        input = ""
        dismissWindow(id: WindowID.pair)
    }
}

/// Embeds an invisible `NSView` in the SwiftUI view tree so we can grab
/// the host `NSWindow` and apply AppKit-level configuration (window
/// level, space collection behaviour) that SwiftUI's `Scene` modifiers
/// don't expose. The closure may fire multiple times — once when the
/// view is first inserted, again on layout updates — so it should be
/// idempotent.
private struct WindowConfigurator: NSViewRepresentable {
    let configure: (NSWindow) -> Void

    func makeNSView(context: Context) -> NSView {
        let view = NSView()
        // `view.window` is `nil` synchronously during `makeNSView` because
        // the view hasn't been added to the window's content view hierarchy
        // yet. Defer one runloop tick.
        DispatchQueue.main.async { [weak view] in
            if let window = view?.window {
                configure(window)
            }
        }
        return view
    }

    func updateNSView(_ nsView: NSView, context: Context) {
        DispatchQueue.main.async { [weak nsView] in
            if let window = nsView?.window {
                configure(window)
            }
        }
    }
}
