//
//  DropDestinationPrompt.swift
//
//  Asks where a dropped drag's files should go.
//
//  The agent core deliberately doesn't choose, and doesn't prompt: a headless
//  target has nowhere to show a dialog, and "ask once then remember" is a
//  platform convention rather than a protocol rule. So core surfaces the drop
//  and waits (`AgentStateView.pending_destination`), and this is the macOS
//  answer to it.
//
//  Policy here: ask the first time, offer "Don't ask again", and honour a
//  remembered folder silently after that. The silent path lives in
//  `AgentObservable` and never reaches this file — by the time we're called, a
//  prompt is genuinely needed.
//

import AppKit
import TinypipeCore

@MainActor
enum DropDestinationPrompt {
    /// Present the folder picker for `drop` and answer the agent with the
    /// result. Cancelling declines the drop, so the sender isn't left waiting.
    static func present(for drop: PendingDrop, agent: AgentObservable) {
        // LSUIElement apps aren't focused when a panel opens, so the dialog
        // would otherwise appear behind whatever the user is looking at.
        NSApplication.shared.activate(ignoringOtherApps: true)

        let panel = NSOpenPanel()
        panel.canChooseDirectories = true
        panel.canChooseFiles = false
        panel.allowsMultipleSelection = false
        panel.canCreateDirectories = true
        panel.prompt = "Save"
        panel.title = "Save dropped files"
        panel.message = "Choose where to save \(drop.summary) dropped from the remote client."
        // Name the files so the user can tell what they're accepting; a long
        // list would blow up the panel, so cap it.
        panel.nameFieldLabel = fileList(drop.fileNames)
        panel.directoryURL = startingDirectory(agent: agent)

        let dontAsk = NSButton(checkboxWithTitle: "Always save dropped files here", target: nil, action: nil)
        dontAsk.state = .off
        panel.accessoryView = dontAsk
        panel.isAccessoryViewDisclosed = true

        let response = panel.runModal()
        guard response == .OK, let url = panel.url else {
            // Declining is a real answer: it releases the drop rather than
            // leaving the peer waiting on a destination that never comes.
            agent.rejectDrag(dragId: drop.dragId)
            return
        }

        let directory = url.path
        agent.rememberDropDirectory(directory, alwaysUse: dontAsk.state == .on)
        if let error = agent.setFileDestination(dragId: drop.dragId, directory: directory) {
            presentFailure(error)
        }
    }

    /// Where the picker opens: the folder last used, else Downloads.
    private static func startingDirectory(agent: AgentObservable) -> URL? {
        if let remembered = agent.rememberedDropDirectory {
            return URL(fileURLWithPath: remembered, isDirectory: true)
        }
        return FileManager.default.urls(for: .downloadsDirectory, in: .userDomainMask).first
    }

    /// A short, readable rendering of the incoming file names.
    private static func fileList(_ names: [String]) -> String {
        let shown = names.prefix(4).joined(separator: ", ")
        return names.count > 4 ? "\(shown), and \(names.count - 4) more" : shown
    }

    private static func presentFailure(_ message: String) {
        let alert = NSAlert()
        alert.alertStyle = .warning
        alert.messageText = "Couldn't save the dropped files"
        alert.informativeText = message
        alert.runModal()
    }
}
