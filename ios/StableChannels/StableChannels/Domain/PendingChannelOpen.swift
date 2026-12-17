import Foundation

/// An open from on-chain funds, saved before the node is asked so it survives a restart.
struct PendingChannelOpen: Codable, Equatable {
    static let spendLockedMessage = String(
        localized: "error_channel_open_spend_locked",
        defaultValue: "Your Lightning account is still opening. Check Home for progress before trying again."
    )

    /// A saved open that cannot be read: held as funded, so receive, a second open and on-chain sends stay
    /// blocked until the node's channels settle it.
    static let unreadable = PendingChannelOpen(startedAt: .distantPast, amountSats: 0, fundingTxid: "")

    let startedAt: Date
    let amountSats: UInt64
    var userChannelId: String?
    /// Set once the funding transaction is signed and sent.
    var fundingTxid: String?
    var fundedAt: Date?
    /// The user gave up an open whose funding never reached the network. Saved before the node is asked
    /// to close its channel; the funding stays saved until that close arrives.
    var cancelRequested = false
    /// The channel a cancel closes, so its amount can be left out of the balance once the cancel ends the open.
    var cancelChannelId: String?
    /// When the channel became ready while the wallet did not list the funding yet.
    var readyAt: Date?

    /// The channel is ready, but until the wallet lists the funding its balance still holds the coins the funding
    /// spent. A wallet sync that ended after the ready also ends it, so a missing row never holds sends forever.
    func afterReady(fundingInWallet: Bool, lastSyncEndedAt: Date?, now: Date) -> ChannelOpenStep {
        if fundingInWallet { return .ready }
        guard let readyAt else {
            var kept = self
            kept.readyAt = now
            return .save(kept)
        }
        return lastSyncEndedAt.map { $0 > readyAt } == true ? .ready : .unrelated
    }

    /// The close of the open's channel after its funding was sent. A cancel whose funding the wallet lists
    /// came too late: the funding reached the network, so the close is a real one. So is a commitment on
    /// chain, which a cancel's own cooperative close never is, though the wallet may not list the funding yet.
    func closedAfterFunding(fundingInWallet: Bool, commitmentConfirmed: Bool = false) -> ChannelOpenStep {
        cancelRequested && !fundingInWallet && !commitmentConfirmed ? .cancelled : .fundedClose
    }

    /// The funding spent the wallet's coins: until the channel is ready they must not be spent again.
    var locksOnchainSpend: Bool {
        fundingTxid != nil
    }

    /// The open reserves the wallet's coins from the moment it is saved, before the node builds the funding,
    /// so any saved open holds on-chain sends. Every way an unfunded open ends clears it.
    static func holdsOnchainSends(_ open: PendingChannelOpen?) -> Bool {
        open != nil
    }

    /// With its id saved, only that channel. Without one, only an outbound channel to the LSP that is not
    /// ready yet: never a channel the LSP opened for a first payment. A closed channel is no longer
    /// listed, so its unknown direction still counts, and the refusal of an open whose id the call has
    /// not returned yet still ends it; the close of a channel the wallet already had is that channel's.
    func owns(_ event: ChannelOpenEvent, lspPubkey: String, knownChannelIds: Set<String>) -> Bool {
        if let match = savedIdMatches(event.userChannelId) { return match }
        switch event.kind {
        case .pending:
            return Self.isOutboundToLsp(event.counterpartyNodeId, isOutbound: event.isOutbound, lspPubkey: lspPubkey)
        case .ready:
            return false
        case .closed:
            return Self.isLsp(event.counterpartyNodeId, lspPubkey: lspPubkey) && event.isOutbound != false
                && !knownChannelIds.contains(event.userChannelId)
        }
    }

    /// A listed channel by the same rule as a pending event: its saved id, or else outbound to the LSP.
    func owns(_ channel: ChannelSnapshot, lspPubkey: String) -> Bool {
        if let match = savedIdMatches(channel.userChannelId) { return match }
        return Self.isOutboundToLsp(channel.counterpartyNodeId, isOutbound: channel.isOutbound, lspPubkey: lspPubkey)
    }

    /// With a saved id only that channel is this open's; nil leaves it to the direction rule.
    private func savedIdMatches(_ id: String) -> Bool? {
        userChannelId.map { $0 == id }
    }

    /// The channel and funding the node reports for this open; `fundedAt` moves only with the funding.
    func adopting(userChannelId: String, fundingTxid: String?, now: Date) -> PendingChannelOpen {
        var adopted = self
        adopted.userChannelId = userChannelId
        if let fundingTxid, fundingTxid != self.fundingTxid {
            adopted.fundingTxid = fundingTxid
            adopted.fundedAt = now
        }
        return adopted
    }

    static func isOutboundToLsp(_ counterparty: String?, isOutbound: Bool?, lspPubkey: String) -> Bool {
        isOutbound == true && isLsp(counterparty, lspPubkey: lspPubkey)
    }

