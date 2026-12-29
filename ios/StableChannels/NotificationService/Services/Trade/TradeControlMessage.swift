import Foundation

// This file belongs to BOTH the app and notification extension targets.

struct TradeCorrelation: Equatable {
    let tradeId: String
    let tradePaymentId: String
    let requestHash: String
}

enum TradeControlMessage: Equatable {
    struct Sync: Equatable {
        let channelId: String
        let userChannelId: String
        let expectedUSD: Double
        let backingSats: UInt64
        let syncVersion: UInt64
        let correlation: TradeCorrelation?
    }

    struct Rejected: Equatable {
        let channelId: String
        let correlation: TradeCorrelation
        let reasonCode: String
        let decidedAt: UInt64
    }

    case sync(Sync)
    case rejected(Rejected)
}

// MARK: - Parsing

extension TradeProtocol {
    private static let rejectionReasons: Set<String> = [
        "invalid_amount", "stale_request", "invalid_fee", "invalid_quote",
        "quote_deviation", "insufficient_capacity", "settlement_required",
        "unsafe_allocation", "internal_failure"
    ]

    /// Size, strict UTF-8 and field validation all run before signature work, so oversize or
    /// malformed peer input never reaches the node's verifier (matches Android).
    static func parseSignedControl(
        data: Data,
        expectedCounterparty: String,
        verifySignature: ([UInt8], String, String) -> Bool
    ) -> TradeControlMessage? {
        guard data.count <= maxControlTLVBytes,
              let raw = String(data: data, encoding: .utf8),
              let envelope = try? JSONSerialization.jsonObject(with: Data(raw.utf8)) as? [String: Any],
              let payload = envelope["payload"] as? String,
              let signature = envelope["signature"] as? String,
              let object = try? JSONSerialization.jsonObject(with: Data(payload.utf8)) as? [String: Any],
              let type = object["type"] as? String else { return nil }
        let message: TradeControlMessage?
        switch type {
        case "SYNC_V1": message = parseSync(object).map(TradeControlMessage.sync)
        case "TRADE_REJECTED_V1": message = parseRejection(object).map(TradeControlMessage.rejected)
        default: message = nil
        }
        guard let message, verifySignature(Array(payload.utf8), signature, expectedCounterparty) else { return nil }
        return message
    }

    private static func parseSync(_ object: [String: Any]) -> TradeControlMessage.Sync? {
        guard let channelId = object["channel_id"] as? String,
              let userChannelId = object["user_channel_id"] as? String,
              let expectedValue = SignedJSON.double(object["expected_usd"]),
              let backingSigned = SignedJSON.integer(object["backing_sats"]),
              let versionSigned = SignedJSON.integer(object["sync_version"]) else { return nil }
        let expected = normalizeExpectedUSD(expectedValue)
        guard isCanonicalIdentifier(channelId), !userChannelId.isEmpty,
              expected.isFinite, expected >= 0, backingSigned >= 0, versionSigned > 0 else { return nil }
        let fields = ["trade_id", "trade_payment_id", "request_hash"]
        let present = fields.filter { object[$0] != nil }.count
        let correlation: TradeCorrelation?
        switch present {
        case 0: correlation = nil
        case 3:
            guard let parsed = parseCorrelation(object) else { return nil }
            correlation = parsed
        default: return nil
        }
        return TradeControlMessage.Sync(
            channelId: channelId,
            userChannelId: userChannelId,
            expectedUSD: expected,
            backingSats: UInt64(backingSigned),
            syncVersion: UInt64(versionSigned),
            correlation: correlation
        )
    }

    /// The trade a result answers; nil when any of its three ids is missing or malformed.
    private static func parseCorrelation(_ object: [String: Any]) -> TradeCorrelation? {
        guard let tradeId = object["trade_id"] as? String,
              let paymentId = object["trade_payment_id"] as? String,
              let hash = object["request_hash"] as? String,
              isCanonicalIdentifier(tradeId), isCanonicalIdentifier(paymentId),
              isCanonicalIdentifier(hash) else { return nil }
        return TradeCorrelation(tradeId: tradeId, tradePaymentId: paymentId, requestHash: hash)
    }

    private static func parseRejection(_ object: [String: Any]) -> TradeControlMessage.Rejected? {
        let allowed: Set = [
            "type", "channel_id", "trade_id", "trade_payment_id", "request_hash",
            "reason_code", "decided_at"
        ]
        guard Set(object.keys).isSubset(of: allowed),
              let channelId = object["channel_id"] as? String,
              let correlation = parseCorrelation(object),
              let reason = object["reason_code"] as? String,
              let decidedAt = SignedJSON.integer(object["decided_at"]),
              decidedAt >= 0,
              isCanonicalIdentifier(channelId),
              rejectionReasons.contains(reason) else { return nil }
        return TradeControlMessage.Rejected(
            channelId: channelId,
            correlation: correlation,
            reasonCode: reason,
            decidedAt: UInt64(decidedAt)
        )
    }

    static func rejectionMessage(_ reason: String) -> String {
        switch reason {
        case "invalid_amount": return "The trade amount is invalid. Review the amount and retry."
        case "stale_request": return "The quote expired before it could be accepted. Refresh and retry."
        case "invalid_fee": return "The trade fee was invalid. Refresh the quote before retrying."
        case "invalid_quote": return "A valid market quote is required. Refresh and retry."
        case "quote_deviation": return "The market moved outside the quote range. Refresh and retry."
        case "insufficient_capacity": return "The channel does not have enough capacity for this trade. Reduce the amount."
        case "settlement_required": return "Settle the current stability adjustment before retrying this trade."
        case "unsafe_allocation": return "This trade cannot preserve the current channel allocation safely."
        default: return "The provider could not process the trade. Try again later."
        }
    }
}
