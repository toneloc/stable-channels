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

final class FakeStabilityLightning: StabilityNodePort {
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
    var currentChannelReads = 0
    var syncAgeReads = 0

    var hasChannels: Bool { !channels.isEmpty }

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

    func currentChannels() -> [StabilityChannelState] {
        currentChannelReads += 1
        return channels
    }

    func lightningSyncAgeSecs() -> UInt64? {
        syncAgeReads += 1
        return syncAgeSecs
    }

    func outboundPaymentAmountMsat(paymentId: String) -> UInt64? {
        outboundAmountsByPaymentId[paymentId]
    }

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
final class FakeStabilityBookHost: StabilityBookHost {
    var repos: StabilityRepositories?
    var channel: StableChannel
    var dbChannel: StableChannel?
    var dbChannels: [StableChannel] = []
    var refreshCount = 0
    var loadCount = 0
    var saveCalls: [Bool] = []
    var onRefresh: (() -> Void)?
    var awaitingLspBooks = false
    var awaitsLspBooksReads = 0
    var markedAwaitingLspBooks: [(paymentId: String, userChannelId: String)] = []
    var markAwaitingLspBooksError: Error?

    init(channel: StableChannel, repos: StabilityRepositories?) {
        self.channel = channel
        self.repos = repos
    }

    func currentRepositories() -> StabilityRepositories? { repos }
    func currentStableChannel() -> StableChannel { channel }
    func applyStableChannel(_ channel: StableChannel) { self.channel = channel }
    func refreshBalancesAndPosition() {
        refreshCount += 1
        onRefresh?()
    }

    func loadChannelFromDB() {
        loadCount += 1
        if !dbChannels.isEmpty {
            channel = dbChannels.removeFirst()
        } else if let dbChannel {
            channel = dbChannel
        }
    }

    func saveChannelToDB(preserveBacking: Bool) { saveCalls.append(preserveBacking) }

    func awaitsLspBooks() -> Bool {
        awaitsLspBooksReads += 1
        return awaitingLspBooks
    }

    func markAwaitingLspBooks(paymentId: String, userChannelId: String) throws {
        if let markAwaitingLspBooksError { throw markAwaitingLspBooksError }
        markedAwaitingLspBooks.append((paymentId, userChannelId))
    }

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

final class StaticStatusProvider: PaymentStatusProviding, SpliceStatusProviding, StabilitySendStatusProviding {
    func hasPendingOutgoingPayments() -> Bool { false }
    func hasPendingSplice() -> Bool { false }
    func hasPendingStabilitySend() -> Bool { false }
}
