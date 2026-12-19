import Foundation
import Darwin
import LDKNode

/// Cross-process exclusive lock on the LDK wallet data directory.
///
/// Both the main app and the Notification Service Extension run LDK nodes
/// against the same App Group directory. Two live nodes (or any out-of-band
/// write to ldk_node_data.sqlite while a node has it open) can regress
/// channel state by a commitment and force-close the channel. UserDefaults
/// heartbeats are advisory and racy; this is a kernel-enforced flock that is
/// automatically released if the holding process dies.
///
/// Rules:
/// - Acquire BEFORE building/starting a node or touching ldk_node_data.sqlite
///   (gossip strip/restore, purge, wipe).
/// - Hold for the node's entire lifetime, including the background grace
///   period; release only after the last post-stop DB write.
/// - The lock is BINARY: any release() frees it, no matter how many acquires
///   observed it held. Callers that may run under an outer lease use the
///   `...ReportingNew` variants to release on failure only when they were the
///   actual acquirer.
///
/// Keep in sync with the copy in NotificationService/NotificationService.swift
/// (the NSE copy stays the minimal binary variant without lease reporting).
final class NodeDirLock: @unchecked Sendable {
    static let shared = NodeDirLock()
    static let lockFilename = "ldk-node.lock"

    private var fd: Int32 = -1
    private let queue = DispatchQueue(label: "com.stablechannels.nodedirlock")

    var isHeld: Bool {
        queue.sync { fd >= 0 }
    }

    /// Take the lock without blocking. Returns true if acquired or already
    /// held by this process.
    func tryAcquire(dataDir: URL) -> Bool {
        queue.sync { tryAcquireLocked(dataDir: dataDir).held }
    }

    /// Like `tryAcquire`, but also reports whether THIS call newly acquired the
    /// flock. The lock stays binary — any `release()` frees it — so a caller that
    /// may run under an outer lease (NodeService.start under AppState's acquire)
    /// uses `newlyAcquired` to release on failure only when it was the actual
    /// acquirer, leaving the outer holder's lock intact.
    func tryAcquireReportingNew(dataDir: URL) -> (held: Bool, newlyAcquired: Bool) {
        queue.sync { tryAcquireLocked(dataDir: dataDir) }
    }

    /// Poll for the lock up to `timeout` seconds (the NSE's execution window
    /// is ~30s, so 35s outlasts any live extension). Returns true when held.
    func acquire(dataDir: URL, timeout: TimeInterval) async -> Bool {
        await acquireReportingNew(dataDir: dataDir, timeout: timeout).held
    }

    /// Polling variant of `tryAcquireReportingNew` — see that method for the
    /// ownership semantics. Returns not held as soon as the calling task is cancelled.
    func acquireReportingNew(dataDir: URL, timeout: TimeInterval) async -> (held: Bool, newlyAcquired: Bool) {
        let deadline = Date().addingTimeInterval(timeout)
        while true {
            let lease = tryAcquireReportingNew(dataDir: dataDir)
            if lease.held {
                return lease
            }
            if Date() >= deadline {
                return (held: false, newlyAcquired: false)
            }
            do {
                try await Task.sleep(for: Constants.nodeDirLockPollInterval)
            } catch {
                return (held: false, newlyAcquired: false)
            }
        }
    }

    /// `acquireReportingNew` that logs `NODE_LOCK_TIMEOUT` for `caller` when the wait times out, not
    /// when a pause cancelled it.
    func acquireReportingTimeout(
        dataDir: URL,
        timeout: TimeInterval,
        caller: String,
        log: (String, [String: Any]) -> Void
    ) async -> (held: Bool, newlyAcquired: Bool) {
        let lease = await acquireReportingNew(dataDir: dataDir, timeout: timeout)
        if !lease.held, !Task.isCancelled {
            log("NODE_LOCK_TIMEOUT", ["where": caller])
        }
        return lease
    }

    /// Release if held. Safe to call when not holding (no-op).
    func release() {
        queue.sync {
            guard fd >= 0 else { return }
            flock(fd, LOCK_UN)
            close(fd)
            fd = -1
        }
    }

    private func tryAcquireLocked(dataDir: URL) -> (held: Bool, newlyAcquired: Bool) {
        if fd >= 0 {
            return (held: true, newlyAcquired: false)
        } // already held by this process
        try? FileManager.default.createDirectory(at: dataDir, withIntermediateDirectories: true)
        let path = dataDir.appendingPathComponent(Self.lockFilename).path
        let f = open(path, O_CREAT | O_RDWR, 0o644)
        guard f >= 0 else { return (held: false, newlyAcquired: false) }
        guard flock(f, LOCK_EX | LOCK_NB) == 0 else {
            close(f)
            return (held: false, newlyAcquired: false)
        }
        fd = f
        return (held: true, newlyAcquired: true)
    }
}

extension NodeDirLock {
    /// Runs `body` under one wallet-dir lease (a no-op acquire under an outer lease). When `body`
    /// fails, no node is running and this call took the lock, it is released so a broken start never
    /// starves the NSE; an outer lease stays with its owner.
    /// A wait cancelled by a pause throws `CancellationError`; a timed-out wait logs
    /// `NODE_LOCK_TIMEOUT` for `caller` and throws `NodeServiceError.dataDirLocked`.
    @MainActor
    func withHeldLock<T>(
        dataDir: URL,
        timeout: TimeInterval,
        caller: String,
        log: (String, [String: Any]) -> Void,
        isNodeRunning: () -> Bool,
        _ body: () async throws -> T
    ) async throws -> T {
        let lease = await acquireReportingTimeout(dataDir: dataDir, timeout: timeout, caller: caller, log: log)
        guard lease.held else {
            // A paused retry gave up waiting; report the pause, not a locked wallet dir.
            try Task.checkCancellation()
            throw NodeServiceError.dataDirLocked
        }
        do {
            return try await body()
        } catch {
            if lease.newlyAcquired, !isNodeRunning() {
                release()
            }
            throw error
        }
    }
}

