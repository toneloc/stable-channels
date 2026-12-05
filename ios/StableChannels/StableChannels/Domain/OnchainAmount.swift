import Foundation

/// Bitcoin amounts that arrive from outside the wallet, such as the mempool WebSocket feed.
/// They are checked before any arithmetic, so a hostile value is rejected instead of
/// overflowing and crashing the app.
enum OnchainAmount {
    /// 21 million BTC in sats: no real output, or sum of outputs, can be larger.
    static let maxSats: Int64 = 2_100_000_000_000_000

    /// The sum of `values`, or nil when any value is negative or the total exceeds ``maxSats``.
    static func total(of values: some Sequence<Int64>) -> Int64? {
        var total: Int64 = 0
        for value in values {
            guard value >= 0 else { return nil }
            let (sum, overflow) = total.addingReportingOverflow(value)
            guard !overflow, sum <= maxSats else { return nil }
            total = sum
        }
        return total
    }

    /// Whether an output value can be real: no more than ``maxSats``.
    static func isPossibleOutput(sats: UInt64) -> Bool {
        sats <= UInt64(maxSats)
    }

    /// An output value from an explorer's JSON, or nil unless it is a whole number of sats from 0 to ``maxSats``.
    /// Read through Double, which holds every such value exactly, so a fraction, a negative or a number wider
    /// than UInt64 is dropped instead of being truncated or wrapped into a small value. A JSON boolean is not a number.
    static func outputSats(json value: Any?) -> UInt64? {
        guard let number = value as? NSNumber, CFGetTypeID(number) != CFBooleanGetTypeID(),
              let sats = UInt64(exactly: number.doubleValue),
              isPossibleOutput(sats: sats) else { return nil }
        return sats
    }

    /// The sum of output values, or nil when it would pass ``maxSats``: no real set of outputs can.
    static func total(ofOutputSats values: some Sequence<UInt64>) -> UInt64? {
        var signed: [Int64] = []
        for value in values {
            guard let sats = Int64(exactly: value) else { return nil }
            signed.append(sats)
        }
        return total(of: signed).map(UInt64.init)
    }

    /// `sats` in millisatoshis, or nil when `sats` is negative or above ``maxSats``.
    static func msats(fromSats sats: Int64) -> UInt64? {
        guard (0...maxSats).contains(sats) else { return nil }
        return UInt64(sats) * 1000
    }

    /// The price a payment row stores: nil when no price is known.
    static func storedPrice(_ price: Double) -> Double? {
        price > 0 ? price : nil
    }

    /// USD value of `sats` at `price`, or nil when no price is known.
    static func usd(sats: Int64, price: Double) -> Double? {
        price > 0 ? Double(sats) / Double(Constants.satsInBTC) * price : nil
    }

    /// USD value of `msats` at `price`, or nil when no price is known.
    static func usd(msats: UInt64, price: Double) -> Double? {
        price > 0 ? BitcoinUnits.usd(msats: msats, price: price) : nil
    }
}
