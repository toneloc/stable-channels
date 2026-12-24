import XCTest
@testable import StableChannels

final class LspBackingPolicyTests: XCTestCase {
    /// The LSP side must hold at least 10% of the stable amount: 10,000 sats ($10 at $100k) backs up to $100.
    func testTheLspSideBacksTenTimesWhatItHolds() {
        XCTAssertEqual(LspBackingPolicy.maxBackedUSD(lspSpendableSats: 10_000, price: 100_000), 100, accuracy: 0.0001)
        XCTAssertEqual(LspBackingPolicy.maxBackedUSD(lspSpendableSats: 0, price: 100_000), 0)
        XCTAssertEqual(LspBackingPolicy.maxBackedUSD(lspSpendableSats: 10_000, price: 0), 0)
    }

    func testHeadroomIsWhatIsLeftAboveTheCurrentPosition() {
        XCTAssertEqual(
            LspBackingPolicy.maxGrossOrderCents(expectedUSD: 0, lspSpendableSats: 10_000, price: 100_000, feeRate: 0),
            10_000
        )
        XCTAssertEqual(
            LspBackingPolicy.maxGrossOrderCents(expectedUSD: 20, lspSpendableSats: 10_000, price: 100_000, feeRate: 0),
            8_000
        )
        XCTAssertEqual(
            LspBackingPolicy.maxGrossOrderCents(expectedUSD: 100, lspSpendableSats: 10_000, price: 100_000, feeRate: 0),
            0
        )
        XCTAssertEqual(
            LspBackingPolicy.maxGrossOrderCents(expectedUSD: 0, lspSpendableSats: 0, price: 100_000, feeRate: 0),
            0
        )
    }

    func testReceiveMustFitTheLspSide() {
        XCTAssertFalse(LspBackingPolicy.allowsReceive(amountSats: 5_000, lspSpendableSats: 4_999))
        XCTAssertTrue(LspBackingPolicy.allowsReceive(amountSats: 5_000, lspSpendableSats: 5_000))
        XCTAssertFalse(LspBackingPolicy.allowsReceive(amountSats: 0, lspSpendableSats: 0))
    }

    func testSpendableRoundsMsatDown() {
        XCTAssertEqual(LspBackingPolicy.lspSpendableSats(inboundCapacityMsat: 1_999), 1)
    }

    func testReceiveCapacityIsTheLargestReadyChannelNotTheFirst() {
        let empty = ChannelSnapshot(ChannelDetailsFixture.channel(id: "c1", inboundSats: 0))
        let funded = ChannelSnapshot(ChannelDetailsFixture.channel(id: "c2", inboundSats: 7_000))
        let smaller = ChannelSnapshot(ChannelDetailsFixture.channel(id: "c3", inboundSats: 3_000))
        let opening = ChannelSnapshot(ChannelDetailsFixture.channel(id: "c4", isReady: false, inboundSats: 9_000))
        XCTAssertEqual(LspBackingPolicy.receivableSats(channels: [empty, funded, smaller, opening]), 7_000)
        XCTAssertEqual(LspBackingPolicy.receivableSats(channels: [opening]), 0)
        XCTAssertEqual(LspBackingPolicy.receivableSats(channels: []), 0)
    }

    func testBackingReadsOnlyTheStableChannel() {
        let stable = ChannelSnapshot(ChannelDetailsFixture.channel(id: "stable", inboundSats: 0))
        let other = ChannelSnapshot(ChannelDetailsFixture.channel(id: "other", inboundSats: 7_000))
        XCTAssertEqual(LspBackingPolicy.backingSats(channels: [other, stable], stableChannelId: "stable"), 0)

        let funded = ChannelSnapshot(ChannelDetailsFixture.channel(id: "stable", inboundSats: 2_000))
        XCTAssertEqual(LspBackingPolicy.backingSats(channels: [other, funded], stableChannelId: "stable"), 2_000)
    }

    func testBackingIsZeroUntilTheStableChannelIsReady() {
        let opening = ChannelSnapshot(ChannelDetailsFixture.channel(id: "stable", isReady: false, inboundSats: 2_000))
        XCTAssertEqual(LspBackingPolicy.backingSats(channels: [opening], stableChannelId: "stable"), 0)
        XCTAssertEqual(LspBackingPolicy.backingSats(channels: [], stableChannelId: ""), 0)
    }

    func testLiquidityReadsReceiveFromAnyChannelAndBackingFromTheStableOne() {
        let stable = ChannelSnapshot(ChannelDetailsFixture.channel(id: "stable", inboundSats: 0))
        let other = ChannelSnapshot(ChannelDetailsFixture.channel(id: "other", inboundSats: 7_000))
        let liquidity = LspLiquidity(channels: [stable, other], stableChannelId: "stable")
        XCTAssertEqual(liquidity.receivableSats, 7_000)
        XCTAssertEqual(liquidity.backingSats, 0)
        XCTAssertTrue(liquidity.isLspSideUnfunded)
    }

    func testStableSidesReadOnlyTheReadyStableChannel() {
        let other = ChannelSnapshot(ChannelDetailsFixture.channel(
            id: "other",
            outboundSats: 20_000,
            inboundSats: 90_000
        ))
        let stable = ChannelSnapshot(ChannelDetailsFixture.channel(
            id: "stable",
            outboundSats: 30_000,
            inboundSats: 10_000
        ))
        let opening = ChannelSnapshot(ChannelDetailsFixture.channel(id: "stable", isReady: false, inboundSats: 2_000))
        let sides = ChannelSides(userSats: 30_000, providerSats: 10_000)

        XCTAssertEqual(LspBackingPolicy.stableSides(channels: [other, stable], stableChannelId: "stable"), sides)
        XCTAssertNil(LspBackingPolicy.stableSides(channels: [other, opening], stableChannelId: "stable"))
        XCTAssertNil(LspBackingPolicy.stableSides(channels: [], stableChannelId: ""))
        XCTAssertEqual(LspLiquidity(channels: [other, stable], stableChannelId: "stable").stableSides, sides)
        XCTAssertEqual(LspLiquidity(channels: [other, stable], stableChannelId: "stable").backingSats, 10_000)
    }