/// Passed in notification userInfo so the handler can veto the eventHandled() call.
/// NotificationCenter.post() is synchronous on MainActor, so all observers run
/// before NodeService checks shouldAck — no race condition.
final class EventAckToken {
    var shouldAck = true
}

protocol NodeServiceProtocol {
    var node: Node? { get }
    var isRunning: Bool { get }
    var nodeId: String { get }
    var activeNetwork: Network? { get }
    var channels: [ChannelDetails] { get }
    var savedMnemonic: String? { get }
    func start(network: Network, esploraURL: String, mnemonic: String, lspConfig: LSPConfig) async throws
    func stop()
    func syncWallets() throws
}

/// The node as AppState and the views reading `appState.nodeService` use it.
protocol AppNodeService: NodeServiceProtocol, EmailRequestSigning, ChannelOpening, AnyObject {
    var isStarting: Bool { get }
    /// The wallet folder the node, its seed and its database live in.
    var dataDir: URL { get }
    func saveSeedPhrase(_ words: String) throws
    func wipeWalletData()
    var databaseService: DatabaseService? { get set }
    func clearSavedMnemonic()
    func refreshChannels()
    func balances() -> BalanceDetails?
    func inboundOnchain() -> WalletInboundOnchain?
    func spendableOnchainSats() -> UInt64
    func lightningSyncAgeSecs() -> UInt64?
    func newOnchainAddress() throws -> String
    func signMessage(_ message: [UInt8]) throws -> String
    func verifySignature(message: [UInt8], signature: String, pubkey: PublicKey) -> Bool
    func requestChannelClose(
        userChannelId: UserChannelId,
        counterpartyNodeId: PublicKey,
        fundingOutpointTxid: String,
        fundingOutpointVout: UInt32,
        balanceSats: UInt64,
        balanceUsd: Double?,
        btcPrice: Double?,
        counterparty: String?,
        force: Bool
    ) async throws
    func spliceInWithAll(userChannelId: UserChannelId, counterpartyNodeId: PublicKey) throws
    func spliceOut(
        userChannelId: UserChannelId,
        counterpartyNodeId: PublicKey,
        address: String,
        amountSats: UInt64
    ) throws
    func outboundPaymentStatus(paymentHash: PaymentHash) throws -> PaymentStatus?
    func sendPayment(invoice: Bolt11Invoice) throws -> PaymentId
    func sendPaymentUsingAmount(invoice: Bolt11Invoice, amountMsat: UInt64) throws -> PaymentId
    func sendBolt12UsingAmount(offer: Offer, amountMsat: UInt64) throws -> PaymentId
    func sendKeysendWithTLV(amountMsat: UInt64, to nodeId: PublicKey, tlvs: [CustomTlvRecord]) throws -> PaymentId
    func sendStabilityPayment(amountMsat: UInt64, to nodeId: PublicKey, tlvs: [CustomTlvRecord]) throws -> PaymentId
    func sendOnchain(address: String, amountSats: UInt64, feeRateSatVb: Double?) throws -> Txid
    func sendAllOnchain(address: String, feeRateSatVb: Double?) throws -> Txid
    func receivePayment(amountMsat: UInt64, description: String) throws -> Bolt11Invoice
    func receiveVariablePayment(description: String) throws -> Bolt11Invoice
    func receiveViaJitChannel(amountMsat: UInt64, description: String) throws -> Bolt11Invoice
}

@Observable
class NodeService: AppNodeService {
    static let shared = NodeService()

    private(set) var node: Node?
    private(set) var isRunning = false
    private(set) var activeNetwork: Network?
    /// True while start() is in flight (incl. lock acquisition and build).
    /// Lets background-stop logic distinguish "abandoned before node came up"
    /// (safe to release the wallet-dir lock) from "start owns the lock".
    private(set) var isStarting = false
    private(set) var nodeId: String = ""
    #if DEBUG
        var channelsOverride: [ChannelDetails]?
        var channels: [ChannelDetails] {
            get { channelsOverride ?? _channels }
            set { _channels = newValue }
        }
    #else
        var channels: [ChannelDetails] {
            get { _channels }
            set { _channels = newValue }
        }
    #endif

    private var _channels: [ChannelDetails] = []
    private(set) var savedMnemonic: String?
    private var eventTask: Task<Void, Never>?

    weak var databaseService: DatabaseService?
    /// The wallet folder: seed files, LDK storage and its log.
    let dataDir: URL

    init(dataDir: URL = Constants.userDataDir) {
        self.dataDir = dataDir
        // Pre-load saved mnemonic from disk so it's available immediately,
        // even before start() completes (avoids race with early UI display)
        let path = dataDir.appendingPathComponent("seed_phrase")
        if let words = try? String(contentsOfFile: path.path, encoding: .utf8) {
            let trimmed = words.trimmingCharacters(in: .whitespacesAndNewlines)
            if !trimmed.isEmpty {
                savedMnemonic = trimmed
            }
        }
    }

    // MARK: - Lifecycle

