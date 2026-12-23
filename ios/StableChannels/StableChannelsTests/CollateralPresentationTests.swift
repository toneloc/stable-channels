import XCTest
@testable import StableChannels

final class CollateralPresentationTests: XCTestCase {
    /// $1,000 stabilized at $100,000/BTC, so 10,000 provider sats are 1%.
    private func status(providerSats: UInt64, stabilizedUSD: Double = 1_000) throws -> LspCollateralStatus {
        try XCTUnwrap(LspCollateralPolicy.evaluate(
            stabilizedUSD: stabilizedUSD,
            providerSats: providerSats,
            price: 100_000
        ))
    }

    // MARK: - Health and status text

    func testEachHealthTierHasItsOwnLabel() {
        XCTAssertEqual(LspCollateralHealth.healthy.label, "Healthy")
        XCTAssertEqual(LspCollateralHealth.caution.label, "Caution")
        XCTAssertEqual(LspCollateralHealth.low.label, "Low")
    }

    func testStatusTextNamesThePercentTheDollarsAndTheTier() throws {
        let caution = try status(providerSats: 500_000)

        XCTAssertEqual(caution.percentText, "50%")
        XCTAssertEqual(
            caution.coverageText,
            "\(USD(amount: 500).formatted) provider backing for \(USD(amount: 1_000).formatted) stabilized"
        )
        XCTAssertEqual(caution.accessibilityValue, "50 percent, Caution")
    }

    /// Healthy starts at 75%, so its guidance must not claim the provider covers everything.
    func testHealthyGuidanceDoesNotClaimFullCoverageBelowOneHundredPercent() throws {
        let healthyButShort = try status(providerSats: 750_000)

        XCTAssertEqual(healthyButShort.health, .healthy)
        XCTAssertLessThan(healthyButShort.providerUSD, healthyButShort.stabilizedUSD)
        XCTAssertTrue(healthyButShort.guidanceText.contains("most or all"))
    }

    func testEachTierGetsDifferentGuidance() throws {
        let texts = try [1_000_000, 500_000, 150_000].map { try status(providerSats: $0).guidanceText }

        XCTAssertEqual(Set(texts).count, 3)
        XCTAssertTrue(texts[1].contains("moderate"))
        XCTAssertTrue(texts[2].contains("low"))
    }

    // MARK: - Provider coverage section

    func testCoverageIsActiveWhenThereIsAStatus() throws {
        let healthy = try status(providerSats: 1_000_000)
        let coverage = CollateralCoverage(status: healthy, stabilizedUSD: 1_000)

        XCTAssertEqual(coverage, .active(healthy))
        XCTAssertEqual(coverage.status, healthy)
        XCTAssertEqual(coverage.headline, "Healthy")
        XCTAssertEqual(coverage.detail, healthy.coverageText)
        XCTAssertEqual(coverage.footer, healthy.guidanceText)
    }

    /// Before the channel loads the user still holds stabilized USD, so the screen must not say they hold none.
    func testCoverageIsUnavailableWhileStabilizedUSDHasNoReadyChannel() {
        let coverage = CollateralCoverage(status: nil, stabilizedUSD: 40)

        XCTAssertEqual(coverage, .unavailable)
        XCTAssertNil(coverage.status)
        XCTAssertNil(coverage.detail)
        XCTAssertEqual(coverage.headline, "Coverage unavailable right now")
        XCTAssertFalse(coverage.headline.contains("No stabilized"))
        XCTAssertFalse(coverage.footer.contains("Stabilize part"))
    }

    func testCoverageSaysNotStabilizedOnlyWhenNothingIsStabilized() {
        for stabilized in [0.0, -1.0] {
            let coverage = CollateralCoverage(status: nil, stabilizedUSD: stabilized)

            XCTAssertEqual(coverage, .notStabilized)
            XCTAssertNil(coverage.detail)
            XCTAssertEqual(coverage.headline, "No stabilized USD balance yet")
            XCTAssertEqual(coverage.footer, "Stabilize part of your channel balance to track provider collateral.")
        }
    }

    // MARK: - Ring

    func testRingHoleIsWiderWhenItHoldsThePercent() {
        XCTAssertEqual(CollateralRingContent(status: nil, showsPercent: true, animatesIn: false).innerFraction, 0.54)
        XCTAssertEqual(CollateralRingContent(status: nil, showsPercent: false, animatesIn: false).innerFraction, 0.44)
    }

    func testRingCenterShowsThePercentOrADashWithoutAStatus() throws {
        let healthy = try status(providerSats: 1_000_000)

        XCTAssertEqual(CollateralRingContent(status: healthy, showsPercent: true, animatesIn: false).centerText, "100%")
        XCTAssertEqual(CollateralRingContent(status: nil, showsPercent: true, animatesIn: false).centerText, "\u{2014}")
    }

    func testRingAccessibilityValueSaysNotActiveWithoutAStatus() throws {
        let low = try status(providerSats: 150_000)

        XCTAssertEqual(
            CollateralRingContent(status: low, showsPercent: false, animatesIn: false).accessibilityValue,
            "15 percent, Low"
        )
        XCTAssertEqual(
            CollateralRingContent(status: nil, showsPercent: false, animatesIn: false).accessibilityValue,
            "Not active"
        )
    }

