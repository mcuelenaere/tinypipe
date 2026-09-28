//
//  Discovery.swift
//  Bonjour/mDNS browser for `_tinypipe-relay._tcp.local`.
//
//  Uses the lower-level DNS-SD C API (`Darwin.dnssd`) directly rather
//  than `NWBrowser`. Reasons:
//
//  - Same firewall path: both go through `mDNSResponder`, which is
//    whitelisted in macOS's Application Firewall even in "Block all
//    incoming connections" mode (raw multicast UDP isn't).
//  - DNS-SD gives us the IPv6 link-local address + interface index +
//    TXT records via three direct callbacks (`Browse → Resolve →
//    GetAddrInfo`). `NWBrowser` only surfaces a service endpoint; to
//    get the IP you have to actually `NWConnection` to it, which
//    means a real TCP SYN to the KVM device every discovery round.
//  - Resolved candidates are pushed across the FFI to the Rust agent
//    via `AgentHandle.addCandidate(scope_id:peer:device_id:port:)`.
//

import Darwin
import Foundation
import TinypipeFFI
import dnssd
import os

/// Shared logger for the discovery subsystem. Writes to the same
/// `app.tinypipe` os_log subsystem the Rust side uses, under a distinct
/// `discovery` category so it's filterable separately from `agent`:
///
///   log stream --predicate 'subsystem == "app.tinypipe"' --level debug
private let discoveryLog = Logger(subsystem: "app.tinypipe", category: "discovery")

/// Browses for KVM relay endpoints and pushes each resolved instance
/// into the Rust supervisor. Owned by `AgentObservable`. Lifecycle:
///
/// 1. `init(agent:)` stores a strong reference to `AgentHandle` —
///    callers must keep the handle alive at least as long as the
///    `Discovery`.
/// 2. `start()` kicks off the browse asynchronously on a serial
///    background queue. Safe to call once; further calls are no-ops.
/// 3. `cancel()` (or `deinit`) tears down the browse + every in-flight
///    Resolve / GetAddrInfo and waits for the queue to quiesce before
///    returning, so AgentHandle can be safely destroyed afterwards.
public final class Discovery {
    /// Bonjour service type the KVM device publishes the relay
    /// endpoint under. The instance name carries the device_id; the
    /// TXT records carry `device_id` (redundantly, for parsing) and
    /// `protocol_version`.
    private static let serviceType = "_tinypipe-relay._tcp"
    private static let serviceDomain = "local."

    private let agent: AgentHandle
    private let queue = DispatchQueue(label: "app.tinypipe.discovery", qos: .utility)

    /// Single DNSServiceBrowse op. Set inside `startInternal()`, cleared
    /// by `cancelInternal()`. Accessed only from `queue`.
    private var browseRef: DNSServiceRef?

    /// In-flight Resolve/GetAddrInfo sessions, one per browsed service
    /// instance. Strong references; sessions remove themselves on
    /// completion. Accessed only from `queue`.
    private var sessions: [ObjectIdentifier: ResolveSession] = [:]

    /// Instance names we've already started resolving and haven't seen a
    /// `Remove` for. Dedups repeated `Add` callbacks for the same service
    /// — `DNSServiceBrowse` can re-fire `Add` (cache refresh, per-
    /// interface sightings, short-TTL churn), and without this each
    /// re-Add would spin up a fresh Resolve + GetAddrInfo burst. Cleared
    /// by `cancelInternal`. Accessed only from `queue`.
    private var knownInstances: Set<String> = []

    public init(agent: AgentHandle) {
        self.agent = agent
    }

    deinit {
        // Synchronously drain the queue and tear down any live
        // DNSServiceRefs before AgentHandle is released — otherwise an
        // in-flight callback could call `agent.addCandidate` against a
        // freed handle.
        queue.sync { [self] in
            self.cancelInternal()
        }
    }

    public func start() {
        queue.async { [weak self] in
            self?.startInternal()
        }
    }

    public func cancel() {
        queue.sync { [self] in
            self.cancelInternal()
        }
    }

    // MARK: - Queue-bound (accessed only on `queue`)

    private func startInternal() {
        guard browseRef == nil else { return }
        var ref: DNSServiceRef?
        let context = Unmanaged.passUnretained(self).toOpaque()
        let status = DNSServiceBrowse(
            &ref,
            0,  // flags
            UInt32(kDNSServiceInterfaceIndexAny),
            Self.serviceType,
            Self.serviceDomain,
            browseCallback,
            context
        )
        guard status == kDNSServiceErr_NoError, let ref = ref else {
            return
        }
        browseRef = ref
        DNSServiceSetDispatchQueue(ref, queue)
    }

