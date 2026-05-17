//
//  AgentObservable.swift
//  @Observable wrapper around the Rust-side AgentHandle.
//
//  Event-driven, not poll-based: a dedicated background `Thread` parks
//  in `handle.waitForState(lastVersion)`, blocked inside Rust's
//  `Condvar::wait_while` until the supervisor publishes a state mutation.
//  On each wakeup the thread hops back to the main queue and re-snapshots
//  the four observable fields, then re-parks. There's no timer, no fixed
//  poll interval — UIs update with the same latency as the supervisor.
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
    @ObservationIgnored private var observerThread: Thread?

    public private(set) var stateKind: AgentState = .absent
    public private(set) var deviceSerial: String = ""
    public private(set) var lastMessage: String = ""
    public private(set) var autostartEnabled: Bool = false

    public init() {
        // Initial snapshot before the observer parks so there's never a
        // visible "defaults shown" window between init and the first push.
        refresh()
        startObserver()
    }

    deinit {
        // Unblock the observer's `waitForState` so it can release its
        // captured `AgentHandle` reference; the Rust side's `close()` then
        // unwinds the supervisor + tokio runtime as `AgentHandle` deinits.
        handle.wakeStateWaiters()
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

    /// Persist a base32 pairing token to the OS keychain. Returns `nil` on
    /// success or an error message on failure. The next supervisor state
    /// change (typically Pairing → Connecting → Authenticated) lands via
    /// the observer thread; we still take an immediate snapshot so the UI
    /// reflects any error in `lastMessage` synchronously.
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

    // MARK: - Internal

    /// Pull all four observable fields from the Rust side in one go.
    /// Called from the main actor (init + post-action snapshots + observer
    /// wakeups dispatched back via `DispatchQueue.main.async`).
    private func refresh() {
        let kind = handle.stateKind().toString()
        stateKind = AgentState(rawValue: kind) ?? .unknown
        deviceSerial = handle.deviceSerial().toString()
        lastMessage = handle.lastMessage().toString()
        autostartEnabled = handle.isAutostartEnabled()
    }

    /// Spawn the background thread that blocks on `waitForState` and
    /// dispatches each wakeup back to the main queue.
    ///
    /// We use a plain `Thread` rather than a `Task.detached` because the
    /// inner `waitForState` is a blocking C call — parking it on Swift's
    /// shared cooperative thread pool would starve other Tasks. A dedicated
    /// utility-priority thread sidesteps that.
    private func startObserver() {
        // Capture the handle by value so the thread holds a strong
        // reference of its own; that keeps the Rust Agent alive long enough
        // for the thread to observe the close-sentinel cleanly on shutdown
        // (see `deinit`).
        let handle = self.handle
        let thread = Thread { [weak self] in
            // Anchor at the current version so we only react to changes
            // that happen *after* the initial `refresh()` above.
            var lastVersion = handle.stateVersion()
            while true {
                let newVersion = handle.waitForState(lastVersion)
                if newVersion == 0 {
                    // Sentinel: the Rust hub was closed (Agent dropped, or
                    // `wakeStateWaiters` called from our own deinit).
                    // Releasing `handle` here lets the AgentHandle refcount
                    // drop to zero so the tokio runtime can drain.
                    return
                }
                lastVersion = newVersion
                DispatchQueue.main.async { [weak self] in
                    self?.refresh()
                }
            }
        }
        thread.name = "tinypipe.AgentObservable.observer"
        thread.qualityOfService = .utility
        thread.start()
        observerThread = thread
    }
}
