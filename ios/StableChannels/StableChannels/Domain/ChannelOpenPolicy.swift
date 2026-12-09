import Foundation

/// When the wallet may open a channel from on-chain funds, or Move them into the one it has.
enum ChannelOpenPolicy {
    /// The least the channel may hold once the network fee is paid.
    static let minimumChannelSats: UInt64 = 10_000

    enum Reason: Equatable {
        case noFunds, opening, waitingForConfirmation, closing, moveInFlight, channelExists
        case depositConfirming, onchainSendInFlight, invoiceLive, openPending, noFeeEstimate, belowMinimum
    }

    enum Decision: Equatable {
        case offerOpen(ChannelOpenQuote), offerMove, none(Reason)
    }

    struct Inputs: Equatable {
        let presence: ChannelPresence
        let isChannelClosing: Bool
        let isMovePending: Bool
        /// A saved open: a second one would spend the same coins.
        let hasPendingOpen: Bool
        let isOnchainSendInFlight: Bool
        let totalOnchainSats: UInt64
        let spendableOnchainSats: UInt64
        /// Seconds a first-payment invoice stays payable; paying it would open a second channel.
        let invoiceSecsLeft: UInt64
        /// The estimated network fee of the funding transaction; nil while unknown.
        let feeSats: UInt64?
    }

    static func decide(_ inputs: Inputs) -> Decision {
        if inputs.hasPendingOpen {
            return .none(.openPending)
        }
        if inputs.isChannelClosing {
            return .none(.closing)
        }
        switch inputs.presence {
        case .opening:
            return .none(.opening)
        case .closing:
            return .none(.closing)
        case .readyUnconfirmed:
            return .none(.waitingForConfirmation)
        case .readyConfirmed:
            if inputs.isMovePending {
                return .none(.moveInFlight)
            }
            return inputs.spendableOnchainSats > 0 ? .offerMove : .none(.noFunds)
        case .none:
            return openDecision(inputs)
        }
    }

    private static func openDecision(_ inputs: Inputs) -> Decision {
        if inputs.totalOnchainSats == 0 {
            return .none(.noFunds)
        }
        if inputs.isOnchainSendInFlight {
            return .none(.onchainSendInFlight)
        }
        // The funding transaction would spend the unconfirmed coins too.
        if inputs.spendableOnchainSats != inputs.totalOnchainSats {
            return .none(.depositConfirming)
        }
        if inputs.invoiceSecsLeft > 0 {
            return .none(.invoiceLive)
        }
        guard let feeSats = inputs.feeSats else {
            return .none(.noFeeEstimate)
        }
        let quote = ChannelOpenQuote(amountSats: inputs.spendableOnchainSats, feeSats: feeSats)
        return quote.amountAfterFee < minimumChannelSats ? .none(.belowMinimum) : .offerOpen(quote)
    }

    /// Seconds until a first-payment invoice made at `createdAt` expires; 0 when there is none.
    /// A clock set back counts as no time passed, so the invoice stays live.
    static func invoiceSecsLeft(createdAt: Date?, now: Date) -> UInt64 {
        guard let createdAt else { return 0 }
        let left = Double(Constants.invoiceExpirySecs) - max(0, now.timeIntervalSince(createdAt))
        return left > 0 ? UInt64(left.rounded(.up)) : 0
    }

    /// What the node's channel event is to the saved open; `knownChannelIds` are channels the wallet already had.
    static func step(
        open: PendingChannelOpen?,
        event: ChannelOpenEvent,
        lspPubkey: String,
        knownChannelIds: Set<String>,
        now: Date
    ) -> ChannelOpenStep {
        guard let open, open.owns(event, lspPubkey: lspPubkey, knownChannelIds: knownChannelIds) else {
            return .unrelated
        }
        switch event.kind {
        case let .pending(fundingTxid):
            guard open.fundingTxid == nil else { return .unrelated }
            return .save(open.adopting(userChannelId: event.userChannelId, fundingTxid: fundingTxid, now: now))
        case .ready:
            return .ready
        case .closed:
            return open.fundingTxid == nil ? .refused : .fundedClose
        }
    }

    /// What the node's channel list is to the saved open, for events the app never saw: a call cut short
    /// by a kill, or events the notification extension handled.
    static func reconcile(
        open: PendingChannelOpen?,
        listed: [ChannelSnapshot],
        isOpenInFlight: Bool,
        lspPubkey: String,
        now: Date
    ) -> ChannelOpenStep {
        guard let open else { return .unrelated }
        guard let channel = listed.first(where: { open.owns($0, lspPubkey: lspPubkey) }) else {
            return unlisted(open, listed: listed, isOpenInFlight: isOpenInFlight, lspPubkey: lspPubkey)
        }
        if channel.isChannelReady {
            return .ready
        }
        let adopted = open.adopting(userChannelId: channel.userChannelId, fundingTxid: channel.fundingTxid, now: now)
        return adopted == open ? .unrelated : .save(adopted)
    }

    /// The node keeps a funded channel until it closes, so a funded open no longer listed has closed; an
    /// unreadable open's channel is unknown, so it stays. An unfunded open goes only once no call may still
    /// fund it and no channel to the LSP could be its own: sooner, a second open could spend the same coins.
    private static func unlisted(
        _ open: PendingChannelOpen,
        listed: [ChannelSnapshot],
        isOpenInFlight: Bool,
        lspPubkey: String
    ) -> ChannelOpenStep {
        if open.locksOnchainSpend {
            return open.userChannelId == nil ? .unrelated : .fundedClose
        }
        let mayBeItsChannel = listed.contains {
            PendingChannelOpen.isOutboundToLsp($0.counterpartyNodeId, isOutbound: $0.isOutbound, lspPubkey: lspPubkey)
        }
        return isOpenInFlight || mayBeItsChannel ? .unrelated : .refused
    }
}
