@testable import StableChannels
import XCTest

final class PaymentTypeLabelTests: XCTestCase {
    func testEveryStoredTypeHasItsLabel() {
        let expected = [
            "stability": "Stability", "lightning": "Lightning", "splice_in": "Splice In", "splice_out": "Splice Out",
            "onchain": "Onchain", "channel_close": "Channel Close", "bolt12": "Bolt 12", "lnurl": "Lightning"
        ]
        for (type, label) in expected {
            XCTAssertEqual(PaymentTypeLabel.text(for: type, stabilityEnabled: true), label, type)
        }
    }

    func testWithoutStabilityAStabilityPaymentShowsAsLightning() {
        XCTAssertEqual(PaymentTypeLabel.text(for: "stability", stabilityEnabled: false), "Lightning")
        XCTAssertEqual(PaymentTypeLabel.text(for: "onchain", stabilityEnabled: false), "Onchain")
    }

    func testAnUnknownTypeShowsAsStored() {
        XCTAssertEqual(PaymentTypeLabel.text(for: "something_new", stabilityEnabled: true), "something_new")
    }

    func testAPaymentSaysWhichWayItWent() {
        XCTAssertEqual(PaymentRecord.fixture(direction: "received").directionLabel, "Received")
        XCTAssertEqual(PaymentRecord.fixture(direction: "sent").directionLabel, "Sent")
    }

    func testAConversionSaysWhichWayItWent() {
        XCTAssertEqual(TradeRecord.fixture(action: "buy").actionLabel, "USD → BTC")
        XCTAssertEqual(TradeRecord.fixture(action: "sell").actionLabel, "BTC → USD")
    }

    func testAnUnknownConversionShowsAsStored() {
        XCTAssertEqual(TradeRecord.fixture(action: "swap").actionLabel, "swap")
    }
}
