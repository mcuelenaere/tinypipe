//
//  PairWindow.swift
//  Single focused text field that captures the 52-char base32 token the
//  JetKVM types via its USB HID keyboard. This is the highest-stakes window
//  in the app — the TextField MUST have keyboard focus when the JetKVM web
//  UI's "Type token to host" button is clicked, otherwise keystrokes land
//  in the wrong place.
//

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
            Text("Pair with JetKVM")
                .font(.title2)
                .bold()

            Text(
                "Click \"Type token to host\" on the JetKVM web UI now. The "
                    + "JetKVM will type the 52-character pairing code into the "
                    + "field below. You can also paste it manually."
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
    }

    /// Heuristic: "the JetKVM probably finished typing" — 52 base32 chars,
    /// or 52+ once hyphens are stripped.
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
