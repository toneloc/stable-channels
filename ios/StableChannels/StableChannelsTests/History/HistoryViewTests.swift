import SwiftUI
import XCTest
@testable import StableChannels

@MainActor
final class HistoryViewTests: XCTestCase {
    private func show(_ view: some View, height: CGFloat = 1600) throws -> ScreenHost {
        let screen = try ScreenHost(view, height: height)
        addTeardownBlock { @MainActor in screen.close() }
        return screen
    }

    func testAConversionReadsTheSameInTheListAndOnItsPage() throws {
        let words = [
            "accepted": "Completed", "sent": "Pending", "fee_paid": "Awaiting result",
            "uncertain": "Result delayed", "send_failed": "Failed"
        ]
        for (stored, word) in words {
            let trade = TradeRecord.fixture(status: stored)

            for screen in try [show(TradeRowView(trade: trade)), show(TradeDetailView(trade: trade))] {
                XCTAssertTrue(screen.shows(word), "\(stored) reads:\n\(screen.text)")
                XCTAssertTrue(screen.shows(trade.amountUSD.usdFormatted), "\(stored) reads:\n\(screen.text)")
                XCTAssertFalse(screen.shows(stored.capitalized), "\(stored) reads:\n\(screen.text)")
            }
        }
    }

    func testTheListAndThePageAgreeOnWhichWayMoneyWent() throws {
        for (action, words) in ["buy": "USD → BTC", "sell": "BTC → USD"] {
            let trade = TradeRecord.fixture(action: action)
            for screen in try [show(TradeRowView(trade: trade)), show(TradeDetailView(trade: trade))] {
                XCTAssertTrue(screen.shows(words), "\(action) reads:\n\(screen.text)")
            }
        }
        let wallet = try HistoryDatabase(self)
        for (direction, word) in ["received": "Received", "sent": "Sent"] {
            let id = try wallet.addPayment(direction, direction: direction)
            let payment = try XCTUnwrap(wallet.appState.paymentQueries.payment(byId: id))
            let row = try show(PaymentRowView(payment: payment, displayPrice: 90000))
            let page = try show(PaymentDetailView(paymentId: id, displayPrice: 90000).environment(wallet.appState))
            page.waitUntilShown("Payment Details")

            XCTAssertTrue(row.shows(word), "\(direction) reads:\n\(row.text)")
            XCTAssertTrue(page.shows(word), "\(direction) reads:\n\(page.text)")
        }
    }

    func testAPaymentReadsTheSameInTheListAndOnItsPage() throws {
        let wallet = try HistoryDatabase(self)
        let cases: [(id: Int64, words: [String])] = try [
            (wallet.addPayment("failed", type: "splice_out", usd: 5, status: "expired"), ["Failed", "$5.00"]),
            (
                wallet.addPayment("open", type: "onchain", sats: 100_000, usd: nil, price: nil, status: "pending"),
                ["0/6 confirmed", "$90.00"]
            ),
            (
                wallet.addPayment("done", type: "onchain", sats: 100_000, usd: nil, price: 50000, confirmations: 6),
                ["Confirmed", "$50.00"]
            ),
            (wallet.addPayment("old", type: "lightning", sats: 100_000, usd: nil, price: nil), ["Completed", "$90.00"])
        ]
        for (id, words) in cases {
            let payment = try XCTUnwrap(wallet.appState.paymentQueries.payment(byId: id))
            let row = try show(PaymentRowView(payment: payment, displayPrice: 90000))
            let page = try show(PaymentDetailView(paymentId: id, displayPrice: 90000).environment(wallet.appState))
            page.waitUntilShown("Payment Details")

            for word in words {
                XCTAssertTrue(row.shows(word), "\(word) is missing from the row:\n\(row.text)")
                XCTAssertTrue(page.shows(word), "\(word) is missing from the page:\n\(page.text)")
            }
        }
    }

    func testThePagesShowEveryStoredFact() throws {
        let wallet = try HistoryDatabase(self)
        let id = try wallet.addPayment("pay-1", confirmations: 4321)
        try wallet.database.rawSQL.execute(
            "UPDATE payments SET fee_msat = 2000, txid = 'tx-1', address = 'address-1' WHERE id = ?",
            params: [.integer(id)]
        )
        let page = try show(PaymentDetailView(paymentId: id, displayPrice: 90000).environment(wallet.appState))
        page.waitUntilShown("Payment Details")
        let facts = [
            "Fee",
            "\(UInt64(2).btcSpacedFormatted) BTC",
            "Confirmations",
            "4321",
            "pay-1",
            "tx-1",
            "address-1"
        ]
        for fact in facts {
            XCTAssertTrue(page.shows(fact), "\(fact) is missing:\n\(page.text)")
        }

        let order = try show(TradeDetailView(trade: .fixture(paymentId: "order-1")))
        XCTAssertTrue(order.shows("order-1"), order.text)
    }

    func testADepositStaysInHistoryAfterManyStabilityPayments() throws {
        let wallet = try HistoryDatabase(self)
        try wallet.addPayment("deposit", type: "onchain", usd: 81.25, confirmations: 6)
        for number in 1 ... 60 {
            try wallet.addPayment("stability-\(number)", type: "stability", usd: 0.05)
        }
        let coordinator = PaymentDetailCoordinator()
        // Tall enough to build every row, because a list only builds the rows in view.
        let screen = try show(HistoryView().environment(wallet.appState).environment(coordinator), height: 6000)

        // Opening a payment switches History to its payments.
        coordinator.paymentId = 1

        screen.waitUntilShown("$81.25")
        XCTAssertTrue(screen.shows("$0.05"))
    }
}