    private static func isLsp(_ counterparty: String?, lspPubkey: String) -> Bool {
        counterparty?.caseInsensitiveCompare(lspPubkey) == .orderedSame
    }
}

extension PendingChannelOpen {
    /// A record saved before a cancel could be asked for has no cancel flag.
    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        startedAt = try container.decode(Date.self, forKey: .startedAt)
        amountSats = try container.decode(UInt64.self, forKey: .amountSats)
        userChannelId = try container.decodeIfPresent(String.self, forKey: .userChannelId)
        fundingTxid = try container.decodeIfPresent(String.self, forKey: .fundingTxid)
        fundedAt = try container.decodeIfPresent(Date.self, forKey: .fundedAt)
        cancelRequested = try container.decodeIfPresent(Bool.self, forKey: .cancelRequested) ?? false
        cancelChannelId = try container.decodeIfPresent(String.self, forKey: .cancelChannelId)
        readyAt = try container.decodeIfPresent(Date.self, forKey: .readyAt)
    }
}

/// The saved open as Home shows it while its funding confirms.
struct ChannelOpenProgress: Equatable {
    /// Nil when the saved open cannot be read.
    let amountSats: UInt64?
    let fundingTxid: String?
    let confirmations: Int?
    let requiredConfirmations: Int?
    /// The funding never reached the network, so the user can give the open up.
    let canCancel: Bool

    /// Nil without an open, and once its channel is ready though the open is kept until the wallet lists its funding.
    static func of(_ open: PendingChannelOpen?, channel: ChannelSnapshot?, canCancel: Bool) -> ChannelOpenProgress? {
        guard let open, open.readyAt == nil else { return nil }
        return ChannelOpenProgress(
            amountSats: open.amountSats > 0 ? open.amountSats : nil,
            fundingTxid: open.fundingTxid?.isEmpty == false ? open.fundingTxid : nil,
            confirmations: channel?.confirmations.map(Int.init),
            requiredConfirmations: channel?.confirmationsRequired.map(Int.init),
            canCancel: canCancel
        )
    }
}

/// A node channel event as the saved open sees it.
struct ChannelOpenEvent: Equatable {
    enum Kind: Equatable {
        case pending(fundingTxid: String), ready, closed
    }

    let kind: Kind
    let userChannelId: String
    let counterpartyNodeId: String?
    /// Nil when the node no longer lists the channel.
    let isOutbound: Bool?
    /// The close's reason shows the channel was funded, though the open never saw its funding.
    var closeProvesFunding = false
    /// The close's reason is a commitment on chain: funded even when a cancel was asked.
    var closeConfirmsCommitment = false
}

/// The channel of an open that ended with nothing moved, so its close event is never taken for a channel close.
struct EndedOpen: Codable, Equatable {
    let userChannelId: String
    let wasCancelled: Bool
}

/// What a channel event is to the saved open.
enum ChannelOpenStep: Equatable {
    /// Retry this close when wallet history can distinguish a cancelled open from a funded close.
    case awaitingFundingHistory
    /// Another channel, or no saved open.
    case unrelated
    /// The open's channel was funded: save this record.
    case save(PendingChannelOpen)
    /// The open's channel is ready: the open is done.
    case ready
    /// Closed before any funding: nothing moved, so it is not a channel close.
    case refused
    /// Closed after its funding: a close like any other.
    case fundedClose
    /// Closed after the user cancelled an open whose funding never reached the network: nothing moved.
    case cancelled
    /// The close of an open's channel that the node's list had already ended with nothing moved.
    case endedEarlier(EndedOpen)
    /// An unreadable open the node's channels show no trace of: nothing to tell the user.
    case released

    static let refusedMessage = String(
        localized: "error_channel_open_refused",
        defaultValue: "The provider can't open an account right now. Your bitcoin is still onchain."
    )
    static let cancelledMessage = String(
        localized: "channel_open_cancelled",
        defaultValue: "Opening the account was cancelled. Your bitcoin is still onchain."
    )

    /// The wallet's saved funding after this step. A cancel that ended the open with nothing moved, with no
    /// channel left the funding could belong to, clears it. A cancelled open's funding the wallet has since
    /// listed reached the network after all, so it comes back whenever nothing else is saved (#364 recovery).
    func savedFunding(_ saved: String?, channelsLeft: Bool, cancelledFundingSeen: String?) -> String? {
        let kept = self == .cancelled && !channelsLeft ? nil : saved
        return kept ?? cancelledFundingSeen
    }

    /// What to tell the user when the open ended with nothing moved, so there is no close to record; nil
    /// for every other step.
    var endedWithNothingMoved: String? {
        switch self {
        case .refused: Self.refusedMessage
        case .cancelled: Self.cancelledMessage
        case let .endedEarlier(ended): ended.wasCancelled ? Self.cancelledMessage : Self.refusedMessage
        case .unrelated, .save, .ready, .fundedClose, .released, .awaitingFundingHistory: nil
        }
    }
}
