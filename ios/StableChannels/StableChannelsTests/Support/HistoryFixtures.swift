@testable import StableChannels

extension PaymentRecord {
    static func fixture(
        id: Int64 = 1,
        paymentId: String? = nil,
        type: String = "lightning",
        direction: String = "received",
        sats: UInt64 = 10000,
        amountUSD: Double? = nil,
        btcPrice: Double? = nil,
        status: String = "completed",
        createdAt: Int64 = 1_700_000_000,
        txid: String? = nil,
        address: String? = nil,
        confirmations: UInt32 = 0
    ) -> PaymentRecord {
        PaymentRecord(
            id: id, paymentId: paymentId, paymentType: type, direction: direction, amountMsat: sats * 1000,
            amountUSD: amountUSD, btcPrice: btcPrice, counterparty: nil, status: status, createdAt: createdAt,
            feeMsat: 0, txid: txid, address: address, confirmations: confirmations, txBlockHeight: nil
        )
    }
}

extension TradeRecord {
    static func fixture(status: String = "accepted", action: String = "buy", paymentId: String? = nil) -> TradeRecord {
        TradeRecord(
            id: 1, channelId: "channel", action: action, amountUSD: 1234.5, amountBTC: 0.012345, btcPrice: 100_000,
            feeUSD: 0.2, paymentId: paymentId, status: status, createdAt: 1_700_000_000
        )
    }
}
