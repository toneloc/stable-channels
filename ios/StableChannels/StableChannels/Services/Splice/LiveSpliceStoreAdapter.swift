import Foundation
import LDKNode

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
    ) throws -> SpliceEventPersistenceResult {
        try recordSpliceEvent(
            kind: .negotiated, channelId: channelId, userChannelId: userChannelId,
            outpoint: outpoint, lspSplice: lspSplice
        )
    }

    func recordReadyEvent(
        channelId: String, userChannelId: String, outpoint: SpliceOutpoint?, lspSplice: Bool
    ) throws -> SpliceEventPersistenceResult {
        try recordSpliceEvent(
            kind: .ready, channelId: channelId, userChannelId: userChannelId,
            outpoint: outpoint, lspSplice: lspSplice
        )
    }

    private func recordSpliceEvent(
        kind: SpliceEventReceipt.Kind, channelId: String, userChannelId: String,
        outpoint: SpliceOutpoint?, lspSplice: Bool
    ) throws -> SpliceEventPersistenceResult {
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
        do {
            let change = try databaseService.spliceRepo.recordEvent(receipt, lspSplice: lspSplice)
            return SpliceEventPersistenceResult(
                change: change,
                resolvedTxid: receipt.fundingTxid ?? ""
            )
        } catch {
            throw SpliceEventPersistFailure(eventKey: receipt.eventKey, underlying: error)
        }
    }

    func recordChannelClosed(userChannelId: String, channelId: String) throws {
        _ = try recordSpliceEvent(kind: .closed, channelId: channelId, userChannelId: userChannelId,
                                  outpoint: nil, lspSplice: false)
    }

    func channelExplicitlyClosed(forSplice txid: String) throws -> Bool {
        try databaseService.spliceRepo.channelExplicitlyClosed(forSplice: txid)
    }

    func canCompleteConfirmedSplice(txid: String) throws -> Bool {
        let channels = nodeService.channels
        return try databaseService.spliceRepo.canCompleteConfirmedSplice(txid: txid) { userId, channelId in
            SpliceEventReceipt.liveFunding(in: channels, userChannelId: userId, channelId: channelId)
                .map { ($0.txid, $0.vout) }
        }
    }

    func unnegotiatedRowId(userChannelId: String, channelId: String, matching rowId: Int64?) throws -> Int64? {
        try databaseService.spliceRepo.unnegotiatedRowId(
            userChannelId: userChannelId,
            channelId: channelId,
            matching: rowId
        )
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
    func recoverClosedSpliceFailureChecks() throws { try databaseService.spliceRepo.recoverClosedSpliceFailureChecks() }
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
