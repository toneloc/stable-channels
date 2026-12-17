import Foundation

/// Abstracts LDK's event-acknowledgement handle so `SpliceCoordinator` stays independent of `NodeService`.
protocol SpliceEventAcking: AnyObject {
    func deferAcknowledgement()
}

/// Lightning node operations and channel snapshots needed by `SpliceCoordinator`.
protocol SpliceNodePort {
    var isRunning: Bool { get }
    var channels: [SpliceChannelSnapshot] { get }
    func refreshChannels()
    func spendableAndTotalOnchainSats() -> (spendable: UInt64, total: UInt64)?
    func syncWallets() throws
    func spliceInWithAll(userChannelId: String, counterpartyNodeId: String) throws
}

/// Chain-explorer broadcast and confirmation lookups used by splice recovery and monitoring.
protocol SpliceChainPort {
    @MainActor var chainLookupURLs: [String] { get }
    func checkBroadcastStatus(txid: String, endpointURLs: [String]) async -> TxBroadcastStatus
    func isTxConfirmed(_ txid: String, endpointURLs: [String]) async -> Bool
}

/// Outcome of persisting an inbound splice or channel-ready event via `SpliceStorePort`.
struct SpliceEventPersistenceResult: Equatable {
    let change: LspSpliceChange?
    let resolvedTxid: String
}

/// Preserves the resolved event key when `SpliceStorePort` fails to persist an event.
struct SpliceEventPersistFailure: Error {
    let eventKey: String
    let underlying: Error
}

/// Durable storage for splice failure tracking, row locking, and confirmation reconciliation.
@MainActor
protocol SpliceStorePort: AnyObject {
    func isPendingSplice(txid: String) throws -> Bool
    func isLspSplice(txid: String) throws -> Bool
    func recordNegotiatedEvent(
        channelId: String,
        userChannelId: String,
        outpoint: SpliceOutpoint,
        lspSplice: Bool
    ) throws -> SpliceEventPersistenceResult
    func recordReadyEvent(
        channelId: String,
        userChannelId: String,
        outpoint: SpliceOutpoint?,
        lspSplice: Bool
    ) throws -> SpliceEventPersistenceResult
    func recordChannelClosed(userChannelId: String, channelId: String) throws
    func channelExplicitlyClosed(forSplice txid: String) throws -> Bool
    func canCompleteConfirmedSplice(txid: String) throws -> Bool
    func unnegotiatedRowId(userChannelId: String, channelId: String, matching rowId: Int64?) throws -> Int64?

    func getPendingSpliceTxid() throws -> String?
    func getPendingSpliceTxid(userChannelId: String, channelId: String) throws -> String?
    func deferFailureCheck(txid: String, channelId: String, userChannelId: String) throws
    func lspSpliceHoldsFailableSplice(rowId: Int64?) throws -> Bool
    func failPendingSplice(rowId: Int64?) -> Bool
    func recoverClosedSpliceFailureChecks() throws
    func pendingFailureChecks() throws -> [PendingSpliceFailureCheck]
    func clearFailureCheck(txid: String) throws
    func failUnbroadcastSplice(txid: String) throws -> Bool
    func isOwnReceiveAddress(_ address: String?, currentReceiveAddress: String?) -> Bool
    func recordSpliceStart(_ request: SpliceStartRequest) throws -> Int64
    func acceptSpliceStart(rowId: Int64)
    func failSpliceStart(rowId: Int64?)
    func recoverReadyEvents(
        liveFunding: (_ userChannelId: String, _ channelId: String) -> SpliceOutpoint?
    ) throws
    func recoverUnboundNegotiations(
        liveFunding: (_ userChannelId: String, _ channelId: String) -> SpliceOutpoint?
    ) throws
    func hasPendingSplice() throws -> Bool
    func recoverCompletionAssignments()
    func reconcileBooks(_ channel: inout StableChannel, price: Double) throws -> StabilityService.RepairResult?
    func selfSendBaseline(
        txid: String,
        baseline: OnchainDepositBaseline,
        onchainSats: UInt64,
        currentReceiveAddress: String?
    ) -> UInt64?
    func completeSpliceRow(txid: String) -> Bool
}

/// Bridges observable UI/channel state on `AppState` to `SpliceCoordinator`.
@MainActor
protocol SpliceStateHost: AnyObject {
    var isSweeping: Bool { get set }
    var spliceTxid: String? { get set }
    var pendingSplice: PendingSplice? { get set }
    var statusMessage: String { get set }
    var hasReadyChannel: Bool { get }
    var accountingBTCPrice: Double { get }
    var spotOrBookedPrice: Double { get }
    var stableChannel: StableChannel { get set }
    var onchainBalanceSats: UInt64 { get }
    var onchainReceiveAddress: String? { get }
    var depositBaseline: OnchainDepositBaseline { get }

    func expectsLspSplice(moveInFlight: Bool) -> Bool
    func currentStore() -> (any SpliceStorePort)?
    func clearStoreCache()
    func saveFunding(_ outpoint: SpliceOutpoint)
    func refreshBalancesAndPosition()
    func saveChannelToDB(preserveBacking: Bool)
    func absorbSelfSendBaseline(txid: String, sats: UInt64)
    func notifyPaymentsChanged()
    func scheduleClearConfirmedStatus()
}