    func start(network: Network, esploraURL: String, mnemonic: String, lspConfig: LSPConfig = .default) async throws {
        guard network != .testnet4 else { throw NodeServiceError.unsupportedNetwork }
        guard !isRunning, !isStarting else { throw NodeServiceError.alreadyRunning }
        isStarting = true
        defer { isStarting = false }

        // Cross-process exclusivity: never open the wallet dir while another
        // process (the NSE) has a node on it. No-op if already held.
        let lease = await NodeDirLock.shared.acquireReportingTimeout(
            dataDir: dataDir,
            timeout: Constants.nodeDirLockTimeoutSecs,
            caller: "NodeService.start",
            log: AuditService.log
        )
        guard lease.held else {
            // A paused retry gave up waiting; report the pause, not a locked wallet dir.
            try Task.checkCancellation()
            throw NodeServiceError.dataDirLocked
        }
        // A failed start leaves no node; free the dir for the NSE — but only when this
        // call was the actual acquirer. Under an outer AppState lease (every node-owning
        // flow takes one), the flock must survive a failed primary attempt so the Esplora
        // failover retry never opens a window for the NSE to grab the wallet dir.
        var startSucceeded = false
        defer {
            if !startSucceeded {
                self.eventTask?.cancel()
                self.eventTask = nil
                try? self.node?.stop()
                self.node = nil
                self.isRunning = false
                self.activeNetwork = nil
                self.nodeId = ""
                self.channels = []
                if lease.newlyAcquired {
                    NodeDirLock.shared.release()
                }
            }
        }

        // Ensure data directory exists
        try? FileManager.default.createDirectory(at: dataDir, withIntermediateDirectories: true)

        var config = defaultConfig()
        config.storageDirPath = dataDir.path
        config.network = network
        config.trustedPeers0conf = [lspConfig.pubkey]
        config.lsps2MaxTotalLspFeeLimitMsat = Constants.maxLspFeeMsat

        // Anchor channels: trust LSP so no reserve held for their channel
        config.anchorChannelsConfig = AnchorChannelsConfig(
            trustedPeersNoReserve: [lspConfig.pubkey],
            perChannelReserveSats: 25_000,
            enableZeroFeeCommitments: false
        )

        let builder = Builder.fromConfig(config: config)

        // After the node dir lock and before LDK opens the log, so nothing else is writing it.
        let logPath = Constants.preparedLdkLogPath(in: dataDir)
        builder.setFilesystemLogger(logFilePath: logPath, logLevel: .debug)

        builder.setChainSourceEsplora(serverUrl: esploraURL, syncConfig: Constants.esploraSyncConfig)

        switch network {
        case .bitcoin:
            builder.setGossipSourceRgs(rgsServerUrl: Constants.RGSServer.bitcoin)
        case .signet:
            builder.setGossipSourceRgs(rgsServerUrl: Constants.RGSServer.signet)
        case .testnet:
            builder.setGossipSourceRgs(rgsServerUrl: Constants.RGSServer.testnet)
        default:
            break
        }

        // LSPS2 liquidity source — enables JIT channel opening on first receive
        builder.addLiquiditySource(
            nodeId: lspConfig.pubkey,
            address: lspConfig.address,
            token: lspConfig.token,
            trustPeer0conf: true
        )

        let seedPhrasePath = dataDir.appendingPathComponent("seed_phrase")
        let keySeedPath = dataDir.appendingPathComponent("keys_seed")

        // Determine which mnemonic to use
        let words: String
        if !mnemonic.isEmpty {
            // Explicit restore callers must reset app + LDK state before
            // starting with a replacement seed. NodeService only starts LDK.
            words = mnemonic.trimmingCharacters(in: .whitespacesAndNewlines)
        } else if let saved = try? String(contentsOfFile: seedPhrasePath.path, encoding: .utf8),
                  !saved.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            // Existing wallet — re-read saved mnemonic
            words = saved.trimmingCharacters(in: .whitespacesAndNewlines)
        } else if !FileManager.default.fileExists(atPath: keySeedPath.path) {
            // Truly new wallet — no seed_phrase, no keys_seed
            wipeWalletData()
            words = try Mnemonic.generate(wordCount: .words24).words().joined(separator: " ")
        } else {
            // Pre-upgrade wallet with only keys_seed, no mnemonic available
            words = ""
        }
        // Reject invalid recovery phrases before writing them or opening the node.
        guard words.isEmpty || MnemonicUtils.isValidBIP39(words) else { throw NodeServiceError.invalidSeedPhrase }

        // Save mnemonic to file and derive node entropy (now passed to build()).
        let nodeEntropy: NodeEntropy
        if !words.isEmpty {
            try saveSeedPhrase(words)
            self.savedMnemonic = words
            nodeEntropy = NodeEntropy.fromBip39Mnemonic(
                mnemonic: try Mnemonic.fromStr(mnemonicStr: words),
                passphrase: nil
            )
        } else {
            // Pre-upgrade wallet with only keys_seed: derive entropy from that seed file.
            nodeEntropy = try NodeEntropy.fromSeedPath(seedPath: keySeedPath.path)
        }

        let ldkNode = try builder.build(nodeEntropy: nodeEntropy)
        try ldkNode.start()

        self.node = ldkNode
        self.isRunning = true
        self.nodeId = ldkNode.nodeId()
        self.activeNetwork = network

        // Connect to LSP — propagate error if custom LSP fails so switchLSP rolls back
        do {
            try ldkNode.connect(
                nodeId: lspConfig.pubkey,
                address: lspConfig.address,
                persist: true
            )
        } catch {
            print(
                "[NodeService] Warning: Could not connect to LSP (\(lspConfig.address)): \(error.localizedDescription)"
            )
            if !lspConfig.isDefault {
                throw error
            }
        }

