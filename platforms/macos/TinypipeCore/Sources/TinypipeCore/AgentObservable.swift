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
    @ObservationIgnored private let handle: AgentHandle
    @ObservationIgnored private var observerThread: Thread?
    @ObservationIgnored private let discovery: Discovery

    public private(set) var stateKind: AgentState = .absent
    public private(set) var deviceSerial: String = ""
    public private(set) var lastMessage: String = ""
    public private(set) var autostartEnabled: Bool = false

    /// UserDefaults key for the Settings → Advanced "Enable debug logs"
    /// toggle. `Bool` (missing key == `false`). Exposed publicly so
    /// `SettingsWindow` can read/write the same key without duplicating
    /// the string literal.
    public static let userDefaultsDebugLogsKey = "app.tinypipe.debugLogsEnabled"

    /// EnvFilter spec applied when the debug-logs toggle is on. Kept as
    /// a constant so the UI and the install-time bootstrap can't drift.
    public static let debugLogFilterSpec = "tinypipe_core=debug,tinypipe_macos_ffi=debug"

    /// EnvFilter spec applied when the debug-logs toggle goes off
    /// mid-session — needed so the live filter actually drops back
    /// from debug to info. Must match Rust's `logger::DEFAULT_FILTER`.
    /// (At app boot, "off" means "empty spec → let `RUST_LOG` win";
    /// only mid-session toggling needs an explicit info spec.)
    public static let infoLogFilterSpec = "tinypipe_core=info,tinypipe_macos_ffi=info"

    public init() {
        // Resolve the persisted "debug logs?" choice BEFORE building the
        // AgentHandle: `AgentHandle.init` runs `logger::install` (the
        // one-shot subscriber setup) and then immediately `Agent::start()`,
        // whose supervisor begins logging right away. Passing the spec in
        // up front lets the very first event come out at the right level
        // — without this, anything emitted between Agent::start and a
        // follow-up `setLogFilter` call would leak at the default.
        self.handle = AgentHandle(Self.initialLogFilterSpec())
        // mDNS discovery via `mDNSResponder` (Application-Firewall-
        // whitelisted). Pushes resolved candidates into the supervisor
        // via the handle's `addCandidate` FFI route. Started immediately
        // after the handle so we don't miss any advertisements.
        self.discovery = Discovery(agent: handle)
        // Initial snapshot before the observer parks so there's never a
        // visible "defaults shown" window between init and the first push.
        refresh()
        startObserver()
        // Start browsing unless we somehow booted straight into
        // Authenticated (we won't, but be defensive — `refresh()` above
        // already reconciled `stateKind`). Subsequent start/stop is
        // driven by `refresh()` on state transitions.
        if stateKind != .authenticated {
            discovery.start()
        }
    }

    deinit {
        // Order matters: tear down discovery first so no in-flight
        // mDNS callback can hit a freed AgentHandle, then unblock the
        // observer's `waitForState` so it can release its captured
        // handle reference. The Rust side's `close()` then unwinds the
        // supervisor + tokio runtime as `AgentHandle` deinits.
        discovery.cancel()
        handle.wakeStateWaiters()
    }

    // MARK: - Computed labels

    public var statusLabel: String {
        switch stateKind {
        case .absent: return "KVM device not detected"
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

    /// Apply a new `tracing` EnvFilter spec immediately. Returns `nil`
    /// on success or an error message if the spec doesn't parse. Does
    /// **not** persist — the caller (typically Settings UI) writes to
    /// `UserDefaults` itself after a successful apply.
    @discardableResult
    public func setLogFilter(_ spec: String) -> String? {
        let err = handle.setLogFilter(spec).toString()
        return err.isEmpty ? nil : err
    }

    /// Spec to hand to `AgentHandle.init` at app launch. Returns the
    /// debug spec when the "Enable debug logs" toggle is on, or the
    /// empty string when it's off / unset — empty makes Rust fall back
    /// to `RUST_LOG` (dev shell escape hatch) or the built-in default.
    private static func initialLogFilterSpec() -> String {
        UserDefaults.standard.bool(forKey: userDefaultsDebugLogsKey)
            ? debugLogFilterSpec
            : ""
    }

    // MARK: - Internal

    /// Pull all four observable fields from the Rust side in one go.
    /// Called from the main actor (init + post-action snapshots + observer
    /// wakeups dispatched back via `DispatchQueue.main.async`).
    private func refresh() {
        let kind = handle.stateKind().toString()
        let newKind = AgentState(rawValue: kind) ?? .unknown
        let wasAuthenticated = (stateKind == .authenticated)
        let isAuthenticated = (newKind == .authenticated)
        stateKind = newKind
        deviceSerial = handle.deviceSerial().toString()
        lastMessage = handle.lastMessage().toString()
        autostartEnabled = handle.isAutostartEnabled()

        // Pause mDNS browsing while connected, resume on disconnect.
        // Once Authenticated we don't need more candidates; and the
        // device advertises its relay service send-only, so any browse/
        // resolve we keep running just emits queries that never get
        // answered (they'd retransmit on mDNS backoff). Edge-triggered
        // on the Authenticated boundary so we don't churn start/cancel
        // on unrelated state-field updates.
        if isAuthenticated && !wasAuthenticated {
            discovery.cancel()
        } else if !isAuthenticated && wasAuthenticated {
            discovery.start()
        }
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
