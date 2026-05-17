//
//  SettingsWindow.swift
//  Small pane for v1 preferences: autostart toggle, device info, forget-token
//  button. Future versions can add log-filter selection, theme, etc.
//

import SwiftUI
import TinypipeCore

struct SettingsWindow: View {
    let agent: AgentObservable

    @State private var autostartLocal: Bool = false
    @State private var errorMessage: String? = nil

    var body: some View {
        Form {
            Section("Status") {
                LabeledContent("State", value: agent.statusLabel)
                if !agent.deviceSerial.isEmpty {
                    LabeledContent("Device serial", value: agent.deviceSerial)
                }
                if !agent.lastMessage.isEmpty {
                    LabeledContent("Last message", value: agent.lastMessage)
                }
            }

            Section("Startup") {
                Toggle("Launch tinypipe on login", isOn: $autostartLocal)
                    .onChange(of: autostartLocal) { _, newValue in
                        if let err = agent.setAutostart(newValue) {
                            errorMessage = err
                            // Roll back the UI to match the actual state.
                            autostartLocal = agent.autostartEnabled
                        } else {
                            errorMessage = nil
                        }
                    }
            }

            Section("Pairing") {
                Button("Forget pairing token") {
                    if let err = agent.forgetToken() {
                        errorMessage = err
                    } else {
                        errorMessage = nil
                    }
                }
                .disabled(agent.stateKind == .absent)
            }

            if let error = errorMessage {
                Section {
                    Text(error)
                        .foregroundStyle(.red)
                        .font(.callout)
                }
            }
        }
        .formStyle(.grouped)
        .padding(8)
        .frame(width: 460, height: 360)
        .onAppear {
            autostartLocal = agent.autostartEnabled
        }
        // Keep the local toggle in sync if the agent's view of autostart
        // changes externally (e.g. via the smoke CLI).
        .onChange(of: agent.autostartEnabled) { _, newValue in
            autostartLocal = newValue
        }
    }
}
