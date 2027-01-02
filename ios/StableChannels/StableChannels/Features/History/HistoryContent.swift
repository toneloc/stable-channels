import Foundation

/// Keeps the last good snapshot and independent network/database errors.
struct HistoryContent {
    private(set) var trades: [TradeRecord] = []
    private(set) var payments: [PaymentRecord] = []
    var networkError: String?
    private(set) var loadError: String?
    var errorMessage: String? { loadError ?? networkError }

    /// Every result replaces the network error; only a clean result clears it.
    mutating func apply(refreshResult: ConfirmationRefreshResult?) {
        networkError = refreshResult?.errorMessage
    }

    mutating func clearErrors() {
        networkError = nil
        loadError = nil
    }

    mutating func reload(
        loadTrades: () throws -> [TradeRecord],
        loadPayments: () throws -> [PaymentRecord]
    ) {
        do {
            let newTrades = try loadTrades()
            let newPayments = try loadPayments()
            trades = newTrades
            payments = newPayments
            loadError = nil
        } catch {
            loadError = ConfirmationRefreshResult.databaseUnavailable.errorMessage
        }
    }
}
