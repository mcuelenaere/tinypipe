//
//  TinypipeApp.swift
//
//  Menu-bar-only SwiftUI app. The Info.plist that xcodegen generates from
//  project.yml has LSUIElement=true, so AppKit registers us as an accessory
//  app at launch (no Dock icon, status item allowed) — no runtime activation
//  policy juggling needed.
//

import SwiftUI
import TinypipeCore

@main
struct TinypipeApp: App {
    /// Owns the Rust-side AgentHandle and exposes its state via @Observable
    /// for the rest of the SwiftUI tree.
    @State private var agent = AgentObservable()

    init() {
        // Core surfaces a dropped drag and waits for somewhere to put it. Wire
        // that to the folder picker here, in the app layer — the agent stays
        // free of UI, and the remembered-folder path answers without prompting
        // (see AgentObservable.handlePendingDrop).
        let agent = self._agent.wrappedValue
        agent.pendingDropHandler = { [weak agent] drop in
            guard let agent else { return }
            DropDestinationPrompt.present(for: drop, agent: agent)
        }
        // Likewise a newly detected device waits for the user to allow it.
        agent.newDeviceHandler = { [weak agent] deviceId in
            guard let agent else { return }
            DevicePrompt.present(deviceId: deviceId, agent: agent)
        }
    }

    var body: some Scene {
        MenuBarExtra("tinypipe", systemImage: agent.menuBarSystemImage) {
            MenuBarContent(agent: agent)
        }
        .menuBarExtraStyle(.menu)

        // Settings scene rather than a plain Window — gives the dedicated
        // "Preferences" appearance (subtly tinted background so the .grouped
        // form sections render as cards) and integrates with the standard
        // openSettings() environment value.
        Settings {
            SettingsWindow(agent: agent)
        }
    }
}

/// Contents of the dropdown when the user clicks the menu-bar icon.
struct MenuBarContent: View {
    let agent: AgentObservable
    @Environment(\.openSettings) private var openSettings

    var body: some View {
        // Status header echoes the menu-bar icon so the user has a visual
        // anchor — "yes, this menu came from tinypipe".
        Label(agent.statusLabel, systemImage: agent.menuBarSystemImage)
        if !agent.deviceSerial.isEmpty {
            Label("Device: \(agent.deviceSerial)", systemImage: "cable.connector")
        }

        // Sampled as the menu is built, not observed: progress advances once
        // per frame and has no business waking the UI that often.
        let transfers = agent.currentTransfers()
        if !transfers.isEmpty {
            Divider()
            ForEach(transfers) { t in
                Label(transferLabel(t), systemImage: t.inbound ? "arrow.down.circle" : "arrow.up.circle")
            }
        }

        Divider()

        // The way back after "Don't Allow": connect without asking again.
        if agent.stateKind == .pairing {
            Button(action: { DevicePrompt.allow(deviceId: agent.deviceSerial, agent: agent) }) {
                Label("Connect to KVM device", systemImage: "checkmark.shield")
            }
        }
        if agent.stateKind == .authenticated {
            Button(action: { agent.forgetDevice() }) {
                Label("Forget this device", systemImage: "xmark.shield")
            }
        }
        Button(action: showSettings) {
            Label("Settings…", systemImage: "gearshape")
        }

        Divider()

        Button(action: { NSApplication.shared.terminate(nil) }) {
            Label("Quit", systemImage: "power")
        }
        .keyboardShortcut("q")
    }

    /// "photo.png — 42%", or just the name when the size is unknown.
    private func transferLabel(_ t: TransferProgress) -> String {
        guard let fraction = t.fraction else { return t.label }
        return "\(t.label) — \(Int(fraction * 100))%"
    }

    /// Wraps the SwiftUI `openSettings` environment action so we can also
    /// force-activate the app — LSUIElement apps don't auto-focus on
    /// scene open.
    private func showSettings() {
        openSettings()
        NSApplication.shared.activate(ignoringOtherApps: true)
    }
}
