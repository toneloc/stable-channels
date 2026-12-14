import Foundation
import LDKNode

/// Live adapter bridging `AppNodeService` to the stability coordinator's Lightning and node ports.
struct AppNodeStabilityAdapter: StabilityLightningSending, StabilitySignatureVerifying, StabilityNodeStateProviding {
    private let nodeService: any AppNodeService

    init(nodeService: any AppNodeService) {
        self.nodeService = nodeService
    }

    func signMessage(_ message: [UInt8]) throws -> String {
        try nodeService.signMessage(message)
    }

    func sendStabilityPayment(
        amountMsat: UInt64,
        to nodeId: String,
        tlvs: [StabilityTLVRecord]
    ) throws -> String {
        let ldkTLVs = tlvs.map { CustomTlvRecord(typeNum: $0.typeNum, value: $0.value) }
        return try nodeService.sendStabilityPayment(amountMsat: amountMsat, to: nodeId, tlvs: ldkTLVs)
    }

    func verifySignature(message: [UInt8], signature: String, pubkey: String) -> Bool {
        nodeService.verifySignature(message: message, signature: signature, pubkey: pubkey)
    }

    func currentChannels() -> [StabilityChannelState] {
        nodeService.channels.map {
            StabilityChannelState(
                userChannelId: $0.userChannelId,
                isChannelReady: $0.isChannelReady,
                outboundCapacityMsat: $0.outboundCapacityMsat,
                nextOutboundHtlcLimitMsat: $0.nextOutboundHtlcLimitMsat
            )
        }
    }

    func lightningSyncAgeSecs() -> UInt64? {
        nodeService.lightningSyncAgeSecs()
    }

    func outboundPaymentAmountMsat(paymentId: String) -> UInt64? {
        guard let details = nodeService.node?.payment(paymentId: paymentId),
              details.direction == .outbound else {
            return nil
        }
        return details.amountMsat
    }

    func spontaneousOutboundPayments(
        amountMsat: UInt64,
        minTimestampSecs: Int64
    ) -> [StabilitySpontaneousPayment]? {
        guard let node = nodeService.node else { return nil }
        return node.listPayments().compactMap { payment in
            guard payment.direction == .outbound,
                  payment.amountMsat == amountMsat,
                  Int64(payment.latestUpdateTimestamp) >= minTimestampSecs,
                  case .spontaneous = payment.kind else {
                return nil
            }
            let status: StabilitySpontaneousPaymentStatus
            switch payment.status {
            case .succeeded: status = .succeeded
            case .pending: status = .pending
            case .failed: status = .failed
            }
            return StabilitySpontaneousPayment(paymentId: "\(payment.id)", status: status)
        }
    }
}

/// Live adapter reading point-in-time price state from `PriceService`.
struct PriceServiceStabilityAdapter: StabilityPriceProviding {
    private let priceService: PriceService

    init(priceService: PriceService) {
        self.priceService = priceService
    }

    func priceSnapshot() -> StabilityPriceSnapshot {
        StabilityPriceSnapshot(
            accountingPrice: priceService.accountingPrice,
            displayPrice: priceService.currentPrice,
            isTrustedForAccounting: priceService.isTrustedForAccounting,
            isQuarantined: priceService.isQuarantined,
            isPriceStale: priceService.isPriceStale
        )
    }
}

/// Live audit logger forwarding to `AuditService.log`.
struct SystemStabilityAuditLogger: StabilityAuditLogging {
    func log(_ event: String, data: [String: String]) {
        AuditService.log(event, data: data)
    }
}

/// Live wall-clock time source backed by `Date`.
struct SystemStabilityClock: StabilityClock {
    func nowTimeInterval() -> TimeInterval {
        Date().timeIntervalSince1970
    }
}

/// Live App Group `UserDefaults` store for NSE handoff flags.
struct AppGroupStabilitySharedStore: StabilitySharedStateStoring {
    private enum Keys {
        static let lastStabilitySent = "nse_last_stability_sent"
        static let pendingPushPayment = "pending_push_payment"
    }

    func recordLastStabilitySent(at timestamp: TimeInterval) {
        let shared = UserDefaults(suiteName: Constants.appGroupIdentifier)
        shared?.set(timestamp, forKey: Keys.lastStabilitySent)
        shared?.synchronize()
    }

    func setPendingPushPayment(_ pending: Bool) {
        UserDefaults(suiteName: Constants.appGroupIdentifier)?
            .set(pending, forKey: Keys.pendingPushPayment)
    }
}

/// Bridges `AppState`'s `@Observable` channel state and mutable DB reference to `StabilityCoordinator`.
@MainActor
final class AppStateStabilityHost: StabilityRepositoryProviding, StabilityBookSyncing {
    private weak var appState: AppState?
    private let customRepairBooksUseCase: RepairBooksUseCase?

    init(appState: AppState, customRepairBooksUseCase: RepairBooksUseCase?) {
        self.appState = appState
        self.customRepairBooksUseCase = customRepairBooksUseCase
    }

    func currentRepositories() -> StabilityRepositories? {
        guard let appState, let db = appState.databaseService else { return nil }
        let nodeService = appState.nodeService
        let customUseCase = customRepairBooksUseCase
        return StabilityRepositories(
            stabilityRepo: db.stabilityRepo,
            paymentRepo: db.paymentRepo,
            makeRepairBooksUseCase: {
                customUseCase ?? RepairBooksUseCase(
                    paymentStatusProvider: LDKPaymentStatusAdapter(nodeService: nodeService, databaseService: db),
                    spliceStatusProvider: DatabaseSpliceStatusAdapter(databaseService: db),
                    stabilitySendStatusProvider: DatabaseStabilitySendStatusAdapter(databaseService: db)
                )
            }
        )
    }

    func currentStableChannel() -> StableChannel {
        appState?.stableChannel ?? .default
    }

    func applyStableChannel(_ channel: StableChannel) {
        appState?.stableChannel = channel
    }

    func refreshBalancesAndPosition() {
        appState?.refreshBalances()
        appState?.updateStableBalances()
    }

    func loadChannelFromDB() {
        _ = appState?.loadChannelFromDB()
    }

    func saveChannelToDB(preserveBacking: Bool) {
        appState?.saveChannelToDB(preserveBacking: preserveBacking)
    }

    func repairContext(price: Double) -> RepairBooksUseCase.Context {
        guard let appState else {
            return RepairBooksUseCase.Context(
                hasUserChannelId: false,
                hasReadyChannel: false,
                isChannelClosing: false,
                isSweeping: false,
                hasPendingSpliceInMemory: false,
                price: price
            )
        }
        return RepairBooksUseCase.Context(
            hasUserChannelId: !appState.stableChannel.userChannelId.isEmpty,
            hasReadyChannel: appState.hasReadyChannel,
            isChannelClosing: appState.isChannelClosing,
            isSweeping: appState.isSweeping,
            hasPendingSpliceInMemory: appState.pendingSplice != nil,
            price: price
        )
    }
}
