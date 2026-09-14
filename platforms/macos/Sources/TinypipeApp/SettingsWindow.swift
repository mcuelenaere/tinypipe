//
//  SettingsWindow.swift
//  Small pane for v1 preferences: autostart toggle, device info, forget-token
//  button, where dropped files land, and a debug-logs toggle under Advanced.
//

import SwiftUI
import TinypipeCore

struct SettingsWindow: View {
    let agent: AgentObservable

    @State private var autostartLocal: Bool = false
    @State private var errorMessage: String? = nil

    /// Local mirror of the persisted "Enable debug logs" toggle, hydrated
    /// in `onAppear` from `UserDefaults` so the checkbox matches whatever
    /// `AgentObservable.init` already pushed to Rust at app launch.
    @State private var debugLogsEnabled: Bool = false

    /// Mirrors the "Always save dropped files here" choice made in the drop
    /// prompt. Without this, ticking it there would be a one-way door — the
    /// prompt never appears again to offer the checkbox back.
    @State private var alwaysUseDropDirectory: Bool = false
    @State private var dropDirectory: String = ""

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

            Section("Dropped files") {
                if dropDirectory.isEmpty {
                    Text("You'll be asked where to save each drop.")
                        .foregroundStyle(.secondary)
                        .font(.callout)
                } else {
                    LabeledContent("Folder", value: abbreviate(dropDirectory))
                    Toggle("Always save dropped files here", isOn: $alwaysUseDropDirectory)
                        .onChange(of: alwaysUseDropDirectory) { _, newValue in
                            agent.rememberDropDirectory(dropDirectory, alwaysUse: newValue)
                        }
                    Button("Forget this folder") {
                        agent.forgetDropDirectory()
                        refreshDropSettings()
                    }
                }
            }

            Section("Advanced settings") {
                Toggle("Enable debug logs", isOn: $debugLogsEnabled)
                    .onChange(of: debugLogsEnabled) { _, _ in applyDebugLogs() }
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
        .frame(width: 460, height: 380)
        .onAppear {
            autostartLocal = agent.autostartEnabled
            debugLogsEnabled = UserDefaults.standard.bool(
                forKey: AgentObservable.userDefaultsDebugLogsKey)
            refreshDropSettings()
        }
        // Keep the local toggle in sync if the agent's view of autostart
        // changes externally (e.g. via the smoke CLI).
        .onChange(of: agent.autostartEnabled) { _, newValue in
            autostartLocal = newValue
        }
    }

    private func refreshDropSettings() {
        dropDirectory = agent.rememberedDropDirectory ?? ""
        alwaysUseDropDirectory = agent.alwaysUseRememberedDropDirectory
    }

    /// `~`-relative where possible, so a long home path stays readable.
    private func abbreviate(_ path: String) -> String {
        (path as NSString).abbreviatingWithTildeInPath
    }

    /// Apply the checkbox state: push the matching EnvFilter spec to Rust
    /// (debug when on, info when off) so the change takes effect
    /// immediately, then persist the bool to `UserDefaults`. Surfaces
    /// any parse failure in `errorMessage` without touching the saved
    /// value.
    ///
    /// Note: the toggle-off spec is the explicit info spec, not the
    /// empty string, so toggling off mid-session actually drops the
    /// live filter back from debug. At app boot the empty-spec branch
    /// (in `AgentObservable.init`) still defers to `RUST_LOG` /
    /// `DEFAULT_FILTER`.
    private func applyDebugLogs() {
        let spec =
            debugLogsEnabled
            ? AgentObservable.debugLogFilterSpec
            : AgentObservable.infoLogFilterSpec
        if let err = agent.setLogFilter(spec) {
            errorMessage = err
            return
        }
        errorMessage = nil
        UserDefaults.standard.set(
            debugLogsEnabled, forKey: AgentObservable.userDefaultsDebugLogsKey)
    }
}
