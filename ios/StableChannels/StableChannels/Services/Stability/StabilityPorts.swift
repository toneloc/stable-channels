import Foundation

/// Wire-level custom TLV record carried on keysend settlements, keeping `LDKNode` out of stability ports.
struct StabilityTLVRecord: Equatable {
    let typeNum: UInt64
    let value: Data
}

/// Outcome of validating an inbound `STABILITY_PAYMENT_V1` settlement envelope.
enum IncomingSettlementResult: Equatable {
    case valid(settlementId: String)
    /// Validation failed but the sats arrived: record a Lightning receipt, not backing.
    case invalid
    /// Already applied — dropping it is what keeps backing from being credited twice.
    case replayed
    /// Local channel state is unreadable, which says nothing about the peer's envelope.
    case stateUnavailable
}

/// Point-in-time price read used by a stability check tick.
struct StabilityPriceSnapshot: Equatable {
    let accountingPrice: Double
    let displayPrice: Double
    let isTrustedForAccounting: Bool
    let isQuarantined: Bool
    let isPriceStale: Bool
}

/// Lifecycle state of an outbound spontaneous payment during crash-marker recovery.
enum StabilitySpontaneousPaymentStatus: Equatable {
    case succeeded
    case pending
    case failed
}

/// Minimal spontaneous payment view needed to reconcile an empty `payment_id` pending marker.
struct StabilitySpontaneousPayment: Equatable {
    let paymentId: String
    let status: StabilitySpontaneousPaymentStatus
}

/// Lightning, signing, channel-state, and payment-store interface for the stability coordinator.
protocol StabilityNodePort {
    var hasChannels: Bool { get }
    func currentChannels() -> [StabilityChannelState]
    func lightningSyncAgeSecs() -> UInt64?
    func signMessage(_ message: [UInt8]) throws -> String
    func sendStabilityPayment(amountMsat: UInt64, to nodeId: String, tlvs: [StabilityTLVRecord]) throws -> String
    func verifySignature(message: [UInt8], signature: String, pubkey: String) -> Bool
    func outboundPaymentAmountMsat(paymentId: String) -> UInt64?
    /// Returns `nil` when the LDK node is unavailable so callers can distinguish unavailable vs. empty.
    func spontaneousOutboundPayments(amountMsat: UInt64, minTimestampSecs: Int64) -> [StabilitySpontaneousPayment]?
}

/// Durable storage for the cross-process pending stability send marker and stability payment lookup.
protocol StabilitySendStoring {
    func claimPendingSend(amountMsat: UInt64, price: Double) -> Bool
    @discardableResult
    func setPendingSendPaymentId(_ paymentId: String) -> Bool
    func loadPendingSend() -> PendingStabilitySend?
    func clearPendingSend()
    func isOutgoingStabilityPayment(paymentId: String) throws -> Bool
}

extension StabilitySendRepository: StabilitySendStoring {}

/// Durable storage for payment history, settlement replay protection, and atomic backing updates.
protocol StabilityPaymentStoring {
    func isSettlementSeen(settlementId: String) -> Bool
    func recordPaymentAndMaybeUpdateBacking(
        paymentId: String?,
        paymentType: String,
        direction: String,
        amountMsat: UInt64,
        amountUSD: Double?,
        btcPrice: Double?,
        status: String,
        userChannelId: String?,
        backingDeltaSats: Int64?,
        settlementId: String?
    ) throws -> PaymentPersistenceResult
    func updatePaymentStatus(paymentId: String, status: String, feeMsat: UInt64?) throws
}

extension StabilityPaymentStoring {
    func recordPaymentAndMaybeUpdateBacking(
        paymentId: String?,
        paymentType: String,
        direction: String,
        amountMsat: UInt64,
        amountUSD: Double?,
        btcPrice: Double?,
        status: String,
        userChannelId: String?,
        backingDeltaSats: Int64?
    ) throws -> PaymentPersistenceResult {
        try recordPaymentAndMaybeUpdateBacking(
            paymentId: paymentId,
            paymentType: paymentType,
            direction: direction,
            amountMsat: amountMsat,
            amountUSD: amountUSD,
            btcPrice: btcPrice,
            status: status,
            userChannelId: userChannelId,
            backingDeltaSats: backingDeltaSats,
            settlementId: nil
        )
    }
}

extension PaymentRepository: StabilityPaymentStoring {}

/// Bundles the database-backed stability dependencies available while the DB is open.
struct StabilityRepositories {
    let stabilityRepo: any StabilitySendStoring
    let paymentRepo: any StabilityPaymentStoring
    let makeRepairBooksUseCase: () -> RepairBooksUseCase
}

/// Bridges `StableChannel` state, balance refreshes, and database persistence for `StabilityCoordinator`.
@MainActor
protocol StabilityBookHost: AnyObject {
    func currentRepositories() -> StabilityRepositories?
    func currentStableChannel() -> StableChannel
    func applyStableChannel(_ channel: StableChannel)
    func refreshBalancesAndPosition()
    func loadChannelFromDB()
    func saveChannelToDB(preserveBacking: Bool)
    func awaitsLspBooks() -> Bool
    func markAwaitingLspBooks(paymentId: String, userChannelId: String) throws
    func repairContext(price: Double) -> RepairBooksUseCase.Context
}

/// Cross-process App Group `UserDefaults` markers shared with the Notification Service Extension.
struct StabilitySharedMarkers {
    let recordLastStabilitySent: (TimeInterval) -> Void
    let setPendingPushPayment: (Bool) -> Void
}