    fileprivate func handleBrowseAdd(name: String, regtype: String, domain: String, interfaceIndex: UInt32) {
        if knownInstances.contains(name) {
            discoveryLog.debug("mDNS Add (duplicate, skipping resolve): \(name, privacy: .public)")
            return
        }
        knownInstances.insert(name)
        discoveryLog.debug(
            "mDNS Add: \(name, privacy: .public) iface=\(interfaceIndex) — resolving")
        let session = ResolveSession(
            owner: self,
            agent: agent,
            queue: queue,
            name: name,
            regtype: regtype,
            domain: domain,
            interfaceIndex: interfaceIndex
        )
        sessions[ObjectIdentifier(session)] = session
        session.start()
    }

    fileprivate func handleBrowseRemove(name: String) {
        // Drop from the dedup set so a genuine re-appearance (device
        // re-plugged, goodbye+re-announce) resolves again. Any in-flight
        // session for this name finishes or fails naturally; we don't
        // force-cancel it.
        if knownInstances.remove(name) != nil {
            discoveryLog.debug("mDNS Remove: \(name, privacy: .public)")
        }
    }

    fileprivate func sessionDidFinish(_ session: ResolveSession) {
        sessions.removeValue(forKey: ObjectIdentifier(session))
    }

    private func cancelInternal() {
        if let ref = browseRef {
            DNSServiceRefDeallocate(ref)
            browseRef = nil
        }
        for (_, session) in sessions {
            session.cancel()
        }
        sessions.removeAll()
        knownInstances.removeAll()
    }
}

// MARK: - Per-instance resolve + getaddrinfo session

private final class ResolveSession {
    weak var owner: Discovery?
    let agent: AgentHandle
    let queue: DispatchQueue
    let name: String
    let regtype: String
    let domain: String
    let interfaceIndex: UInt32

    private var resolveRef: DNSServiceRef?
    private var addrRef: DNSServiceRef?

    private var resolvedPort: UInt16?
    private var deviceId: String?

    init(
        owner: Discovery, agent: AgentHandle, queue: DispatchQueue,
        name: String, regtype: String, domain: String, interfaceIndex: UInt32
    ) {
        self.owner = owner
        self.agent = agent
        self.queue = queue
        self.name = name
        self.regtype = regtype
        self.domain = domain
        self.interfaceIndex = interfaceIndex
    }

    func start() {
        var ref: DNSServiceRef?
        let context = Unmanaged.passUnretained(self).toOpaque()
        let status = DNSServiceResolve(
            &ref,
            0,
            interfaceIndex,
            name,
            regtype,
            domain,
            resolveCallback,
            context
        )
        guard status == kDNSServiceErr_NoError, let ref = ref else {
            finish()
            return
        }
        resolveRef = ref
        DNSServiceSetDispatchQueue(ref, queue)
    }

    fileprivate func handleResolve(host: String, port: UInt16, txt: [String: String]) {
        guard let deviceId = txt["device_id"],
            let protoVer = txt["protocol_version"],
            protoVer == "1"
        else {
            finish()
            return
        }
        self.deviceId = deviceId
        self.resolvedPort = port

        if let r = resolveRef {
            DNSServiceRefDeallocate(r)
            resolveRef = nil
        }

        var ref: DNSServiceRef?
        let context = Unmanaged.passUnretained(self).toOpaque()
        let status = DNSServiceGetAddrInfo(
            &ref,
            0,
            interfaceIndex,
            DNSServiceProtocol(kDNSServiceProtocol_IPv6),
            host,
            getAddrInfoCallback,
            context
        )
        guard status == kDNSServiceErr_NoError, let ref = ref else {
            finish()
            return
        }
        addrRef = ref
        DNSServiceSetDispatchQueue(ref, queue)
    }

    fileprivate func handleAddrInfo(scopeId: UInt32, addrString: String) {
        guard let deviceId = deviceId, let port = resolvedPort else {
            finish()
            return
        }
        // The interface name (`en7`) goes to the allow prompt, where a
        // device answering over Wi-Fi instead of USB stands out.
        var nameBuf = [CChar](repeating: 0, count: Int(IF_NAMESIZE))
        let interface = if_indextoname(scopeId, &nameBuf).map { String(cString: $0) } ?? ""
        // `addCandidate` validates the address is fe80::/10 and pushes
        // into the supervisor's channel. Empty return = success; a
        // non-empty string is an error we surface to the discovery log.
        let err = agent.addCandidate(scopeId, addrString, deviceId, port, interface).toString()
        if err.isEmpty {
            discoveryLog.debug(
                "mDNS resolved candidate: device_id=\(deviceId, privacy: .public) addr=\(addrString, privacy: .public) scope=\(scopeId) port=\(port)"
            )
        } else {
            discoveryLog.error("addCandidate rejected: \(err, privacy: .public)")
        }
        finish()
    }

