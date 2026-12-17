import Foundation
import LDKNode
@testable import StableChannels

final class StubSpliceAppNodeService: AppNodeService {
    var node: Node? { nil }
    var isRunning = true
    var isStarting = false
    var nodeId = ""
    var activeNetwork: Network?
    var channels: [ChannelDetails] = []
    var savedMnemonic: String?
    var databaseService: DatabaseService?
    let dataDir = FileManager.default.temporaryDirectory.appendingPathComponent("stub-splice-\(UUID().uuidString)")

    func saveSeedPhrase(_: String) throws {}
    func wipeWalletData() {}
    func start(network _: Network, esploraURL _: String, mnemonic _: String, lspConfig _: LSPConfig) async throws {}
    func stop() {}
    func syncWallets() throws {}
    func clearSavedMnemonic() {}
    func refreshChannels() {}
    func balances() -> BalanceDetails? { nil }
    func inboundOnchain() -> WalletInboundOnchain? { nil }
    func spendableOnchainSats() -> UInt64 { 0 }
    func lightningSyncAgeSecs() -> UInt64? { nil }
    func newOnchainAddress() throws -> String { throw NodeServiceError.notRunning }
    func signMessage(_: [UInt8]) throws -> String { throw NodeServiceError.notRunning }
    func verifySignature(message _: [UInt8], signature _: String, pubkey _: PublicKey) -> Bool { false }
    func connect(pubkey _: String, address _: String) async throws { throw NodeServiceError.notRunning }
    func openChannelWithAll(pubkey _: String, address _: String) async throws -> String {
        throw NodeServiceError.notRunning
    }

    func syncOnchainAndListChannels() async throws -> [ChannelSnapshot] { throw NodeServiceError.notRunning }
    func listChannels() -> [ChannelSnapshot] { [] }
    func listsOnchainTx(_: String) -> Bool { false }
    func lastOnchainSyncEndedAt() -> Date? { nil }
    func depositSatsNewestFirst() -> [UInt64] { [] }
    func newestDepositConfirmations() -> Int? { nil }
    func closeChannel(userChannelId _: String, counterpartyNodeId _: String) throws {
        throw NodeServiceError.notRunning
    }

    func requestChannelClose(
        userChannelId _: UserChannelId,
        counterpartyNodeId _: PublicKey,
        fundingOutpointTxid _: String,
        fundingOutpointVout _: UInt32,
        balanceSats _: UInt64,
        balanceUsd _: Double?,
        btcPrice _: Double?,
        counterparty _: String?,
        force _: Bool
    ) async throws {
        throw NodeServiceError.notRunning
    }

    func spliceInWithAll(userChannelId _: UserChannelId, counterpartyNodeId _: PublicKey) throws {
        throw NodeServiceError.notRunning
    }

    func spliceOut(
        userChannelId _: UserChannelId,
        counterpartyNodeId _: PublicKey,
        address _: String,
        amountSats _: UInt64
    ) throws {
        throw NodeServiceError.notRunning
    }

    func outboundPaymentStatus(paymentHash _: PaymentHash) -> PaymentStatus? { nil }
    func sendPayment(invoice _: Bolt11Invoice) throws -> PaymentId { throw NodeServiceError.notRunning }
    func sendPaymentUsingAmount(invoice _: Bolt11Invoice, amountMsat _: UInt64) throws -> PaymentId {
        throw NodeServiceError.notRunning
    }

    func sendBolt12UsingAmount(offer _: Offer, amountMsat _: UInt64) throws -> PaymentId {
        throw NodeServiceError.notRunning
    }

    func sendKeysendWithTLV(amountMsat _: UInt64, to _: PublicKey, tlvs _: [CustomTlvRecord]) throws -> PaymentId {
        throw NodeServiceError.notRunning
    }

    func sendStabilityPayment(amountMsat _: UInt64, to _: PublicKey, tlvs _: [CustomTlvRecord]) throws -> PaymentId {
        throw NodeServiceError.notRunning
    }

    func sendOnchain(address _: String, amountSats _: UInt64, feeRateSatVb _: Double?) throws -> Txid {
        throw NodeServiceError.notRunning
    }