        refreshChannels()
        startEventLoop()
        startSucceeded = true
    }

    /// Stops the node WITHOUT releasing the data-dir lock: callers do
    /// post-stop DB writes (gossip extract) and then release via
    /// `NodeDirLock.shared.release()` — see AppState.performBackgroundStop.
    func stop() {
        eventTask?.cancel()
        eventTask = nil
        try? node?.stop()
        node = nil
        activeNetwork = nil
        isRunning = false
        nodeId = ""
        channels = []
    }

    func clearSavedMnemonic() {
        savedMnemonic = nil
    }

    // MARK: - Event Loop

    private func startEventLoop() {
        eventTask?.cancel()
        eventTask = Task { [weak self] in
            guard let self, let node = self.node else { return }
            var retryDelayNanoseconds: UInt64 = 1_000_000_000
            while !Task.isCancelled {
                let event = await node.nextEventAsync()
                if Task.isCancelled {
                    break
                }

                let shouldAck = await MainActor.run {
                    let token = EventAckToken()
                    NotificationCenter.default.post(
                        name: .ldkEventReceived,
                        object: event,
                        userInfo: ["ackToken": token]
                    )
                    return token.shouldAck
                }
                if shouldAck {
                    try? node.eventHandled()
                    retryDelayNanoseconds = 1_000_000_000
                } else {
                    try? await Task.sleep(nanoseconds: retryDelayNanoseconds)
                    retryDelayNanoseconds = min(retryDelayNanoseconds * 2, 30_000_000_000)
                }
            }
        }
    }

    // MARK: - Channel Operations

    func refreshChannels() {
        guard let node else { return }
        channels = node.listChannels()
    }

    /// The wallet's inbound on-chain payments, read live; nil while the node is not running.
    func inboundOnchain() -> WalletInboundOnchain? {
        guard let node, let payments = try? LdkPaymentHistory.onchain(node: node) else { return nil }
        return WalletInboundOnchain(payments)
    }

    func connect(pubkey: String, address: String) async throws {
        guard let node else { throw NodeServiceError.notRunning }
        // connect() blocks on TCP + Noise XK handshake; keep it off the caller's actor.
        try await Task.detached(priority: .userInitiated) {
            try NodeService.typingOpenErrors { try node.connect(nodeId: pubkey, address: address, persist: true) }
        }.value
    }

    func openChannelWithAll(pubkey: String, address: String) async throws -> String {
        guard let node else { throw NodeServiceError.notRunning }
        let userChannelId = try await Task.detached(priority: .userInitiated) {
            try NodeService.typingOpenErrors {
                try node.open0reserveChannelWithAll(
                    nodeId: pubkey,
                    address: address,
                    pushToCounterpartyMsat: nil,
                    feeRate: nil,
                    channelConfig: nil
                )
            }
        }.value
        // Back on the main actor: views read the observed channel list there.
        await MainActor.run { refreshChannels() }
        return userChannelId
    }

    private static func typingOpenErrors<T>(_ body: () throws -> T) throws -> T {
        do { return try body() } catch let error as NodeError { throw ChannelOpenFailure(error) ?? error }
    }

    func syncOnchainAndListChannels() async throws -> [ChannelSnapshot] {
        guard let node else { throw NodeServiceError.notRunning }
        // A full wallet sync blocks on the chain server; keep it off the caller's actor.
        try await Task.detached(priority: .userInitiated) { try node.syncWallets() }.value
        return await MainActor.run { listChannels() }
    }

    func listChannels() -> [ChannelSnapshot] {
        guard node != nil else { return [] }
        refreshChannels()
        return channels.map(ChannelSnapshot.init)
    }

    func listsOnchainTx(_ txid: String) throws -> Bool {
        guard let node else { throw NodeServiceError.notRunning }
        return try LdkPaymentHistory.contains(node: node) { payment in
            if case let .onchain(paymentTxid, _, _) = payment.kind { return paymentTxid == txid }
            return false
        }
    }

    func lastOnchainSyncEndedAt() -> Date? {
        node?.status().latestOnchainWalletSyncTimestamp.map { Date(timeIntervalSince1970: TimeInterval($0)) }
    }

    func newestDepositConfirmations() -> Int? {
        guard let node else { return nil }
        // An unreadable history must not waive the minimum deposit confirmations.
        guard let payments = try? LdkPaymentHistory.onchain(node: node) else { return 0 }
        let heights: [UInt32] = payments.compactMap { payment in
            guard payment.direction == .inbound, payment.status != .failed,
                  case let .onchain(_, status, _) = payment.kind,
                  case let .confirmed(_, height, _) = status else { return nil }
            return height
        }
        return ChannelOpenPolicy.newestDepositConfirmations(
            confirmedHeights: heights,
            tipHeight: node.status().currentBestBlock.height
        )
    }

    func depositSatsNewestFirst() throws -> [UInt64] {
        guard let node else { throw NodeServiceError.notRunning }
        return try LdkPaymentHistory.onchain(node: node)
            .filter { payment in
                guard case .onchain = payment.kind, payment.direction == .inbound else { return false }
                if case .failed = payment.status { return false }
                return true
            }
            .sorted { $0.latestUpdateTimestamp > $1.latestUpdateTimestamp }
            .compactMap { $0.amountMsat.map { $0 / 1000 } }
    }

    func closeChannel(userChannelId: UserChannelId, counterpartyNodeId: PublicKey) throws {
        guard let node else { throw NodeServiceError.notRunning }
        try node.closeChannel(userChannelId: userChannelId, counterpartyNodeId: counterpartyNodeId)
    }

    func requestChannelClose(
        userChannelId: UserChannelId,
        counterpartyNodeId: PublicKey,
        fundingOutpointTxid: String,
        fundingOutpointVout: UInt32,
        balanceSats: UInt64,
        balanceUsd: Double?,
        btcPrice: Double?,
        counterparty: String?,
        force: Bool = false
    ) async throws {
        guard let node else { throw NodeServiceError.notRunning }

        // Persist intent + snapshot first: resolver reads from this row at resolve time
        let opId = "close-\(userChannelId)"
        databaseService?.pendingOpRepo.insertPendingOperation(
            opId: opId,
            opType: "channel_close",
            fundingOutpointTxid: fundingOutpointTxid,
            fundingOutpointVout: fundingOutpointVout,
            balanceSats: balanceSats,
            balanceUsd: balanceUsd,
            btcPrice: btcPrice,
            counterparty: counterparty
        )

        AuditService.log("CHANNEL_CLOSE_REQUESTED", data: [
            "user_channel_id": "\(userChannelId)",
            "funding_outpoint": "\(fundingOutpointTxid):\(fundingOutpointVout)",
            "force": force
        ])

        do {
            if force {
                // Unilateral close (#363). With the LSP as a trusted peer, ldk-node does not
                // broadcast our close; AppState.requestChannelClose follows it (#456).
                try node.forceCloseChannel(
                    userChannelId: userChannelId,
                    counterpartyNodeId: counterpartyNodeId,
                    reason: "user_emergency_force_close"
                )
            } else {
                try node.closeChannel(
                    userChannelId: userChannelId,
                    counterpartyNodeId: counterpartyNodeId
                )
            }
        } catch {
            databaseService?.pendingOpRepo.updatePendingOperation(
                opId: opId,
                closingTxid: "",
                status: "failed"
            )
            AuditService.log("CHANNEL_CLOSE_REQUEST_FAILED", data: [
                "user_channel_id": "\(userChannelId)",
                "error": "\(error)"
            ])
            throw error
        }
    }

    // MARK: - Splice Operations

    func spliceIn(userChannelId: UserChannelId, counterpartyNodeId: PublicKey, amountSats: UInt64) throws {
        guard let node else { throw NodeServiceError.notRunning }
        try node.spliceIn(
            userChannelId: userChannelId,
            counterpartyNodeId: counterpartyNodeId,
            spliceAmountSats: amountSats,
            minFeeRate: nil
        )
    }

    func spliceInWithAll(userChannelId: UserChannelId, counterpartyNodeId: PublicKey) throws {
        guard let node else { throw NodeServiceError.notRunning }
        try node.spliceInWithAll(
            userChannelId: userChannelId,
            counterpartyNodeId: counterpartyNodeId,
            minFeeRate: nil
        )
    }

    func spliceOut(
        userChannelId: UserChannelId,
        counterpartyNodeId: PublicKey,
        address: String,
        amountSats: UInt64
    ) throws {
        #if DEBUG
            if let spliceOutOverride {
                return try spliceOutOverride(userChannelId, counterpartyNodeId, address, amountSats)
            }
        #endif
        guard let node else { throw NodeServiceError.notRunning }
        try node.spliceOut(
            userChannelId: userChannelId,
            counterpartyNodeId: counterpartyNodeId,
            address: address,
            spliceAmountSats: amountSats,
            minFeeRate: nil
        )
    }

    // MARK: - Payments

    /// Status of an outbound BOLT11 payment for this payment hash, if the node has one.
    func outboundPaymentStatus(paymentHash: PaymentHash) throws -> PaymentStatus? {
        guard let node else { throw NodeServiceError.notRunning }
        return try LdkPaymentHistory.collect(node: node, matching: { payment in
            guard payment.direction == .outbound, case let .bolt11(hash, _, _, _) = payment.kind else { return false }
            return hash == paymentHash
        }).first?.status
    }

    // User-facing Lightning sends pass an explicit fee cap so the ceiling the send screen
    // shows and reserves is the one LDK enforces. Spontaneous/stability/trade sends below
    // keep `routeParameters: nil` (LDK defaults): their fees are not displayed or reserved.

    // LDK defaults for the non-fee route limits, kept so payment success is unchanged.
    private static let defaultMaxTotalCltvExpiryDelta: UInt32 = 1008
    private static let defaultMaxPathCount: UInt8 = 10
    private static let defaultMaxChannelSaturationPowerOfHalf: UInt8 = 2

    private func userRouteParameters(amountMsat: UInt64) -> RouteParametersConfig {
        RouteParametersConfig(
            maxTotalRoutingFeeMsat: PaymentFeeEstimator.maxLightningRoutingFeeMsat(amountMsat: amountMsat),
            maxTotalCltvExpiryDelta: Self.defaultMaxTotalCltvExpiryDelta,
            maxPathCount: Self.defaultMaxPathCount,
            maxChannelSaturationPowerOfHalf: Self.defaultMaxChannelSaturationPowerOfHalf
        )
    }

    func sendPayment(invoice: Bolt11Invoice) throws -> PaymentId {
        guard let node else { throw NodeServiceError.notRunning }
        // Amountless invoices are rejected by LDK's send(); don't fabricate an amount for the cap.
        let routeParameters = invoice.amountMilliSatoshis().map { userRouteParameters(amountMsat: $0) }
        return try node.bolt11Payment().send(invoice: invoice, routeParameters: routeParameters)
    }

    func sendPaymentUsingAmount(invoice: Bolt11Invoice, amountMsat: UInt64) throws -> PaymentId {
        #if DEBUG
            if let sendPaymentUsingAmountOverride {
                return try sendPaymentUsingAmountOverride(invoice, amountMsat)
            }
        #endif
        guard let node else { throw NodeServiceError.notRunning }
        return try node.bolt11Payment().sendUsingAmount(
            invoice: invoice,
            amountMsat: amountMsat,
            routeParameters: userRouteParameters(amountMsat: amountMsat)
        )
    }

    func sendBolt12(offer: Offer, amountMsat _: UInt64) throws -> PaymentId {
        guard let node else { throw NodeServiceError.notRunning }
        // Cap on the offer's own BTC amount; currency-denominated or amountless offers keep LDK defaults.
        var routeParameters: RouteParametersConfig?
        if case let .bitcoin(amountMsats) = offer.amount() {
            routeParameters = userRouteParameters(amountMsat: amountMsats)
        }
        return try node.bolt12Payment().send(
            offer: offer,
            quantity: nil,
            payerNote: nil,
            routeParameters: routeParameters
        )
    }

    func sendBolt12UsingAmount(offer: Offer, amountMsat: UInt64) throws -> PaymentId {
        guard let node else { throw NodeServiceError.notRunning }
        return try node.bolt12Payment().sendUsingAmount(
            offer: offer,
            amountMsat: amountMsat,
            quantity: nil,
            payerNote: nil,
            routeParameters: userRouteParameters(amountMsat: amountMsat)
        )
    }

    func sendKeysend(amountMsat: UInt64, to nodeId: PublicKey) throws -> PaymentId {
        guard let node else { throw NodeServiceError.notRunning }
        return try node.spontaneousPayment().send(amountMsat: amountMsat, nodeId: nodeId, routeParameters: nil)
    }

    func sendKeysendWithTLV(
        amountMsat: UInt64,
        to nodeId: PublicKey,
        tlvs: [CustomTlvRecord]
    ) throws -> PaymentId {
        guard let node else { throw NodeServiceError.notRunning }
        return try node.spontaneousPayment().sendWithCustomTlvs(
            amountMsat: amountMsat,
            nodeId: nodeId,
            routeParameters: nil,
            customTlvs: tlvs
        )
    }

    #if DEBUG
        // Test seams for driving stability checks without live LDK node
        var lightningSyncAgeSecsOverride: UInt64?
        var sendStabilityPaymentOverride: ((UInt64, PublicKey, [CustomTlvRecord]) throws -> PaymentId)?
        var signMessageOverride: (([UInt8]) throws -> String)?
        var spliceOutOverride: ((UserChannelId, PublicKey, String, UInt64) throws -> Void)?
        var sendPaymentUsingAmountOverride: ((Bolt11Invoice, UInt64) throws -> PaymentId)?
    #endif

    /// Age in seconds of LDK's last successful Lightning-wallet chain sync, or nil when the
    /// node isn't running, the wallet has never synced, or the timestamp is in the future.
    func lightningSyncAgeSecs() -> UInt64? {
        #if DEBUG
            if let lightningSyncAgeSecsOverride { return lightningSyncAgeSecsOverride }
        #endif
        guard let node else { return nil }
        return StabilityFreshness.syncAgeSecs(
            node.status().latestLightningWalletSyncTimestamp,
            now: UInt64(Date().timeIntervalSince1970)
        )
    }

    /// Send-boundary gate for stability payments (see #243): all foreground stability sends
    /// must go through this wrapper, which refuses to pay on a stale chain tip. Throws
    /// `NodeServiceError.staleLightningSync` so the caller can release its send claim and
    /// retry on the next stability tick once LDK's background sync catches up.
    func sendStabilityPayment(
        amountMsat: UInt64,
        to nodeId: PublicKey,
        tlvs: [CustomTlvRecord]
    ) throws -> PaymentId {
        #if DEBUG
            if let sendStabilityPaymentOverride {
                return try sendStabilityPaymentOverride(amountMsat, nodeId, tlvs)
            }
        #endif
        guard let node else { throw NodeServiceError.notRunning }
        let now = UInt64(Date().timeIntervalSince1970)
        guard StabilityFreshness.isFresh(
            node.status().latestLightningWalletSyncTimestamp, now: now
        ) else {
            throw NodeServiceError.staleLightningSync
        }
        return try node.spontaneousPayment().sendWithCustomTlvs(
            amountMsat: amountMsat,
            nodeId: nodeId,
            routeParameters: nil,
            customTlvs: tlvs
        )
    }

    func receivePayment(amountMsat: UInt64, description: String) throws -> Bolt11Invoice {
        guard let node else { throw NodeServiceError.notRunning }
        return try node.bolt11Payment().receive(
            amountMsat: amountMsat,
            description: .direct(description: description),
            expirySecs: Constants.invoiceExpirySecs
        )
    }

    func receiveVariablePayment(description: String) throws -> Bolt11Invoice {
        guard let node else { throw NodeServiceError.notRunning }
        return try node.bolt11Payment().receiveVariableAmount(
            description: .direct(description: description),
            expirySecs: Constants.invoiceExpirySecs
        )
    }

    /// Receive via JIT channel (LSPS2) — for users without a channel yet
    func receiveViaJitChannel(amountMsat: UInt64, description: String) throws -> Bolt11Invoice {
        guard let node else { throw NodeServiceError.notRunning }
        return try node.bolt11Payment().receiveViaJitChannel(
            amountMsat: amountMsat,
            description: .direct(description: description),
            expirySecs: Constants.invoiceExpirySecs
        )
    }

    // MARK: - On-Chain

    func newOnchainAddress() throws -> String {
        guard let node else { throw NodeServiceError.notRunning }
        return try node.onchainPayment().newAddress()
    }

    private func validateAndBuildFeeRate(_ feeRateSatVb: Double?) throws -> FeeRate? {
        guard let rate = feeRateSatVb else { return nil }
        guard rate.isFinite && rate >= Constants.minAllowedFeeRateSatVb && rate <= Constants.maxAllowedFeeRateSatVb
        else {
            throw NodeServiceError.invalidFeeRate
        }
        return FeeRate.fromSatPerKwu(satKwu: PaymentFeeEstimator.satPerKwu(fromSatPerVb: rate))
    }

    func sendOnchain(address: String, amountSats: UInt64, feeRateSatVb: Double? = nil) throws -> Txid {
        guard let node else { throw NodeServiceError.notRunning }
        if let rate = feeRateSatVb, amountSats > 0 {
            let estimatedFee = PaymentFeeEstimator.estimateOnchainFee(feeRateSatVb: rate, isSendAll: false)
            guard estimatedFee <= amountSats else {
                throw NodeServiceError.invalidFeeRate
            }
        }
        let ldkFeeRate = try validateAndBuildFeeRate(feeRateSatVb)
        return try node.onchainPayment().sendToAddress(address: address, amountSats: amountSats, feeRate: ldkFeeRate)
    }

    func sendAllOnchain(address: String, feeRateSatVb: Double? = nil) throws -> Txid {
        guard let node else { throw NodeServiceError.notRunning }
        let ldkFeeRate = try validateAndBuildFeeRate(feeRateSatVb)
        return try node.onchainPayment().sendAllToAddress(address: address, retainReserves: false, feeRate: ldkFeeRate)
    }

    func syncWallets() throws {
        guard let node else { throw NodeServiceError.notRunning }
        try node.syncWallets()
    }

    // MARK: - Balances

    func balances() -> BalanceDetails? {
        node?.listBalances()
    }

    func spendableOnchainSats() -> UInt64 {
        node?.listBalances().spendableOnchainBalanceSats ?? 0
    }

    // MARK: - Wallet

    func signMessage(_ message: [UInt8]) throws -> String {
        #if DEBUG
            if let signMessageOverride {
                return try signMessageOverride(message)
            }
        #endif
        guard let node else { throw NodeServiceError.notRunning }
        return try node.signMessage(msg: message)
    }

    func verifySignature(message: [UInt8], signature: String, pubkey: PublicKey) -> Bool {
        node?.verifySignature(msg: message, sig: signature, pkey: pubkey) ?? false
    }

    /// Writes the wallet's seed words, which every later start of the app or the notification extension opens.
    func saveSeedPhrase(_ words: String) throws {
        let path = dataDir.appendingPathComponent("seed_phrase")
        try words.write(to: path, atomically: true, encoding: .utf8)
    }

    /// Wipe all wallet data files (keys_seed, SQLite + journals, seed_phrase)
    /// so a fresh wallet can be created without descriptor conflicts.
    func wipeWalletData() {
        let dir = dataDir
        let filesToDelete = [
            "keys_seed",
            "seed_phrase",
            "ldk_node_data.sqlite",
            "ldk_node_data.sqlite-wal",
            "ldk_node_data.sqlite-shm",
            StanProfile.filename
        ]
        for file in filesToDelete {
            try? FileManager.default.removeItem(at: dir.appendingPathComponent(file))
        }
    }
}

