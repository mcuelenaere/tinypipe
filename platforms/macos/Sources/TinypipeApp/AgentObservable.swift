//
//  AgentObservable.swift
//  @Observable wrapper around the Rust-side AgentHandle. Polls state every
//  500 ms so SwiftUI views refresh without us having to wire a callback
//  across the FFI boundary.
//

import Combine
import Foundation
import TinypipeCoreSwift

/// Mirror of `tinypipe_core::agent::AgentStateKind`. The Rust side returns
/// the kind as a lower-case string; we decode into this enum for type-safe
/// SwiftUI rendering.
enum AgentState: String, CaseIterable {
    case absent
    case pairing
    case connecting
    case authenticated
    case transient
    case unknown
}

@MainActor
@Observable
final class AgentObservable {
    @ObservationIgnored private let handle: AgentHandle = .init()
    @ObservationIgnored private var timer: Timer?

    private(set) var stateKind: AgentState = .absent
    private(set) var deviceSerial: String = ""
    private(set) var lastMessage: String = ""
    private(set) var autostartEnabled: Bool = false

    init() {
        timer = Timer.scheduledTimer(withTimeInterval: 0.5, repeats: true) { [weak self] _ in
            Task { @MainActor in self?.refresh() }
        }
        refresh()
    }

    deinit {
        timer?.invalidate()
        // AgentHandle's deinit calls the Rust-side __swift_bridge__$AgentHandle$_free,
        // which drops the Rust Agent and signals its worker thread to stop.
    }

    // MARK: - Computed labels

    var statusLabel: String {
        switch stateKind {
        case .absent: return "JetKVM not detected"
        case .pairing: return "Waiting for pairing"
        case .connecting: return "Connecting…"
        case .authenticated: return "Connected"
        case .transient: return lastMessage.isEmpty ? "Reconnecting…" : lastMessage
        case .unknown: return "Unknown"
        }
    }

    var menuBarSystemImage: String {
        switch stateKind {
        case .authenticated: return "doc.on.clipboard.fill"
        case .pairing: return "lock.shield"
        case .connecting: return "ellipsis.circle"
        case .transient: return "exclamationmark.triangle"
        default: return "doc.on.clipboard"
        }
    }

    // MARK: - Actions

    /// Poll the Rust side for current state. Triggered by the timer and after
    /// any mutation (`submitToken`, `forgetToken`, …).
    func refresh() {
        let kind = handle.stateKind().toString()
        stateKind = AgentState(rawValue: kind) ?? .unknown
        deviceSerial = handle.deviceSerial().toString()
        lastMessage = handle.lastMessage().toString()
        autostartEnabled = handle.isAutostartEnabled()
    }

    /// Persist a base32 pairing token to the OS keychain. Returns `nil` on
    /// success or an error message on failure.
    func submitToken(_ base32: String) -> String? {
        let err = handle.submitToken(base32).toString()
        refresh()
        return err.isEmpty ? nil : err
    }

    @discardableResult
    func forgetToken() -> String? {
        let err = handle.forgetToken().toString()
        refresh()
        return err.isEmpty ? nil : err
    }

    @discardableResult
    func setAutostart(_ enabled: Bool) -> String? {
        let err = handle.setAutostart(enabled: enabled).toString()
        refresh()
        return err.isEmpty ? nil : err
    }
}
