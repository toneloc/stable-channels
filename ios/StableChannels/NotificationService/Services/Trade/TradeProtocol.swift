import CryptoKit
import Foundation
import Security

// This file belongs to BOTH the app and notification extension targets.

struct PreparedMobileTrade {
    let channelId: String
    let userChannelId: String
    let tradeId: String
    let requestHash: String
    let requestPayload: String
    let action: String
    let amountUSD: Double
    let amountBTC: Double
    let feeUSD: Double
    let feeMsat: UInt64
    let oldExpectedUSD: Double
    let newExpectedUSD: Double
    let newBackingSats: UInt64
    let quotePrice: Double
    let createdAt: UInt64
    let expiresAt: UInt64
}

enum TradeProtocol {
    /// Signed control TLVs larger than this are refused before any parsing.
    static let maxControlTLVBytes = 8 * 1024
    static let resultControlAmountMsat: UInt64 = 1
    static let resultTimeoutSecs: UInt64 = 15 * 60
    static let responseRetryWindowSecs: UInt64 = 14 * 24 * 60 * 60

    /// Oldest `created_at` of a prepared trade a fee payment without an attached id can still
    /// belong to; nil when [now] is out of range.
    static func unattachedTradeCutoff(now: UInt64) -> Int64? {
        guard now <= UInt64(Int64.max) else { return nil }
        return Int64(max(now, responseRetryWindowSecs) - responseRetryWindowSecs)
    }

    static let feeRate = 0.01
    static func normalizeExpectedUSD(_ value: Double) -> Double {
        value.isFinite && value >= 0 && value < StabilizationPolicy.minimumStableUSD ? 0 : value
    }

    static func requestHash(_ bytes: Data) -> String {
        SHA256.hash(data: bytes).hexString
    }

    static func expectedTradeFeeMsat(
        oldExpectedUSD: Double,
        newExpectedUSD: Double,
        quotePrice: Double
    ) -> UInt64? {
        guard oldExpectedUSD.isFinite, oldExpectedUSD >= 0,
              newExpectedUSD.isFinite, newExpectedUSD >= 0,
              quotePrice.isFinite, quotePrice > 0,
              feeRate.isFinite, feeRate >= 0, feeRate < 1 else { return nil }
        let targetDelta = abs(newExpectedUSD - oldExpectedUSD)
        let grossUSD = newExpectedUSD > oldExpectedUSD ? targetDelta / (1 - feeRate) : targetDelta
        let feeSats = BitcoinUnits.sats(usd: grossUSD * feeRate, price: quotePrice)
        return feeMsat(fromSats: feeSats)
    }

    /// `feeSats` truncated like Rust and converted to msat (at least 1), or nil when it is negative or does not
    /// fit a UInt64. Checked conversion and multiply, because Swift traps where Rust would wrap.
    static func feeMsat(fromSats feeSats: Double) -> UInt64? {
        guard feeSats.isFinite, feeSats >= 0,
              let sats = UInt64(exactly: feeSats.rounded(.towardZero)) else { return nil }
        let (msat, overflow) = sats.multipliedReportingOverflow(by: 1000)
        return overflow ? nil : max(msat, 1)
    }

    /// Nullable form, kept for callers that only care whether a trade could be built.
    static func prepare(
        channelId: String,
        userChannelId: String,
        currentExpectedUSD: Double,
        currentBackingSats: UInt64,
        receiverSats: UInt64,
        spendableSats: UInt64,
        action: String,
        amountUSD: Double,
        amountBTC: Double,
        feeUSD: Double,
        newExpectedUSD: Double,
        quotePrice: Double,
        now: UInt64 = UInt64(Date().timeIntervalSince1970),
        tradeId: String = randomIdentifier()
    ) -> PreparedMobileTrade? {
        try? prepareOrFailure(
            channelId: channelId,
            userChannelId: userChannelId,
            currentExpectedUSD: currentExpectedUSD,
            currentBackingSats: currentBackingSats,
            receiverSats: receiverSats,
            spendableSats: spendableSats,
            action: action,
            amountUSD: amountUSD,
            amountBTC: amountBTC,
            feeUSD: feeUSD,
            newExpectedUSD: newExpectedUSD,
            quotePrice: quotePrice,
            now: now,
            tradeId: tradeId
        ).get()
    }

