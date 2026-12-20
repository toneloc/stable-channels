import Foundation

/// Rules for exchange price candles before they are stored.
enum PriceCandlePolicy {
    /// 2100-01-01 UTC. A candle stamped later is bad data, and the cap keeps the
    /// repository's 30 minute duplicate window far from Int64 overflow.
    static let latestTimestamp: Int64 = 4_102_444_800

    static func isStorable(_ timestamp: Int64) -> Bool {
        timestamp > 0 && timestamp <= latestTimestamp
    }

    /// Exchange JSON gives the candle time as Int64, Int or Double.
    /// Nil when the value is not a number, does not fit Int64, or is not storable.
    static func timestamp(from raw: Any) -> Int64? {
        let timestamp: Int64? = switch raw {
        case let value as Int64: value
        case let value as Int: Int64(value)
        case let value as Double: Int64(exactly: value.rounded(.towardZero))
        default: nil
        }
        guard let timestamp, isStorable(timestamp) else { return nil }
        return timestamp
    }
}
