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

/// The network fee of the funding transaction.
enum ChannelOpenFee {
    /// Above this share of the amount the fee is flagged; the user still decides.
    static let highFeePercent: UInt64 = 2

    /// P2WPKH inputs and one channel output; an open with the whole balance has no change.
    static func fundingVbytes(inputs: Int) -> UInt64 {
        54 + 68 * UInt64(max(inputs, 1))
    }

    /// The rate for about six blocks, the tier the funding transaction is quoted at.
    static func fundingRate(_ fees: RecommendedFees) -> Double {
        fees.hourFee
    }

    /// Rounded up, and never at a rate under the network's minimum.
    static func estimateSats(rateSatVb: Double, inputs: Int) -> UInt64 {
        let floor = Constants.minAllowedFeeRateSatVb
        let rate = rateSatVb.isFinite ? max(rateSatVb, floor) : floor
        return UInt64((rate * Double(fundingVbytes(inputs: inputs))).rounded(.up))
    }

    /// How many coins make up the balance: the node does not list its coins, so the newest deposits
    /// are counted until they cover it.
    static func estimateInputs(balanceSats: UInt64, depositsNewestFirst: [UInt64]) -> Int {
        var covered: UInt64 = 0
        var inputs = 0
        for deposit in depositsNewestFirst where deposit > 0 {
            if covered >= balanceSats { break }
            covered += deposit
            inputs += 1
        }
        return max(inputs, 1)
    }

    /// Multiplied out: a division would round the share down and miss fees just over the limit.
    static func isHigh(feeSats: UInt64, amountSats: UInt64) -> Bool {
        amountSats == 0 || feeSats * 100 > amountSats * highFeePercent
    }
}

/// What an open would move: the whole spendable balance, less the network fee.
struct ChannelOpenQuote: Equatable {
    let amountSats: UInt64
    let feeSats: UInt64

    /// What lands in the channel.
    var amountAfterFee: UInt64 {
        amountSats > feeSats ? amountSats - feeSats : 0
    }

    var isHigh: Bool {
        ChannelOpenFee.isHigh(feeSats: feeSats, amountSats: amountSats)
    }
}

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
