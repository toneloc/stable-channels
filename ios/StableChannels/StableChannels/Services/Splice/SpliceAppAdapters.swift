import Foundation
import LDKNode

/// Adapts `AppNodeService` to `SpliceNodePort`, confining `LDKNode` types to this file.
struct LDKSpliceNodeAdapter: SpliceNodePort {
    private let nodeService: any AppNodeService

    init(nodeService: any AppNodeService) {
        self.nodeService = nodeService
    }

    var isRunning: Bool { nodeService.isRunning }

    var channels: [SpliceChannelSnapshot] {
        nodeService.channels.map {
            SpliceChannelSnapshot(
                channelId: "\($0.channelId)",
                userChannelId: "\($0.userChannelId)",
                counterpartyNodeId: "\($0.counterpartyNodeId)",
                isChannelReady: $0.isChannelReady,
                outboundCapacityMsat: $0.outboundCapacityMsat,
                nextOutboundHtlcLimitMsat: $0.nextOutboundHtlcLimitMsat,
                confirmations: $0.confirmations,
                channelValueSats: $0.channelValueSats,
                fundingTxid: $0.fundingTxo.map { "\($0.txid)" },
                fundingVout: $0.fundingTxo?.vout
            )
        }
    }

    func refreshChannels() {
        nodeService.refreshChannels()
    }

    func spendableAndTotalOnchainSats() -> (spendable: UInt64, total: UInt64)? {
        guard let balances = nodeService.balances() else { return nil }
        return (balances.spendableOnchainBalanceSats, balances.totalOnchainBalanceSats)
    }

    func syncWallets() throws {
        try nodeService.syncWallets()
    }

    func spliceInWithAll(userChannelId: String, counterpartyNodeId: String) throws {
        try nodeService.spliceInWithAll(userChannelId: userChannelId, counterpartyNodeId: counterpartyNodeId)
    }
}

/// Bridges Esplora broadcast checks and confirmation polling to `SpliceChainPort`.
struct ChainSpliceAdapter: SpliceChainPort {
    private let lookupURLs: () -> [String]
    private let broadcastChecker: any SpliceBroadcastChecking

    init(lookupURLs: @escaping () -> [String], broadcastChecker: any SpliceBroadcastChecking) {
        self.lookupURLs = lookupURLs
        self.broadcastChecker = broadcastChecker
    }

    var chainLookupURLs: [String] { lookupURLs() }

    func checkBroadcastStatus(txid: String, endpointURLs: [String]) async -> TxBroadcastStatus {
        await broadcastChecker.checkStatus(txid: txid, endpointURLs: endpointURLs)
    }

    func isTxConfirmed(_ txid: String) async -> Bool {
        let lookup = try? await TxConfirmationResolver.singlePass(chainURLs: chainLookupURLs).status(for: txid)
        guard case .found(let status)? = lookup else {
            AuditService.log("SPLICE_CONFIRMATION_CHECK_FAILED", data: ["txid": txid])
            return false
        }
        return status.blockHeight != nil
    }
}

/// Live `SpliceStorePort` backed by `DatabaseService`, converting `SpliceOutpoint` at the boundary.
@MainActor
final class LiveSpliceStoreAdapter: SpliceStorePort {
    private let databaseService: DatabaseService
    private let nodeService: any AppNodeService
    private let startService: SpliceStartService
    private let completionService: SpliceCompletionService

    init(databaseService: DatabaseService, nodeService: any AppNodeService) {
        self.databaseService = databaseService
        self.nodeService = nodeService
        self.startService = SpliceStartService(spliceRepo: databaseService.spliceRepo)
        self.completionService = SpliceCompletionService(databaseService: databaseService)
    }

    func isPendingSplice(txid: String) throws -> Bool {
        try databaseService.spliceRepo.isPendingSplice(txid: txid)
    }

    func isLspSplice(txid: String) throws -> Bool {
        try databaseService.spliceRepo.isLspSplice(txid: txid)
    }

