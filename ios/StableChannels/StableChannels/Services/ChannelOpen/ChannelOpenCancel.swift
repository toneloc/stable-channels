import Foundation
import LDKNode

/// The fresh look a cancel takes before it closes the channel: the wallet synced, the node's channels read
/// again, and every chain server asked for the funding.
@MainActor
struct ChannelOpenCancelCheck {
    let opener: any ChannelOpening
    let chainServers: any TxPresenceProviding

    /// The check, with the open's channel as the node lists it once every server has answered. The wallet
    /// syncs first; the rule then reads the node and the wallet as they are after the lookup, so a wallet
    /// record or a first confirmation that arrived meanwhile makes it too late, and so does a stopped node.
    func run(_ open: PendingChannelOpen) async -> (ChannelOpenPolicy.CancelCheck, ChannelSnapshot?) {
        guard let txid = open.fundingTxid, !txid.isEmpty else { return (.tooLate, nil) }
        do {
            _ = try await opener.syncOnchainAndListChannels()
        } catch {
            return (.unanswered, nil)
        }
        let serversKnowFunding = await chainServers.isKnown(txid: txid)
        let channel = opener.listChannels().first { $0.userChannelId == open.userChannelId }
        guard let sight = opener.fundingSight(open, confirmations: channel?.confirmations ?? 0) else {
            return (.unanswered, nil)
        }
        let check = ChannelOpenPolicy.cancelCheck(
            sight: sight,
            channelListed: channel != nil,
            serversKnowFunding: serversKnowFunding
        )
        return (check, channel)
    }
}

/// Cancelled opens whose channel amount the node goes on counting, by channel id with their funding txid. One
/// whose funding the wallet lists did reach the network after all, so it is counted again.
@MainActor
struct CancelledChannelOpens {
    let store: any ChannelOpenStore
    let opener: any ChannelOpening
    let log: (String, [String: Any]) -> Void

    /// Their amount is no closed channel's funds either.
    var channelIds: Set<String> {
        Set(store.cancelledOpens.keys)
    }

    /// LDK's Lightning total without what it still counts for cancelled opens.
    func lightningSats(_ balances: BalanceDetails) -> UInt64 {
        let total = balances.totalLightningBalanceSats
        return total - min(
            total,
            ClosedChannelFunds.neverFundedSats(balances.lightningBalances, channelIds: channelIds)
        )
    }

    func book(_ open: PendingChannelOpen) {
        guard let channelId = open.cancelChannelId, let txid = open.fundingTxid, !txid.isEmpty else { return }
        store.cancelledOpens[channelId] = txid
    }

    /// The funding of the cancelled open whose channel is `channelId`, while the ledger keeps it.
    func fundingTxid(channelId: String) -> String? {
        store.cancelledOpens[channelId]
    }

    /// Drops the cancelled opens whose funding the wallet lists, and returns those fundings: they reached the
    /// network after all.
    @discardableResult
    func dropFundingsSeen() -> [String] {
        var seen: [String] = []
        for (channelId, txid) in store.cancelledOpens where (try? opener.listsOnchainTx(txid)) == true {
            store.cancelledOpens[channelId] = nil
            seen.append(txid)
            log("CHANNEL_OPEN_CANCELLED_FUNDING_SEEN", ["channel_id": channelId, "funding_txid": txid])
        }
        return seen
    }
}