    func cancel() {
        if let r = resolveRef {
            DNSServiceRefDeallocate(r)
            resolveRef = nil
        }
        if let r = addrRef {
            DNSServiceRefDeallocate(r)
            addrRef = nil
        }
    }

    private func finish() {
        cancel()
        owner?.sessionDidFinish(self)
    }
}

// MARK: - C callbacks (file-scoped, no captures)

private let browseCallback: DNSServiceBrowseReply = {
    _, flags, interfaceIndex, errorCode, serviceName, regtype, replyDomain, context in
    guard let context = context else { return }
    let me = Unmanaged<Discovery>.fromOpaque(context).takeUnretainedValue()
    guard errorCode == kDNSServiceErr_NoError else { return }
    let name = serviceName.flatMap { String(cString: $0) } ?? ""
    let isAdd = (flags & UInt32(kDNSServiceFlagsAdd)) != 0
    if isAdd {
        let regtype = regtype.flatMap { String(cString: $0) } ?? ""
        let domain = replyDomain.flatMap { String(cString: $0) } ?? ""
        me.handleBrowseAdd(
            name: name, regtype: regtype, domain: domain, interfaceIndex: interfaceIndex)
    } else {
        // Remove event: clear the dedup entry so a genuine re-appearance
        // re-resolves. We don't otherwise react — the supervisor handles
        // a vanished device via WS failure → Absent.
        me.handleBrowseRemove(name: name)
    }
}

private let resolveCallback: DNSServiceResolveReply = {
    _, _, _, errorCode, _, hostTarget, portBigEndian, txtLen, txtRecord, context in
    guard let context = context else { return }
    let session = Unmanaged<ResolveSession>.fromOpaque(context).takeUnretainedValue()
    guard errorCode == kDNSServiceErr_NoError,
        let hostTarget = hostTarget,
        let txtRecord = txtRecord
    else {
        session.cancel()
        return
    }
    let host = String(cString: hostTarget)
    let port = UInt16(bigEndian: portBigEndian)
    let txtData = Data(bytes: txtRecord, count: Int(txtLen))
    let txt = parseTXT(txtData)
    session.handleResolve(host: host, port: port, txt: txt)
}

private let getAddrInfoCallback: DNSServiceGetAddrInfoReply = {
    _, _, interfaceIndex, errorCode, _, address, _, context in
    guard let context = context else { return }
    let session = Unmanaged<ResolveSession>.fromOpaque(context).takeUnretainedValue()
    guard errorCode == kDNSServiceErr_NoError, let address = address else {
        return
    }
    guard address.pointee.sa_family == sa_family_t(AF_INET6) else {
        // IPv4 result (shouldn't happen — we asked for IPv6 only).
        return
    }
    var addr6 = address.withMemoryRebound(to: sockaddr_in6.self, capacity: 1) { $0.pointee }
    var buf = [CChar](repeating: 0, count: Int(INET6_ADDRSTRLEN))
    let result = inet_ntop(AF_INET6, &addr6.sin6_addr, &buf, socklen_t(INET6_ADDRSTRLEN))
    guard result != nil else { return }
    let addrString = String(cString: buf)
    session.handleAddrInfo(scopeId: interfaceIndex, addrString: addrString)
}

// MARK: - TXT parsing

/// Parse a Bonjour TXT record blob (length-prefixed `key=value` entries)
/// into a `[String: String]` dictionary. Entries without `=` are stored
/// with an empty string value.
private func parseTXT(_ data: Data) -> [String: String] {
    var result: [String: String] = [:]
    var i = 0
    while i < data.count {
        let len = Int(data[i])
        i += 1
        guard i + len <= data.count else { break }
        let entryData = data.subdata(in: i..<(i + len))
        i += len
        guard let entry = String(data: entryData, encoding: .utf8) else { continue }
        if let eqIdx = entry.firstIndex(of: "=") {
            let key = String(entry[..<eqIdx])
            let value = String(entry[entry.index(after: eqIdx)...])
            result[key] = value
        } else {
            result[entry] = ""
        }
    }
    return result
}
