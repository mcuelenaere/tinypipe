//
//  TinypipeApp.swift
//  Top-level SwiftUI App: menu-bar-only (no Dock icon), opens the pair window
//  on demand and the settings window from the menu.
//

import AppKit
import SwiftUI

@main
struct TinypipeApp: App {
    @State private var agent = AgentObservable()

    init() {
        // When run via `swift run` (no .app bundle / Info.plist), AppKit's
        // default activation policy can leave MenuBarExtra without a status
        // item slot. Forcing .accessory makes us a proper menu-bar-only app:
        // status item visible, no Dock icon. The same call is also what
        // LSUIElement=true in a bundled Info.plist would do.
        NSApplication.shared.setActivationPolicy(.accessory)
    }

    var body: some Scene {
        MenuBarExtra {
            MenuBarContent(agent: agent)
        } label: {
            // SwiftUI lets us pass a Label with both text and SF Symbol;
            // showing only the icon keeps the menu bar tidy.
            Image(systemName: agent.menuBarSystemImage)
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

/// Menu contents shown when the user clicks the menu-bar icon.
struct MenuBarContent: View {
    @Bindable var agent: AgentObservable
    @Environment(\.openWindow) private var openWindow

    var body: some View {
        Text(agent.statusLabel)
        if !agent.deviceSerial.isEmpty {
            Text("Device: \(agent.deviceSerial)")
        }

        Divider()

        if agent.stateKind == .pairing {
            Button("Pair…") {
                openWindow(id: WindowID.pair)
                NSApp.activate(ignoringOtherApps: true)
            }
        }

        if agent.stateKind == .authenticated {
            Button("Forget token") {
                _ = agent.forgetToken()
            }
        }

        Button("Settings…") {
            openWindow(id: WindowID.settings)
            NSApp.activate(ignoringOtherApps: true)
        }

        Divider()

        Button("Quit") {
            NSApp.terminate(nil)
        }
        .keyboardShortcut("q")
    }
}
