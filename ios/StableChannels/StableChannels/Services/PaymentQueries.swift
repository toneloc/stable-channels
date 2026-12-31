import Foundation

/// Read-only payment and trade lookups for views. Writes stay with the services and AppState
/// commands that own them.
@MainActor
struct PaymentQueries {
    let databaseService: DatabaseService?

    func pendingOnchainActivity() -> (receives: [PaymentRecord], sends: [PaymentRecord]) {
        guard let repo = databaseService?.paymentRepo else { return ([], []) }
        return (repo.pendingOnchainReceives(), repo.pendingOnchainSends())
    }

    func latestReceivedPayment() -> PaymentRecord? {
        databaseService?.paymentRepo.latestReceivedPayment()
    }

    /// nil when there is no database yet; throws when the lookup fails.
    func payment(byId id: Int64) throws -> PaymentRecord? {
        try databaseService?.paymentRepo.getPayment(byId: id)
    }

    func payment(paymentId: String) -> PaymentRecord? {
        databaseService?.paymentRepo.payment(paymentId: paymentId)
    }

    func payment(txid: String) -> PaymentRecord? {
        databaseService?.paymentRepo.payment(txid: txid)
    }

    /// Throws when there is no database yet or the lookup fails.
    func recentTrades(limit: Int) throws -> [TradeRecord] {
        guard let databaseService else { throw DatabaseError.openFailed("Database unavailable") }
        return try databaseService.channelRepo.getRecentTrades(limit: limit)
    }

    /// Throws when there is no database yet or the lookup fails.
    func recentPayments(limit: Int) throws -> [PaymentRecord] {
        guard let databaseService else { throw DatabaseError.openFailed("Database unavailable") }
        return try databaseService.paymentRepo.getRecentPayments(limit: limit)
    }

    func trades(from startTimestamp: Int64?, to endTimestamp: Int64?) throws -> [TradeRecord] {
        guard let databaseService else { throw DatabaseError.openFailed("Database unavailable") }
        return try databaseService.channelRepo.getTradesInRange(
            startTimestamp: startTimestamp,
            endTimestamp: endTimestamp
        )
    }

    func payments(from startTimestamp: Int64?, to endTimestamp: Int64?) throws -> [PaymentRecord] {
        guard let databaseService else { throw DatabaseError.openFailed("Database unavailable") }
        return try databaseService.paymentRepo.getPaymentsInRange(
            startTimestamp: startTimestamp,
            endTimestamp: endTimestamp
        )
    }
}

enum HistoryExportFormat: String, CaseIterable, Identifiable {
    case csv
    case json

    var id: String { rawValue }
    var title: String { rawValue.uppercased() }
    var fileExtension: String { rawValue }
}

enum HistoryDateFilter: String, CaseIterable, Identifiable {
    case last30Days
    case yearToDate
    case custom
    case all

    var id: String { rawValue }
    var title: String {
        switch self {
        case .last30Days: return "Last 30 days"
        case .yearToDate: return "Year to date"
        case .custom: return "Custom"
        case .all: return "All"
        }
    }
}

struct HistoryExportEntry: Equatable, Encodable {
    let timestamp: String
    let eventType: String
    let status: String
    let sats: String
    let usdValue: String?
    let btcUsdPrice: String?
    let feeSats: String
    let paymentHashOrTxid: String?

    enum CodingKeys: String, CodingKey {
        case timestamp
        case eventType = "event_type"
        case status
        case sats
        case usdValue = "usd_value"
        case btcUsdPrice = "btc_usd_price"
        case feeSats = "fee_sats"
        case paymentHashOrTxid = "payment_hash_or_txid"
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(timestamp, forKey: .timestamp)
        try c.encode(eventType, forKey: .eventType)
        try c.encode(status, forKey: .status)
        try c.encode(sats, forKey: .sats)
        try c.encode(usdValue, forKey: .usdValue)
        try c.encode(btcUsdPrice, forKey: .btcUsdPrice)
        try c.encode(feeSats, forKey: .feeSats)
        try c.encode(paymentHashOrTxid, forKey: .paymentHashOrTxid)
    }
}

enum HistoryExporter {
    private static let csvHeader =
        "timestamp,event_type,status,sats,usd_value,btc_usd_price,fee_sats,payment_hash_or_txid"

    static func resolveDateBounds(
        filter: HistoryDateFilter,
        customStart: Date? = nil,
        customEnd: Date? = nil,
        now: Date = Date(),
        calendar: Calendar = .current
    ) -> (Int64?, Int64?) {
        switch filter {
        case .all:
            return (nil, nil)
        case .last30Days:
            let end = Int64(now.timeIntervalSince1970)
            return (end - 30 * 86400, end)
        case .yearToDate:
            let year = calendar.component(.year, from: now)
            let jan1 = calendar.date(from: DateComponents(year: year, month: 1, day: 1)) ?? now
            return (Int64(jan1.timeIntervalSince1970), Int64(now.timeIntervalSince1970))
        case .custom:
            let start = customStart.map { Int64(calendar.startOfDay(for: $0).timeIntervalSince1970) }
            let end = customEnd.flatMap { date -> Int64? in
                let startDay = calendar.startOfDay(for: date)
                guard let nextDay = calendar.date(byAdding: .day, value: 1, to: startDay) else { return nil }
                return Int64(nextDay.timeIntervalSince1970) - 1
            }
            return (start, end)
        }
    }

