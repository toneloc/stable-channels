import Foundation

/// The user's inbound capacity is what the LSP can still send.
enum LspBackingPolicy {
    /// The LSP side must hold at least this share of the stable amount (the operator splices in to keep it there).
    static let minLspShareOfStable = 0.10

    static func lspSpendableSats(inboundCapacityMsat: UInt64) -> UInt64 {
        inboundCapacityMsat / 1_000
    }

    /// The largest payment that can arrive: one payment has to fit in one ready channel, so the max, not the sum.
    static func receivableSats(channels: [ChannelSnapshot]) -> UInt64 {
        channels.filter(\.isChannelReady)
            .map { lspSpendableSats(inboundCapacityMsat: $0.inboundCapacityMsat) }
            .max() ?? 0
    }

    /// The ready stable channel's two sides, nil until it is ready.
    static func stableSides(channels: [ChannelSnapshot], stableChannelId: String) -> ChannelSides? {
        ChannelSnapshot.readyStable(in: channels, userChannelId: stableChannelId).map { ChannelSides($0) }
    }

    /// The LSP side that backs the stable position: the stable channel's only, 0 until it is ready.
    static func backingSats(channels: [ChannelSnapshot], stableChannelId: String) -> UInt64 {
        stableSides(channels: channels, stableChannelId: stableChannelId)?.providerSats ?? 0
    }

    /// The largest stable amount the LSP side can back: the one it holds `minLspShareOfStable` of.
    static func maxBackedUSD(lspSpendableSats: UInt64, price: Double) -> Double {
        guard price.isFinite, price > 0 else { return 0 }
        return BitcoinUnits.usd(sats: lspSpendableSats, price: price) / minLspShareOfStable
    }

    /// The largest order, in whole cents before the trade fee, whose net amount still fits what the LSP side backs on
    /// top of `expectedUSD`; 0 once the position uses all the backing.
    static func maxGrossOrderCents(
        expectedUSD: Double,
        lspSpendableSats: UInt64,
        price: Double,
        feeRate: Double
    ) -> UInt64 {
        guard feeRate.isFinite, feeRate >= 0, feeRate < 1 else { return 0 }
        let headroom = maxBackedUSD(lspSpendableSats: lspSpendableSats, price: price) - expectedUSD
        let cents = (headroom / (1 - feeRate) * 100).rounded(.down)
        guard cents.isFinite, cents > 0, cents < Double(Int64.max) else { return 0 }
        return UInt64(cents)
    }

    /// How many cents a sell may step below its computed maximum to find one the trade accepts.
    static let maxStepDownCents: UInt64 = 3

    /// The net amount of a gross order, computed exactly as the trade computes it (amount minus amount x rate), so
    /// a check and the trade never disagree in the last floating-point place.
    static func netUSD(grossCents: UInt64, feeRate: Double) -> Double {
        let gross = Double(grossCents) / 100
        return gross - gross * feeRate
    }

    /// The largest order from `upperCents` down that `accepts` takes, trying only a few cents below: at a whole cent
    /// the fee can put an order a hair over its limit. 0 when none of them is accepted.
    static func largestAcceptedOrderCents(upTo upperCents: UInt64, accepts: (UInt64) -> Bool) -> UInt64 {
        let lowest = upperCents > maxStepDownCents ? upperCents - maxStepDownCents : 0
        for cents in stride(from: upperCents, to: lowest, by: -1) where accepts(cents) {
            return cents
        }
        return 0
    }

    /// Why raising the stable position from `currentUSD` to `newExpectedUSD` cannot go through, or nil when the
    /// LSP side backs it.
    static func increaseRefusal(
        currentUSD: Double,
        newExpectedUSD: Double,
        lspSpendableSats: UInt64,
        price: Double,
        feeRate: Double
    ) -> TradeValidationError? {
        guard lspSpendableSats > 0 else { return .lspSideUnfunded }
        guard newExpectedUSD <= maxBackedUSD(lspSpendableSats: lspSpendableSats, price: price) else {
            return .exceedsLspBacking(maxGrossOrderCents(
                expectedUSD: currentUSD, lspSpendableSats: lspSpendableSats, price: price, feeRate: feeRate
            ))
        }
        return nil
    }

    static func allowsReceive(amountSats: UInt64, lspSpendableSats: UInt64) -> Bool {
        amountSats > 0 && amountSats <= lspSpendableSats
    }
}

/// What the LSP side of the wallet's channels allows right now, read once from the live channel list.
struct LspLiquidity: Equatable {
    /// The largest Lightning payment any ready channel can take.
    let receivableSats: UInt64
    /// The stable channel's LSP side, which backs the stable position.
    let backingSats: UInt64
    /// A ready channel whose stable side the LSP has not funded yet, as after opening one from on-chain funds.
    let isLspSideUnfunded: Bool
    /// Both sides of the ready stable channel, nil until it is ready.
    let stableSides: ChannelSides?

    init(channels: [ChannelSnapshot], stableChannelId: String) {
        receivableSats = LspBackingPolicy.receivableSats(channels: channels)
        stableSides = LspBackingPolicy.stableSides(channels: channels, stableChannelId: stableChannelId)
        backingSats = stableSides?.providerSats ?? 0
        isLspSideUnfunded = ChannelPresence.of(channels).hasReadyChannel && backingSats == 0
    }

    /// Home's "turns on once Stable Channels adds its side" note: only where stability is shown and nothing is
    /// stabilized yet, since a drained side under an existing position is not "turning on".
    func showsUnfundedNote(stabilityShown: Bool, stableUSD: Double) -> Bool {
        stabilityShown && isLspSideUnfunded && stableUSD <= 0
    }
}

/// The two sides of one channel: what the user can send and what the LSP can send.
struct ChannelSides: Equatable {
    let userSats: UInt64
    let providerSats: UInt64

    /// Share of the channel's liquidity on the user's side in `[0, 1]`, nil when the channel holds nothing.
    var userShare: Double? {
        let total = Double(userSats) + Double(providerSats)
        guard total > 0 else { return nil }
        return Double(userSats) / total
    }
}

extension ChannelSides {
    init(_ channel: ChannelSnapshot) {
        userSats = channel.outboundCapacityMsat / 1_000
        providerSats = LspBackingPolicy.lspSpendableSats(inboundCapacityMsat: channel.inboundCapacityMsat)
    }
}
