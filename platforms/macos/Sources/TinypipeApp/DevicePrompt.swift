//
//  DevicePrompt.swift
//
//  Asks whether a newly detected KVM device may connect — this app's
//  "Allow accessory to connect?".
//
//  Core surfaces the device and waits (`AgentState.pairing`). `AgentObservable`
//  calls in here once each time that state is entered or its device changes,
//  so a "Don't Allow" sticks until the device is forgotten or the app
//  restarts. The menu's "Connect to KVM device" item is the way back.
//

import AppKit
import TinypipeCore

@MainActor
enum DevicePrompt {
    /// Ask whether `deviceId` may connect, and allow it on "Allow".
    static func present(deviceId: String, agent: AgentObservable) {
        // LSUIElement apps aren't focused when an alert opens, so it would
        // otherwise appear behind whatever the user is looking at.
        NSApplication.shared.activate(ignoringOtherApps: true)

        let alert = NSAlert()
        alert.messageText = "Allow KVM device to connect?"
        alert.informativeText = details(deviceId: deviceId, agent: agent)
        alert.addButton(withTitle: "Allow")
        alert.addButton(withTitle: "Don't Allow")
        if alert.runModal() == .alertFirstButtonReturn {
            allow(deviceId: deviceId, agent: agent)
        }
    }

    /// Allow `deviceId`, saying so when it fails rather than leaving the user
    /// wondering why nothing connects.
    static func allow(deviceId: String, agent: AgentObservable) {
        guard let error = agent.allowDevice(deviceId) else { return }
        let alert = NSAlert()
        alert.alertStyle = .warning
        alert.messageText = "Couldn't allow the KVM device"
        alert.informativeText = error
        alert.runModal()
    }

    /// What we know about the device, so the user can tell it's theirs — and
    /// spot one answering over the wrong interface.
    private static func details(deviceId: String, agent: AgentObservable) -> String {
        var lines = ["ID: \(deviceId)"]
        if !agent.deviceMac.isEmpty {
            lines.append("MAC: \(agent.deviceMac)")
        }
        if !agent.deviceInterface.isEmpty {
            lines.append("Interface: \(agent.deviceInterface)")
        }
        // Why we're asking again, e.g. the device's identity changed.
        if !agent.lastMessage.isEmpty {
            lines.append("\n\(agent.lastMessage)")
        }
        lines.append(
            "\nIts remote user will be able to share this computer's clipboard and drop files onto it."
        )
        return lines.joined(separator: "\n")
    }
}
