import Foundation
import LDKNode

extension EventAckToken: SpliceEventAcking {
    func deferAcknowledgement() {
        shouldAck = false
    }
}

extension SpliceChannelSnapshot {
    init(_ details: ChannelDetails) {
        self.init(
            channelId: "\(details.channelId)",
            userChannelId: "\(details.userChannelId)",
            counterpartyNodeId: "\(details.counterparty.nodeId)",
            isChannelReady: details.isChannelReady,
            outboundCapacityMsat: details.outboundCapacityMsat,
            nextOutboundHtlcLimitMsat: details.nextOutboundHtlcLimitMsat,
            confirmations: details.confirmations,
            fundingTxid: details.fundingTxo.map { "\($0.txid)" },
            fundingVout: details.fundingTxo?.vout
        )
    }
}

/// Adapts `AppNodeService` to `SpliceNodePort`, confining `LDKNode` types to this file.
struct LDKSpliceNodeAdapter: SpliceNodePort {
    private let nodeService: any AppNodeService

    init(nodeService: any AppNodeService) {
        self.nodeService = nodeService
    }

    var isRunning: Bool { nodeService.isRunning }

    var channels: [SpliceChannelSnapshot] {
        nodeService.channels.map(SpliceChannelSnapshot.init)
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
    private let lookupURLs: @MainActor () -> [String]
    private let broadcastChecker: any SpliceBroadcastChecking

    init(lookupURLs: @escaping @MainActor () -> [String], broadcastChecker: any SpliceBroadcastChecking) {
        self.lookupURLs = lookupURLs
        self.broadcastChecker = broadcastChecker
    }

    @MainActor var chainLookupURLs: [String] { lookupURLs() }

    func checkBroadcastStatus(txid: String, endpointURLs: [String]) async -> TxBroadcastStatus {
        await broadcastChecker.checkStatus(txid: txid, endpointURLs: endpointURLs)
    }

    func isTxConfirmed(_ txid: String, endpointURLs: [String]) async -> Bool {
        let lookup = try? await TxConfirmationResolver.singlePass(chainURLs: endpointURLs).status(for: txid)
        guard case .found(let status)? = lookup else {
            AuditService.log("SPLICE_CONFIRMATION_CHECK_FAILED", data: ["txid": txid])
            return false
        }
        return status.blockHeight != nil
    }
}
