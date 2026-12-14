import Foundation

// MARK: - Bitcoin

struct Bitcoin: Codable, Equatable {
    var sats: UInt64

    static let zero = Bitcoin(sats: 0)

    static func fromSats(_ sats: UInt64) -> Bitcoin {
        Bitcoin(sats: sats)
    }

    static func fromBTC(_ btc: Double) -> Bitcoin {
        guard btc > 0, btc.isFinite else { return Bitcoin(sats: 0) }
        let sats = btc * BitcoinUnits.satsPerBTC
        guard !sats.isNaN, !sats.isInfinite, sats >= 0 else { return Bitcoin(sats: 0) }
        let clamped = min(sats.rounded(), Double(UInt64.max))
        return Bitcoin(sats: UInt64(clamped))
    }

    func toBTC() -> Double {
        Double(sats) / BitcoinUnits.satsPerBTC
    }

    static func fromUSD(_ usd: USD, price: Double) -> Bitcoin {
        guard price > 0, price.isFinite, usd.amount > 0, usd.amount.isFinite else {
            return Bitcoin(sats: 0)
        }
        let btc = usd.amount / price
        return Bitcoin.fromBTC(btc)
    }

    var formatted: String {
        "\(sats.btcSpacedFormatted) BTC"
    }
}

// MARK: - USD

struct USD: Codable, Equatable {
    var amount: Double

    static let zero = USD(amount: 0.0)

    static func fromBitcoin(_ btc: Bitcoin, price: Double) -> USD {
        USD(amount: btc.toBTC() * price)
    }

    func toMsats(price: Double) -> UInt64 {
        guard price > 0 else { return 0 }
        let btcValue = amount / price
        let sats = btcValue * BitcoinUnits.satsPerBTC
        let millisats = sats * 1000.0
        guard !millisats.isNaN, !millisats.isInfinite, millisats >= 0 else { return 0 }
        let rounded = abs(millisats).rounded(.down)
        guard rounded < Double(UInt64.max) else { return UInt64.max }
        return UInt64(rounded)
    }

    var formatted: String {
        String(format: "$%.2f", amount)
    }
}

// MARK: - StableChannel

struct StableChannel: Codable, Equatable {
    var channelId: String // ldk-node ChannelId is a String in Swift bindings
    var userChannelId: String // ldk-node UserChannelId is a String in Swift bindings
    var isStableReceiver: Bool
    var counterparty: String // hex-encoded pubkey (ldk-node PublicKey = String)
    var expectedUSD: USD
    var expectedBTC: Bitcoin
    var stableReceiverBTC: Bitcoin
    var stableProviderBTC: Bitcoin
    var stableReceiverUSD: USD
    var stableProviderUSD: USD
    var riskLevel: Int32
    var timestamp: Int64
    var formattedDatetime: String
    var paymentMade: Bool
    var scDir: String
    var latestPrice: Double
    var prices: String
    var onchainBTC: Bitcoin
    var onchainUSD: USD
    var note: String?
    var nativeChannelBTC: Bitcoin
    var backingSats: UInt64
    var nativeSats: UInt64
    var lastStabilityPayment: Int64

    static let `default` = StableChannel(
        channelId: "",
        userChannelId: "",
        isStableReceiver: true,
        counterparty: Constants.defaultLSPPubkey,
        expectedUSD: .zero,
        expectedBTC: .zero,
        stableReceiverBTC: .zero,
        stableProviderBTC: .zero,
        stableReceiverUSD: .zero,
        stableProviderUSD: .zero,
        riskLevel: 0,
        timestamp: Int64(Date().timeIntervalSince1970),
        formattedDatetime: "",
        paymentMade: false,
        scDir: ".data",
        latestPrice: 0.0,
        prices: "",
        onchainBTC: .zero,
        onchainUSD: .zero,
        note: nil,
        nativeChannelBTC: .zero,
        backingSats: 0,
        nativeSats: 0,
        lastStabilityPayment: 0
    )

    /// Receiver sats not backing the stable position.
    var unbackedReceiverSats: UInt64 {
        StabilizationPolicy.unbackedSats(receiverSats: stableReceiverBTC.sats, backingSats: backingSats)
    }
}

// MARK: - Domain Errors

enum StabilitySpendError: LocalizedError, Equatable {
    case surplusSettling(owedUSD: Double)

    var errorDescription: String? {
        switch self {
        case .surplusSettling(let owedUSD):
            return StabilitySurface.current.surplusSettlingMessage(owedUSD: owedUSD)
        }
    }
}

enum SpliceOperationError: LocalizedError, Equatable {
    case inProgress
    case databaseUnavailable
    case persistenceFailed(underlyingDescription: String?)

    var errorDescription: String? {
        switch self {
        case .inProgress:
            return "A splice is already in progress — try again shortly"
        case .databaseUnavailable:
            return "Payment history is unavailable — splice not started"
        case .persistenceFailed:
            return "Could not save pending splice — splice not started"
        }
    }
}

/// The parts of a live channel the stable books read, decoupled from the node SDK.
extension StableChannel {
    /// Its channel closed: no channel and no position are left.
    mutating func forgetChannel() {
        expectedUSD = .zero
        backingSats = 0
        nativeSats = 0
        nativeChannelBTC = .zero
        stableReceiverBTC = .zero
        stableReceiverUSD = .zero
        channelId = ""
        userChannelId = ""
    }
}

struct ChannelSnapshot: Equatable {
    let userChannelId: String
    let channelId: String
    let counterpartyNodeId: String
    let isChannelReady: Bool
    let outboundCapacityMsat: UInt64
    let unspendablePunishmentReserve: UInt64?
    let channelValueSats: UInt64
    var confirmations: UInt32?
    var confirmationsRequired: UInt32?
    var inboundCapacityMsat: UInt64 = 0
    var isOutbound = false
    /// Nil until the funding transaction is known.
    var fundingTxid: String?
    /// A shutdown was sent or received: the channel is closing.
    var isClosing = false
}

extension ChannelSnapshot {
    /// The stable channel once it is ready; nil while it opens or after it closes.
    static func readyStable(in channels: [ChannelSnapshot], userChannelId: String) -> ChannelSnapshot? {
        channels.first(where: { $0.userChannelId == userChannelId && $0.isChannelReady })
    }
}