    func sendAllOnchain(address _: String, feeRateSatVb _: Double?) throws -> Txid {
        throw NodeServiceError.notRunning
    }

    func receivePayment(amountMsat _: UInt64, description _: String) throws -> Bolt11Invoice {
        throw NodeServiceError.notRunning
    }

    func receiveVariablePayment(description _: String) throws -> Bolt11Invoice { throw NodeServiceError.notRunning }
    func receiveViaJitChannel(amountMsat _: UInt64, description _: String) throws -> Bolt11Invoice {
        throw NodeServiceError.notRunning
    }
}

final class FakeSpliceAck: SpliceEventAcking {
    var didDefer = false
    func deferAcknowledgement() { didDefer = true }
}

final class FakeSpliceNode: SpliceNodePort {
    var isRunning = true
    var channels: [SpliceChannelSnapshot] = [
        SpliceChannelSnapshot(
            channelId: "chan-1",
            userChannelId: "user-chan-1",
            counterpartyNodeId: "02" + String(repeating: "22", count: 32),
            isChannelReady: true,
            outboundCapacityMsat: 100_000_000,
            nextOutboundHtlcLimitMsat: 100_000_000,
            confirmations: 6,
            fundingTxid: "fund-0",
            fundingVout: 0
        )
    ]
    var onchainBalances: (spendable: UInt64, total: UInt64)? = (50_000, 52_000)
    var refreshCount = 0
    var syncCount = 0
    var spliceInCalls: [(userChannelId: String, counterpartyNodeId: String)] = []
    var spliceInError: Error?

    func refreshChannels() { refreshCount += 1 }
    func spendableAndTotalOnchainSats() -> (spendable: UInt64, total: UInt64)? { onchainBalances }
    func syncWallets() throws { syncCount += 1 }

    func spliceInWithAll(userChannelId: String, counterpartyNodeId: String) throws {
        spliceInCalls.append((userChannelId, counterpartyNodeId))
        if let spliceInError { throw spliceInError }
    }
}

final class FakeSpliceChain: SpliceChainPort {
    @MainActor var chainLookupURLs: [String] = ["https://mempool.space/api"]
    var broadcastStatusByTxid: [String: TxBroadcastStatus] = [:]
    var confirmedTxids: Set<String> = []
    var confirmationCheckURLs: [[String]] = []
    var onBroadcastCheck: ((String) async -> Void)?

    func checkBroadcastStatus(txid: String, endpointURLs _: [String]) async -> TxBroadcastStatus {
        await onBroadcastCheck?(txid)
        return broadcastStatusByTxid[txid] ?? .inconclusive
    }

    func isTxConfirmed(_ txid: String, endpointURLs: [String]) async -> Bool {
        confirmationCheckURLs.append(endpointURLs)
        return confirmedTxids.contains(txid)
    }
}

@MainActor
final class FakeSpliceStore: SpliceStorePort {
    var pendingSpliceTxids: Set<String> = []
    var lspSpliceTxids: Set<String> = []
    var isPendingSpliceError: Error?
    var isLspSpliceError: Error?
    var lspSpliceChangeResult: LspSpliceChange?
    var recordEventError: Error?
    var recordedNegotiatedEvents: [(channelId: String, userChannelId: String, outpoint: SpliceOutpoint)] = []
    var recordedReadyEvents: [(channelId: String, userChannelId: String, outpoint: SpliceOutpoint?)] = []
    var resolvedEventTxidOverride: String?
    var pendingTxid: String?
    var pendingTxidByChannel: [String: String] = [:]
    var deferredFailureChecks: [PendingSpliceFailureCheck] = []
    var deferFailureError: Error?
    var lspHoldsFailableMove = false
    var failPendingSpliceResult = true
    var failedRowIds: [Int64?] = []
    var clearedFailureTxids: [String] = []
    var failedUnbroadcastTxids: [String] = []
    var failUnbroadcastResult = true
    var ownAddresses: Set<String> = []
    var nextRowId: Int64 = 42
    var recordStartError: Error?
    var recordedStarts: [SpliceStartRequest] = []
    var acceptedRowIds: [Int64] = []
    var recoverReadyCalls = 0
    var recoverUnboundCalls = 0
    var hasPendingSpliceRow = false
    var recoverCompletionCalls = 0
    var reconcileResult: StabilityService.RepairResult?
    var reconcileHandler: ((inout StableChannel, Double) -> StabilityService.RepairResult?)?
    var reconcileError: Error?
    var selfSendBaselineResult: UInt64?
    var completeRowResult = true
    var completedTxids: [String] = []

