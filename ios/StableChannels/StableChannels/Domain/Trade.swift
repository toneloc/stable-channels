import Foundation

enum TradeAction: String, Codable {
    case buyBTC = "buy"
    case sellBTC = "sell"

    var displayName: String {
        switch self {
        case .buyBTC: return "USD → BTC"
        case .sellBTC: return "BTC → USD"
        }
    }
}

struct PendingTrade {
    let action: TradeAction
    let amountUSD: Double
    let btcPrice: Double
    let feeUSD: Double
    let btcAmount: Double
    let netAmountUSD: Double
}

/// Trade payment sent but not yet confirmed by LDK.
/// Stored in a map keyed by PaymentId so we can finalize on PaymentSuccessful
/// or revert on PaymentFailed.
struct PendingTradePayment {
    let newExpectedUSD: Double
    let price: Double
    let tradeDbId: Int64
    let action: String // "buy" or "sell"
    let status: String
}

enum TradeControlApplyStatus: Equatable {
    case applied
    case duplicate
    case invalid
    case retry
}

struct TradeControlApplyResult {
    let status: TradeControlApplyStatus
    let localBackingSats: UInt64?
    let peerBackingSats: UInt64?
    let paymentId: String?
    let action: String?
    let allocationApplied: Bool?

    init(
        status: TradeControlApplyStatus,
        localBackingSats: UInt64? = nil,
        peerBackingSats: UInt64? = nil,
        paymentId: String? = nil,
        action: String? = nil,
        allocationApplied: Bool? = nil
    ) {
        self.status = status
        self.localBackingSats = localBackingSats
        self.peerBackingSats = peerBackingSats
        self.paymentId = paymentId
        self.action = action
        self.allocationApplied = allocationApplied
    }
}

/// Outgoing splice awaiting confirmation.
struct PendingSplice {
    let paymentType: SplicePaymentType
    let amountSats: UInt64
    let address: String? // For splice_out
    var rowId: Int64? // Persisted history row, once recorded
}

// MARK: - Database Records

struct ChannelRecord: Codable {
    let channelId: String
    let userChannelId: String
    let expectedUSD: Double
    let note: String?
    let backingSats: UInt64
    let nativeSats: UInt64
    let receiverSats: UInt64
    let latestPrice: Double
    let syncVersion: UInt64
}

struct TradeRecord: Codable, Identifiable {
    let id: Int64
    let channelId: String
    let action: String
    let amountUSD: Double
    let amountBTC: Double
    let btcPrice: Double
    let feeUSD: Double
    let paymentId: String?
    let status: String
    let createdAt: Int64

    var date: Date {
        Date(timeIntervalSince1970: TimeInterval(createdAt))
    }

    var tradeAction: TradeAction? {
        TradeAction(rawValue: action)
    }
}

struct PaymentRecord: Codable, Equatable, Identifiable {
    let id: Int64
    let paymentId: String?
    let paymentType: String
    let direction: String
    let amountMsat: UInt64
    let amountUSD: Double?
    let btcPrice: Double?
    let counterparty: String?
    let status: String
    let createdAt: Int64
    let feeMsat: UInt64
    let txid: String?
    let address: String?
    let confirmations: UInt32
    let txBlockHeight: UInt32?

    var date: Date {
        Date(timeIntervalSince1970: TimeInterval(createdAt))
    }

    var amountSats: UInt64 {
        amountMsat / 1000
    }

    /// A newly broadcast Send All row uses zero as an unresolved amount, not as a receipt.
    var isAwaitingOnchainAmounts: Bool {
        guard let txid, !txid.isEmpty, let address, !address.isEmpty else { return false }
        return paymentType == "onchain" && direction == "sent" && amountMsat == 0 && paymentId == txid
    }

    var isIncoming: Bool {
        direction == "received"
    }

    var isSettled: Bool {
        status == "completed"
    }

    var isFailed: Bool {
        status == "failed"
    }
}

/// The home "Payment received" banner and the payment row it describes, so the banner's text
/// and its tap stay on the same payment.
struct ReceivedPaymentBanner: Equatable {
    let message: String
    let paymentRowId: Int64

    /// The row a tap opens while `shownMessage` is on screen; nil once another status replaced it.
    func paymentRowId(showing shownMessage: String) -> Int64? {
        shownMessage == message ? paymentRowId : nil
    }

    /// Whether the banner, still on screen, describes a payment that has since failed.
    func isStale(showing shownMessage: String, row: PaymentRecord?) -> Bool {
        shownMessage == message && row?.isFailed == true
    }
}

struct PriceRecord: Codable, Identifiable {
    let id: Int64
    let price: Double
    let source: String?
    let timestamp: Int64

    var date: Date {
        Date(timeIntervalSince1970: TimeInterval(timestamp))
    }
}

struct DailyPriceRecord: Codable, Identifiable {
    var id: String { date }
    let date: String
    let open: Double
    let high: Double
    let low: Double
    let close: Double
    let volume: Double?
}

struct OnchainTxRecord: Codable, Identifiable {
    let id: Int64
    let txid: String
    let direction: String
    let amountSats: UInt64
    let address: String?
    let btcPrice: Double?
    let status: String
    let confirmations: UInt32
    let createdAt: Int64

    var date: Date {
        Date(timeIntervalSince1970: TimeInterval(createdAt))
    }
}

// MARK: - Trade Policies

/// Pure business rules for USD -> BTC conversion limits.
/// Enforces two-decimal down-rounding to eliminate floating-point overshoot above available balance.
enum BuyAmountPolicy {
    static func maximumUsd(_ balanceUsd: Double) -> Double {
        guard balanceUsd.isFinite, balanceUsd > 0.0 else { return 0.0 }
        let cents = floor(balanceUsd * 100.0 + 1e-9)
        return cents / 100.0
    }

    static func accepts(amountUsd: Double, balanceUsd: Double) -> Bool {
        guard amountUsd.isFinite, amountUsd > 0.0 else { return false }
        return amountUsd <= maximumUsd(balanceUsd)
    }
}