enum NodeServiceError: LocalizedError {
    case notRunning
    case alreadyRunning
    case dataDirLocked
    case staleLightningSync
    case invalidFeeRate
    case invalidSeedPhrase
    case unsupportedNetwork

    var errorDescription: String? {
        switch self {
        case .notRunning: return "Node is not running"
        case .alreadyRunning: return "Node is already running"
        case .dataDirLocked: return "Wallet is busy in another process. Please try again."
        case .staleLightningSync: return "Lightning wallet chain sync is too old to safely pay"
        case .unsupportedNetwork: return "This wallet does not support the testnet4 network."
        case .invalidSeedPhrase:
            return "The saved seed phrase is not valid. Restore your wallet from your seed phrase."
        case .invalidFeeRate:
            return "Fee rate must be between \(Int(Constants.minAllowedFeeRateSatVb)) and \(Int(Constants.maxAllowedFeeRateSatVb)) sat/vB"
        }
    }
}

/// Chain-freshness rule for stability payments (see #243): a stability payment may only be
/// sent when LDK completed a Lightning-wallet chain sync within
/// `Constants.stabilityMaxLightningSyncAgeSecs`. Paying on a stale chain tip understates
/// outbound HTLC expiry, which LDK later force-closes on.
///
/// Keep in sync with `lightning_sync_is_fresh` in `src/stable.rs` and the NSE copy in
/// NotificationService/NotificationService.swift.
enum StabilityFreshness {
    /// True when the timestamp exists, is not in the future, and is at most `maxAgeSecs`
    /// old (exactly `maxAgeSecs` old is accepted).
    static func isFresh(
        _ latestSyncTimestampSecs: UInt64?,
        now nowSecs: UInt64,
        maxAgeSecs: UInt64 = Constants.stabilityMaxLightningSyncAgeSecs
    ) -> Bool {
        guard let ts = latestSyncTimestampSecs, ts <= nowSecs else { return false }
        return nowSecs - ts <= maxAgeSecs
    }