    func recordNegotiatedEvent(
        channelId: String, userChannelId: String, outpoint: SpliceOutpoint, lspSplice: Bool
    ) throws -> LspSpliceChange? {
        try recordSpliceEvent(
            kind: .negotiated, channelId: channelId, userChannelId: userChannelId,
            outpoint: outpoint, lspSplice: lspSplice
        )
    }

    func recordReadyEvent(
        channelId: String, userChannelId: String, outpoint: SpliceOutpoint?, lspSplice: Bool
    ) throws -> LspSpliceChange? {
        try recordSpliceEvent(
            kind: .ready, channelId: channelId, userChannelId: userChannelId,
            outpoint: outpoint, lspSplice: lspSplice
        )
    }

    private func recordSpliceEvent(
        kind: SpliceEventReceipt.Kind, channelId: String, userChannelId: String,
        outpoint: SpliceOutpoint?, lspSplice: Bool
    ) throws -> LspSpliceChange? {
        let explicit = outpoint.map { OutPoint(txid: $0.txid, vout: $0.vout) }
        let fallback = kind == .ready
            ? SpliceEventReceipt.liveFunding(
                in: nodeService.channels,
                userChannelId: userChannelId,
                channelId: channelId
            )
            : nil
        let receipt = SpliceEventReceipt(
            kind: kind, userChannelId: userChannelId, channelId: channelId,
            identityTxid: outpoint?.txid, funding: explicit ?? fallback, channels: nodeService.channels
        )
        return try databaseService.spliceRepo.recordEvent(receipt, lspSplice: lspSplice)
    }

    func getPendingSpliceTxid() throws -> String? { try databaseService.spliceRepo.getPendingSpliceTxid() }
    func getPendingSpliceTxid(userChannelId: String, channelId: String) throws -> String? {
        try databaseService.spliceRepo.getPendingSpliceTxid(userChannelId: userChannelId, channelId: channelId)
    }

    func deferFailureCheck(txid: String, channelId: String, userChannelId: String) throws {
        try databaseService.spliceRepo.deferFailureCheck(txid: txid, channelId: channelId, userChannelId: userChannelId)
    }

    func lspSpliceHoldsFailableSplice(rowId: Int64?) throws -> Bool {
        try databaseService.spliceRepo.lspSpliceHoldsFailableSplice(rowId: rowId)
    }

    func failPendingSplice(rowId: Int64?) -> Bool { databaseService.spliceRepo.failPendingSplice(rowId: rowId) }
    func pendingFailureChecks() throws -> [PendingSpliceFailureCheck] { try databaseService.spliceRepo
        .pendingFailureChecks()
    }

    func clearFailureCheck(txid: String) throws { try databaseService.spliceRepo.clearFailureCheck(txid: txid) }
    func failUnbroadcastSplice(txid: String) throws -> Bool { try databaseService.spliceRepo
        .failUnbroadcastSplice(txid: txid)
    }

    func isOwnReceiveAddress(_ address: String?, currentReceiveAddress: String?) -> Bool {
        databaseService.onchainRepo.isOwnReceiveAddress(address, currentReceiveAddress: currentReceiveAddress)
    }

    func recordSpliceStart(_ request: SpliceStartRequest) throws -> Int64 { try startService.record(request) }
    func acceptSpliceStart(rowId: Int64) { startService.accepted(rowId: rowId) }
    func failSpliceStart(rowId: Int64?) { startService.failed(rowId: rowId) }

    func recoverReadyEvents(liveFunding: (String, String) -> SpliceOutpoint?) throws {
        try databaseService.spliceRepo.recoverReadyEvents { ucid, cid in
            liveFunding(ucid, cid).map { (txid: $0.txid, vout: $0.vout) }
        }
    }

    func recoverUnboundNegotiations(liveFunding: (String, String) -> SpliceOutpoint?) throws {
        try databaseService.spliceRepo.recoverUnboundNegotiations { ucid, cid in
            liveFunding(ucid, cid).map { (txid: $0.txid, vout: $0.vout) }
        }
    }