    func isPendingSplice(txid: String) throws -> Bool {
        if let isPendingSpliceError { throw isPendingSpliceError }
        return pendingSpliceTxids.contains(txid)
    }

    func isLspSplice(txid: String) throws -> Bool {
        if let isLspSpliceError { throw isLspSpliceError }
        return lspSpliceTxids.contains(txid)
    }

    func recordNegotiatedEvent(
        channelId: String,
        userChannelId: String,
        outpoint: SpliceOutpoint,
        lspSplice _: Bool
    ) throws -> SpliceEventPersistenceResult {
        let key = "negotiated:\(userChannelId):\(channelId):\(outpoint.txid)"
        if let recordEventError {
            throw SpliceEventPersistFailure(eventKey: key, underlying: recordEventError)
        }
        recordedNegotiatedEvents.append((channelId, userChannelId, outpoint))
        return SpliceEventPersistenceResult(
            change: lspSpliceChangeResult,
            resolvedTxid: resolvedEventTxidOverride ?? outpoint.txid
        )
    }

    func recordReadyEvent(
        channelId: String,
        userChannelId: String,
        outpoint: SpliceOutpoint?,
        lspSplice _: Bool
    ) throws -> SpliceEventPersistenceResult {
        let txid = resolvedEventTxidOverride ?? outpoint?.txid ?? "unknown"
        let key = "ready:\(userChannelId):\(channelId):\(txid)"
        if let recordEventError {
            throw SpliceEventPersistFailure(eventKey: key, underlying: recordEventError)
        }
        recordedReadyEvents.append((channelId, userChannelId, outpoint))
        return SpliceEventPersistenceResult(
            change: lspSpliceChangeResult,
            resolvedTxid: resolvedEventTxidOverride ?? outpoint?.txid ?? ""
        )
    }

    var closedChannels: Set<String> = []
    var closedTxids: Set<String> = []

    func recordChannelClosed(userChannelId: String, channelId: String) throws {
        if let recordEventError { throw recordEventError }
        closedChannels.insert("\(userChannelId):\(channelId)")
    }

    func canCompleteConfirmedSplice(txid _: String) throws -> Bool { true }
    func channelExplicitlyClosed(forSplice txid: String) throws -> Bool { closedTxids.contains(txid) }

    func unnegotiatedRowId(userChannelId _: String, channelId _: String,
                           matching rowId: Int64?) throws -> Int64? { rowId }

    func getPendingSpliceTxid() throws -> String? { pendingTxid }
    func getPendingSpliceTxid(userChannelId: String, channelId: String) throws -> String? {
        pendingTxidByChannel["\(userChannelId):\(channelId)"]
    }

    func deferFailureCheck(txid: String, channelId: String, userChannelId: String) throws {
        if let deferFailureError { throw deferFailureError }
        deferredFailureChecks.append(PendingSpliceFailureCheck(
            txid: txid, channelId: channelId, userChannelId: userChannelId
        ))
    }

    func lspSpliceHoldsFailableSplice(rowId _: Int64?) throws -> Bool { lspHoldsFailableMove }

    func failPendingSplice(rowId: Int64?) -> Bool {
        failedRowIds.append(rowId)
        return failPendingSpliceResult
    }

    func recoverClosedSpliceFailureChecks() throws {}
    func pendingFailureChecks() throws -> [PendingSpliceFailureCheck] { deferredFailureChecks }
    func clearFailureCheck(txid: String) throws {
        clearedFailureTxids.append(txid)
        deferredFailureChecks.removeAll { $0.txid == txid }
    }