    /// Builds a trade, or reports which local check refused it.
    static func prepareOrFailure(
        channelId: String,
        userChannelId: String,
        currentExpectedUSD: Double,
        currentBackingSats: UInt64,
        receiverSats: UInt64,
        spendableSats: UInt64,
        action: String,
        amountUSD: Double,
        amountBTC: Double,
        feeUSD: Double,
        newExpectedUSD: Double,
        quotePrice: Double,
        now: UInt64 = UInt64(Date().timeIntervalSince1970),
        tradeId: String = randomIdentifier()
    ) -> Result<PreparedMobileTrade, TradeValidationError> {
        let normalizedExpected = normalizeExpectedUSD(newExpectedUSD)
        guard isCanonicalIdentifier(channelId), !userChannelId.isEmpty,
              isCanonicalIdentifier(tradeId) else { return .failure(.channelNotReady) }
        guard amountUSD.isFinite, amountUSD > 0,
              amountBTC.isFinite, amountBTC >= 0, feeUSD.isFinite, feeUSD >= 0 else {
            return .failure(.invalidAmount)
        }
        guard let feeMsat = expectedTradeFeeMsat(
            oldExpectedUSD: currentExpectedUSD,
            newExpectedUSD: normalizedExpected,
            quotePrice: quotePrice
        ) else { return .failure(.feeUnavailable) }
        let feeSats = feeMsat / 1000
        guard feeSats <= receiverSats else { return .failure(.feeExceedsBalance) }
        let postFeeReceiver = receiverSats - feeSats
        guard let backing = tradeBackingAfterDelta(
            receiverSats: postFeeReceiver,
            currentBackingSats: currentBackingSats,
            currentExpectedUSD: currentExpectedUSD,
            newExpectedUSD: normalizedExpected,
            price: quotePrice
        ) else { return .failure(.allocationUnavailable) }

        // Preparation is the last pure guard before persistence/payment, not a settlement rule.
        if action == "sell" || normalizedExpected > currentExpectedUSD {
            let snapshot = StabilizationSnapshot(receiverSats: receiverSats, spendableSats: spendableSats,
                                                 backingSats: currentBackingSats, expectedUSD: currentExpectedUSD,
                                                 price: quotePrice)
            guard feeSats <= spendableSats else { return .failure(.feeExceedsBalance) }
            guard let limit = StabilizationPolicy.clientLimit(spendableSats - feeSats), backing <= limit,
                  amountUSD * 100 < Double(Int64.max),
                  snapshot.accepts(UInt64((amountUSD * 100 + 1e-7).rounded(.down))) else {
                return .failure(.stabilizationLimit(snapshot.maxOrderCents()))
            }
        }

        let object: [String: Any] = [
            "type": "TRADE_V1",
            "channel_id": channelId,
            "user_channel_id": userChannelId,
            "trade_id": tradeId,
            "expected_usd": normalizedExpected,
            "quote_price": quotePrice,
            "ts": now
        ]
        // Unreachable once the identifiers and amounts above are validated; keep the amount
        // reason rather than inventing an internal one the user could never act on.
        guard let payload = SignedJSON.text(object) else { return .failure(.invalidAmount) }
        return .success(PreparedMobileTrade(
            channelId: channelId,
            userChannelId: userChannelId,
            tradeId: tradeId,
            requestHash: requestHash(Data(payload.utf8)),
            requestPayload: payload,
            action: action,
            amountUSD: amountUSD,
            amountBTC: amountBTC,
            feeUSD: feeUSD,
            feeMsat: feeMsat,
            oldExpectedUSD: currentExpectedUSD,
            newExpectedUSD: normalizedExpected,
            newBackingSats: backing,
            quotePrice: quotePrice,
            createdAt: now,
            expiresAt: now + resultTimeoutSecs
        ))
    }

    static func isCanonicalIdentifier(_ value: String) -> Bool {
        value.count == 64 && value.utf8.allSatisfy {
            ($0 >= 48 && $0 <= 57) || ($0 >= 97 && $0 <= 102)
        }
    }

    static func randomIdentifier() -> String {
        var bytes = [UInt8](repeating: 0, count: 32)
        guard SecRandomCopyBytes(kSecRandomDefault, bytes.count, &bytes) == errSecSuccess else {
            return UUID().uuidString.replacingOccurrences(of: "-", with: "").lowercased()
                + UUID().uuidString.replacingOccurrences(of: "-", with: "").lowercased()
        }
        return bytes.hexString
    }
}
