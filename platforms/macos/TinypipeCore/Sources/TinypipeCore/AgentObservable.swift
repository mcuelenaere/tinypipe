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

/// A drag dropped on this machine whose files need a destination directory.
/// Mirrors `tinypipe_core::drag::PendingDrop`.
public struct PendingDrop: Equatable, Sendable {
    public let dragId: UInt32
    public let fileNames: [String]
    public let totalBytes: UInt64

    /// "3 files (12.4 MB)" — ready for a prompt's message line.
    public var summary: String {
        let count = fileNames.count == 1 ? "1 file" : "\(fileNames.count) files"
        let size = ByteCountFormatter.string(fromByteCount: Int64(totalBytes), countStyle: .file)
        return "\(count) (\(size))"
    }
}

/// One transfer in flight. Mirrors `tinypipe_core::progress::StreamProgress`.
public struct TransferProgress: Identifiable, Equatable, Sendable {
    public let streamId: UInt32
    /// `true` when we're receiving, `false` when sending.
    public let inbound: Bool
    /// A file name, or the MIME type of a clipboard flavor.
    public let label: String
    public let done: UInt64
    public let total: UInt64

    public var id: UInt32 { streamId }

    /// Completed fraction, or `nil` when the size isn't known (show an
    /// indeterminate indicator).
    public var fraction: Double? {
        total == 0 ? nil : min(1.0, Double(done) / Double(total))
    }
}

@MainActor
@Observable
public final class AgentObservable {
    @ObservationIgnored private let handle: AgentHandle
    @ObservationIgnored private var observerThread: Thread?
    @ObservationIgnored private let discovery: Discovery

    public private(set) var stateKind: AgentState = .absent
    public private(set) var deviceSerial: String = ""
    /// The device's USB NIC MAC, for the allow prompt; empty when unknown.
    public private(set) var deviceMac: String = ""
    /// The interface the device was found on, for the allow prompt; empty
    /// when unknown.
    public private(set) var deviceInterface: String = ""
    public private(set) var lastMessage: String = ""
    public private(set) var autostartEnabled: Bool = false

    /// Set while a dropped drag waits for a destination. Answer it with
    /// [`setFileDestination`] or [`rejectDrag`].
    public private(set) var pendingDrop: PendingDrop?

    /// Called when a drop needs a destination *and* no remembered choice
    /// applies. The app layer installs this to present a folder picker; the
    /// silent remembered-folder path never invokes it.
    @ObservationIgnored public var pendingDropHandler: ((PendingDrop) -> Void)?

    /// Called with the device id when a device starts waiting for approval
    /// (`.pairing` entered, or its device changed). Once per such edge, so a
    /// "Don't Allow" sticks until the device is forgotten or the app restarts;
    /// the app layer installs this to show the allow prompt.
    @ObservationIgnored public var newDeviceHandler: ((String) -> Void)?

    /// UserDefaults key for the Settings → Advanced "Enable debug logs"
    /// toggle. `Bool` (missing key == `false`). Exposed publicly so
    /// `SettingsWindow` can read/write the same key without duplicating
    /// the string literal.
    public static let userDefaultsDebugLogsKey = "app.tinypipe.debugLogsEnabled"

    /// UserDefaults key holding the folder dropped files go to.
    public static let userDefaultsDropDirectoryKey = "app.tinypipe.dropDirectory"

    /// UserDefaults key for "Don't ask again" — when set, a drop is answered
    /// with the remembered folder without prompting.
    public static let userDefaultsDropAlwaysUseKey = "app.tinypipe.dropAlwaysUseDirectory"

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
        case .pairing: return "Waiting for approval"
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

    /// Allow `deviceId` to connect — the prompt's answer, or the menu's
    /// fallback after "Don't Allow". Returns `nil` on success or an error
    /// message. The following state changes (Pairing → Connecting → …) land
    /// via the observer thread; we still snapshot immediately.
    @discardableResult
    public func allowDevice(_ deviceId: String) -> String? {
        let err = handle.allowDevice(deviceId).toString()
        refresh()
        return err.isEmpty ? nil : err
    }

    /// Forget the current device and disconnect from it. It becomes a new
    /// device again, so it gets the allow prompt again.
    @discardableResult
    public func forgetDevice() -> String? {
        let err = handle.forgetDevice().toString()
        refresh()
        return err.isEmpty ? nil : err
    }

    @discardableResult
    public func setAutostart(_ enabled: Bool) -> String? {
        let err = handle.setAutostart(enabled).toString()
        refresh()
        return err.isEmpty ? nil : err
    }

    // MARK: - Dropped files

    /// Land drop `dragId`'s files in `directory`, which must already exist.
    /// Returns `nil` on success or an error message.
    @discardableResult
    public func setFileDestination(dragId: UInt32, directory: String) -> String? {
        let err = handle.setFileDestination(dragId, directory).toString()
        refresh()
        return err.isEmpty ? nil : err
    }

