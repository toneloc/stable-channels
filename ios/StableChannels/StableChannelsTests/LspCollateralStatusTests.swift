import XCTest
@testable import StableChannels

final class LspCollateralStatusTests: XCTestCase {
    func testFullyCollateralizedPositionIsHealthyWithFullRing() throws {
        // $50 stabilized, LSP holds 50,000 sats ($50 at $100k/BTC) => 100% healthy.
        let status = try XCTUnwrap(LspCollateralPolicy.evaluate(
            stabilizedUSD: 50,
            providerSats: 50_000,
            price: 100_000
        ))

        XCTAssertEqual(status.providerUSD, 50, accuracy: 0.0001)
        XCTAssertEqual(status.collateralRatio, 1.0, accuracy: 0.0001)
        XCTAssertEqual(status.ringProgress, 1.0, accuracy: 0.0001)
        XCTAssertEqual(status.collateralPercent, 100)
        XCTAssertEqual(status.health, .healthy)
    }

    func testHalfCollateralizedPositionIsCautionWithHalfRing() throws {
        // $50 stabilized, LSP holds $25 => 50% caution, ring half filled.
        let status = try XCTUnwrap(LspCollateralPolicy.evaluate(
            stabilizedUSD: 50,
            providerSats: 50_000,
            price: 50_000
        ))

        XCTAssertEqual(status.providerUSD, 25, accuracy: 0.0001)
        XCTAssertEqual(status.collateralRatio, 0.5, accuracy: 0.0001)
        XCTAssertEqual(status.ringProgress, 0.5, accuracy: 0.0001)
        XCTAssertEqual(status.collateralPercent, 50)
        XCTAssertEqual(status.health, .caution)
    }

    func testOverCollateralizedClampsRingToOneWhileKeepingRatioAndPercent() throws {
        // $40 stabilized, LSP holds $60 (60,000 sats at $100k) => 150% ratio, ring clamped at 1.0.
        let status = try XCTUnwrap(LspCollateralPolicy.evaluate(
            stabilizedUSD: 40,
            providerSats: 60_000,
            price: 100_000
        ))

        XCTAssertEqual(status.collateralRatio, 1.5, accuracy: 0.0001)
        XCTAssertEqual(status.ringProgress, 1.0, accuracy: 0.0001)
        XCTAssertEqual(status.collateralPercent, 150)
        XCTAssertEqual(status.health, .healthy)
    }

    func testDustStabilizedBalanceCapsThePercentInsteadOfOverflowing() throws {
        // $0.00000001 stabilized against 1 BTC ($100k) is a 1e12 ratio; the percent stops at the cap.
        let status = try XCTUnwrap(LspCollateralPolicy.evaluate(
            stabilizedUSD: 0.000_000_01,
            providerSats: 100_000_000,
            price: 100_000
        ))

        XCTAssertEqual(status.collateralPercent, LspCollateralPolicy.maxPercent)
        XCTAssertEqual(status.ringProgress, 1.0, accuracy: 0.0001)
        XCTAssertEqual(status.health, .healthy)
    }

    func testCriticallyLowAndZeroCollateralAreLow() throws {
        let low = try XCTUnwrap(LspCollateralPolicy.evaluate(
            stabilizedUSD: 100,
            providerSats: 10_000,
            price: 100_000
        ))
        XCTAssertEqual(low.collateralPercent, 10)
        XCTAssertEqual(low.ringProgress, 0.10, accuracy: 0.0001)
        XCTAssertEqual(low.health, .low)

        let empty = try XCTUnwrap(LspCollateralPolicy.evaluate(
            stabilizedUSD: 100,
            providerSats: 0,
            price: 100_000
        ))
        XCTAssertEqual(empty.collateralPercent, 0)
        XCTAssertEqual(empty.ringProgress, 0)
        XCTAssertEqual(empty.health, .low)
    }

    func testThresholdBoundaries() {
        XCTAssertEqual(LspCollateralPolicy.health(forRatio: 0.75), .healthy)
        XCTAssertEqual(LspCollateralPolicy.health(forRatio: 0.7499), .caution)
        XCTAssertEqual(LspCollateralPolicy.health(forRatio: 0.25), .caution)
        XCTAssertEqual(LspCollateralPolicy.health(forRatio: 0.2499), .low)
        XCTAssertEqual(LspCollateralPolicy.health(forRatio: .nan), .low)
        XCTAssertEqual(LspCollateralPolicy.health(forRatio: -0.1), .low)
    }