    func testRingThatSweepsInStartsEmptyUntilItAppears() throws {
        let caution = try status(providerSats: 500_000)
        let sweeping = CollateralRingContent(status: caution, showsPercent: true, animatesIn: true)
        let still = CollateralRingContent(status: caution, showsPercent: false, animatesIn: false)

        XCTAssertEqual(sweeping.fillProgress(hasAppeared: false), 0)
        XCTAssertEqual(sweeping.fillProgress(hasAppeared: true), 0.5, accuracy: 0.0001)
        XCTAssertEqual(still.fillProgress(hasAppeared: false), 0.5, accuracy: 0.0001)
        XCTAssertEqual(
            CollateralRingContent(status: nil, showsPercent: true, animatesIn: true).fillProgress(hasAppeared: true),
            0
        )
    }

    // MARK: - Liquidity bar

    func testLiquiditySplitLeavesAGapOnlyWhenBothSidesHoldSomething() {
        let split = ChannelLiquidityLayout(totalWidth: 102, userShare: 0.25)
        XCTAssertEqual(split.gap, 2)
        XCTAssertEqual(split.userWidth, 25, accuracy: 0.0001)
        XCTAssertEqual(split.providerWidth, 75, accuracy: 0.0001)

        let allUser = ChannelLiquidityLayout(totalWidth: 100, userShare: 1)
        XCTAssertEqual(allUser.gap, 0)
        XCTAssertEqual(allUser.userWidth, 100)
        XCTAssertEqual(allUser.providerWidth, 0)

        let allProvider = ChannelLiquidityLayout(totalWidth: 100, userShare: 0)
        XCTAssertEqual(allProvider, ChannelLiquidityLayout(totalWidth: 100, userShare: -0.5))
        XCTAssertEqual(allProvider.userWidth, 0)
        XCTAssertEqual(allProvider.providerWidth, 100)
    }

    func testLiquiditySplitNeverGoesNegativeOrPastTheBar() {
        let tiny = ChannelLiquidityLayout(totalWidth: 1, userShare: 0.5)
        XCTAssertEqual(tiny.userWidth, 0)
        XCTAssertEqual(tiny.providerWidth, 0)

        let overfull = ChannelLiquidityLayout(totalWidth: 100, userShare: 1.5)
        XCTAssertEqual(overfull.userWidth, 100)
        XCTAssertEqual(overfull.providerWidth, 0)
    }

    func testLiquiditySideShowsUSDOnlyOnceThereIsAPrice() {
        XCTAssertEqual(ChannelLiquidityLayout.usdText(sats: 50_000, price: 100_000), "$50.00")
        XCTAssertNil(ChannelLiquidityLayout.usdText(sats: 50_000, price: 0))
        XCTAssertNil(ChannelLiquidityLayout.usdText(sats: 50_000, price: -1))
    }

    // MARK: - Home balance labels

    func testBalanceLabelsShowDollarsOrBitcoinForBothSides() {
        let allocation = ChannelAllocation(stableUSD: 40, lightningBalanceSats: 100_000, btcPrice: 100_000)

        XCTAssertEqual(
            BalanceLabelContent.stable(allocation: allocation, stableUSD: 40, showBTC: false),
            BalanceLabelContent(text: 40.0.usdFormatted, value: 40)
        )
        XCTAssertEqual(
            BalanceLabelContent.stable(allocation: allocation, stableUSD: 40, showBTC: true),
            BalanceLabelContent(
                text: "\(allocation.stableSats.btcSpacedFormatted) BTC",
                value: Double(allocation.stableSats)
            )
        )
        XCTAssertEqual(
            BalanceLabelContent.native(allocation: allocation, showBTC: false),
            BalanceLabelContent(text: allocation.nativeUSD.usdFormatted, value: allocation.nativeUSD)
        )
        XCTAssertEqual(
            BalanceLabelContent.native(allocation: allocation, showBTC: true),
            BalanceLabelContent(
                text: "\(allocation.nativeSats.btcSpacedFormatted) BTC",
                value: Double(allocation.nativeSats)
            )
        )
        XCTAssertEqual(allocation.stableSats + allocation.nativeSats, 100_000)
    }

    // MARK: - Peg status

    func testEachPegActionHasItsOwnLabel() {
        let labels: [StabilityService.StabilityAction: String] = [
            .stable: "On peg", .pay: "Settling", .checkOnly: "Checking", .highRiskNoAction: "Paused"
        ]
        for (action, label) in labels {
            XCTAssertEqual(action.pegLabel, label)
        }
    }

    func testPegTextShowsTheLabelAndTwoDecimalDistanceFromPar() {
        let result = StabilityService.StabilityCheckResult(
            action: .pay, percentFromPar: 0.4249, stableUSDValue: 0, targetUSD: 0, dollarsFromPar: 0
        )

        XCTAssertEqual(result.pegText, "Settling \u{00B7} 0.42%")
    }
}
