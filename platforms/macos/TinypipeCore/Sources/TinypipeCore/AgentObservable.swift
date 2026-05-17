//
//  AgentObservable.swift
//  @Observable wrapper around the Rust-side AgentHandle. Polls state every
//  500 ms so SwiftUI views refresh without us having to wire a callback
//  across the FFI boundary.
//
//  Lives in the `TinypipeCore` Swift Package — the hand-written Swift API
//  layer that hides the raw `TinypipeFFI` (swift-bridge) types from app
//  code. SwiftUI views `import TinypipeCore` and never see `AgentHandle`
//  or the C-bridge symbols directly.

import Combine
import Foundation
import TinypipeFFI

/// Mirror of `tinypipe_core::agent::AgentStateKind`. The Rust side returns
/// the kind as a lower-case string; we decode into this enum for type-safe
/// SwiftUI rendering.
public enum AgentState: String, CaseIterable, Sendable {
    case absent
    case pairing
    case connecting
    case authenticated
    case transient
    case unknown
}

@MainActor
@Observable
public final class AgentObservable {
    @ObservationIgnored private let handle: AgentHandle = .init()
    @ObservationIgnored private var timer: Timer?

    public private(set) var stateKind: AgentState = .absent
    public private(set) var deviceSerial: String = ""
    public private(set) var lastMessage: String = ""
    public private(set) var autostartEnabled: Bool = false

    public init() {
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

    public var statusLabel: String {
        switch stateKind {
        case .absent: return "JetKVM not detected"
        case .pairing: return "Waiting for pairing"
        case .connecting: return "Connecting…"
        case .authenticated: return "Connected"
        case .transient: return lastMessage.isEmpty ? "Reconnecting…" : lastMessage
        case .unknown: return "Unknown"
        }
    }

    public var menuBarSystemImage: String {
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
    public func refresh() {
        let kind = handle.stateKind().toString()
        stateKind = AgentState(rawValue: kind) ?? .unknown
        deviceSerial = handle.deviceSerial().toString()
        lastMessage = handle.lastMessage().toString()
        autostartEnabled = handle.isAutostartEnabled()
    }

    /// Persist a base32 pairing token to the OS keychain. Returns `nil` on
    /// success or an error message on failure.
    public func submitToken(_ base32: String) -> String? {
        let err = handle.submitToken(base32).toString()
        refresh()
        return err.isEmpty ? nil : err
    }

    @discardableResult
    public func forgetToken() -> String? {
        let err = handle.forgetToken().toString()
        refresh()
        return err.isEmpty ? nil : err
    }

    @discardableResult
    public func setAutostart(_ enabled: Bool) -> String? {
        let err = handle.setAutostart(enabled).toString()
        refresh()
        return err.isEmpty ? nil : err
    }
}
