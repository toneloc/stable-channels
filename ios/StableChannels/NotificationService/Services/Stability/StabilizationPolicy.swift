import Foundation

// This file belongs to BOTH the app and notification extension targets.

// Trade-entry only:
// never enforce this policy in accepted-result reconciliation or stability settlements.
enum StabilizationPolicy {
    static let maxStableAllocationPercent: UInt64 = 99
    static let clientSafetyMarginSats: UInt64 = 50
    /// Below this the position counts as zero-target; a zero target with no backing is closed.
    static let minimumStableUSD = 0.01
    /// Drift from par, in dollars and in percent, that a stability payment settles; less is noise.
    static let thresholdUSD = 0.25
    static let thresholdPercent = 0.1

    /// Drift from par as a percentage of [targetUSD]. The denominator is clamped: at a zero/tiny
    /// target an unclamped ratio would pin the residue inside the deadband and block its settlement.
    static func percentFromPar(dollarsFromPar: Double, targetUSD: Double) -> Double {
        abs(dollarsFromPar / max(targetUSD, minimumStableUSD)) * 100.0
    }

    /// Whether drift from par is large enough to settle: past the dollar and the percent threshold.
    static func driftNeedsSettlement(dollarsFromPar: Double, targetUSD: Double) -> Bool {
        abs(dollarsFromPar) >= thresholdUSD
            && percentFromPar(dollarsFromPar: dollarsFromPar, targetUSD: targetUSD) >= thresholdPercent
    }

    /// What a settlement of this drift pays. Whole sats only: the signed amount_msat must equal the
    /// amount sent exactly.
    static func settlementAmountMsat(dollarsFromPar: Double, price: Double) -> UInt64 {
        BitcoinUnits.msats(usd: abs(dollarsFromPar), price: price) / 1000 * 1000
    }

    /// Receiver sats not backing the stable position.
    static func unbackedSats(receiverSats: UInt64, backingSats: UInt64) -> UInt64 {
        receiverSats >= backingSats ? receiverSats - backingSats : 0
    }

    static func backingCap(_ postFeeSpendable: UInt64) -> UInt64? {
        return (postFeeSpendable / 100) * maxStableAllocationPercent
            + ((postFeeSpendable % 100) * maxStableAllocationPercent) / 100
    }

    static func clientLimit(_ postFeeSpendable: UInt64) -> UInt64? {
        guard let cap = backingCap(postFeeSpendable), cap > clientSafetyMarginSats else { return nil }
        return cap - clientSafetyMarginSats
    }

    static func maximumMessage(_ cents: UInt64) -> String {
        String(
            format: String(localized: "maximum_additional_trade", defaultValue: "Maximum additional trade: $%.2f"),
            Double(cents) / 100
        )
    }

    static func limitExceededMessage(_ cents: UInt64) -> String {
        let explanation = String(localized: "stabilization_reserve_explanation",
                                 defaultValue: "Keeps a small BTC reserve in the channel.")
        return maximumMessage(cents) + "\n" + explanation
    }
}

struct StabilizationSnapshot {
    let receiverSats: UInt64
    let spendableSats: UInt64
    let backingSats: UInt64
    let expectedUSD: Double
    let price: Double

    /// Receiver sats not backing the stable position.
    private var nativeSats: UInt64 {
        StabilizationPolicy.unbackedSats(receiverSats: receiverSats, backingSats: backingSats)
    }

    func accepts(_ orderCents: UInt64) -> Bool {
        fits(orderCents, searching: false)
    }

    private func fits(_ orderCents: UInt64, searching: Bool) -> Bool {
        guard orderCents > 0, price.isFinite, price > 0, expectedUSD.isFinite, expectedUSD >= 0 else { return false }
        let amount = Double(orderCents) / 100
        let required = (BitcoinUnits.sats(usd: amount, price: price)).rounded(.up)
        let native = nativeSats
        guard required.isFinite, required <= Double(native) else { return false }
        let target = TradeProtocol.normalizeExpectedUSD(expectedUSD + (amount - amount * TradeProtocol.feeRate))
        guard target >= expectedUSD, searching || target > expectedUSD,
              let feeMsat = TradeProtocol.expectedTradeFeeMsat(
                  oldExpectedUSD: expectedUSD,
                  newExpectedUSD: target,
                  quotePrice: price
              ) else { return false }
        let fee = feeMsat / 1000
        guard fee <= receiverSats, fee <= spendableSats,
              let limit = StabilizationPolicy.clientLimit(spendableSats - fee),
              target <= BitcoinUnits.usd(sats: receiverSats - fee, price: price) else { return false }
        // Ignore the lower no-op bound only during the upper-bound search.
        if searching, backingSats == 0,
           (BitcoinUnits.sats(usd: target, price: price)).rounded(.down) == (BitcoinUnits.sats(
               usd: expectedUSD,
               price: price
           ))
           .rounded(.down) { return true }
        guard let backing = TradeProtocol.tradeBackingAfterDelta(
            receiverSats: receiverSats - fee,
            currentBackingSats: backingSats,
            currentExpectedUSD: expectedUSD,
            newExpectedUSD: target,
            price: price
        ) else { return false }
        return backing <= limit
    }

    func maxOrderCents() -> UInt64 {
        guard price.isFinite, price > 0, expectedUSD.isFinite, expectedUSD >= 0 else { return 0 }
        let native = nativeSats
        let cents = (BitcoinUnits.usd(sats: native, price: price) * 100).rounded(.down)
        guard cents.isFinite, cents >= 1, cents < Double(Int64.max) else { return 0 }
        var low: UInt64 = 0
        var high = UInt64(cents)
        while low < high {
            let distance = high - low
            let mid = low + distance / 2 + distance % 2
            if fits(mid, searching: true) { low = mid } else { high = mid - 1 }
        }
        return low > 0 && accepts(low) ? low : 0
    }
}
