import XCTest
@testable import StableChannels

@MainActor
final class HistoryPaymentsTests: XCTestCase {
    private func ids(_ wallet: HistoryDatabase, limit: Int) throws -> [String?] {
        try wallet.appState.paymentQueries.historyPayments(limit: limit).map(\.paymentId)
    }

    func testStabilityPaymentsPushNoOtherPaymentOut() throws {
        let wallet = try HistoryDatabase(self)
        try wallet.addPayment("deposit", type: "onchain")
        try wallet.addPayment("s1", type: "stability")
        try wallet.addPayment("send", direction: "sent")
        try wallet.addPayment("s2", type: "stability")
        try wallet.addPayment("s3", type: "stability")

        XCTAssertEqual(try ids(wallet, limit: 2), ["s3", "s2", "send", "deposit"])
        XCTAssertEqual(try ids(wallet, limit: 1), ["s3", "send"])
        XCTAssertEqual(
            try ids(wallet, limit: 10),
            ["s3", "s2", "send", "s1", "deposit"],
            "Newest first, both kinds mixed"
        )
    }

    func testRowsThatAreNotPaymentsStayOut() throws {
        let wallet = try HistoryDatabase(self)
        try wallet.addPayment("dust", sats: 0)
        let placeholder = try wallet.addPayment("placeholder", type: "stability")
        try wallet.database.rawSQL.execute(
            "UPDATE payments SET is_placeholder = 1 WHERE id = ?", params: [.integer(placeholder)]
        )
        XCTAssertEqual(try ids(wallet, limit: 10), [])
    }

    func testAPlaceholderShowsOnceItsPaymentIsRecorded() throws {
        let wallet = try HistoryDatabase(self)
        let repo = wallet.database.paymentRepo
        try repo.updatePaymentStatus(paymentId: "late", status: "completed", feeMsat: 1000)
        XCTAssertEqual(try ids(wallet, limit: 10), [])

        _ = try repo.recordPayment(
            paymentId: "late", paymentType: "lightning", direction: "sent", amountMsat: 42_000_000,
            amountUSD: 42, btcPrice: 100_000, counterparty: nil, status: "completed"
        )
        XCTAssertEqual(try ids(wallet, limit: 10), ["late"])
    }

    func testConversionsAreNewestFirstUpToTheLimit() throws {
        let wallet = try HistoryDatabase(self)
        for id in ["first", "second", "third"] {
            try wallet.addConversion(paymentId: id)
        }
        let queries = wallet.appState.paymentQueries
        XCTAssertEqual(try queries.recentTrades(limit: 2).map(\.paymentId), ["third", "second"])
        XCTAssertEqual(try queries.recentTrades(limit: 10).map(\.paymentId), ["third", "second", "first"])
    }

    func testWithoutADatabaseBothReadsFail() {
        let queries = PaymentQueries(databaseService: nil)
        XCTAssertThrowsError(try queries.historyPayments(limit: 10))
        XCTAssertThrowsError(try queries.recentTrades(limit: 10))
    }
}