    /// Decline drop `dragId`; nothing is transferred.
    @discardableResult
    public func rejectDrag(dragId: UInt32) -> String? {
        let err = handle.rejectDrag(dragId).toString()
        refresh()
        return err.isEmpty ? nil : err
    }

    /// The folder dropped files go to, if the user has chosen one.
    public var rememberedDropDirectory: String? {
        UserDefaults.standard.string(forKey: Self.userDefaultsDropDirectoryKey)
    }

    /// Whether a remembered folder is used without prompting.
    public var alwaysUseRememberedDropDirectory: Bool {
        UserDefaults.standard.bool(forKey: Self.userDefaultsDropAlwaysUseKey)
    }

    /// Persist the user's choice from the folder prompt.
    public func rememberDropDirectory(_ directory: String, alwaysUse: Bool) {
        UserDefaults.standard.set(directory, forKey: Self.userDefaultsDropDirectoryKey)
        UserDefaults.standard.set(alwaysUse, forKey: Self.userDefaultsDropAlwaysUseKey)
    }

    /// Forget the remembered folder, so the next drop asks again. Without this
    /// the prompt's "always save here" checkbox would be a one-way door: once
    /// set, the prompt never reappears to offer it back.
    public func forgetDropDirectory() {
        UserDefaults.standard.removeObject(forKey: Self.userDefaultsDropDirectoryKey)
        UserDefaults.standard.removeObject(forKey: Self.userDefaultsDropAlwaysUseKey)
    }

    /// Transfers in flight right now.
    ///
    /// A snapshot rather than an observable field: progress advances once per
    /// ~63 KiB frame, so pushing it through the state channel would wake this
    /// object thousands of times per file. Call it when you're about to draw —
    /// e.g. as the menu opens, or from a timer while a progress view is visible.
    public func currentTransfers() -> [TransferProgress] {
        handle.transfersTsv().toString()
            .split(separator: "\n", omittingEmptySubsequences: true)
            .compactMap { line in
                // stream_id \t direction \t label \t done \t total
                let f = line.split(separator: "\t", omittingEmptySubsequences: false)
                guard f.count == 5,
                      let streamId = UInt32(f[0]),
                      let done = UInt64(f[3]),
                      let total = UInt64(f[4])
                else { return nil }
                return TransferProgress(
                    streamId: streamId,
                    inbound: f[1] == "inbound",
                    label: String(f[2]),
                    done: done,
                    total: total
                )
            }
    }

    /// Decide what to do about a drop that just arrived: answer it silently from
    /// the remembered folder, or hand it to the UI to ask.
    private func handlePendingDrop(_ drop: PendingDrop) {
        if alwaysUseRememberedDropDirectory,
           let dir = rememberedDropDirectory,
           isUsableDirectory(dir) {
            setFileDestination(dragId: drop.dragId, directory: dir)
            return
        }
        pendingDropHandler?(drop)
    }

    /// A remembered folder can go away (unmounted, deleted, renamed). Falling
    /// back to a prompt beats failing the drop.
    private func isUsableDirectory(_ path: String) -> Bool {
        var isDir: ObjCBool = false
        let exists = FileManager.default.fileExists(atPath: path, isDirectory: &isDir)
        return exists && isDir.boolValue && FileManager.default.isWritableFile(atPath: path)
    }

    private func readPendingDrop() -> PendingDrop? {
        let dragId = handle.pendingDropDragId()
        // Real drag ids start at 1, so 0 means nothing is pending.
        guard dragId != 0 else { return nil }
        let names = handle.pendingDropFileNames().toString()
            .split(separator: "\n", omittingEmptySubsequences: true)
            .map(String.init)
        return PendingDrop(
            dragId: dragId,
            fileNames: names,
            totalBytes: handle.pendingDropTotalBytes()
        )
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

    /// Pull the observable fields from the Rust side in one go.
    /// Called from the main actor (init + post-action snapshots + observer
    /// wakeups dispatched back via `DispatchQueue.main.async`).
    private func refresh() {
        let kind = handle.stateKind().toString()
        let newKind = AgentState(rawValue: kind) ?? .unknown
        let wasAuthenticated = (stateKind == .authenticated)
        let isAuthenticated = (newKind == .authenticated)
        let previouslyPairing = stateKind == .pairing ? deviceSerial : nil
        stateKind = newKind
        deviceSerial = handle.deviceSerial().toString()
        deviceMac = handle.deviceMac().toString()
        deviceInterface = handle.deviceInterface().toString()
        lastMessage = handle.lastMessage().toString()
        autostartEnabled = handle.isAutostartEnabled()

        // Only act on a *change*: `refresh()` runs on every state push, and the
        // same drop staying pending must not re-prompt.
        let newDrop = readPendingDrop()
        if newDrop != pendingDrop {
            pendingDrop = newDrop
            if let drop = newDrop {
                handlePendingDrop(drop)
            }
        }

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

        // Last, since the prompt runs modally: a device just started waiting
        // for approval. Re-entrant refreshes while it's up see no new edge.
        if newKind == .pairing, !deviceSerial.isEmpty, deviceSerial != previouslyPairing {
            newDeviceHandler?(deviceSerial)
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
