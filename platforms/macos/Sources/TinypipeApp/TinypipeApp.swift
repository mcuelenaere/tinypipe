//
//  TinypipeApp.swift
//
//  Menu-bar-only SwiftUI app. The Info.plist that xcodegen generates from
//  project.yml has LSUIElement=true, so AppKit registers us as an accessory
//  app at launch (no Dock icon, status item allowed) — no runtime activation
//  policy juggling needed.
//

import SwiftUI

@main
struct TinypipeApp: App {
    /// Owns the Rust-side AgentHandle and exposes its state via @Observable
    /// for the rest of the SwiftUI tree.
    @State private var agent = AgentObservable()

    var body: some Scene {
        MenuBarExtra("tinypipe", systemImage: agent.menuBarSystemImage) {
            MenuBarContent(agent: agent)
        }
        .menuBarExtraStyle(.menu)

        Window("Pair with JetKVM", id: WindowID.pair) {
            PairWindow(agent: agent)
        }
        .windowResizability(.contentSize)

        Window("Settings", id: WindowID.settings) {
            SettingsWindow(agent: agent)
        }
        .windowResizability(.contentSize)
    }
}

enum WindowID {
    static let pair = "pair"
    static let settings = "settings"
}

/// Contents of the dropdown when the user clicks the menu-bar icon.
struct MenuBarContent: View {
    let agent: AgentObservable
    @Environment(\.openWindow) private var openWindow

    var body: some View {
        // Status header echoes the menu-bar icon so the user has a visual
        // anchor — "yes, this menu came from tinypipe".
        Label(agent.statusLabel, systemImage: agent.menuBarSystemImage)
        if !agent.deviceSerial.isEmpty {
            Label("Device: \(agent.deviceSerial)", systemImage: "cable.connector")
        }

        Divider()

        if agent.stateKind == .pairing {
            Button(action: openPair) {
                Label("Pair…", systemImage: "key.horizontal.fill")
            }
        }
        if agent.stateKind == .authenticated {
            Button(action: { agent.forgetToken() }) {
                Label("Forget token", systemImage: "key.slash")
            }
        }
        Button(action: openSettings) {
            Label("Settings…", systemImage: "gearshape")
        }

        Divider()

        Button(action: { NSApplication.shared.terminate(nil) }) {
            Label("Quit", systemImage: "power")
        }
        .keyboardShortcut("q")
    }

    private func openPair() {
        openWindow(id: WindowID.pair)
        NSApplication.shared.activate(ignoringOtherApps: true)
    }

    private func openSettings() {
        openWindow(id: WindowID.settings)
        NSApplication.shared.activate(ignoringOtherApps: true)
    }
}
