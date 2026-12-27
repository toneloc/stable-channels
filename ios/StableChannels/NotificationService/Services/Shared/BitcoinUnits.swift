import Foundation

// This file belongs to BOTH the app and notification extension targets.

/// The one sats/USD conversion. Both targets use it; their `Constants.satsInBTC` derive from it.
enum BitcoinUnits {
    static let satsPerBTC: Double = 100_000_000

    static func usd(sats: some BinaryInteger, price: Double) -> Double {
        Double(sats) / satsPerBTC * price
    }

    static func usd(msats: some BinaryInteger, price: Double) -> Double {
        Double(msats) / 1000 / satsPerBTC * price
    }

    /// Unrounded: callers pick the rounding their rule needs.
    static func sats(usd: Double, price: Double) -> Double {
        usd / price * satsPerBTC
    }

    /// The cumulative floor every stable target uses, or nil when it is not a representable
    /// non-negative sats amount (invalid price, overflow).
    static func floorTargetSats(usd: Double, price: Double) -> UInt64? {
        let target = sats(usd: usd, price: price)
        guard target.isFinite, target >= 0, target < Double(UInt64.max) else { return nil }
        return UInt64(target.rounded(.down))
    }
}
