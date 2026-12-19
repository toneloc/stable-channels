import XCTest
@testable import StableChannels

final class PriceCandlePolicyTests: XCTestCase {
    func testAcceptsExchangeTimestampTypes() {
        XCTAssertEqual(PriceCandlePolicy.timestamp(from: Int64(1_700_000_000)), 1_700_000_000)
        XCTAssertEqual(PriceCandlePolicy.timestamp(from: 1_700_000_000), 1_700_000_000)
        XCTAssertEqual(PriceCandlePolicy.timestamp(from: 1_700_000_000.0), 1_700_000_000)
    }

    func testRejectsTimestampsOutsideTheStorableRange() {
        XCTAssertNil(PriceCandlePolicy.timestamp(from: Int64(0)))
        XCTAssertNil(PriceCandlePolicy.timestamp(from: Int64(-1)))
        XCTAssertNil(PriceCandlePolicy.timestamp(from: Int64.max))
        XCTAssertNil(PriceCandlePolicy.timestamp(from: PriceCandlePolicy.latestTimestamp + 1))
        XCTAssertEqual(
            PriceCandlePolicy.timestamp(from: PriceCandlePolicy.latestTimestamp),
            PriceCandlePolicy.latestTimestamp
        )
    }

    func testRejectsDoublesThatDoNotFitInt64() {
        XCTAssertNil(PriceCandlePolicy.timestamp(from: 1e30))
        XCTAssertNil(PriceCandlePolicy.timestamp(from: Double.nan))
        XCTAssertNil(PriceCandlePolicy.timestamp(from: Double.infinity))
    }

    func testRejectsNonNumbers() {
        XCTAssertNil(PriceCandlePolicy.timestamp(from: "1700000000"))
    }
}