    func failUnbroadcastSplice(txid: String) throws -> Bool {
        failedUnbroadcastTxids.append(txid)
        if failUnbroadcastResult {
            deferredFailureChecks.removeAll { $0.txid == txid }
        }
        return failUnbroadcastResult
    }

    func isOwnReceiveAddress(_ address: String?, currentReceiveAddress: String?) -> Bool {
        guard let address else { return false }
        return ownAddresses.contains(address) || address == currentReceiveAddress
    }

    func recordSpliceStart(_ request: SpliceStartRequest) throws -> Int64 {
        if let recordStartError { throw recordStartError }
        recordedStarts.append(request)
        return nextRowId
    }

    func acceptSpliceStart(rowId: Int64) { acceptedRowIds.append(rowId) }
    func failSpliceStart(rowId: Int64?) { failedRowIds.append(rowId) }

    func recoverReadyEvents(liveFunding _: (String, String) -> SpliceOutpoint?) throws {
        recoverReadyCalls += 1
    }

    func recoverUnboundNegotiations(liveFunding _: (String, String) -> SpliceOutpoint?) throws {
        recoverUnboundCalls += 1
    }

    func hasPendingSplice() throws -> Bool { hasPendingSpliceRow }
    func recoverCompletionAssignments() { recoverCompletionCalls += 1 }

    func reconcileBooks(_ channel: inout StableChannel, price: Double) throws -> StabilityService.RepairResult? {
        if let reconcileError { throw reconcileError }
        if let reconcileHandler { return reconcileHandler(&channel, price) }
        return reconcileResult
    }

    func selfSendBaseline(
        txid _: String,
        baseline _: OnchainDepositBaseline,
        onchainSats _: UInt64,
        currentReceiveAddress _: String?
    ) -> UInt64? {
        selfSendBaselineResult
    }

    func completeSpliceRow(txid: String) -> Bool {
        completedTxids.append(txid)
        return completeRowResult
    }
}

@MainActor
final class FakeSpliceStateHost: SpliceStateHost {
    let fakeStore = FakeSpliceStore()
    var storeUnavailable = false
    var isSweeping = false
    var spliceTxid: String?
    var pendingSplice: PendingSplice?
    var statusMessage = ""
    var hasReadyChannel = true
    var accountingBTCPrice: Double = 100_000.0
    var spotOrBookedPrice: Double = 100_000.0
    var stableChannel: StableChannel
    var onchainBalanceSats: UInt64 = 50_000
    var onchainReceiveAddress: String?
    var expectsLspSpliceResult = false
    var depositBaseline = OnchainDepositBaseline(sats: 0, txids: nil)

    var savedFundings: [SpliceOutpoint] = []
    var refreshCount = 0
    var saveChannelCalls: [Bool] = []
    var absorbedBaselines: [(txid: String, sats: UInt64)] = []
    var notifyPaymentsCount = 0
    var clearStatusScheduledCount = 0
    var clearStoreCacheCount = 0

    init() {
        var sc = StableChannel.default
        sc.channelId = "chan-1"
        sc.userChannelId = "user-chan-1"
        sc.isStableReceiver = true
        sc.expectedUSD = USD(amount: 100.0)
        sc.backingSats = 100_000
        sc.stableReceiverBTC = Bitcoin(sats: 100_000)
        self.stableChannel = sc
    }

    func expectsLspSplice(moveInFlight: Bool) -> Bool { !moveInFlight && expectsLspSpliceResult }
    func currentStore() -> (any SpliceStorePort)? { storeUnavailable ? nil : fakeStore }
    func clearStoreCache() { clearStoreCacheCount += 1 }
    func saveFunding(_ outpoint: SpliceOutpoint) { savedFundings.append(outpoint) }
    func refreshBalancesAndPosition() { refreshCount += 1 }
    func saveChannelToDB(preserveBacking: Bool) { saveChannelCalls.append(preserveBacking) }
    func absorbSelfSendBaseline(txid: String, sats: UInt64) { absorbedBaselines.append((txid, sats)) }
    func notifyPaymentsChanged() { notifyPaymentsCount += 1 }
    func scheduleClearConfirmedStatus() { clearStatusScheduledCount += 1 }
}
