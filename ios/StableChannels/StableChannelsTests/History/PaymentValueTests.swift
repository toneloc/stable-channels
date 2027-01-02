import XCTest
@testable import StableChannels

final class PaymentValueTests: XCTestCase {
    private let onchainKinds = ["onchain", "splice_in", "splice_out", "channel_close"]

    func testAStoredDollarValueWinsOverEveryPriceEvenWhenItIsZero() {
        for type in ["lightning", "onchain"] {
            let zero = PaymentRecord.fixture(type: type, sats: 100_000, amountUSD: 0, btcPrice: 50000)
            XCTAssertEqual(zero.displayUSD(fallbackPrice: 90000), 0, type)
        }
    }

    func testOtherKindsWithoutADollarValueHaveNone() {
        for type in ["lightning", "stability", "bolt12", "something_new"] {
            let payment = PaymentRecord.fixture(type: type, sats: 12345, btcPrice: 50000)
            XCTAssertNil(payment.displayUSD(fallbackPrice: 90000), type)
        }
    }

    func testAnOnchainPaymentUsesItsOwnPriceThenTheCurrentOne() throws {
        for type in onchainKinds {
            let priced = PaymentRecord.fixture(type: type, sats: 100_000, btcPrice: 50000)
            XCTAssertEqual(try XCTUnwrap(priced.displayUSD(fallbackPrice: 90000)), 50, accuracy: 0.001, type)
            let unpriced = PaymentRecord.fixture(type: type, sats: 100_000)
            XCTAssertEqual(try XCTUnwrap(unpriced.displayUSD(fallbackPrice: 90000)), 90, accuracy: 0.001, type)
        }
    }

    func testAPriceThatCannotBeRealIsSkipped() throws {
        for bad in [0, -1, .nan, .infinity] as [Double] {
            let badPrice = PaymentRecord.fixture(type: "onchain", sats: 100_000, btcPrice: bad)
            XCTAssertEqual(try XCTUnwrap(badPrice.displayUSD(fallbackPrice: 90000)), 90, accuracy: 0.001, "\(bad)")
            XCTAssertNil(badPrice.displayUSD(fallbackPrice: bad), "\(bad)")
        }
    }
}
