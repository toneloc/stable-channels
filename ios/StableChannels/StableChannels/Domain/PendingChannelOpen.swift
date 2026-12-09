import Foundation

/// An open from on-chain funds, saved before the node is asked so it survives a restart.
struct PendingChannelOpen: Codable, Equatable {
    static let spendLockedMessage = String(
        localized: "error_channel_open_spend_locked",
        defaultValue: "Your account is being opened. Try again in a few minutes."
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

    /// The funding spent the wallet's coins: until the channel is ready they must not be spent again.
    var locksOnchainSpend: Bool {
        fundingTxid != nil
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
}

/// What a channel event is to the saved open.
enum ChannelOpenStep: Equatable {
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

    static let refusedMessage = String(
        localized: "error_channel_open_refused",
        defaultValue: "The provider can't open an account right now. Your bitcoin is still on-chain."
    )
}
