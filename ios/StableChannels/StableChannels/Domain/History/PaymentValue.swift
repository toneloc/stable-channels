import Foundation

extension PaymentRecord {
    /// The stored dollar value, else the value at the payment's own price, else at `fallbackPrice`.
    func displayUSD(fallbackPrice: Double) -> Double? {
        if let amountUSD, amountUSD.isFinite {
            return amountUSD
        }
        let price = BitcoinUnits.firstPositivePrice(btcPrice ?? 0, fallbackPrice)
        guard price > 0 else { return nil }
        return BitcoinUnits.usd(sats: amountSats, price: price)
    }
}
