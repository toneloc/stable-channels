import Foundation

/// What the wallet knows of an open's funding transaction once it was sent.
enum FundingSight: Equatable {
    /// The wallet lists it, or it has a confirmation: it reached the network.
    case seen
    /// Too early to say: no wallet sync has started well after it was sent.
    case wait
    /// A wallet sync that started well after it was sent did not find it: it never reached the network.
    case unseen
}

extension ChannelOpenPolicy {
    /// After this a sent funding is on the server the wallet syncs from.
    static let fundingSightGraceSecs: TimeInterval = 60

    /// The node gives only when its last sync ended; a sync runs at most its timeout, so that one started
    /// no earlier than its end less the timeout. A sync that merely ended after the funding may have read
    /// the chain before it was sent, so only one known to have started after it can find it missing.
    static func fundingSight(
        walletListsFunding: Bool,
        confirmations: UInt32,
        fundedAt: Date?,
        lastSyncEndedAt: Date?
    ) -> FundingSight {
        if walletListsFunding || confirmations > 0 {
            return .seen
        }
        guard let fundedAt, let lastSyncEndedAt else { return .wait }
        let syncStartedBy = lastSyncEndedAt - TimeInterval(Constants.onchainWalletSyncTimeoutSecs)
        return syncStartedBy >= fundedAt + fundingSightGraceSecs ? .unseen : .wait
    }

    /// Only an open whose funding never reached the network, and not while a cancel asked for in this run
    /// is under way. A cancel saved before a relaunch may never have reached the node, so it can be asked again.
    static func canCancel(_ open: PendingChannelOpen?, sight: FundingSight?, cancelInFlight: Bool) -> Bool {
        guard let open, open.fundingTxid?.isEmpty == false else { return false }
        return sight == .unseen && !cancelInFlight
    }

    enum CancelCheck: Equatable {
        case allowed, tooLate, unanswered
    }

    /// The last look before a cancel closes the channel, taken after a fresh wallet sync. The wallet's server can
    /// lag, so every chain server must answer that it has no such transaction: one that knows it makes the cancel
    /// too late, and one that could not be asked leaves it to a retry.
    static func cancelCheck(sight: FundingSight, channelListed: Bool, serversKnowFunding: Bool?) -> CancelCheck {
        if sight == .seen || !channelListed {
            return .tooLate
        }
        guard let serversKnowFunding else { return .unanswered }
        return sight == .unseen && !serversKnowFunding ? .allowed : .tooLate
    }
}