    func testReturnsNilWhenUnstabilizedUnpricedDisabledOrNoReadyStableChannel() {
        let sides = ChannelSides(userSats: 50_000, providerSats: 50_000)

        XCTAssertNil(LspCollateralPolicy.evaluate(sides: sides, stabilizedUSD: 0, price: 100_000, stabilityShown: true))
        XCTAssertNil(LspCollateralPolicy.evaluate(sides: sides, stabilizedUSD: 50, price: 0, stabilityShown: true))
        XCTAssertNil(LspCollateralPolicy.evaluate(sides: sides, stabilizedUSD: 50, price: .nan, stabilityShown: true))
        XCTAssertNil(LspCollateralPolicy.evaluate(
            sides: sides, stabilizedUSD: 50, price: 100_000, stabilityShown: false
        ))
        XCTAssertNil(LspCollateralPolicy.evaluate(sides: nil, stabilizedUSD: 50, price: 100_000, stabilityShown: true))
    }

    func testEvaluateReadsTheProviderSideOfTheStableChannel() throws {
        let status = try XCTUnwrap(LspCollateralPolicy.evaluate(
            sides: ChannelSides(userSats: 90_000, providerSats: 40_000),
            stabilizedUSD: 40,
            price: 100_000,
            stabilityShown: true
        ))

        XCTAssertEqual(status.providerUSD, 40, accuracy: 0.0001)
        XCTAssertEqual(status.collateralPercent, 100)
        XCTAssertEqual(status.health, .healthy)
    }

    @MainActor
    func testAppStateCollateralStatusReadsTheReadyStableChannelAndBookedOrSpotPrice() throws {
        let appState = AppState()
        appState.priceService.setPriceForTesting(100_000)
        appState.stableChannel = StableChannel.default
        appState.stableChannel.userChannelId = "stable-1"
        appState.stableChannel.expectedUSD = USD(amount: 40)
        appState.concreteNodeService.channelsOverride = [
            ChannelDetailsFixture.channel(id: "other", outboundSats: 10_000, inboundSats: 90_000),
            ChannelDetailsFixture.channel(id: "stable-1", outboundSats: 60_000, inboundSats: 40_000)
        ]

        let status = try XCTUnwrap(appState.lspCollateralStatus)
        XCTAssertEqual(status.providerUSD, 40, accuracy: 0.0001)
        XCTAssertEqual(status.collateralPercent, 100)
        XCTAssertEqual(status.health, .healthy)
        XCTAssertEqual(appState.lspLiquidity.stableSides, ChannelSides(userSats: 60_000, providerSats: 40_000))
    }

    /// Home and Stable Position read this one value, so their Backing and Native rows always match.
    @MainActor
    func testAppStateChannelAllocationSplitsTheBalanceByRecordedBacking() {
        let appState = AppState()
        appState.priceService.setPriceForTesting(100_000)
        appState.stableChannel = StableChannel.default
        appState.stableChannel.expectedUSD = USD(amount: 40)
        appState.lightningBalanceSats = 100_000

        appState.stableChannel.backingSats = 40_000
        XCTAssertEqual(appState.channelAllocation.stableSats, 40_000)
        XCTAssertEqual(appState.channelAllocation.nativeSats, 60_000)

        // Backing above the balance is capped, so the two rows never add up to more than the channel.
        appState.stableChannel.backingSats = 150_000
        XCTAssertEqual(appState.channelAllocation.stableSats, 100_000)
        XCTAssertEqual(appState.channelAllocation.nativeSats, 0)

        // A recorded zero stays zero instead of falling back to the USD estimate.
        appState.stableChannel.backingSats = 0
        XCTAssertEqual(appState.channelAllocation.stableSats, 0)
        XCTAssertEqual(appState.channelAllocation.nativeSats, 100_000)
    }

    /// With no live spot price the ring falls back to the channel's booked price instead of going blank.
    @MainActor
    func testAppStateCollateralStatusFallsBackToTheBookedPriceWithoutASpotPrice() throws {
        let appState = AppState()
        appState.priceService.setPriceForTesting(0)
        appState.stableChannel = StableChannel.default
        appState.stableChannel.userChannelId = "stable-1"
        appState.stableChannel.expectedUSD = USD(amount: 40)
        appState.stableChannel.latestPrice = 50_000
        appState.concreteNodeService.channelsOverride = [
            ChannelDetailsFixture.channel(id: "stable-1", outboundSats: 60_000, inboundSats: 40_000)
        ]

        // 40,000 sats at the booked $50,000 is $20 against $40 stabilized.
        let status = try XCTUnwrap(appState.lspCollateralStatus)
        XCTAssertEqual(status.providerUSD, 20, accuracy: 0.0001)
        XCTAssertEqual(status.collateralPercent, 50)
        XCTAssertEqual(status.health, .caution)
    }
}