    /// Age of the last sync in seconds, or nil when missing or in the future.
    static func syncAgeSecs(_ latestSyncTimestampSecs: UInt64?, now nowSecs: UInt64) -> UInt64? {
        guard let ts = latestSyncTimestampSecs, ts <= nowSecs else { return nil }
        return nowSecs - ts
    }
}

/// Reads the wallet's inbound on-chain payments from the node's payment list.
extension WalletInboundOnchain {
    init(_ payments: [PaymentDetails]) {
        var txids: Set<String> = []
        var sats: [String: Int64] = [:]
        for payment in payments where payment.direction == .inbound {
            guard case let .onchain(txid, _, _) = payment.kind else { continue }
            if case .failed = payment.status { continue }
            txids.insert(txid)
            if let msat = payment.amountMsat, let amount = Int64(exactly: msat / 1000),
               amount <= OnchainAmount.maxSats {
                sats[txid] = amount
            }
        }
        self.init(txids: txids, sats: sats)
    }
}

extension Notification.Name {
    static let ldkEventReceived = Notification.Name("ldkEventReceived")
}

extension Error {
    /// Determines whether a failed node start is a transient chain-source failure (fee
    /// estimation or wallet sync) worth retrying with backoff instead of showing the error
    /// screen. Typed match only, for the same reason as `isRetryableEsploraStartupError`.
    var isRetryableNodeStartError: Bool {
        if isRetryableEsploraStartupError { return true }
        guard let nodeError = self as? NodeError else { return false }
        switch nodeError {
        case .TxSyncFailed, .TxSyncTimeout:
            return true
        default:
            return false
        }
    }
}

