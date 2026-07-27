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
    }

    var body: some Scene {
        MenuBarExtra("tinypipe", systemImage: agent.menuBarSystemImage) {
            MenuBarContent(agent: agent)
        }
        .menuBarExtraStyle(.menu)

        Window(WindowID.pairTitle, id: WindowID.pair) {
            PairWindow(agent: agent)
        }
        .windowResizability(.contentSize)

        // Settings scene rather than a plain Window — gives the dedicated
        // "Preferences" appearance (subtly tinted background so the .grouped
        // form sections render as cards) and integrates with the standard
        // openSettings() environment value.
        Settings {
            SettingsWindow(agent: agent)
        }
    }
}

enum WindowID {
    static let pair = "pair"
    /// Also used by `findWindow(titled:)` to locate the NSWindow — must
    /// match the `Window` scene's title.
    static let pairTitle = "Pair with KVM device"
}

/// Contents of the dropdown when the user clicks the menu-bar icon.
struct MenuBarContent: View {
    let agent: AgentObservable
    @Environment(\.openWindow) private var openWindow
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

    private func openPair() {
        // `openWindow(id:)` instantiates the SwiftUI Window scene if it
        // isn't open yet, but in `LSUIElement` apps it doesn't reliably
        // bring an already-open-but-buried window to the front. We force
        // both: activate the process, then locate the underlying NSWindow
        // and key/order-front it ourselves. The DispatchQueue tick gives
        // SwiftUI a runloop pass to materialise the NSWindow when this is
        // the first invocation.
        openWindow(id: WindowID.pair)
        DispatchQueue.main.async {
            NSApplication.shared.activate(ignoringOtherApps: true)
            if let window = findWindow(titled: WindowID.pairTitle) {
                window.level = .floating  // belt-and-suspenders alongside
                                          // PairWindow's WindowConfigurator
                window.makeKeyAndOrderFront(nil)
                window.orderFrontRegardless()
            }
        }
    }

    /// Wraps the SwiftUI `openSettings` environment action so we can also
    /// force-activate the app — LSUIElement apps don't auto-focus on
    /// scene open.
    private func showSettings() {
        openSettings()
        NSApplication.shared.activate(ignoringOtherApps: true)
    }

    /// Find a top-level `NSWindow` by exact title. The pair window's title
    /// is set in the `Window(_:id:)` initializer in `TinypipeApp.body`, so
    /// matching by title is stable. (SwiftUI's `NSWindow.identifier`
    /// derived from the scene id is undocumented and not relied on.)
    private func findWindow(titled title: String) -> NSWindow? {
        NSApplication.shared.windows.first { $0.title == title }
    }
}
