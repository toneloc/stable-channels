import Foundation
@testable import StableChannels

enum FakeSendError: LocalizedError {
    case routeFailed
    var errorDescription: String? { "route failed" }
}

enum FakeRepoError: LocalizedError {
    case writeFailed
    var errorDescription: String? { "write failed" }
}

final class FakeStabilityLightning: StabilityLightningSending, StabilitySignatureVerifying,
    StabilityNodeStateProviding {
    var signResult: Result<String, Error> = .success("sig")
    var sendResult: Result<String, Error> = .success("pay-1")
    var sentPayments: [(amountMsat: UInt64, nodeId: String, tlvs: [StabilityTLVRecord])] = []
    var verifyResult = true
    var channels: [StabilityChannelState] = [
        StabilityChannelState(
            userChannelId: "chan-1",
            isChannelReady: true,
            outboundCapacityMsat: 200_000_000,
            nextOutboundHtlcLimitMsat: 200_000_000
        )
    ]
    var syncAgeSecs: UInt64? = 5
    var outboundAmountsByPaymentId: [String: UInt64] = [:]
    var spontaneousMatches: [StabilitySpontaneousPayment]? = []

    func signMessage(_: [UInt8]) throws -> String {
        try signResult.get()
    }

    func sendStabilityPayment(
        amountMsat: UInt64,
        to nodeId: String,
        tlvs: [StabilityTLVRecord]
    ) throws -> String {
        sentPayments.append((amountMsat, nodeId, tlvs))
        return try sendResult.get()
    }

    func verifySignature(message _: [UInt8], signature _: String, pubkey _: String) -> Bool {
        verifyResult
    }

    func currentChannels() -> [StabilityChannelState] { channels }
    func lightningSyncAgeSecs() -> UInt64? { syncAgeSecs }
    func outboundPaymentAmountMsat(paymentId: String) -> UInt64? { outboundAmountsByPaymentId[paymentId] }

    func spontaneousOutboundPayments(
        amountMsat _: UInt64,
        minTimestampSecs _: Int64
    ) -> [StabilitySpontaneousPayment]? {
        spontaneousMatches
    }
}

final class FakeStabilitySendStore: StabilitySendStoring {
    var pendingSend: PendingStabilitySend?
    var claimResult = true
    var claimCalls: [(amountMsat: UInt64, price: Double)] = []
    var setIdCalls: [String] = []
    var clearCalls = 0
    var outgoingStabilityIds: Set<String> = []

    func claimPendingSend(amountMsat: UInt64, price: Double) -> Bool {
        claimCalls.append((amountMsat, price))
        guard claimResult, pendingSend == nil else { return false }
        pendingSend = PendingStabilitySend(
            paymentId: "",
            amountMsat: amountMsat,
            price: price,
            createdAt: 1_700_000_000
        )
        return true
    }

    @discardableResult
    func setPendingSendPaymentId(_ paymentId: String) -> Bool {
        setIdCalls.append(paymentId)
        guard let existing = pendingSend else { return false }
        pendingSend = PendingStabilitySend(
            paymentId: paymentId,
            amountMsat: existing.amountMsat,
            price: existing.price,
            createdAt: existing.createdAt
        )
        return true
    }

    func loadPendingSend() -> PendingStabilitySend? { pendingSend }
    func clearPendingSend() {
        clearCalls += 1
        pendingSend = nil
    }

    func isOutgoingStabilityPayment(paymentId: String) throws -> Bool {
        outgoingStabilityIds.contains(paymentId)
    }
}

final class FakeStabilityPaymentStore: StabilityPaymentStoring {
    struct RecordedPayment {
        let paymentId: String?
        let paymentType: String
        let direction: String
        let amountMsat: UInt64
        let amountUSD: Double?
        let btcPrice: Double?
        let status: String
        let userChannelId: String?
        let backingDeltaSats: Int64?
    }

