import XCTest
@testable import StableChannels

final class LspBackingPolicyTests: XCTestCase {
    /// 10,000 sats is $10 at $100k. After a 30% fall the LSP pays 3/7 of the stable amount, so $10 backs $23.33.
    func testTheLspSideBacksWhatItCouldPayAfterTheCoveredDrop() {
        XCTAssertEqual(LspBackingPolicy.maxBackedUSD(lspSpendableSats: 10_000, price: 100_000), 23.33, accuracy: 0.01)
        XCTAssertEqual(LspBackingPolicy.maxBackedUSD(lspSpendableSats: 0, price: 100_000), 0)
        XCTAssertEqual(LspBackingPolicy.maxBackedUSD(lspSpendableSats: 10_000, price: 0), 0)
    }

    func testHeadroomIsWhatIsLeftAboveTheCurrentPosition() {
        XCTAssertEqual(LspBackingPolicy.headroomCents(expectedUSD: 0, lspSpendableSats: 10_000, price: 100_000), 2_333)
        XCTAssertEqual(LspBackingPolicy.headroomCents(expectedUSD: 20, lspSpendableSats: 10_000, price: 100_000), 333)
        XCTAssertEqual(LspBackingPolicy.headroomCents(expectedUSD: 30, lspSpendableSats: 10_000, price: 100_000), 0)
        XCTAssertEqual(LspBackingPolicy.headroomCents(expectedUSD: 0, lspSpendableSats: 0, price: 100_000), 0)
    }

    func testReceiveMustFitTheLspSide() {
        XCTAssertFalse(LspBackingPolicy.allowsReceive(amountSats: 5_000, lspSpendableSats: 4_999))
        XCTAssertTrue(LspBackingPolicy.allowsReceive(amountSats: 5_000, lspSpendableSats: 5_000))
        XCTAssertFalse(LspBackingPolicy.allowsReceive(amountSats: 0, lspSpendableSats: 0))
    }

    func testSpendableRoundsMsatDown() {
        XCTAssertEqual(LspBackingPolicy.lspSpendableSats(inboundCapacityMsat: 1_999), 1)
    }

    func testSpendableReadsTheFirstReadyChannel() {
        let opening = ChannelSnapshot(ChannelDetailsFixture.channel(id: "c1", isReady: false, inboundSats: 9))
        let ready = ChannelSnapshot(ChannelDetailsFixture.channel(id: "c2", isReady: true, inboundSats: 7_000))
        XCTAssertEqual(LspBackingPolicy.lspSpendableSats(channels: [opening, ready]), 7_000)
        XCTAssertEqual(LspBackingPolicy.lspSpendableSats(channels: []), 0)
    }
}
