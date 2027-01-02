import Foundation

// This file belongs to BOTH the app and notification extension targets.

/// The one sats/USD conversion. Both targets use it; their `Constants.satsInBTC` derive from it.
enum BitcoinUnits {
    static let satsPerBTC: Double = 100_000_000

    /// The first usable (positive, finite) price in preference order, or 0 when none is.
    static func firstPositivePrice(_ prices: Double...) -> Double {
        prices.first { $0.isFinite && $0 > 0 } ?? 0
    }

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

    /// Whole msats, rounded down: 0 for an unusable price or amount, `UInt64.max` when it does not fit.
    static func msats(usd: Double, price: Double) -> UInt64 {
        guard price > 0 else { return 0 }
        let msats = sats(usd: usd, price: price) * 1000
        guard msats.isFinite, msats >= 0 else { return 0 }
        let rounded = msats.rounded(.down)
        guard rounded < Double(UInt64.max) else { return UInt64.max }
        return UInt64(rounded)
    }

    /// The cumulative floor every stable target uses, or nil when it is not a representable
    /// non-negative sats amount (invalid price, overflow).
    static func floorTargetSats(usd: Double, price: Double) -> UInt64? {
        let target = sats(usd: usd, price: price)
        guard target.isFinite, target >= 0, target < Double(UInt64.max) else { return nil }
        return UInt64(target.rounded(.down))
    }
}