    func hasPendingSplice() throws -> Bool { try databaseService.spliceRepo.hasPendingSplice() }
    func recoverCompletionAssignments() { completionService.recoverAssignments() }
    func reconcileBooks(_ channel: inout StableChannel, price: Double) throws -> StabilityService.RepairResult? {
        try completionService.reconcileBooks(&channel, price: price)
    }

    func selfSendBaseline(
        txid: String,
        baseline: OnchainDepositBaseline,
        onchainSats: UInt64,
        currentReceiveAddress: String?
    ) -> UInt64? {
        completionService.selfSendBaseline(
            txid: txid, baseline: baseline, onchainSats: onchainSats, currentReceiveAddress: currentReceiveAddress
        )
    }

    func completeSpliceRow(txid: String) -> Bool { completionService.completeRow(txid: txid) }
}

/// Bridges `AppState`'s `@Observable` properties and DB pointer to `SpliceStateHost`.
@MainActor
final class AppStateSpliceHost: SpliceStateHost {
    private weak var appState: AppState?
    private var cachedDb: DatabaseService?
    private var cachedAdapter: LiveSpliceStoreAdapter?

    init(appState: AppState) { self.appState = appState }

    var isSweeping: Bool {
        get { appState?.isSweeping ?? false }
        set { appState?.isSweeping = newValue }
    }

    var spliceTxid: String? {
        get { appState?.spliceTxid }
        set { appState?.spliceTxid = newValue }
    }

    var pendingSplice: PendingSplice? {
        get { appState?.pendingSplice }
        set { appState?.pendingSplice = newValue }
    }

    var sweepOnchainStart: UInt64 {
        get { appState?.sweepOnchainStart ?? 0 }
        set { appState?.sweepOnchainStart = newValue }
    }

    var statusMessage: String {
        get { appState?.statusMessage ?? "" }
        set { appState?.statusMessage = newValue }
    }

    var hasReadyChannel: Bool { appState?.channelPresence.hasReadyChannel ?? false }
    var accountingBTCPrice: Double { appState?.accountingBTCPrice ?? 0 }
    var spotOrBookedPrice: Double { appState?.spotOrBookedPrice ?? 0 }
    var stableChannel: StableChannel {
        get { appState?.stableChannel ?? .default }
        set { appState?.stableChannel = newValue }
    }

    var onchainBalanceSats: UInt64 { appState?.onchainBalanceSats ?? 0 }
    var onchainReceiveAddress: String? { appState?.transactionLinkService.onchainReceiveAddress }
    var lspSpliceDefaults: UserDefaults? { appState?.lspSpliceDefaults }
    var depositBaseline: OnchainDepositBaseline { appState?.depositBaseline ?? OnchainDepositBaseline(
        sats: 0,
        txids: nil
    ) }

    func currentStore() -> (any SpliceStorePort)? {
        guard let appState, let db = appState.databaseService else {
            cachedDb = nil
            cachedAdapter = nil
            return nil
        }
        if cachedDb === db, let cachedAdapter {
            return cachedAdapter
        }
        let adapter = LiveSpliceStoreAdapter(databaseService: db, nodeService: appState.nodeService)
        cachedDb = db
        cachedAdapter = adapter
        return adapter
    }

    func saveFunding(_ outpoint: SpliceOutpoint) {
        appState?.saveFunding(OutPoint(txid: outpoint.txid, vout: outpoint.vout))
    }

    func refreshBalancesAndPosition() {
        appState?.refreshBalances()
        appState?.updateStableBalances()
    }

    func saveChannelToDB(preserveBacking: Bool) {
        appState?.saveChannelToDB(preserveBacking: preserveBacking)
    }

    func absorbSelfSendBaseline(txid: String, sats: UInt64) {
        appState?.depositBaseline.absorbSelfSend(txid: txid, sats: sats)
    }

    func notifyPaymentsChanged() {
        appState?.notifyPaymentsChanged()
    }

    func scheduleClearConfirmedStatus() {
        Task { @MainActor [weak appState] in
            try? await Task.sleep(nanoseconds: 4_000_000_000)
            if appState?.statusMessage == "Move confirmed" {
                appState?.statusMessage = ""
            }
        }
    }
}