    static func buildEntries(trades: [TradeRecord], payments: [PaymentRecord]) -> [HistoryExportEntry] {
        var sortable: [(Int64, HistoryExportEntry)] = []

        for trade in trades {
            let eventType = trade.action == "buy" ? "trade_buy" : "trade_sell"
            let satsMsat = UInt64(max(0.0, trade.amountBTC * Double(Constants.satsInBTC) * 1000.0).rounded())
            let feeMsat: UInt64 = (trade.feeUSD > 0 && trade.btcPrice > 0)
                ? UInt64(max(0.0, (trade.feeUSD / trade.btcPrice) * Double(Constants.satsInBTC) * 1000.0).rounded())
                : 0
            let hasQuote = trade.btcPrice > 0
            sortable.append((
                trade.createdAt,
                HistoryExportEntry(
                    timestamp: formatISO8601(trade.createdAt),
                    eventType: eventType,
                    status: trade.status,
                    sats: formatMsatAsSats(satsMsat),
                    usdValue: hasQuote ? String(format: "%.2f", trade.amountUSD) : nil,
                    btcUsdPrice: hasQuote ? String(format: "%.2f", trade.btcPrice) : nil,
                    feeSats: formatMsatAsSats(feeMsat),
                    paymentHashOrTxid: trade.paymentId.flatMap { $0.isEmpty ? nil : $0 }
                )
            ))
        }

        for payment in payments {
            let eventType: String
            switch payment.paymentType {
            case "splice_in", "splice_out", "channel_close":
                eventType = payment.paymentType
            default:
                eventType = "\(payment.direction)_\(payment.paymentType)"
            }
            let normalizedStatus = payment.status == "expired" ? "failed" : payment.status
            let price = (payment.btcPrice ?? 0) > 0 ? payment.btcPrice : nil
            let usd = payment.amountUSD ?? price.map {
                (Double(payment.amountMsat) / 1000.0 / Double(Constants.satsInBTC)) * $0
            }
            let hashOrTxid = [payment.txid, payment.paymentId]
                .compactMap { $0 }
                .first { !$0.isEmpty }
            sortable.append((
                payment.createdAt,
                HistoryExportEntry(
                    timestamp: formatISO8601(payment.createdAt),
                    eventType: eventType,
                    status: normalizedStatus,
                    sats: formatMsatAsSats(payment.amountMsat),
                    usdValue: usd.map { String(format: "%.2f", $0) },
                    btcUsdPrice: price.map { String(format: "%.2f", $0) },
                    feeSats: formatMsatAsSats(payment.feeMsat),
                    paymentHashOrTxid: hashOrTxid
                )
            ))
        }

        return sortable
            .sorted { lhs, rhs in
                if lhs.0 != rhs.0 { return lhs.0 > rhs.0 }
                return lhs.1.eventType < rhs.1.eventType
            }
            .map(\.1)
    }

    static func encode(_ entries: [HistoryExportEntry], format: HistoryExportFormat) throws -> String {
        switch format {
        case .csv:
            var lines = [csvHeader]
            for entry in entries {
                let row = [
                    csvCell(entry.timestamp),
                    csvCell(entry.eventType),
                    csvCell(entry.status),
                    csvCell(entry.sats),
                    csvCell(entry.usdValue ?? ""),
                    csvCell(entry.btcUsdPrice ?? ""),
                    csvCell(entry.feeSats),
                    csvCell(entry.paymentHashOrTxid ?? ""),
                ]
                lines.append(row.joined(separator: ","))
            }
            return lines.joined(separator: "\n") + "\n"
        case .json:
            let encoder = JSONEncoder()
            encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
            let data = try encoder.encode(entries)
            return String(data: data, encoding: .utf8) ?? "[]"
        }
    }

    static func formatMsatAsSats(_ msat: UInt64) -> String {
        if msat == 0 { return "0" }
        let whole = msat / 1000
        let rem = Int(msat % 1000)
        if rem == 0 { return "\(whole)" }
        var frac = String(format: "%03d", rem)
        while frac.last == "0" {
            frac.removeLast()
        }
        return "\(whole).\(frac)"
    }

    static func formatISO8601(_ epochSeconds: Int64) -> String {
        let formatter = ISO8601DateFormatter()
        formatter.timeZone = TimeZone(secondsFromGMT: 0)
        formatter.formatOptions = [.withInternetDateTime]
        return formatter.string(from: Date(timeIntervalSince1970: TimeInterval(epochSeconds)))
    }

    private static func csvCell(_ raw: String) -> String {
        let dangerousPrefix = raw.first.map {
            $0 == "=" || $0 == "+" || $0 == "-" || $0 == "@" || $0 == "\t" || $0 == "\r"
        } ?? false
        let safe = dangerousPrefix ? "'\(raw)" : raw
        if safe.contains(",") || safe.contains("\"") || safe.contains("\n") || safe.contains("\r") {
            return "\"\(safe.replacingOccurrences(of: "\"", with: "\"\""))\""
        }
        return safe
    }
}
