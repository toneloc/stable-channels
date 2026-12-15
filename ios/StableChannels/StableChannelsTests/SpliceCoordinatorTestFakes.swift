import Foundation
@testable import StableChannels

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
            channelValueSats: 200_000,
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
    var chainLookupURLs: [String] = ["https://mempool.space/api"]
    var broadcastStatusByTxid: [String: TxBroadcastStatus] = [:]
    var confirmedTxids: Set<String> = []
    var onBroadcastCheck: ((String) async -> Void)?

    func checkBroadcastStatus(txid: String, endpointURLs _: [String]) async -> TxBroadcastStatus {
        await onBroadcastCheck?(txid)
        return broadcastStatusByTxid[txid] ?? .inconclusive
    }

    func isTxConfirmed(_ txid: String) async -> Bool {
        confirmedTxids.contains(txid)
    }
}

@MainActor
final class FakeSpliceStore: SpliceStorePort {
    var pendingSpliceTxids: Set<String> = []
    var lspSpliceTxids: Set<String> = []
    var lspSpliceChangeResult: LspSpliceChange?
    var recordEventError: Error?
    var recordedReadyEvents: [(channelId: String, userChannelId: String, outpoint: SpliceOutpoint?)] = []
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
    var reconcileError: Error?
    var selfSendBaselineResult: UInt64?
    var completeRowResult = true
    var completedTxids: [String] = []

    func isPendingSplice(txid: String) throws -> Bool { pendingSpliceTxids.contains(txid) }
    func isLspSplice(txid: String) throws -> Bool { lspSpliceTxids.contains(txid) }

    func recordNegotiatedEvent(
        channelId _: String,
        userChannelId _: String,
        outpoint _: SpliceOutpoint,
        lspSplice _: Bool
    ) throws -> LspSpliceChange? {
        if let recordEventError { throw recordEventError }
        return lspSpliceChangeResult
    }

    func recordReadyEvent(
        channelId: String,
        userChannelId: String,
        outpoint: SpliceOutpoint?,
        lspSplice _: Bool
    ) throws -> LspSpliceChange? {
        if let recordEventError { throw recordEventError }
        recordedReadyEvents.append((channelId, userChannelId, outpoint))
        return lspSpliceChangeResult
    }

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

    func reconcileBooks(_: inout StableChannel, price _: Double) throws -> StabilityService.RepairResult? {
        if let reconcileError { throw reconcileError }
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
    var sweepOnchainStart: UInt64 = 0
    var statusMessage = ""
    var hasReadyChannel = true
    var accountingBTCPrice: Double = 100_000.0
    var spotOrBookedPrice: Double = 100_000.0
    var stableChannel: StableChannel
    var onchainBalanceSats: UInt64 = 50_000
    var onchainReceiveAddress: String?
    var lspSpliceDefaults: UserDefaults?
    var depositBaseline = OnchainDepositBaseline(sats: 0, txids: nil)

    var savedFundings: [SpliceOutpoint] = []
    var refreshCount = 0
    var saveChannelCalls: [Bool] = []
    var absorbedBaselines: [(txid: String, sats: UInt64)] = []
    var notifyPaymentsCount = 0
    var clearStatusScheduledCount = 0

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

    func currentStore() -> (any SpliceStorePort)? { storeUnavailable ? nil : fakeStore }
    func saveFunding(_ outpoint: SpliceOutpoint) { savedFundings.append(outpoint) }
    func refreshBalancesAndPosition() { refreshCount += 1 }
    func saveChannelToDB(preserveBacking: Bool) { saveChannelCalls.append(preserveBacking) }
    func absorbSelfSendBaseline(txid: String, sats: UInt64) { absorbedBaselines.append((txid, sats)) }
    func notifyPaymentsChanged() { notifyPaymentsCount += 1 }
    func scheduleClearConfirmedStatus() { clearStatusScheduledCount += 1 }
}
