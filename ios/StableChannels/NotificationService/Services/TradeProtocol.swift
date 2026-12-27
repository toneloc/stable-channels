import CryptoKit
import Foundation
import Security

// This file belongs to BOTH the app and notification extension targets.

/// Why a trade could not be prepared or executed on this device. Distinct from a signed
/// TRADE_REJECTED_V1 reason code: these are decided locally, before anything is signed or
/// sent, so no fee has been spent and there is nothing to reconcile with the LSP.
///
/// Every local refusal must map to one of these. Collapsing them into a bare `nil` is what
/// let a failed local check surface as one generic order-failure message (issue #272).
/// The taxonomy and copy mirror Android's `TradeFailure`.
enum TradeValidationError: LocalizedError, Equatable {
    case invalidAmount
    case invalidPrice
    case exceedsStableBalance
    case channelNotReady
    case feeUnavailable
    case feeExceedsBalance
    case allocationUnavailable
    case stabilizationLimit(UInt64)
    /// LDK may fail to persist its payment row after the fee keysend started. The prepared
    /// row stays recoverable and blocks the next order until the outcome is known.
    case sendOutcomeUnknown
    case unavailableInThisBuild
    case lspSideUnfunded
    case exceedsLspBacking(UInt64)
    case lspSideNotLoaded