extension LightningPaymentResolution {
    /// nil while LDK still reports the payment pending. An unreported fee is recorded as 0.
    init?(_ payment: PaymentDetails) {
        switch payment.status {
        case .succeeded: self = .succeeded(feeMsat: payment.feePaidMsat ?? 0)
        case .failed: self = .failed(reasonCode: nil)
        case .pending: return nil
        }
    }
}

extension ChannelSnapshot {
    init(_ details: ChannelDetails) {
        self.init(
            userChannelId: details.userChannelId,
            channelId: details.channelId,
            counterpartyNodeId: details.counterparty.nodeId,
            isChannelReady: details.isChannelReady,
            outboundCapacityMsat: details.outboundCapacityMsat,
            unspendablePunishmentReserve: details.unspendablePunishmentReserve,
            channelValueSats: details.channelValueSats,
            confirmations: details.confirmations,
            confirmationsRequired: details.confirmationsRequired,
            inboundCapacityMsat: details.inboundCapacityMsat,
            isOutbound: details.isOutbound,
            fundingTxid: details.fundingTxo.map { "\($0.txid)" },
            isClosing: details.channelShutdownState.map { $0 != .notShuttingDown } ?? false
        )
    }
}

extension ChannelOpenFailure {
    /// The LDK errors the open use case acts on; nil keeps any other error as it is.
    init?(_ error: NodeError) {
        switch error {
        case .InsufficientFunds: self = .insufficientFunds
        case .ConnectionFailed: self = .lspUnreachable
        default: return nil
        }
    }
}

