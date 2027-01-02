import Foundation

extension PaymentRecord {
    /// The stored dollar value. An onchain row without one is priced at its own rate, then at `fallbackPrice`.
    func displayUSD(fallbackPrice: Double) -> Double? {
        if let amountUSD {
            return amountUSD
        }
        guard isOnchainKind else { return nil }
        let price = BitcoinUnits.firstPositivePrice(btcPrice ?? 0, fallbackPrice)
        guard price > 0 else { return nil }
        return BitcoinUnits.usd(sats: amountSats, price: price)
    }
}