    /// Fixed local copy. Says what happened and, where the user can act, what to do about it.
    var errorDescription: String? {
        switch self {
        case .invalidAmount: return "Enter a valid amount and try again."
        case .invalidPrice: return "A fresh BTC/USD consensus is required before trading."
        case .exceedsStableBalance: return "That is more than your stabilized balance. Reduce the amount."
        case .channelNotReady: return "This channel is not ready to trade yet."
        case .feeUnavailable: return "The trade fee could not be calculated. Refresh the price and try again."
        case .feeExceedsBalance: return "Your balance cannot cover this trade and its fee. Reduce the amount."
        case .allocationUnavailable: return "That is more than this channel can convert right now. Reduce the amount."
        case .stabilizationLimit(let cents): return StabilizationPolicy.limitExceededMessage(cents)
        case .sendOutcomeUnknown:
            return "The trade may have been sent, but its status could not be saved. "
                + "Keep the wallet connected and check History. Do not place the order again."
        case .unavailableInThisBuild: return "Not available in this version."
        case .lspSideUnfunded:
            return "Your Target USD feature will become available once the provider adds funds."
        case .exceedsLspBacking(let cents):
            return StabilizationPolicy.maximumMessage(cents) + "\nThat is what Stable Channels can back right now."
        case .lspSideNotLoaded:
            return "Reconnect to check what Stable Channels can back right now."
        }
    }
}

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
    private static let rejectionReasons: Set<String> = [
        "invalid_amount", "stale_request", "invalid_fee", "invalid_quote",
        "quote_deviation", "insufficient_capacity", "settlement_required",
        "unsafe_allocation", "internal_failure"
    ]

    static func normalizeExpectedUSD(_ value: Double) -> Double {
        value.isFinite && value >= 0 && value < 0.01 ? 0 : value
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

    static func tradeBackingAfterDelta(
        receiverSats: UInt64,
        currentBackingSats: UInt64,
        currentExpectedUSD: Double,
        newExpectedUSD: Double,
        price: Double
    ) -> UInt64? {
        let normalizedExpected = normalizeExpectedUSD(newExpectedUSD)
        guard currentExpectedUSD.isFinite, currentExpectedUSD >= 0,
              normalizedExpected.isFinite, normalizedExpected >= 0,
              price.isFinite, price > 0 else { return nil }
        let receiverUSD = BitcoinUnits.usd(sats: receiverSats, price: price)
        guard normalizedExpected <= receiverUSD else { return nil }
        if normalizedExpected == 0 {
            return allocationDriftIsActionable(
                backingSats: currentBackingSats,
                expectedUSD: currentExpectedUSD,
                price: price
            ) ? nil : 0
        }

        guard let currentTargetSats = BitcoinUnits.floorTargetSats(usd: currentExpectedUSD, price: price),
              let newTargetSats = BitcoinUnits.floorTargetSats(usd: normalizedExpected, price: price)
        else { return nil }
        let backing: UInt64
        if normalizedExpected >= currentExpectedUSD {
            let delta = newTargetSats - currentTargetSats
            let (value, overflow) = currentBackingSats.addingReportingOverflow(delta)
            guard !overflow else { return nil }
            backing = value
        } else {
            let delta = currentTargetSats - newTargetSats
            guard delta <= currentBackingSats else { return nil }
            backing = currentBackingSats - delta
        }
        var normalizedBacking = backing
        if currentExpectedUSD < 0.01, currentBackingSats == 0, backing <= receiverSats {
            let nativeUSD = BitcoinUnits.usd(sats: receiverSats - backing, price: price)
            if nativeUSD < 0.01 { normalizedBacking = receiverSats }
        }
        return normalizedBacking > 0 && normalizedBacking <= receiverSats ? normalizedBacking : nil
    }

    /// Reconcile an authenticated target using our allocation and price, bounded by our balance.
    /// Unlike a new trade, a correction must not fail just because its target exceeds capacity
    /// (#318). Zero-target settlement is handled separately by the caller.
    static func syncBackingAfterDelta(
        receiverSats: UInt64,
        currentBackingSats: UInt64,
        currentExpectedUSD: Double,
        newExpectedUSD: Double,
        price: Double
    ) -> UInt64? {
        guard currentExpectedUSD.isFinite, currentExpectedUSD >= 0,
              newExpectedUSD.isFinite, newExpectedUSD > 0,
              price.isFinite, price > 0 else { return nil }
        if let backing = tradeBackingAfterDelta(
            receiverSats: receiverSats,
            currentBackingSats: currentBackingSats,
            currentExpectedUSD: currentExpectedUSD,
            newExpectedUSD: newExpectedUSD,
            price: price
        ) {
            return backing
        }

        // Use cumulative floors, as trades do, without repricing the existing position or
        // adopting the peer's backing. This preserves unsettled drift through corrections.
        let int64Max = UInt64(Int64.max)
        guard let currentTarget = BitcoinUnits.floorTargetSats(usd: currentExpectedUSD, price: price),
              let newTarget = BitcoinUnits.floorTargetSats(usd: newExpectedUSD, price: price),
              currentTarget <= int64Max, newTarget <= int64Max,
              currentBackingSats <= int64Max, receiverSats <= int64Max else { return nil }
        let delta = Int64(newTarget) - Int64(currentTarget)
        let current = Int64(currentBackingSats)
        let receiver = Int64(receiverSats)
        let backing: Int64
        if delta >= 0 {
            // Clamp before adding to avoid overflowing on a large correction.
            let available = max(receiver - current, 0)
            backing = min(current, receiver) + min(delta, available)
        } else {
            backing = min(max(current + delta, 0), receiver)
        }
        return backing > 0 ? UInt64(backing) : nil
    }

    /// The backing an uncorrelated SYNC writes. A zero target keeps leftover backing only up to
    /// what the LSP still books: its signed residue settles via the stability machinery (#322),
    /// while a signed backing of 0 means the LSP already booked the close, so the wallet's stale
    /// pre-exit allocation is released rather than paid away as phantom surplus.
    /// The LSP's figure is never taken past `backingLimitWithoutNewDebt`: a signature proves who
    /// sent the SYNC, not that the wallet agreed to owe more.
    /// Nil means the SYNC cannot be applied yet and must be retried.
    static func uncorrelatedSyncBacking(
        receiverSats: UInt64,
        currentBackingSats: UInt64,
        currentExpectedUSD: Double,
        sync: TradeControlMessage.Sync,
        price: Double,
        answersWaitingSend: Bool = false
    ) -> UInt64? {
        let newExpectedUSD = normalizeExpectedUSD(sync.expectedUSD)
        // A sync that answers a send still waiting for the LSP's books carries the backing the LSP
        // booked for that send, at its own price. Worked out from the target change at today's
        // price instead, the backing ends off the LSP's whenever the price moved, and the next
        // stability payment pays or claims the gap. The LSP's figure may lower the backing to what
        // it booked, never raise it past what the wallet held or the channel holds. Other
        // corrections keep the wallet's own backing, as before.
        if newExpectedUSD == 0 || (answersWaitingSend && sync.backingSats > 0) {
            guard let limit = StabilityAllocation.backingLimitWithoutNewDebt(
                currentBackingSats: currentBackingSats,
                currentExpectedUSD: currentExpectedUSD,
                newExpectedUSD: newExpectedUSD,
                price: price
            ) else { return nil }
            let backing = min(currentBackingSats, sync.backingSats, receiverSats, limit)
            return newExpectedUSD == 0 || backing > 0 ? backing : nil
        }
        if currentBackingSats > 0, sync.expectedUSD == currentExpectedUSD {
            return min(currentBackingSats, receiverSats)
        }
        return syncBackingAfterDelta(
            receiverSats: receiverSats,
            currentBackingSats: currentBackingSats,
            currentExpectedUSD: currentExpectedUSD,
            newExpectedUSD: sync.expectedUSD,
            price: price
        )
    }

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
            guard let tradeId = object["trade_id"] as? String,
                  let paymentId = object["trade_payment_id"] as? String,
                  let hash = object["request_hash"] as? String,
                  isCanonicalIdentifier(tradeId), isCanonicalIdentifier(paymentId),
                  isCanonicalIdentifier(hash) else { return nil }
            correlation = TradeCorrelation(
                tradeId: tradeId,
                tradePaymentId: paymentId,
                requestHash: hash
            )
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

    private static func parseRejection(_ object: [String: Any]) -> TradeControlMessage.Rejected? {
        let allowed: Set = [
            "type", "channel_id", "trade_id", "trade_payment_id", "request_hash",
            "reason_code", "decided_at"
        ]
        guard Set(object.keys).isSubset(of: allowed),
              let channelId = object["channel_id"] as? String,
              let tradeId = object["trade_id"] as? String,
              let paymentId = object["trade_payment_id"] as? String,
              let hash = object["request_hash"] as? String,
              let reason = object["reason_code"] as? String,
              let decidedAt = SignedJSON.integer(object["decided_at"]),
              decidedAt >= 0,
              isCanonicalIdentifier(channelId), isCanonicalIdentifier(tradeId),
              isCanonicalIdentifier(paymentId), isCanonicalIdentifier(hash),
              rejectionReasons.contains(reason) else { return nil }
        return TradeControlMessage.Rejected(
            channelId: channelId,
            correlation: TradeCorrelation(
                tradeId: tradeId,
                tradePaymentId: paymentId,
                requestHash: hash
            ),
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

    static func isCanonicalIdentifier(_ value: String) -> Bool {
        value.count == 64 && value.utf8.allSatisfy {
            ($0 >= 48 && $0 <= 57) || ($0 >= 97 && $0 <= 102)
        }
    }

    private static func allocationDriftIsActionable(
        backingSats: UInt64,
        expectedUSD: Double,
        price: Double
    ) -> Bool {
        let currentValue = BitcoinUnits.usd(sats: backingSats, price: price)
        let driftUSD = abs(currentValue - expectedUSD)
        if expectedUSD < StabilizationPolicy.minimumStableUSD { return driftUSD >= StabilizationPolicy.thresholdUSD }
        let driftPercent = driftUSD / expectedUSD * 100
        return driftUSD >= StabilizationPolicy.thresholdUSD && driftPercent >= StabilizationPolicy.thresholdPercent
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