extension ClosureReason {
    /// How a close reason is written to the audit log.
    static func auditData(_ reason: ClosureReason?) -> [String: Any] {
        guard let reason else { return ["kind": "UNKNOWN"] }
        switch reason {
        case .counterpartyForceClosed(let peerMsg):
            return ["kind": "COUNTERPARTY_FORCE_CLOSED", "peer_msg": peerMsg]
        case .holderForceClosed(let broadcastedLatestTxn, let message):
            var d: [String: Any] = ["kind": "HOLDER_FORCE_CLOSED", "message": message]
            if let broadcastedLatestTxn { d["broadcasted_latest_txn"] = broadcastedLatestTxn }
            return d
        case .legacyCooperativeClosure:
            return ["kind": "LEGACY_COOPERATIVE_CLOSURE"]
        case .counterpartyInitiatedCooperativeClosure:
            return ["kind": "COUNTERPARTY_INITIATED_COOPERATIVE_CLOSURE"]
        case .locallyInitiatedCooperativeClosure:
            return ["kind": "LOCALLY_INITIATED_COOPERATIVE_CLOSURE"]
        case .commitmentTxConfirmed:
            return ["kind": "COMMITMENT_TX_CONFIRMED"]
        case .fundingTimedOut:
            return ["kind": "FUNDING_TIMED_OUT"]
        case .processingError(let err):
            return ["kind": "PROCESSING_ERROR", "err": err]
        case .disconnectedPeer:
            return ["kind": "DISCONNECTED_PEER"]
        case .outdatedChannelManager:
            return ["kind": "OUTDATED_CHANNEL_MANAGER"]
        case .counterpartyCoopClosedUnfundedChannel:
            return ["kind": "COUNTERPARTY_COOP_CLOSED_UNFUNDED_CHANNEL"]
        case .locallyCoopClosedUnfundedChannel:
            return ["kind": "LOCALLY_COOP_CLOSED_UNFUNDED_CHANNEL"]
        case .fundingBatchClosure:
            return ["kind": "FUNDING_BATCH_CLOSURE"]
        case .htlCsTimedOut(let paymentHash):
            var d: [String: Any] = ["kind": "HTLCS_TIMED_OUT"]
            if let paymentHash { d["payment_hash"] = paymentHash }
            return d
        case .peerFeerateTooLow(let peerFeerateSatPerKw, let requiredFeerateSatPerKw):
            return [
                "kind": "PEER_FEERATE_TOO_LOW",
                "peer_feerate_sat_per_kw": Int(peerFeerateSatPerKw),
                "required_feerate_sat_per_kw": Int(requiredFeerateSatPerKw)
            ]
        @unknown default:
            return ["kind": "OTHER"]
        }
    }
}
