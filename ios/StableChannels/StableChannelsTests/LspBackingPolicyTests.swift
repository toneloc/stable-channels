import XCTest
@testable import StableChannels

final class LspBackingPolicyTests: XCTestCase {
    func testStabilityIncreaseNeedsTheMinimumOnTheLspSide() {
        XCTAssertFalse(LspBackingPolicy.allowsStabilityIncrease(lspSpendableSats: 0))
        XCTAssertFalse(LspBackingPolicy
            .allowsStabilityIncrease(lspSpendableSats: LspBackingPolicy.minLspSpendableSats - 1))
        XCTAssertTrue(LspBackingPolicy.allowsStabilityIncrease(lspSpendableSats: LspBackingPolicy.minLspSpendableSats))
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
