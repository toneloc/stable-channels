import Foundation

/// When the wallet may open a channel from onchain funds, or Move them into the one it has.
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
        /// Confirmations of the newest confirmed deposit; nil when the balance has no deposit behind it.
        var newestDepositConfirmations: Int?
    }

    /// Confirmations the newest deposit needs before the balance can open a channel.
    static let minDepositConfirmations = 3

    /// Confirmations of the newest deposit confirmed at `confirmedHeights`, with the chain tip at
    /// `tipHeight`; nil without a confirmed deposit. Older deposits have more, so the newest decides.
    static func newestDepositConfirmations(confirmedHeights: [UInt32], tipHeight: UInt32) -> Int? {
        confirmedHeights.max().map { $0 > tipHeight ? 0 : Int(tipHeight - $0) + 1 }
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
        // A deposit only just confirmed can still be undone by a reorg or a double spend.
        if let confirmations = inputs.newestDepositConfirmations, confirmations < minDepositConfirmations {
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

    /// What the node's channel event is to the saved open; `knownChannelIds` are channels the wallet already
    /// had, `ended` the last open that ended with nothing moved.
    static func step(
        open: PendingChannelOpen?,
        event: ChannelOpenEvent,
        lspPubkey: String,
        knownChannelIds: Set<String>,
        ended: EndedOpen?,
        fundingInWallet: Bool,
        now: Date
    ) -> ChannelOpenStep {
        // User channel ids are random, so this close can only be the end a reconcile already settled.
        if case .closed = event.kind, let ended, event.userChannelId == ended.userChannelId {
            return .endedEarlier(ended)
        }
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
            return open.fundingTxid == nil ? .refused : open.closedAfterFunding(fundingInWallet: fundingInWallet)
        }
    }

    /// What the node's channel list is to the saved open, for events the app never saw: a call cut short
    /// by a kill, or events the notification extension handled.
    static func reconcile(
        open: PendingChannelOpen?,
        listed: [ChannelSnapshot],
        isOpenInFlight: Bool,
        walletSyncedSinceLoad: Bool,
        fundingInWallet: Bool,
        lspPubkey: String,
        now: Date
    ) -> ChannelOpenStep {
        guard let open else { return .unrelated }
        guard let channel = listed.first(where: { open.owns($0, lspPubkey: lspPubkey) }) else {
            return unlisted(
                open,
                listed: listed,
                isOpenInFlight: isOpenInFlight,
                walletSyncedSinceLoad: walletSyncedSinceLoad,
                fundingInWallet: fundingInWallet,
                lspPubkey: lspPubkey
            )
        }
        if channel.isChannelReady {
            return .ready
        }
        let adopted = open.adopting(userChannelId: channel.userChannelId, fundingTxid: channel.fundingTxid, now: now)
        return adopted == open ? .unrelated : .save(adopted)
    }

    /// The node keeps a funded channel until it closes, so a funded open no longer listed has closed. An
    /// unreadable open's channel is unknown: it goes only once a wallet sync since launch lists no channel
    /// still opening. An unfunded open goes only once no call may still fund it and no channel to the LSP
    /// could be its own (with a saved id, only that one): sooner, a second open could spend the same coins.
    private static func unlisted(
        _ open: PendingChannelOpen,
        listed: [ChannelSnapshot],
        isOpenInFlight: Bool,
        walletSyncedSinceLoad: Bool,
        fundingInWallet: Bool,
        lspPubkey: String
    ) -> ChannelOpenStep {
        if open.locksOnchainSpend {
            guard open.userChannelId == nil else { return open.closedAfterFunding(fundingInWallet: fundingInWallet) }
            let settled = walletSyncedSinceLoad && listed.allSatisfy(\.isChannelReady)
            return settled ? .released : .unrelated
        }
        let mayBeItsChannel = open.userChannelId == nil && listed.contains {
            PendingChannelOpen.isOutboundToLsp($0.counterpartyNodeId, isOutbound: $0.isOutbound, lspPubkey: lspPubkey)
        }
        return isOpenInFlight || mayBeItsChannel ? .unrelated : .refused
    }
}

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

    /// Until the wallet lists the funding, the on-chain balance still holds the coins it spent, so a total must
    /// not add it to the channel's. Without a saved funding or a channel the node lists, there is no new
    /// channel yet, and Lightning holds only what closed channels left.
    static func onchainHoldsFunding(_ open: PendingChannelOpen?, walletListsFunding: Bool,
                                    nodeListsChannel: Bool) -> Bool {
        guard let open, !walletListsFunding else { return false }
        return open.fundingTxid != nil || nodeListsChannel
    }

    /// Only an open whose funding never reached the network, and not while a cancel asked for in this run
    /// is under way. A cancel saved before a relaunch may never have reached the node, so it can be asked again.
    static func canCancel(_ open: PendingChannelOpen?, sight: FundingSight?, cancelInFlight: Bool) -> Bool {
        guard let open, open.fundingTxid?.isEmpty == false else { return false }
        return sight == .unseen && !cancelInFlight
    }

    /// Why Home cannot offer an open, for the blocks the user can wait out; nil for the rest.
    static func blockedNote(_ reason: Reason, invoiceSecsLeft: UInt64) -> String? {
        switch reason {
        case .belowMinimum:
            let minimum = minimumChannelSats.satsFormatted
            return String(
                localized: "channel_open_below_minimum",
                defaultValue: "Opening an account from onchain funds needs at least \(minimum) after the network fee."
            )
        case .invoiceLive:
            let minutes = max((invoiceSecsLeft + 59) / 60, 1)
            return String(
                localized: "channel_open_invoice_live",
                defaultValue: "Opening an account from onchain funds is available in about \(minutes) min, once your open Lightning invoice has expired."
            )
        default:
            return nil
        }
    }
}
