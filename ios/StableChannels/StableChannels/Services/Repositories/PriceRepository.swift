import Foundation

/// The persisted daily candle key is an ASCII Gregorian date in UTC, not a UI date.
enum DailyPriceKey {
    private static let style = Date.ISO8601FormatStyle(timeZone: .gmt).year().month().day()

    static func string(from date: Date) -> String {
        date.formatted(style)
    }

    static func date(from key: String) -> Date? {
        guard let date = try? style.parse(key), string(from: date) == key else { return nil }
        return date
    }
}

final class PriceRepository {
    private let rawSQL: RawSQL

    init(rawSQL: RawSQL) {
        self.rawSQL = rawSQL
    }

    func recordPrice(_ price: Double, source: String? = nil) throws {
        try rawSQL.execute(
            "INSERT INTO price_history (price, source) VALUES (?, ?)",
            params: [.real(price), source.map { .text($0) } ?? .null]
        )
    }

    func backfillHourlyPrices(_ prices: [(timestamp: Int64, price: Double)]) throws -> Int {
        let window: Int64 = 1800
        // Out-of-range stamps are dropped here too, so the window math below cannot overflow.
        let prices = prices.filter { PriceCandlePolicy.isStorable($0.timestamp) }
        let stamps = prices.map(\.timestamp)
        guard let first = stamps.min(), let last = stamps.max() else { return 0 }
        return try rawSQL.inTransaction(mode: "DEFERRED") {
            // Sorted stored timestamps in the batch's range, plus each candle as it is inserted.
            var known = try rawSQL.query(
                "SELECT timestamp FROM price_history WHERE timestamp BETWEEN ? AND ? ORDER BY timestamp",
                params: [.integer(first - window), .integer(last + window)]
            ).map { $0.int64(0) }
            var count = 0
            for (ts, price) in prices {
                let nearest = known.lowerBound(for: ts - window)
                if nearest < known.endIndex, known[nearest] <= ts + window { continue }
                try rawSQL.execute(
                    "INSERT INTO price_history (price, source, timestamp) VALUES (?, 'kraken_ohlc', ?)",
                    params: [.real(price), .integer(ts)]
                )
                known.insert(ts, at: known.lowerBound(for: ts))
                count += 1
            }
            return count
        }
    }

    func getOldestPriceHistoryTimestamp() throws -> Int64? {
        let rows = try rawSQL.query("SELECT MIN(timestamp) FROM price_history")
        return rows.first?.optInt64(0)
    }

    func getLatestPriceHistoryTimestamp() throws -> Int64? {
        let rows = try rawSQL.query("SELECT MAX(timestamp) FROM price_history")
        return rows.first?.optInt64(0)
    }

    func getPriceHistory(hours: UInt32) throws -> [PriceRecord] {
        let cutoff = Int64(Date().timeIntervalSince1970) - Int64(hours) * 3600
        let sql = """
            SELECT id, price, source, timestamp FROM price_history
            WHERE timestamp > ? ORDER BY timestamp ASC
        """
        let rows = try rawSQL.query(sql, params: [.integer(cutoff)])
        return rows.map { row in
            PriceRecord(
                id: row.int64(0),
                price: row.double(1),
                source: row.optString(2),
                timestamp: row.int64(3)
            )
        }
    }

    func getDailyPrices(days: UInt32, now: Date = Date()) throws -> [DailyPriceRecord] {
        // UTC daily candles span fixed 24-hour buckets, independent of device DST.
        let cutoff = DailyPriceKey.string(from: now.addingTimeInterval(-Double(days) * 86_400))
        let today = DailyPriceKey.string(from: now)
        let sql = """
            SELECT date, open, high, low, close, volume FROM daily_prices
            WHERE date BETWEEN ? AND ? ORDER BY date ASC
        """
        let rows = try rawSQL.query(sql, params: [.text(cutoff), .text(today)])
        return rows.map { row in
            DailyPriceRecord(
                date: row.string(0),
                open: row.double(1),
                high: row.double(2),
                low: row.double(3),
                close: row.double(4),
                volume: row.optDouble(5)
            )
        }
    }

    func recordDailyPrice(
        date: String, open: Double, high: Double, low: Double,
        close: Double, volume: Double?, source: String? = nil
    ) throws {
        try rawSQL.execute(
            "INSERT OR REPLACE INTO daily_prices (date, open, high, low, close, volume, source) VALUES (?, ?, ?, ?, ?, ?, ?)",
            params: [
                .text(date), .real(open), .real(high), .real(low), .real(close),
                volume.map { .real($0) } ?? .null,
                source.map { .text($0) } ?? .null
            ]
        )
    }

    func bulkInsertDailyPrices(_ prices: [(String, Double, Double, Double, Double, Double?)]) throws -> Int {
        guard !prices.isEmpty else { return 0 }
        return try rawSQL.inTransaction(mode: "DEFERRED") {
            for (date, open, high, low, close, volume) in prices {
                try rawSQL.execute(
                    "INSERT OR IGNORE INTO daily_prices (date, open, high, low, close, volume, source) VALUES (?, ?, ?, ?, ?, ?, 'seed')",
                    params: [
                        .text(date), .real(open), .real(high), .real(low), .real(close),
                        volume.map { .real($0) } ?? .null
                    ]
                )
            }
            return prices.count
        }
    }

    func getOldestDailyPriceDate() throws -> String? {
        let rows = try rawSQL.query("SELECT date FROM daily_prices ORDER BY date ASC LIMIT 1", params: [])
        return rows.first?.optString(0)
    }

    func getLatestDailyPriceDate(now: Date = Date()) throws -> String? {
        // Older builds may have persisted future-looking keys under another calendar.
        // Leave those cache rows untouched, but never let them advance the backfill cursor.
        let rows = try rawSQL.query(
            "SELECT date FROM daily_prices WHERE date <= ? ORDER BY date DESC LIMIT 1",
            params: [.text(DailyPriceKey.string(from: now))]
        )
        return rows.first?.optString(0)
    }

    func backfillDailyPrices(_ prices: [(
        date: String,
        open: Double,
        high: Double,
        low: Double,
        close: Double,
        volume: Double?
    )]) throws -> Int {
        let dates = prices.map(\.date)
        guard let first = dates.min(), let last = dates.max() else { return 0 }
        return try rawSQL.inTransaction(mode: "DEFERRED") {
            var known = Set(try rawSQL.query(
                "SELECT date FROM daily_prices WHERE date BETWEEN ? AND ?",
                params: [.text(first), .text(last)]
            ).compactMap { $0.optString(0) })
            var insertedCount = 0
            for (date, open, high, low, close, volume) in prices {
                if known.insert(date).inserted {
                    insertedCount += 1
                }
                try rawSQL.execute(
                    "INSERT OR REPLACE INTO daily_prices (date, open, high, low, close, volume, source) VALUES (?, ?, ?, ?, ?, ?, 'kraken_ohlc')",
                    params: [
                        .text(date), .real(open), .real(high), .real(low), .real(close),
                        volume.map { .real($0) } ?? .null
                    ]
                )
            }
            return insertedCount
        }
    }
}
