import Foundation
import LDKNode

/// Live adapter bridging `AppNodeService` to `StabilityNodePort`.
struct AppNodeStabilityAdapter: StabilityNodePort {
    private let nodeService: any AppNodeService

    init(nodeService: any AppNodeService) {
        self.nodeService = nodeService
    }

    var hasChannels: Bool {
        !nodeService.channels.isEmpty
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
        guard let details = try? nodeService.node?.payment(paymentId: paymentId),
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
        guard let payments = try? LdkPaymentHistory.collect(node: node, matching: { payment in
            guard payment.direction == .outbound, payment.amountMsat == amountMsat,
                  Int64(payment.latestUpdateTimestamp) >= minTimestampSecs,
                  case .spontaneous = payment.kind else { return false }
            return true
        }) else { return nil }
        return payments.map { payment in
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

extension StabilitySharedMarkers {
    private enum Keys {
        static let lastStabilitySent = "nse_last_stability_sent"
        static let pendingPushPayment = "pending_push_payment"
    }

    /// Live App Group `UserDefaults` markers shared with the Notification Service Extension.
    static func appGroup() -> StabilitySharedMarkers {
        StabilitySharedMarkers(
            recordLastStabilitySent: { timestamp in
                let shared = UserDefaults(suiteName: Constants.appGroupIdentifier)
                shared?.set(timestamp, forKey: Keys.lastStabilitySent)
                shared?.synchronize()
            },
            setPendingPushPayment: { pending in
                UserDefaults(suiteName: Constants.appGroupIdentifier)?
                    .set(pending, forKey: Keys.pendingPushPayment)
            }
        )
    }
}

/// Bridges `AppState`'s `@Observable` channel state and mutable DB reference to `StabilityCoordinator`.
@MainActor
final class AppStateStabilityHost: StabilityBookHost {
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

    func awaitsLspBooks() -> Bool {
        (try? appState?.databaseService?.channelRepo.awaitsLspBooks()) ?? true
    }

    func markAwaitingLspBooks(paymentId: String, userChannelId: String) throws {
        try appState?.databaseService?.channelRepo.markAwaitingLspBooks(
            paymentId: paymentId,
            userChannelId: userChannelId
        )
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
