import Foundation

/// When the wallet may open a channel from onchain funds, or Move them into the one it has.
enum ChannelOpenPolicy {
    /// The least the channel may hold once the network fee is paid.
    static let minimumChannelSats: UInt64 = 10_000

    enum Reason: Equatable {
        case noFunds, opening, waitingForConfirmation, closing, moveInFlight, channelExists
        case depositConfirming, onchainSendInFlight, invoiceLive, openPending, noFeeEstimate, belowMinimum
        /// Confirmed, but not yet by `minDepositConfirmations` blocks; Home has no other row that says so.
        case depositSettling, nodeStopped
        /// LDK still counts a closed channel's funds, which the on-chain wallet may already hold as well.
        case closedFundsSettling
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
        /// A stopped node reads no deposit confirmations, so the deposit rule could not hold the open back.
        var isNodeRunning = true
        /// LDK's Lightning total less what it still counts for cancelled opens; with no channel listed, a
        /// closed channel's funds it has not let go of yet.
        var lightningSats: UInt64 = 0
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
        // A new channel's total would add these funds, also on-chain once a close output confirms, twice.
        if inputs.lightningSats > 0 {
            return .none(.closedFundsSettling)
        }
        // The funding transaction would spend the unconfirmed coins too.
        if inputs.spendableOnchainSats != inputs.totalOnchainSats {
            return .none(.depositConfirming)
        }
        // A stopped node reads no confirmations, so the rule below could not hold the open back.
        if !inputs.isNodeRunning {
            return .none(.nodeStopped)
        }
        // A deposit only just confirmed can still be undone by a reorg or a double spend.
        if let confirmations = inputs.newestDepositConfirmations, confirmations < minDepositConfirmations {
            return .none(.depositSettling)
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
        fundingInWallet: Bool?,
        now: Date
    ) -> ChannelOpenStep {
        // User channel ids are random, so this close can only be the end a reconcile already settled.
        if case .closed = event.kind, let ended, event.userChannelId == ended.userChannelId {
            // A commitment on chain shows it was funded after all: a close like any other, not this open's.
            return event.closeConfirmsCommitment ? .unrelated : .endedEarlier(ended)
        }
        guard let open, open.owns(event, lspPubkey: lspPubkey, knownChannelIds: knownChannelIds) else {
            return .unrelated
        }
        switch event.kind {
        case let .pending(fundingTxid):
            guard open.fundingTxid == nil else { return .unrelated }
            return .save(open.adopting(userChannelId: event.userChannelId, fundingTxid: fundingTxid, now: now))
        case .ready:
            guard let fundingInWallet else { return .unrelated }
            return open.afterReady(fundingInWallet: fundingInWallet, lastSyncEndedAt: nil, now: now)
        case .closed:
            guard let fundingInWallet else {
                // A confirmed commitment settles this exact open even if the wallet cannot list payments.
                if event.closeConfirmsCommitment, open.userChannelId == event.userChannelId { return .fundedClose }
                return .awaitingFundingHistory
            }
            let unfunded = open.fundingTxid == nil && !event.closeProvesFunding
            return unfunded ? .refused : open.closedAfterFunding(
                fundingInWallet: fundingInWallet,
                commitmentConfirmed: event.closeConfirmsCommitment
            )
        }
    }

    /// What the node's channel list is to the saved open, for events the app never saw: a call cut short
    /// by a kill, or events the notification extension handled.
    static func reconcile(
        open: PendingChannelOpen?,
        listed: [ChannelSnapshot],
        isOpenInFlight: Bool,
        walletSyncedSinceLoad: Bool,
        lastSyncEndedAt: Date?,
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
            return open.afterReady(fundingInWallet: fundingInWallet, lastSyncEndedAt: lastSyncEndedAt, now: now)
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

extension ChannelOpenPolicy {
    /// Until the wallet lists the funding, the on-chain balance still holds the coins it spent, so a total must
    /// not add it to the channel's. Without a saved funding or a listed channel with a funding outpoint, there is
    /// no new channel yet, and Lightning holds only what closed channels left.
    static func onchainHoldsFunding(_ open: PendingChannelOpen?, walletListsFunding: Bool,
                                    listed: [ChannelSnapshot]) -> Bool {
        guard let open, !walletListsFunding else { return false }
        return open.fundingTxid != nil || listed.contains { $0.fundingTxid != nil }
    }

    /// How often Home redraws the open note: each half minute while an invoice counts down, else hardly at all.
    static func noteRedrawSecs(invoiceSecsLeft: UInt64) -> TimeInterval {
        invoiceSecsLeft > 0 ? invoiceNoteRedrawSecs : idleNoteRedrawSecs
    }

    static let invoiceNoteRedrawSecs: TimeInterval = 30
    static let idleNoteRedrawSecs: TimeInterval = 3_600

    /// Why Home cannot offer an open, for the blocks the user can wait out; nil for the rest.
    static func blockedNote(_ reason: Reason, invoiceSecsLeft: UInt64) -> String? {
        switch reason {
        case .belowMinimum:
            let minimum = minimumChannelSats.satsFormatted
            return String(
                localized: "channel_open_below_minimum",
                defaultValue: "You need at least \(minimum) after the network fee to open a Lightning account."
            )
        case .depositSettling:
            return String(
                localized: "channel_open_deposit_confirming",
                defaultValue: "Your deposit needs \(minDepositConfirmations) Bitcoin confirmations before you can open a Lightning account."
            )
        case .closedFundsSettling:
            return String(
                localized: "channel_open_closed_funds_settling",
                defaultValue: "Opening an account from onchain funds is available once your closed account's funds have settled."
            )
        case .invoiceLive:
            let minutes = max((invoiceSecsLeft + 59) / 60, 1)
            return String(
                localized: "channel_open_invoice_live",
                defaultValue: "Wait for your current Lightning invoice to expire (about \(minutes) min) before opening an account with onchain bitcoin."
            )
        default:
            return nil
        }
    }
}