    func testUserShareIsNilForAnEmptyChannelAndSplitsOtherwise() throws {
        XCTAssertNil(ChannelSides(userSats: 0, providerSats: 0).userShare)
        XCTAssertEqual(try XCTUnwrap(ChannelSides(userSats: 0, providerSats: 10).userShare), 0)
        XCTAssertEqual(try XCTUnwrap(ChannelSides(userSats: 10, providerSats: 0).userShare), 1)
        XCTAssertEqual(try XCTUnwrap(ChannelSides(userSats: 30, providerSats: 10).userShare), 0.75, accuracy: 0.0001)
    }

    func testLiquidityIsFundedOnceTheStableChannelHasAnLspSide() {
        let stable = ChannelSnapshot(ChannelDetailsFixture.channel(id: "stable", inboundSats: 2_000))
        XCTAssertFalse(LspLiquidity(channels: [stable], stableChannelId: "stable").isLspSideUnfunded)
    }

    func testNoReadyChannelIsNotUnfunded() {
        let opening = ChannelSnapshot(ChannelDetailsFixture.channel(id: "stable", isReady: false, inboundSats: 0))
        XCTAssertFalse(LspLiquidity(channels: [opening], stableChannelId: "stable").isLspSideUnfunded)
        XCTAssertFalse(LspLiquidity(channels: [], stableChannelId: "").isLspSideUnfunded)
    }

    func testUnfundedNoteShowsOnlyWithStabilityAndNothingStabilized() {
        let stable = ChannelSnapshot(ChannelDetailsFixture.channel(id: "stable", inboundSats: 0))
        let liquidity = LspLiquidity(channels: [stable], stableChannelId: "stable")
        XCTAssertTrue(liquidity.showsUnfundedNote(stabilityShown: true, stableUSD: 0))
        XCTAssertFalse(liquidity.showsUnfundedNote(stabilityShown: false, stableUSD: 0))
        XCTAssertFalse(liquidity.showsUnfundedNote(stabilityShown: true, stableUSD: 25))

        let funded = ChannelSnapshot(ChannelDetailsFixture.channel(id: "stable", inboundSats: 2_000))
        XCTAssertFalse(LspLiquidity(channels: [funded], stableChannelId: "stable")
            .showsUnfundedNote(stabilityShown: true, stableUSD: 0))
    }

    func testIncreaseRefusalNamesWhyTheLspSideCannotBackIt() {
        XCTAssertEqual(
            LspBackingPolicy.increaseRefusal(
                currentUSD: 0,
                newExpectedUSD: 10,
                lspSpendableSats: 0,
                price: 100_000,
                feeRate: 0.01
            ),
            .lspSideUnfunded
        )
        XCTAssertEqual(
            LspBackingPolicy.increaseRefusal(
                currentUSD: 95,
                newExpectedUSD: 105,
                lspSpendableSats: 10_000,
                price: 100_000,
                feeRate: 0.01
            ),
            .exceedsLspBacking(505)
        )
        XCTAssertNil(
            LspBackingPolicy.increaseRefusal(
                currentUSD: 95,
                newExpectedUSD: 100,
                lspSpendableSats: 10_000,
                price: 100_000,
                feeRate: 0.01
            )
        )
    }

    func testMaxGrossOrderAddsTheFeeBackAndRoundsDown() {
        XCTAssertEqual(
            LspBackingPolicy
                .maxGrossOrderCents(expectedUSD: 95, lspSpendableSats: 10_000, price: 100_000, feeRate: 0.01),
            505
        )
        XCTAssertEqual(
            LspBackingPolicy.maxGrossOrderCents(expectedUSD: 0, lspSpendableSats: 1_000, price: 100_000, feeRate: 0.01),
            1_010
        )
        XCTAssertEqual(
            LspBackingPolicy
                .maxGrossOrderCents(expectedUSD: 100, lspSpendableSats: 10_000, price: 100_000, feeRate: 0.01),
            0
        )
        XCTAssertEqual(
            LspBackingPolicy.maxGrossOrderCents(expectedUSD: 0, lspSpendableSats: 10_000, price: 100_000, feeRate: 1),
            0
        )
    }

    func testLargestAcceptedOrderStepsDownAFewCentsAtMost() {
        XCTAssertEqual(LspBackingPolicy.largestAcceptedOrderCents(upTo: 500) { $0 <= 498 }, 498)
        XCTAssertEqual(LspBackingPolicy.largestAcceptedOrderCents(upTo: 500) { $0 <= 400 }, 0)
        XCTAssertEqual(LspBackingPolicy.largestAcceptedOrderCents(upTo: 1) { _ in false }, 0)
        XCTAssertEqual(LspBackingPolicy.largestAcceptedOrderCents(upTo: 0) { _ in true }, 0)
    }

    func testNetIsComputedTheWayTheTradeComputesIt() {
        let amount = 421.75
        XCTAssertEqual(LspBackingPolicy.netUSD(grossCents: 42_175, feeRate: 0.01), amount - amount * 0.01)
    }

    func testHeadroomTooLargeForCentsFailsClosed() {
        XCTAssertEqual(
            LspBackingPolicy.maxGrossOrderCents(expectedUSD: 0, lspSpendableSats: .max, price: 100_000, feeRate: 0),
            0
        )
    }
}