    var seenSettlements: Set<String> = []
    var recordedPayments: [RecordedPayment] = []
    var statusUpdates: [(paymentId: String, status: String, feeMsat: UInt64?)] = []
    var backingAfterDelta: UInt64 = 50_000
    var recordError: Error?

    func isSettlementSeen(settlementId: String) -> Bool {
        seenSettlements.contains(settlementId)
    }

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
        settlementId _: String?
    ) throws -> PaymentPersistenceResult {
        if let recordError { throw recordError }
        recordedPayments.append(RecordedPayment(
            paymentId: paymentId,
            paymentType: paymentType,
            direction: direction,
            amountMsat: amountMsat,
            amountUSD: amountUSD,
            btcPrice: btcPrice,
            status: status,
            userChannelId: userChannelId,
            backingDeltaSats: backingDeltaSats
        ))
        return PaymentPersistenceResult(isNewPayment: true, backingSats: backingAfterDelta)
    }

    func updatePaymentStatus(paymentId: String, status: String, feeMsat: UInt64?) throws {
        statusUpdates.append((paymentId, status, feeMsat))
    }
}

@MainActor
final class FakeStabilityBookSync: StabilityBookSyncing {
    var channel: StableChannel
    var dbChannel: StableChannel?
    var dbChannels: [StableChannel] = []
    var refreshCount = 0
    var loadCount = 0
    var saveCalls: [Bool] = []

    init(channel: StableChannel) {
        self.channel = channel
    }

    func currentStableChannel() -> StableChannel { channel }
    func applyStableChannel(_ channel: StableChannel) { self.channel = channel }
    func refreshBalancesAndPosition() { refreshCount += 1 }
    func loadChannelFromDB() {
        loadCount += 1
        if !dbChannels.isEmpty {
            channel = dbChannels.removeFirst()
        } else if let dbChannel {
            channel = dbChannel
        }
    }

    func saveChannelToDB(preserveBacking: Bool) { saveCalls.append(preserveBacking) }

    func repairContext(price: Double) -> RepairBooksUseCase.Context {
        RepairBooksUseCase.Context(
            hasUserChannelId: !channel.userChannelId.isEmpty,
            hasReadyChannel: true,
            isChannelClosing: false,
            isSweeping: false,
            hasPendingSpliceInMemory: false,
            price: price
        )
    }
}

final class FakeStabilityPrice: StabilityPriceProviding {
    var snapshot = StabilityPriceSnapshot(
        accountingPrice: 200_000.0,
        displayPrice: 200_000.0,
        isTrustedForAccounting: true,
        isQuarantined: false,
        isPriceStale: false
    )

    func priceSnapshot() -> StabilityPriceSnapshot { snapshot }
}

final class FakeStabilityAuditLogger: StabilityAuditLogging {
    var events: [(name: String, data: [String: String])] = []
    func log(_ event: String, data: [String: String]) { events.append((event, data)) }
}

final class FakeStabilityClock: StabilityClock {
    var now: TimeInterval = 1_700_000_500
    func nowTimeInterval() -> TimeInterval { now }
}

final class FakeStabilitySharedState: StabilitySharedStateStoring {
    var lastSentTimestamps: [TimeInterval] = []
    var pendingPushFlags: [Bool] = []
    func recordLastStabilitySent(at timestamp: TimeInterval) { lastSentTimestamps.append(timestamp) }
    func setPendingPushPayment(_ pending: Bool) { pendingPushFlags.append(pending) }
}

@MainActor
final class FakeStabilityRepoProvider: StabilityRepositoryProviding {
    var repos: StabilityRepositories?
    init(repos: StabilityRepositories?) { self.repos = repos }
    func currentRepositories() -> StabilityRepositories? { repos }
}

final class StaticStatusProvider: PaymentStatusProviding, SpliceStatusProviding, StabilitySendStatusProviding {
    func hasPendingOutgoingPayments() -> Bool { false }
    func hasPendingSplice() -> Bool { false }
    func hasPendingStabilitySend() -> Bool { false }
}
