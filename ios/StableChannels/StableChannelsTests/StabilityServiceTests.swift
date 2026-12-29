import XCTest
import LDKNode
@testable import StableChannels

final class StabilityServiceTests: XCTestCase {
    // MARK: - Helper

    private func testSC(expectedUSD: Double, price: Double, receiverSats: UInt64) -> StableChannel {
        let backing: UInt64 = price > 0
            ? UInt64(round(expectedUSD / price * 100_000_000.0))
            : 0
        var sc = StableChannel.default
        sc.expectedUSD = USD(amount: expectedUSD)
        sc.backingSats = backing
        sc.latestPrice = price
        sc.stableReceiverBTC = Bitcoin(sats: receiverSats)
        sc.isStableReceiver = true
        return sc
    }

    // MARK: - reconcileOutgoing

    func testOutgoingNoStablePosition() {
        var sc = testSC(expectedUSD: 0.0, price: 100_000.0, receiverSats: 500_000)
        XCTAssertNil(StabilityService.reconcileOutgoing(&sc, price: 100_000.0))
    }

    func testOutgoingCoveredByNative() {
        var sc = testSC(expectedUSD: 500.0, price: 100_000.0, receiverSats: 800_000)
        XCTAssertNil(StabilityService.reconcileOutgoing(&sc, price: 100_000.0))
        XCTAssertEqual(sc.expectedUSD.amount, 500.0)
    }

    func testOutgoingEatsIntoStable() throws {
        var sc = testSC(expectedUSD: 1000.0, price: 100_000.0, receiverSats: 900_000)
        let deducted = StabilityService.reconcileOutgoing(&sc, price: 100_000.0)
        XCTAssertNotNil(deducted)
        XCTAssertEqual(try XCTUnwrap(deducted), 100.0, accuracy: 0.01)
        XCTAssertEqual(sc.expectedUSD.amount, 900.0, accuracy: 0.01)
        let expectedBacking = UInt64(round(900.0 / 100_000.0 * 100_000_000.0))
        XCTAssertEqual(sc.backingSats, expectedBacking)
    }

    func testReconcileOutgoingIsIdempotentBelowPar() throws {
        var sc = StableChannel.default
        sc.expectedUSD = USD(amount: 100.0)
        sc.backingSats = 90_000
        sc.stableReceiverBTC = Bitcoin(sats: 82_000)
        sc.isStableReceiver = true

        let deducted = try XCTUnwrap(StabilityService.reconcileOutgoing(&sc, price: 100_000.0))
        XCTAssertEqual(deducted, 8.0, accuracy: 0.0001)
        XCTAssertEqual(sc.expectedUSD.amount, 92.0, accuracy: 0.0001)
        XCTAssertEqual(sc.backingSats, 82_000)

        let deductedAgain = StabilityService.reconcileOutgoing(&sc, price: 100_000.0)
        XCTAssertNil(deductedAgain)
        XCTAssertEqual(sc.expectedUSD.amount, 92.0, accuracy: 0.0001)
        XCTAssertEqual(sc.backingSats, 82_000)
    }

    func testReconcileOutgoingPreservesBackingAtZeroBoundary() throws {
        var sc = StableChannel.default
        sc.expectedUSD = USD(amount: 10.0)
        sc.backingSats = 20_000
        sc.stableReceiverBTC = Bitcoin(sats: 5_000)
        sc.isStableReceiver = true

        // Overflow is 15_000 sats = $15, but target is only $10. Report the target drop only.
        let deducted = try XCTUnwrap(StabilityService.reconcileOutgoing(&sc, price: 100_000.0))
        XCTAssertEqual(deducted, 10.0, accuracy: 0.0001)
        XCTAssertEqual(sc.expectedUSD.amount, 0.0, accuracy: 0.0001)
        // Backing stays at receiverSats: the residue is an unsettled LSP surplus
        XCTAssertEqual(sc.backingSats, 5_000)
        XCTAssertEqual(sc.nativeChannelBTC.sats, 0)
    }

    func testOutgoingPartialStableDeduction() throws {
        var sc = testSC(expectedUSD: 500.0, price: 100_000.0, receiverSats: 300_000)
        let deducted = try XCTUnwrap(StabilityService.reconcileOutgoing(&sc, price: 100_000.0))
        XCTAssertEqual(deducted, 200.0, accuracy: 0.01)
        XCTAssertEqual(sc.expectedUSD.amount, 300.0, accuracy: 0.01)
    }

    func testOutgoingSpendsEntireStable() throws {
        var sc = testSC(expectedUSD: 500.0, price: 100_000.0, receiverSats: 0)
        let deducted = try XCTUnwrap(StabilityService.reconcileOutgoing(&sc, price: 100_000.0))
        XCTAssertEqual(deducted, 500.0, accuracy: 0.01)
        XCTAssertLessThan(sc.expectedUSD.amount, 0.01)
        XCTAssertEqual(sc.backingSats, 0)
    }

    func testOutgoingZeroPriceReturnsNil() {
        var sc = testSC(expectedUSD: 500.0, price: 100_000.0, receiverSats: 300_000)
        XCTAssertNil(StabilityService.reconcileOutgoing(&sc, price: 0.0))
        XCTAssertEqual(sc.expectedUSD.amount, 500.0)
    }

    func testOutgoingZeroBackingReturnsNil() {
        var sc = testSC(expectedUSD: 500.0, price: 100_000.0, receiverSats: 300_000)
        sc.backingSats = 0
        XCTAssertNil(StabilityService.reconcileOutgoing(&sc, price: 100_000.0))
    }

    func testOutgoingAtDifferentPrices() throws {
        var sc1 = testSC(expectedUSD: 500.0, price: 100_000.0, receiverSats: 400_000)
        let d1 = try XCTUnwrap(StabilityService.reconcileOutgoing(&sc1, price: 100_000.0))

        var sc2 = testSC(expectedUSD: 500.0, price: 100_000.0, receiverSats: 400_000)
        let d2 = try XCTUnwrap(StabilityService.reconcileOutgoing(&sc2, price: 200_000.0))

        XCTAssertEqual(d1, 100.0, accuracy: 0.01)
        XCTAssertEqual(d2, 200.0, accuracy: 0.01)
    }

    // MARK: - reconcileForwarded

    func testForwardedCoveredByNative() {
        var sc = testSC(expectedUSD: 500.0, price: 100_000.0, receiverSats: 1_000_000)
        sc.isStableReceiver = false
        XCTAssertNil(StabilityService.reconcileForwarded(
            &sc,
            userSats: 1_000_000,
            totalForwardedSats: 200_000,
            price: 100_000.0
        ))
        XCTAssertEqual(sc.expectedUSD.amount, 500.0)
    }

    func testForwardedEatsIntoStable() throws {
        var sc = testSC(expectedUSD: 500.0, price: 100_000.0, receiverSats: 1_000_000)
        let deducted = try XCTUnwrap(StabilityService.reconcileForwarded(
            &sc,
            userSats: 1_000_000,
            totalForwardedSats: 700_000,
            price: 100_000.0
        ))
        XCTAssertEqual(deducted, 200.0, accuracy: 0.01)
        XCTAssertEqual(sc.expectedUSD.amount, 300.0, accuracy: 0.01)
    }

    func testForwardedAllStableNoNative() throws {
        var sc = testSC(expectedUSD: 500.0, price: 100_000.0, receiverSats: 500_000)
        let deducted = try XCTUnwrap(StabilityService.reconcileForwarded(
            &sc,
            userSats: 500_000,
            totalForwardedSats: 100_000,
            price: 100_000.0
        ))
        XCTAssertEqual(deducted, 100.0, accuracy: 0.01)
        XCTAssertEqual(sc.expectedUSD.amount, 400.0, accuracy: 0.01)
    }

    func testForwardedZeroExpectedUSD() {
        var sc = testSC(expectedUSD: 0.0, price: 100_000.0, receiverSats: 500_000)
        XCTAssertNil(StabilityService.reconcileForwarded(
            &sc,
            userSats: 500_000,
            totalForwardedSats: 100_000,
            price: 100_000.0
        ))
    }

    func testForwardedZeroPrice() {
        var sc = testSC(expectedUSD: 500.0, price: 100_000.0, receiverSats: 1_000_000)
        XCTAssertNil(StabilityService.reconcileForwarded(
            &sc,
            userSats: 1_000_000,
            totalForwardedSats: 700_000,
            price: 0.0
        ))
    }

    // MARK: - reconcileIncoming

    func testIncomingPreservesBackingSats() {
        var sc = testSC(expectedUSD: 500.0, price: 100_000.0, receiverSats: 1_200_000)
        sc.backingSats = 600_000
        StabilityService.reconcileIncoming(&sc)
        XCTAssertEqual(sc.backingSats, 600_000)
    }

    func testIncomingNoChangeWhenAtEquilibrium() {
        var sc = testSC(expectedUSD: 500.0, price: 100_000.0, receiverSats: 1_000_000)
        let backingBefore = sc.backingSats
        StabilityService.reconcileIncoming(&sc)
        XCTAssertEqual(sc.backingSats, backingBefore)
    }

    func testIncomingSkipsWhenNoStablePosition() {
        var sc = testSC(expectedUSD: 0.0, price: 100_000.0, receiverSats: 500_000)
        sc.backingSats = 12345
        StabilityService.reconcileIncoming(&sc)
        XCTAssertEqual(sc.backingSats, 12345)
    }

    func testIncomingSkipsWhenNoPrice() {
        var sc = testSC(expectedUSD: 500.0, price: 0.0, receiverSats: 500_000)
        sc.backingSats = 12345
        StabilityService.reconcileIncoming(&sc)
        XCTAssertEqual(sc.backingSats, 12345)
    }

    func testIncomingPreservesExpectedUSD() {
        var sc = testSC(expectedUSD: 500.0, price: 100_000.0, receiverSats: 1_500_000)
        StabilityService.reconcileIncoming(&sc)
        XCTAssertEqual(sc.expectedUSD.amount, 500.0)
    }

    // MARK: - applyTrade

    func testTradeBuyReducesStable() {
        var sc = testSC(expectedUSD: 500.0, price: 100_000.0, receiverSats: 1_000_000)
        StabilityService.applyTrade(&sc, newExpectedUSD: 300.0, price: 100_000.0)
        XCTAssertEqual(sc.expectedUSD.amount, 300.0)
        let expectedBacking = UInt64(300.0 / 100_000.0 * 100_000_000.0)
        XCTAssertEqual(sc.backingSats, expectedBacking)
    }

    func testTradeSellIncreasesStable() {
        var sc = testSC(expectedUSD: 500.0, price: 100_000.0, receiverSats: 1_000_000)
        StabilityService.applyTrade(&sc, newExpectedUSD: 700.0, price: 100_000.0)
        XCTAssertEqual(sc.expectedUSD.amount, 700.0)
        let expectedBacking = UInt64(700.0 / 100_000.0 * 100_000_000.0)
        XCTAssertEqual(sc.backingSats, expectedBacking)
    }

    func testTradeToZero() {
        var sc = testSC(expectedUSD: 500.0, price: 100_000.0, receiverSats: 1_000_000)
        StabilityService.applyTrade(&sc, newExpectedUSD: 0.0, price: 100_000.0)
        XCTAssertEqual(sc.expectedUSD.amount, 0.0)
        XCTAssertEqual(sc.backingSats, 0)
    }

    func testTradeZeroPriceSkipsBackingUpdate() {
        var sc = testSC(expectedUSD: 500.0, price: 100_000.0, receiverSats: 1_000_000)
        let backingBefore = sc.backingSats
        StabilityService.applyTrade(&sc, newExpectedUSD: 700.0, price: 0.0)
        XCTAssertEqual(sc.expectedUSD.amount, 700.0)
        XCTAssertEqual(sc.backingSats, backingBefore)
    }

    func testTradeAtDifferentPrice() {
        var sc = testSC(expectedUSD: 500.0, price: 100_000.0, receiverSats: 1_000_000)
        StabilityService.applyTrade(&sc, newExpectedUSD: 500.0, price: 200_000.0)
        let expectedBacking = UInt64(500.0 / 200_000.0 * 100_000_000.0)
        XCTAssertEqual(sc.backingSats, expectedBacking)
        XCTAssertEqual(expectedBacking, 250_000)
    }

    func testTradeFullBalanceToStable() {
        var sc = testSC(expectedUSD: 0.0, price: 100_000.0, receiverSats: 1_000_000)
        StabilityService.applyTrade(&sc, newExpectedUSD: 1000.0, price: 100_000.0)
        XCTAssertEqual(sc.expectedUSD.amount, 1000.0)
        XCTAssertEqual(sc.backingSats, 1_000_000)
    }

    // MARK: - recomputeNative

    func testNativeHalfStableHalfNative() {
        var sc = testSC(expectedUSD: 500.0, price: 100_000.0, receiverSats: 1_000_000)
        StabilityService.recomputeNative(&sc)
        XCTAssertEqual(sc.nativeChannelBTC.sats, 500_000)
    }

    func testNativeFullyStabilized() {
        var sc = testSC(expectedUSD: 1000.0, price: 100_000.0, receiverSats: 1_000_000)
        StabilityService.recomputeNative(&sc)
        XCTAssertEqual(sc.nativeChannelBTC.sats, 0)
    }

    func testNativeBackingExceedsReceiverSaturates() {
        var sc = testSC(expectedUSD: 1000.0, price: 100_000.0, receiverSats: 800_000)
        StabilityService.recomputeNative(&sc)
        XCTAssertEqual(sc.nativeChannelBTC.sats, 0)
    }

    func testNativeUpdatedAfterReconcileIncoming() {
        var sc = testSC(expectedUSD: 500.0, price: 100_000.0, receiverSats: 1_200_000)
        sc.backingSats = 600_000
        StabilityService.reconcileIncoming(&sc)
        XCTAssertEqual(sc.nativeChannelBTC.sats, 1_200_000 - 600_000)
    }

    func testNativeUpdatedAfterApplyTrade() {
        var sc = testSC(expectedUSD: 500.0, price: 100_000.0, receiverSats: 1_000_000)
        StabilityService.applyTrade(&sc, newExpectedUSD: 800.0, price: 100_000.0)
        let expectedBacking = UInt64(800.0 / 100_000.0 * 100_000_000.0)
        XCTAssertEqual(sc.nativeChannelBTC.sats, 1_000_000 - expectedBacking)
    }

    func testNativeUpdatedAfterReconcileOutgoing() {
        var sc = testSC(expectedUSD: 1000.0, price: 100_000.0, receiverSats: 900_000)
        _ = StabilityService.reconcileOutgoing(&sc, price: 100_000.0)
        XCTAssertLessThanOrEqual(sc.nativeChannelBTC.sats, 1)
    }

    // MARK: - Bitcoin / USD

    func testBitcoinFromSats() {
        let btc = Bitcoin.fromSats(100_000_000)
        XCTAssertEqual(btc.toBTC(), 1.0)
    }

    func testBitcoinFromBTC() {
        let btc = Bitcoin.fromBTC(1.5)
        XCTAssertEqual(btc.sats, 150_000_000)
    }

    func testBitcoinFromUSD() {
        let usd = USD(amount: 100_000.0)
        let btc = Bitcoin.fromUSD(usd, price: 100_000.0)
        XCTAssertEqual(btc.toBTC(), 1.0)
    }

    func testBitcoinFromUSDZeroOrInvalidPrice() {
        let usd = USD(amount: 100.0)
        XCTAssertEqual(Bitcoin.fromUSD(usd, price: 0.0).sats, 0)
        XCTAssertEqual(Bitcoin.fromUSD(usd, price: -50_000.0).sats, 0)
        XCTAssertEqual(Bitcoin.fromUSD(usd, price: Double.nan).sats, 0)
        XCTAssertEqual(Bitcoin.fromUSD(usd, price: Double.infinity).sats, 0)
    }

    func testBitcoinFromBTCInvalidValues() {
        XCTAssertEqual(Bitcoin.fromBTC(0.0).sats, 0)
        XCTAssertEqual(Bitcoin.fromBTC(-1.5).sats, 0)
        XCTAssertEqual(Bitcoin.fromBTC(Double.nan).sats, 0)
        XCTAssertEqual(Bitcoin.fromBTC(Double.infinity).sats, 0)
    }

    func testUSDFromBitcoin() {
        let btc = Bitcoin.fromBTC(1.0)
        let usd = USD.fromBitcoin(btc, price: 50_000.0)
        XCTAssertEqual(usd.amount, 50_000.0)
    }

    func testUSDToMsats() {
        let usd = USD(amount: 100.0)
        let msats = BitcoinUnits.msats(usd: usd.amount, price: 100_000.0)
        XCTAssertEqual(msats, 100_000_000)
    }

    // MARK: - Stability Check Action

    func testStabilityActionStable() {
        let sc = testSC(expectedUSD: 100.0, price: 100_000.0, receiverSats: 100_000)
        let result = StabilityService.checkStabilityAction(sc, price: 100_000.0)
        XCTAssertEqual(result.action, .stable)
    }

    func testStabilityActionPay() {
        // Price went up — stable portion is worth more → need to pay
        var sc = testSC(expectedUSD: 100.0, price: 100_000.0, receiverSats: 200_000)
        sc.isStableReceiver = true
        // At $200k, backing sats (100k) now worth $200 vs target $100 → 100% deviation
        let result = StabilityService.checkStabilityAction(sc, price: 200_000.0)
        XCTAssertEqual(result.action, .pay)
    }

    func testPegStatusNeedsAPriceAndAStablePosition() throws {
        let sc = testSC(expectedUSD: 100.0, price: 100_000.0, receiverSats: 200_000)
        XCTAssertNil(StabilityService.pegStatus(sc, price: 0))
        XCTAssertNil(StabilityService.pegStatus(
            testSC(expectedUSD: 0, price: 100_000.0, receiverSats: 0),
            price: 100_000
        ))

        let status = try XCTUnwrap(StabilityService.pegStatus(sc, price: 200_000.0))
        XCTAssertEqual(status.action, .pay)
        XCTAssertEqual(
            status.percentFromPar,
            StabilityService.checkStabilityAction(sc, price: 200_000.0).percentFromPar
        )
    }

    // MARK: - StabilityFreshness (chain-freshness gate for stability sends)

    private let freshnessNow: UInt64 = 1_000_000

    func testMissingSyncTimestampBlocksSend() {
        XCTAssertFalse(StabilityFreshness.isFresh(nil, now: freshnessNow))
        XCTAssertNil(StabilityFreshness.syncAgeSecs(nil, now: freshnessNow))
    }

    func testFutureSyncTimestampBlocksSend() {
        XCTAssertFalse(StabilityFreshness.isFresh(freshnessNow + 1, now: freshnessNow))
        XCTAssertNil(StabilityFreshness.syncAgeSecs(freshnessNow + 1, now: freshnessNow))
    }

    func testSyncTimestampOlderThanWindowBlocksSend() {
        let maxAge = Constants.stabilityMaxLightningSyncAgeSecs
        XCTAssertFalse(StabilityFreshness.isFresh(freshnessNow - maxAge - 1, now: freshnessNow))
    }

    func testSyncTimestampExactlyAtWindowBoundaryIsAccepted() {
        let maxAge = Constants.stabilityMaxLightningSyncAgeSecs
        XCTAssertTrue(StabilityFreshness.isFresh(freshnessNow - maxAge, now: freshnessNow))
    }

    func testFreshSyncTimestampIsAccepted() {
        XCTAssertTrue(StabilityFreshness.isFresh(freshnessNow, now: freshnessNow))
        XCTAssertTrue(StabilityFreshness.isFresh(freshnessNow - 1, now: freshnessNow))
        XCTAssertEqual(StabilityFreshness.syncAgeSecs(freshnessNow - 90, now: freshnessNow), 90)
    }

    // MARK: - repairBooksAboveLiveBalance

    func testRepairBooksReturnsNilWhenBackingDoesNotExceedReceiver() {
        var channel = StableChannel.default
        channel.stableReceiverBTC = Bitcoin(sats: 100_000)
        channel.backingSats = 100_000
        channel.expectedUSD = USD(amount: 100.0)

        let result = StabilityService.repairBooksAboveLiveBalance(&channel, price: 100_000)
        XCTAssertNil(result)
        XCTAssertEqual(channel.backingSats, 100_000)
        XCTAssertEqual(channel.expectedUSD.amount, 100.0)
    }

    func testRepairBooksReturnsNilWhenPriceIsZeroOrNegative() {
        var channel = StableChannel.default
        channel.stableReceiverBTC = Bitcoin(sats: 50_000)
        channel.backingSats = 100_000
        channel.expectedUSD = USD(amount: 100.0)

        let resultZero = StabilityService.repairBooksAboveLiveBalance(&channel, price: 0.0)
        XCTAssertNil(resultZero)

        let resultNegative = StabilityService.repairBooksAboveLiveBalance(&channel, price: -50_000)
        XCTAssertNil(resultNegative)
    }

    func testRepairBooksDeductsOverflowAndClampsBacking() {
        var channel = StableChannel.default
        channel.stableReceiverBTC = Bitcoin(sats: 60_000)
        channel.backingSats = 100_000
        channel.expectedUSD = USD(amount: 100.0)
        let price = 100_000.0 // 1 sat = $0.001

        let result = StabilityService.repairBooksAboveLiveBalance(&channel, price: price)
        XCTAssertNotNil(result)
        XCTAssertEqual(result?.overflowSats, 40_000)
        XCTAssertEqual(result?.usdDeducted, 40.0)
        XCTAssertEqual(result?.oldExpectedUSD, 100.0)
        XCTAssertEqual(result?.newExpectedUSD, 60.0)

        XCTAssertEqual(channel.backingSats, 60_000)
        XCTAssertEqual(channel.expectedUSD.amount, 60.0)
        XCTAssertEqual(channel.nativeSats, 0)
    }

    func testRepairBooksPreservesBackingAtZeroBoundary() throws {
        var channel = StableChannel.default
        channel.stableReceiverBTC = Bitcoin(sats: 10)
        channel.backingSats = 100_000
        channel.expectedUSD = USD(amount: 10.0)
        let price = 100_000.0 // 99_990 overflow sats = $99.99, but target is only $10

        let result = StabilityService.repairBooksAboveLiveBalance(&channel, price: price)
        let unwrapped = try XCTUnwrap(result)
        XCTAssertEqual(unwrapped.overflowSats, 99_990)
        // usdDeducted is only the target drop, not the full overflow
        XCTAssertEqual(unwrapped.usdDeducted, 10.0, accuracy: 0.0001)
        // Backing stays at receiverSats: the residue is unsettled LSP surplus
        XCTAssertEqual(channel.backingSats, 10)
        XCTAssertEqual(channel.expectedUSD.amount, 0.0)
        XCTAssertEqual(channel.nativeSats, 0)
    }

    // MARK: - checkStabilityAction deadband escape

    func testZeroTargetWithBackingIsNotClosedPosition() {
        var sc = StableChannel.default
        sc.expectedUSD = USD(amount: 0.0)
        sc.backingSats = 5_000
        sc.stableReceiverBTC = Bitcoin(sats: 10_000)
        sc.isStableReceiver = true

        // Sub-cent target + backing should NOT bail as "stable" -- the surplus must settle.
        let result = StabilityService.checkStabilityAction(sc, price: 100_000.0)
        XCTAssertNotEqual(result.action, .stable,
                          "Zero target with backing should not be treated as closed")
        // The backing (5000 sats = $5) is above the $0 target, so action should be .pay
        XCTAssertEqual(result.action, .pay)
    }

    func testZeroTargetWithZeroBackingIsClosedPosition() {
        var sc = StableChannel.default
        sc.expectedUSD = USD(amount: 0.0)
        sc.backingSats = 0
        sc.stableReceiverBTC = Bitcoin(sats: 10_000)
        sc.isStableReceiver = true

        let result = StabilityService.checkStabilityAction(sc, price: 100_000.0)
        XCTAssertEqual(result.action, .stable)
    }

    func testPercentFromParClampedAtZeroTarget() {
        var sc = StableChannel.default
        sc.expectedUSD = USD(amount: 0.001) // Sub-cent but still with backing
        sc.backingSats = 1_000
        sc.stableReceiverBTC = Bitcoin(sats: 2_000)
        sc.isStableReceiver = true

        let result = StabilityService.checkStabilityAction(sc, price: 100_000.0)
        // percentFromPar should be large enough to escape the deadband
        XCTAssertGreaterThan(result.percentFromPar, 1.0)
    }

    func testPercentFromParClampsTheTargetAtTheMinimumStableUSD() {
        XCTAssertEqual(StabilizationPolicy.percentFromPar(dollarsFromPar: -5, targetUSD: 100), 5, accuracy: 1e-9)
        XCTAssertEqual(StabilizationPolicy.percentFromPar(dollarsFromPar: 0.5, targetUSD: 0), 5_000, accuracy: 1e-9)
        XCTAssertEqual(StabilizationPolicy.percentFromPar(dollarsFromPar: 0.5, targetUSD: 0.001), 5_000, accuracy: 1e-9)
    }

    // MARK: - spendConsumesLspSurplus

    func testSpendCoveredByNativeDoesNotConsumeSurplus() {
        var sc = StableChannel.default
        sc.expectedUSD = USD(amount: 50.0)
        sc.backingSats = 60_000 // $60 backing vs $50 target = above par
        sc.stableReceiverBTC = Bitcoin(sats: 100_000)
        sc.isStableReceiver = true

        // Native = 100_000 - 60_000 = 40_000 sats. Spending 30_000 is fully native.
        XCTAssertFalse(
            StabilityService.spendConsumesLspSurplus(sc, price: 100_000.0, amountSats: 30_000)
        )
    }

    func testSpendExceedingTargetConsumesSurplus() {
        var sc = StableChannel.default
        sc.expectedUSD = USD(amount: 50.0)
        sc.backingSats = 60_000 // $60 backing vs $50 target = $10 surplus owed to LSP
        sc.stableReceiverBTC = Bitcoin(sats: 100_000)
        sc.isStableReceiver = true

        // Native = 40_000. Spending 95_000 overflows into 55_000 sats of backing = $55 > $50 target
        XCTAssertTrue(
            StabilityService.spendConsumesLspSurplus(sc, price: 100_000.0, amountSats: 95_000)
        )
    }

    func testSpendNotAboveParReturnsFalse() {
        var sc = StableChannel.default
        sc.expectedUSD = USD(amount: 100.0)
        sc.backingSats = 80_000 // $80 backing vs $100 target = below par, not .pay
        sc.stableReceiverBTC = Bitcoin(sats: 100_000)
        sc.isStableReceiver = true

        // Position is below par so there is no LSP surplus to consume
        XCTAssertFalse(
            StabilityService.spendConsumesLspSurplus(sc, price: 100_000.0, amountSats: 99_000)
        )
    }

    // MARK: - AppState Tick & Spend Guard Tests

    @MainActor
    func testEnsureNoUnsettledSurplusThrowsWhenConsumingSurplus() {
        let appState = AppState()
        appState.stableChannel.isStableReceiver = true
        appState.stableChannel.userChannelId = "test-channel"
        appState.stableChannel.expectedUSD = USD(amount: 50.0)
        appState.stableChannel.backingSats = 60_000
        appState.stableChannel.stableReceiverBTC = Bitcoin(sats: 100_000)

        XCTAssertThrowsError(try appState.ensureNoUnsettledSurplus(amountMsat: 95_000_000, price: 100_000.0)) { error in
            let nsError = error as NSError
            XCTAssertTrue(nsError.localizedDescription.contains("still settling"))
            if case .surplusSettling(let owedUSD) = error as? StabilitySpendError {
                XCTAssertEqual(owedUSD, 10.0, accuracy: 0.01)
            } else {
                XCTFail("Expected StabilitySpendError.surplusSettling, got: \(error)")
            }
        }
    }

    @MainActor
    func testEnsureNoUnsettledSurplusAllowsNativeSpend() {
        let appState = AppState()
        appState.stableChannel.isStableReceiver = true
        appState.stableChannel.userChannelId = "test-channel"
        appState.stableChannel.expectedUSD = USD(amount: 50.0)
        appState.stableChannel.backingSats = 60_000
        appState.stableChannel.stableReceiverBTC = Bitcoin(sats: 100_000)

        XCTAssertNoThrow(try appState.ensureNoUnsettledSurplus(amountMsat: 30_000_000, price: 100_000.0))
    }

    @MainActor
    func testEnsureNoUnsettledSurplusAtZeroTargetWithBacking() {
        let appState = AppState()
        appState.stableChannel.isStableReceiver = true
        appState.stableChannel.userChannelId = "test-channel"
        appState.stableChannel.expectedUSD = USD(amount: 0.0)
        appState.stableChannel.backingSats = 5_000
        appState.stableChannel.stableReceiverBTC = Bitcoin(sats: 5_000)

        XCTAssertThrowsError(try appState.ensureNoUnsettledSurplus(amountSats: 1_000, price: 100_000.0)) { error in
            let nsError = error as NSError
            XCTAssertTrue(nsError.localizedDescription.contains("still settling"))
            if case .surplusSettling(let owedUSD) = error as? StabilitySpendError {
                XCTAssertEqual(owedUSD, 5.0, accuracy: 0.01)
            } else {
                XCTFail("Expected StabilitySpendError.surplusSettling, got: \(error)")
            }
        }
    }

    @MainActor
    func testEnsureNoUnsettledSurplusFailsOpenWhenPriceMissing() {
        let appState = AppState()
        appState.stableChannel.isStableReceiver = true
        appState.stableChannel.userChannelId = "test-channel"
        appState.stableChannel.expectedUSD = USD(amount: 50.0)
        appState.stableChannel.backingSats = 60_000
        appState.stableChannel.stableReceiverBTC = Bitcoin(sats: 100_000)

        // Missing/zero price fails open without throwing
        XCTAssertNoThrow(try appState.ensureNoUnsettledSurplus(amountMsat: 95_000_000, price: 0.0))
    }

    @MainActor
    func testEnsureNoUnsettledSurplusFailsOpenWhenNextOutboundHtlcLimitIsZero() {
        let appState = AppState()
        appState.stableChannel.isStableReceiver = true
        appState.stableChannel.userChannelId = "test-channel"
        appState.stableChannel.expectedUSD = USD(amount: 50.0)
        appState.stableChannel.backingSats = 60_000
        appState.stableChannel.stableReceiverBTC = Bitcoin(sats: 100_000)

        let details = makeMockChannel(
            userChannelId: "test-channel",
            outboundCapacityMsat: 100_000_000,
            nextOutboundHtlcLimitMsat: 0
        )
        appState.concreteNodeService.channelsOverride = [details]
        defer { appState.concreteNodeService.channelsOverride = nil }

        // When nextOutboundHtlcLimitMsat is 0, min(outbound, nextHtlc) == 0, failing open to prevent trapped funds
        XCTAssertNoThrow(try appState.ensureNoUnsettledSurplus(amountMsat: 95_000_000, price: 100_000.0))
    }

    @MainActor
    func testRepairBooksAboveLiveBalanceSkippedWhenPendingOutgoingPaymentExists() throws {
        let tempDir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tempDir) }

        let appState = AppState()
        let db = try DatabaseService(dataDir: tempDir)
        appState.databaseService = db
        appState.priceService.setPriceForTesting(100_000.0)
        appState.stableChannel.isStableReceiver = true
        appState.stableChannel.userChannelId = "test-channel"
        appState.stableChannel.channelId = "test-channel"
        appState.hasReadyChannel = true
        appState.stableChannel.expectedUSD = USD(amount: 100.0)
        appState.stableChannel.backingSats = 100_000
        appState.stableChannel.stableReceiverBTC = Bitcoin(sats: 60_000)

        // Record a pending outgoing payment (in-flight HTLC)
        _ = try db.paymentRepo.recordPayment(
            paymentId: "pending-htlc-1",
            paymentType: "lightning",
            direction: "sent",
            amountMsat: 40_000_000,
            amountUSD: 40.0,
            btcPrice: 100_000.0,
            counterparty: nil,
            status: "pending"
        )

        appState.repairBooksAboveLiveBalance()

        // Books should NOT be modified because a payment is in-flight
        XCTAssertEqual(appState.stableChannel.expectedUSD.amount, 100.0)
        XCTAssertEqual(appState.stableChannel.backingSats, 100_000)

        // Mark payment failed (HTLC canceled)
        try db.paymentRepo.updatePaymentStatus(paymentId: "pending-htlc-1", status: "failed")
        XCTAssertFalse(try db.paymentRepo.hasPendingOutgoingPayment())

        // If the balance genuinely remained low without an in-flight payment, repair runs
        appState.repairBooksAboveLiveBalance()
        XCTAssertEqual(appState.stableChannel.expectedUSD.amount, 60.0)
        XCTAssertEqual(appState.stableChannel.backingSats, 60_000)
    }

    @MainActor
    func testDetectOnchainDepositAbsorbsWhenChannelClosing() {
        let appState = AppState()
        appState.isChannelClosing = true
        appState.depositBaseline.sats = 5_000
        appState.onchainBalanceSats = 105_000

        appState.detectOnchainDeposit()
        XCTAssertEqual(appState.depositBaseline.sats, 105_000)
    }

    @MainActor
    func testDetectOnchainDepositAbsorbsWhenPendingCloseOpExists() throws {
        let tempDir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tempDir) }
        let dbService = try DatabaseService(dataDir: tempDir)
        let appState = AppState()
        appState.databaseService = dbService
        _ = dbService.pendingOpRepo.insertPendingOperation(
            opId: "close-test-ch",
            opType: "channel_close",
            fundingOutpointTxid: "txid-123",
            fundingOutpointVout: 0
        )
        appState.isChannelClosing = false
        appState.depositBaseline.sats = 5_000
        appState.onchainBalanceSats = 105_000

        appState.detectOnchainDeposit()
        XCTAssertEqual(appState.depositBaseline.sats, 105_000)
    }

    @MainActor
    func testDetectOnchainDepositAbsorbsWhenMatchingClosePaymentExists() throws {
        let tempDir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tempDir) }
        let dbService = try DatabaseService(dataDir: tempDir)
        let appState = AppState()
        appState.databaseService = dbService
        _ = try dbService.paymentRepo.recordPayment(
            paymentId: "close-payment-1",
            paymentType: "channel_close",
            direction: "received",
            amountMsat: 100_000_000,
            amountUSD: 100.0,
            btcPrice: 100_000.0,
            counterparty: nil,
            status: "completed"
        )
        appState.isChannelClosing = false
        appState.depositBaseline.sats = 5_000
        // Sweep of 99,000 sats confirms (1,000 sat mining fee difference)
        appState.onchainBalanceSats = 104_000

        appState.detectOnchainDeposit()
        XCTAssertEqual(appState.depositBaseline.sats, 104_000)

        // Verify no duplicate onchain payment row was created
        let payments = try dbService.paymentRepo.getRecentPayments(limit: 50)
        let onchainRows = payments.filter { $0.paymentType == "onchain" }
        XCTAssertTrue(onchainRows.isEmpty)
    }

    // MARK: - Deposit attribution by txid

    private let txA = String(repeating: "a", count: 64)
    private let txB = String(repeating: "b", count: 64)
    private let txC = String(repeating: "c", count: 64)

    @MainActor
    func testTheLspSideCacheKeepsItsValueWhileTheNodeIsStopped() throws {
        let cache = try XCTUnwrap(UserDefaults(suiteName: Constants.appGroupIdentifier))
        let key = AppState.BalanceCacheKey.lspSpendable
        let saved = cache.object(forKey: key)
        defer { cache.set(saved, forKey: key) }
        cache.set(Int64(50_000), forKey: key)

        let appState = AppState()
        XCTAssertFalse(appState.nodeService.isRunning)
        appState.cacheLspBackingIfNodeRunning()

        XCTAssertEqual(cache.integer(forKey: key), 50_000)
    }

    @MainActor
    private func makeDepositAppState() throws -> (AppState, DatabaseService) {
        let tempDir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
        addTeardownBlock { try? FileManager.default.removeItem(at: tempDir) }
        let db = try DatabaseService(dataDir: tempDir)
        let appState = AppState()
        appState.databaseService = db
        appState.transactionLinkService.onchainReceiveAddress = nil
        appState.depositBaseline.sats = 5000
        appState.walletInbound = WalletInboundOnchain()
        appState.depositBaseline.txids = []
        return (appState, db)
    }

    /// A balance refresh: the node reports [balance] and lists [wallet] as its inbound on-chain txids,
    /// with [walletSats] as the amounts it knows for them.
    @MainActor
    private func poll(
        _ appState: AppState,
        balance: UInt64,
        wallet: Set<String>,
        walletSats: [String: Int64] = [:]
    ) {
        appState.walletInbound = WalletInboundOnchain(txids: wallet, sats: walletSats)
        appState.onchainBalanceSats = balance
        appState.detectOnchainDeposit()
    }

    @MainActor
    private func webSocketReceive(_ appState: AppState, txid: String, sats: Int64) {
        appState.handleWebSocketTransactionDetected(event: .receive(target: "bc1qws", txid: txid, amountSats: sats))
    }

    /// The explorer confirmed [txid] gone: what the polling service does before reporting it.
    @MainActor
    private func explorerDrops(_ appState: AppState, _ db: DatabaseService, txid: String) throws {
        if let sats = try db.paymentRepo.failPaymentByTxid(txid: txid) {
            appState.receiveDropped(txid: txid, sats: sats)
        }
    }

    private func receivedSats(_ db: DatabaseService) throws -> [UInt64] {
        try db.paymentRepo.getRecentPayments(limit: 50)
            .filter { $0.paymentType == "onchain" && $0.direction == "received" && $0.status != "failed" }
            .map { $0.amountMsat / 1000 }
            .sorted()
    }

    @MainActor
    func testConfirmedSelfSendSpliceAdvancesTheBaselineSoNoDepositIsRecorded() throws {
        let (appState, db) = try makeDepositAppState()
        appState.priceService.setPriceForTesting(100_000.0)
        appState.stableChannel.userChannelId = "self-send-chan"
        appState.saveChannelToDB()
        appState.transactionLinkService.onchainReceiveAddress = "bc1qown"
        _ = try db.paymentRepo.recordPayment(
            paymentId: "splice-self-send",
            paymentType: SplicePaymentType.spliceOut.rawValue,
            direction: SplicePaymentType.spliceOut.direction,
            amountMsat: 50_000_000,
            amountUSD: nil,
            btcPrice: nil,
            counterparty: nil,
            status: "pending",
            txid: txA,
            address: "bc1qown"
        )
        appState.walletInbound = WalletInboundOnchain(txids: [txA])
        appState.onchainBalanceSats = 55000

        XCTAssertTrue(appState.completeConfirmedSplice(txid: txA, expectedGeneration: 0))

        XCTAssertEqual(appState.depositBaseline.sats, 55000)
        XCTAssertTrue(appState.depositBaseline.counts(txA))
        XCTAssertEqual(db.paymentRepo.payment(txid: txA)?.status, "completed")
        poll(appState, balance: 55000, wallet: [txA])
        XCTAssertEqual(try receivedSats(db), [], "the splice's own output is not a deposit")
    }

    @MainActor
    func testWebSocketThenBalanceRecordsTheDepositOnce() throws {
        let (appState, db) = try makeDepositAppState()

        webSocketReceive(appState, txid: txA, sats: 50000)
        poll(appState, balance: 55000, wallet: [txA])

        XCTAssertEqual(try receivedSats(db), [50000])
        XCTAssertEqual(appState.depositBaseline.sats, 55000)
    }

    @MainActor
    func testBalanceThenWebSocketRecordsTheDepositOnce() throws {
        let (appState, db) = try makeDepositAppState()

        poll(appState, balance: 55000, wallet: [txA])
        webSocketReceive(appState, txid: txA, sats: 50000)

        XCTAssertEqual(try receivedSats(db), [50000])
        XCTAssertNotNil(db.paymentRepo.payment(txid: txA))
    }

    @MainActor
    func testReceiveCountedDuringACloseIsNotSubtractedFromALaterDeposit() throws {
        let (appState, db) = try makeDepositAppState()
        webSocketReceive(appState, txid: txA, sats: 50000)

        appState.isChannelClosing = true
        poll(appState, balance: 55000, wallet: [txA])
        appState.isChannelClosing = false
        poll(appState, balance: 115_000, wallet: [txA, txB])

        XCTAssertEqual(try receivedSats(db), [50000, 60000])
    }

    @MainActor
    func testDepositDeferredBySweepIsRecordedWithoutTheWebSocketReceive() throws {
        let (appState, db) = try makeDepositAppState()
        webSocketReceive(appState, txid: txA, sats: 50000)

        appState.isSweeping = true
        poll(appState, balance: 55000, wallet: [txA])
        XCTAssertEqual(appState.depositBaseline.sats, 5000)
        appState.isSweeping = false
        poll(appState, balance: 115_000, wallet: [txA, txB])

        XCTAssertEqual(try receivedSats(db), [50000, 60000])
    }

    @MainActor
    func testRelaunchBaselineKeepsACountedReceiveOutOfALaterDeposit() throws {
        let (appState, db) = try makeDepositAppState()
        webSocketReceive(appState, txid: txA, sats: 50000)
        // Relaunch after the balance (55k) and its wallet txids were cached, before detection ran.
        appState.depositBaseline.sats = 55000
        appState.depositBaseline.txids = [txA]

        poll(appState, balance: 115_000, wallet: [txA, txB])

        XCTAssertEqual(try receivedSats(db), [50000, 60000])
    }

    /// The stale-lock release frees a lock with no pending splice row, so the sweep must never return
    /// holding its lock before the row is written: it either saves the row or drops the lock first.
    @MainActor
    func testSweepNeverReturnsHoldingTheLockWithoutItsRow() {
        let appState = AppState()

        appState.sweepToChannel()

        XCTAssertFalse(appState.isSweeping)
        XCTAssertNil(appState.pendingSplice)
        XCTAssertEqual(appState.statusMessage, "No ready channel")
    }

    @MainActor
    func testLaunchLoadsTheBaselineTxidsCachedWithTheBalance() {
        let shared = UserDefaults(suiteName: Constants.appGroupIdentifier)
        let keys = [
            AppState.BalanceCacheKey.onchain, AppState.BalanceCacheKey.onchainTxids,
            OnchainDepositBaselineStore.satsKey, OnchainDepositBaselineStore.txidsKey
        ]
        let saved = keys.map { shared?.object(forKey: $0) }
        defer { zip(keys, saved).forEach { shared?.set($1, forKey: $0) } }
        // First launch: nothing persisted yet.
        shared?.removeObject(forKey: OnchainDepositBaselineStore.satsKey)
        shared?.removeObject(forKey: OnchainDepositBaselineStore.txidsKey)
        shared?.set(Int64(40000), forKey: AppState.BalanceCacheKey.onchain)
        shared?.set([txA, txB], forKey: AppState.BalanceCacheKey.onchainTxids)

        XCTAssertEqual(AppState().depositBaseline.txids, [txA, txB])
        XCTAssertEqual(AppState().depositBaseline.sats, 40000)
    }

    /// The balance cache refreshes while detection is deferred during a splice/close; a restart
    /// must keep the baseline from before the deferral so the deposit is still detected.
    @MainActor
    func testRestartKeepsTheBaselineFromBeforeADeferredDeposit() {
        let shared = UserDefaults(suiteName: Constants.appGroupIdentifier)
        let keys = [
            AppState.BalanceCacheKey.onchain, AppState.BalanceCacheKey.onchainTxids,
            OnchainDepositBaselineStore.satsKey, OnchainDepositBaselineStore.txidsKey
        ]
        let saved = keys.map { shared?.object(forKey: $0) }
        defer { zip(keys, saved).forEach { shared?.set($1, forKey: $0) } }

        let before = AppState()
        before.depositBaseline.advance(to: 40000, wallet: [txA])
        // A deposit (txB) lands while a splice defers detection; the balance cache still refreshes.
        shared?.set(Int64(90000), forKey: AppState.BalanceCacheKey.onchain)
        shared?.set([txA, txB], forKey: AppState.BalanceCacheKey.onchainTxids)

        let relaunched = AppState().depositBaseline
        XCTAssertEqual(relaunched.sats, 40000)
        XCTAssertEqual(relaunched.txids, [txA])
    }

    @MainActor
    func testOutOfOrderArrivalSubtractsOnlyTheReceiveThatArrived() throws {
        let (appState, db) = try makeDepositAppState()
        webSocketReceive(appState, txid: txA, sats: 50000)
        webSocketReceive(appState, txid: txB, sats: 45000)

        poll(appState, balance: 50000, wallet: [txB])
        poll(appState, balance: 100_000, wallet: [txA, txB])

        XCTAssertEqual(try receivedSats(db), [45000, 50000])
    }

    @MainActor
    func testTwoDepositsInOnePollThenWebSocketAreRecordedOnce() throws {
        let (appState, db) = try makeDepositAppState()

        poll(appState, balance: 85000, wallet: [txA, txB])
        webSocketReceive(appState, txid: txA, sats: 50000)
        webSocketReceive(appState, txid: txB, sats: 30000)

        XCTAssertEqual(try receivedSats(db), [30000, 50000])
        XCTAssertNotNil(db.paymentRepo.payment(txid: txA))
        XCTAssertNotNil(db.paymentRepo.payment(txid: txB))
    }

    @MainActor
    func testReplacedReceiveLeavesItsReplacementToTheBalanceFallback() throws {
        let (appState, db) = try makeDepositAppState()
        webSocketReceive(appState, txid: txA, sats: 50000)

        // txA is replaced by txC, which pays the same amount; the wallet only ever sees txC.
        poll(appState, balance: 55000, wallet: [txC])
        try explorerDrops(appState, db, txid: txA)

        XCTAssertEqual(try receivedSats(db), [50000])
    }

    @MainActor
    func testReplacementAfterTheBalanceCountedTheOriginalKeepsALiveRow() throws {
        let (appState, db) = try makeDepositAppState()
        webSocketReceive(appState, txid: txA, sats: 50000)
        poll(appState, balance: 55000, wallet: [txA], walletSats: [txA: 50000])

        // The sender fee-bumps txA into txC for the same amount: the balance does not change.
        try explorerDrops(appState, db, txid: txA)
        poll(appState, balance: 55000, wallet: [txC], walletSats: [txC: 50000])

        XCTAssertEqual(try receivedSats(db), [50000])
        XCTAssertEqual(db.paymentRepo.payment(txid: txC)?.status, "pending")
        XCTAssertEqual(appState.transactionLinkService.lastReceiveTxid, txC)
        XCTAssertEqual(appState.depositBaseline.sats, 55000)
    }

    @MainActor
    func testReplacementInOneMessageThenPollBeforeNodeSyncRecordsOnce() throws {
        let (appState, db) = try makeDepositAppState()
        webSocketReceive(appState, txid: txA, sats: 50000)
        poll(appState, balance: 55000, wallet: [txA], walletSats: [txA: 50000])

        // The feed reports txC and txA's removal together; a poll runs before the node syncs.
        webSocketReceive(appState, txid: txC, sats: 50000)
        try explorerDrops(appState, db, txid: txA)
        poll(appState, balance: 55000, wallet: [txA], walletSats: [txA: 50000])
        poll(appState, balance: 55000, wallet: [txC], walletSats: [txC: 50000])

        XCTAssertEqual(try receivedSats(db), [50000])
        XCTAssertEqual(db.paymentRepo.payment(txid: txC)?.status, "pending")
        XCTAssertEqual(appState.depositBaseline.sats, 55000)
    }

    @MainActor
    func testReplacementReceiveAfterAPreSyncPollRecordsOnce() throws {
        let (appState, db) = try makeDepositAppState()
        webSocketReceive(appState, txid: txA, sats: 50000)
        poll(appState, balance: 55000, wallet: [txA], walletSats: [txA: 50000])

        try explorerDrops(appState, db, txid: txA)
        poll(appState, balance: 55000, wallet: [txA], walletSats: [txA: 50000])
        webSocketReceive(appState, txid: txC, sats: 50000)
        poll(appState, balance: 55000, wallet: [txC], walletSats: [txC: 50000])

        XCTAssertEqual(try receivedSats(db), [50000])
    }

    @MainActor
    func testEvictedReceiveDoesNotShrinkALaterDeposit() throws {
        let (appState, db) = try makeDepositAppState()
        webSocketReceive(appState, txid: txA, sats: 50000)
        poll(appState, balance: 55000, wallet: [txA], walletSats: [txA: 50000])

        // Evicted with no replacement: the balance falls back once the node syncs.
        try explorerDrops(appState, db, txid: txA)
        poll(appState, balance: 5000, wallet: [txA], walletSats: [txA: 50000])
        poll(appState, balance: 65000, wallet: [txA, txB], walletSats: [txA: 50000, txB: 60000])

        XCTAssertEqual(try receivedSats(db), [60000])
    }

    @MainActor
    func testRemovedReceiveStillInTheBalanceIsNotAddedToANewDeposit() throws {
        let (appState, db) = try makeDepositAppState()
        webSocketReceive(appState, txid: txA, sats: 50000)
        poll(appState, balance: 55000, wallet: [txA], walletSats: [txA: 50000])

        // The explorer lost txA but the node still holds it when an unrelated deposit lands.
        try explorerDrops(appState, db, txid: txA)
        poll(appState, balance: 115_000, wallet: [txA, txB], walletSats: [txA: 50000, txB: 60000])
        poll(appState, balance: 65000, wallet: [txB], walletSats: [txB: 60000])

        XCTAssertEqual(try receivedSats(db), [60000])
        XCTAssertEqual(appState.depositBaseline.sats, 65000)
    }

    @MainActor
    func testReplacementWhileTheNodeStillListsTheOriginalRecordsOnce() throws {
        let (appState, db) = try makeDepositAppState()
        webSocketReceive(appState, txid: txA, sats: 50000)
        poll(appState, balance: 55000, wallet: [txA], walletSats: [txA: 50000])

        // The node lists the replaced txA next to txC, but only txC is in the balance.
        try explorerDrops(appState, db, txid: txA)
        poll(appState, balance: 55000, wallet: [txA, txC], walletSats: [txA: 50000, txC: 50000])

        XCTAssertEqual(try receivedSats(db), [50000])
        XCTAssertEqual(db.paymentRepo.payment(txid: txC)?.status, "pending")
    }

    @MainActor
    func testRemovedReceiveComesOffAtTheNodesAmountNotTheFeeds() throws {
        let (appState, db) = try makeDepositAppState()
        // The feed overstates txA, and a close moves the baseline without correcting the row.
        webSocketReceive(appState, txid: txA, sats: 500_000)
        appState.isChannelClosing = true
        poll(appState, balance: 55000, wallet: [txA], walletSats: [txA: 50000])
        appState.isChannelClosing = false

        try explorerDrops(appState, db, txid: txA)
        poll(appState, balance: 55000, wallet: [txC], walletSats: [txC: 50000])

        XCTAssertEqual(try receivedSats(db), [50000])
    }

    @MainActor
    func testTheBannerMovesOffADroppedReceiveToTheNextOneThenClears() throws {
        let (appState, db) = try makeDepositAppState()
        appState.priceService.setPriceForTesting(100_000.0)
        webSocketReceive(appState, txid: txA, sats: 50000)
        webSocketReceive(appState, txid: txB, sats: 30000)
        appState.reloadStateWrittenWhileSuspended()
        let rowA = try XCTUnwrap(db.paymentRepo.payment(txid: txA)).id
        let rowB = try XCTUnwrap(db.paymentRepo.payment(txid: txB)).id
        XCTAssertEqual(appState.receivedBanner?.paymentRowId(showing: appState.statusMessage), rowB)

        try explorerDrops(appState, db, txid: txB)
        XCTAssertEqual(appState.receivedBanner?.paymentRowId(showing: appState.statusMessage), rowA)

        try explorerDrops(appState, db, txid: txA)
        XCTAssertNil(appState.receivedBanner)
        XCTAssertEqual(appState.statusMessage, "")
    }

    @MainActor
    func testTheBannerMovesOffAReceiveTheExpirySweepFails() throws {
        let (appState, db) = try makeDepositAppState()
        appState.priceService.setPriceForTesting(100_000.0)
        webSocketReceive(appState, txid: txA, sats: 50000)
        _ = try db.paymentRepo.recordPayment(
            paymentId: "txidless", paymentType: "onchain", direction: "received", amountMsat: 20_000_000,
            amountUSD: nil, btcPrice: nil, counterparty: nil, status: "pending"
        )
        let stale = try XCTUnwrap(db.paymentRepo.payment(paymentId: "txidless")).id
        try db.rawSQL.execute(
            "UPDATE payments SET created_at = created_at - ? WHERE id = ?",
            params: [.integer(ConfirmationPolicy.stalePendingOnchainSeconds + 60), .integer(stale)]
        )
        appState.reloadStateWrittenWhileSuspended()
        XCTAssertEqual(appState.receivedBanner?.paymentRowId(showing: appState.statusMessage), stale)

        let cutoff = ConfirmationPolicy.staleCutoff(now: Int64(Date().timeIntervalSince1970))
        XCTAssertEqual(try db.onchainRepo.failStalePlaceholders(createdBefore: cutoff), 1)
        appState.refreshBannerIfItsRowFailed()

        let rowA = try XCTUnwrap(db.paymentRepo.payment(txid: txA)).id
        XCTAssertEqual(appState.receivedBanner?.paymentRowId(showing: appState.statusMessage), rowA)
    }

    @MainActor
    func testIdentifiedDepositFallsBackWhenItsTxidHasAFailedRow() throws {
        let (_, db) = try makeDepositAppState()
        _ = try db.paymentRepo.recordPayment(
            paymentId: "onchain_receive_\(txA)",
            paymentType: "onchain",
            direction: "received",
            amountMsat: 50_000_000,
            amountUSD: nil,
            btcPrice: nil,
            counterparty: nil,
            status: "failed",
            txid: txA
        )
        let recorder = IdentifiedDepositRecorder(
            txid: txA,
            databaseService: db,
            fallback: UnknownAddressDepositRecorder(databaseService: db)
        )

        let recorded = recorder.record(
            deposit: DepositRecordInput(
                depositId: "onchain_deposit_1",
                depositSats: 50000,
                amountUSD: nil,
                btcPrice: nil
            ),
            address: nil
        )

        XCTAssertTrue(recorded)
        XCTAssertEqual(try receivedSats(db), [50000])
    }

    @MainActor
    func testFirstLaunchAfterUpgradeRecordsAWebSocketDepositOnce() throws {
        let (appState, db) = try makeDepositAppState()
        appState.depositBaseline.txids = nil

        webSocketReceive(appState, txid: txA, sats: 50000)
        poll(appState, balance: 55000, wallet: [txA], walletSats: [txA: 50000])

        XCTAssertEqual(try receivedSats(db), [50000])
    }

    @MainActor
    func testLateWebSocketReceiveFindsItsOwnRowNotAnEarlierDeposit() throws {
        let (appState, db) = try makeDepositAppState()
        let txX = String(repeating: "e", count: 64)
        // Two 50k deposits the WebSocket missed, in separate polls; then txA's event arrives late.
        poll(appState, balance: 55000, wallet: [txX], walletSats: [txX: 50000])
        poll(appState, balance: 105_000, wallet: [txX, txA], walletSats: [txX: 50000, txA: 50000])
        webSocketReceive(appState, txid: txA, sats: 50000)

        XCTAssertEqual(try receivedSats(db), [50000, 50000])
        XCTAssertEqual(db.paymentRepo.payment(txid: txX)?.paymentId, "onchain_receive_\(txX)")
        XCTAssertEqual(db.paymentRepo.payment(txid: txA)?.paymentId, "onchain_receive_\(txA)")
    }

    @MainActor
    func testInflatedFeedAmountDoesNotHideARealDepositInTheSameIncrease() throws {
        let (appState, db) = try makeDepositAppState()
        // A hostile feed reports txA as 500k; the node says it paid 50k. txB (60k) has no WebSocket event.
        webSocketReceive(appState, txid: txA, sats: 500_000)

        poll(appState, balance: 115_000, wallet: [txA, txB], walletSats: [txA: 50000, txB: 60000])

        XCTAssertEqual(try receivedSats(db), [50000, 60000])
    }

    @MainActor
    func testReceiveTheNodeAlreadyListsUsesTheNodeAmount() throws {
        let (appState, db) = try makeDepositAppState()
        appState.walletInbound = WalletInboundOnchain(sats: [txA: 50000])

        webSocketReceive(appState, txid: txA, sats: 500_000)

        XCTAssertEqual(try receivedSats(db), [50000])
    }

    @MainActor
    func testBalanceCountedReceiveTakesOverThePlaceholderAndOthersDoNot() throws {
        let (appState, db) = try makeDepositAppState()
        poll(appState, balance: 55000, wallet: [txA])

        // txB is not in the baseline, so it gets its own row and leaves the placeholder alone.
        webSocketReceive(appState, txid: txB, sats: 50000)
        XCTAssertEqual(try receivedSats(db), [50000, 50000])
        XCTAssertNil(db.paymentRepo.payment(txid: txA))

        // txA is in the baseline, so it takes over the 50k placeholder.
        webSocketReceive(appState, txid: txA, sats: 50000)
        XCTAssertEqual(try receivedSats(db), [50000, 50000])
        XCTAssertNotNil(db.paymentRepo.payment(txid: txA))
    }

    @MainActor
    func testReceiveTheCloseBranchCountedDoesNotShrinkAnEarlierDeposit() throws {
        let (appState, db) = try makeDepositAppState()
        // txA (150k) arrives without a WebSocket event: the fallback records it, unidentified.
        poll(appState, balance: 155_000, wallet: [txA])
        // txB (40k) lands while a close is in flight: the baseline counts it without a row.
        appState.isChannelClosing = true
        poll(appState, balance: 195_000, wallet: [txA, txB])
        appState.isChannelClosing = false

        webSocketReceive(appState, txid: txB, sats: 40000)

        XCTAssertEqual(try receivedSats(db), [40000, 150_000])
    }

    @MainActor
    func testDepositWhoseWriteFailedIsRecordedOnTheNextPoll() throws {
        let (appState, db) = try makeDepositAppState()
        try db.rawSQL.execute(
            """
            CREATE TRIGGER fail_deposit_insert BEFORE INSERT ON payments
            BEGIN SELECT RAISE(ABORT, 'forced deposit write failure'); END
            """
        )

        poll(appState, balance: 55000, wallet: [txA])
        XCTAssertEqual(try receivedSats(db), [])
        XCTAssertEqual(appState.depositBaseline.sats, 5000)

        try db.rawSQL.execute("DROP TRIGGER fail_deposit_insert")
        poll(appState, balance: 55000, wallet: [txA])
        XCTAssertEqual(try receivedSats(db), [50000])
    }

    @MainActor
    func testWebSocketReceivePointsThePendingDepositLinkAtItsTxid() throws {
        let (appState, _) = try makeDepositAppState()
        appState.transactionLinkService.setReceiveTxid(txC)

        webSocketReceive(appState, txid: txA, sats: 50000)

        XCTAssertEqual(appState.transactionLinkService.lastReceiveTxid, txA)
    }

    func testInboundOnchainPaymentsSkipFailedAndOutboundOnes() {
        func payment(_ txid: String, _ direction: PaymentDirection, _ status: PaymentStatus,
                     msat: UInt64?) -> PaymentDetails {
            PaymentDetails(
                id: txid,
                kind: .onchain(txid: txid, status: .unconfirmed),
                amountMsat: msat,
                feePaidMsat: nil,
                direction: direction,
                status: status,
                latestUpdateTimestamp: 0
            )
        }
        let payments = [
            payment(txA, .inbound, .pending, msat: 50_000_000),
            payment(txB, .inbound, .failed, msat: 60_000_000),
            payment(txC, .outbound, .succeeded, msat: 70_000_000),
            payment(String(repeating: "d", count: 64), .inbound, .succeeded, msat: nil)
        ]

        let inbound = WalletInboundOnchain(payments)
        XCTAssertEqual(inbound.txids, [txA, String(repeating: "d", count: 64)])
        XCTAssertEqual(inbound.sats, [txA: 50000])
    }

    @MainActor
    func testCalculateSettlementAmountMsatCapsToOutboundCapacity() {
        let appState = AppState()

        // 100 USD at $100k/BTC = 100,000 sats = 100,000,000 msat.
        // With 75,000 sats outbound capacity (25,000 sat reserve), payment is capped to 75,000,000 msat.
        let capped = appState.calculateSettlementAmountMsat(
            dollarsFromPar: 100.0,
            price: 100_000.0,
            outboundCapacityMsat: 75_000_000
        )
        XCTAssertEqual(capped, 75_000_000)

        // Within capacity: 50 USD = 50,000 sats = 50,000,000 msat.
        let withinCapacity = appState.calculateSettlementAmountMsat(
            dollarsFromPar: 50.0,
            price: 100_000.0,
            outboundCapacityMsat: 75_000_000
        )
        XCTAssertEqual(withinCapacity, 50_000_000)

        // Zero outbound capacity returns 0.
        let zeroCapacity = appState.calculateSettlementAmountMsat(
            dollarsFromPar: 100.0,
            price: 100_000.0,
            outboundCapacityMsat: 0
        )
        XCTAssertEqual(zeroCapacity, 0)
    }

    @MainActor
    func testCalculateSettlementAmountMsatCapsToNextOutboundHtlcLimit() {
        let appState = AppState()

        // 100 USD at $100k/BTC = 100,000 sats = 100,000,000 msat.
        // Outbound capacity is 75,000,000 msat, but nextOutboundHtlcLimitMsat is 50,000,000 msat.
        // Must be capped to 50,000,000 msat.
        let capped = appState.calculateSettlementAmountMsat(
            dollarsFromPar: 100.0,
            price: 100_000.0,
            outboundCapacityMsat: 75_000_000,
            nextOutboundHtlcLimitMsat: 50_000_000
        )
        XCTAssertEqual(capped, 50_000_000)

        // When nextOutboundHtlcLimitMsat is higher than outboundCapacityMsat, outboundCapacity binds.
        let capacityBinds = appState.calculateSettlementAmountMsat(
            dollarsFromPar: 100.0,
            price: 100_000.0,
            outboundCapacityMsat: 60_000_000,
            nextOutboundHtlcLimitMsat: 80_000_000
        )
        XCTAssertEqual(capacityBinds, 60_000_000)
    }

    @MainActor
    func testEnsureNoUnsettledSurplusReleasesWhenOutboundCapacityIsZero() {
        let appState = AppState()
        appState.stableChannel.isStableReceiver = true
        appState.stableChannel.userChannelId = "test-channel"
        appState.stableChannel.expectedUSD = USD(amount: 0.0)
        appState.stableChannel.backingSats = 5_000
        appState.stableChannel.stableReceiverBTC = Bitcoin(sats: 5_000)

        // When outbound capacity is available, guard blocks spend
        XCTAssertThrowsError(
            try appState.ensureNoUnsettledSurplus(
                amountSats: 1_000,
                price: 100_000.0,
                outboundCapacityMsat: 5_000_000
            )
        )

        // When only unspendable reserve remains (outboundCapacity = 0), guard releases so funds are not trapped
        XCTAssertNoThrow(
            try appState.ensureNoUnsettledSurplus(
                amountSats: 1_000,
                price: 100_000.0,
                outboundCapacityMsat: 0
            )
        )
    }

    @MainActor
    func testCalculateSettlementAmountMsatSubSatAndRoundingEdgeCases() {
        let appState = AppState()

        // Sub-sat dollar amount ($0.0000001 at $100k/BTC = 0.0001 sat) floors to 0 msat
        let subSat = appState.calculateSettlementAmountMsat(
            dollarsFromPar: 0.0000001,
            price: 100_000.0,
            outboundCapacityMsat: 100_000_000
        )
        XCTAssertEqual(subSat, 0)

        // Fractional msat capacity (75,999 msat = 75.999 sats) floors to whole sat boundary (75,000 msat)
        let fractionalCapacity = appState.calculateSettlementAmountMsat(
            dollarsFromPar: 100.0,
            price: 100_000.0,
            outboundCapacityMsat: 75_999
        )
        XCTAssertEqual(fractionalCapacity, 75_000)

        // Zero or negative price returns 0 msat
        let zeroPrice = appState.calculateSettlementAmountMsat(
            dollarsFromPar: 50.0,
            price: 0.0,
            outboundCapacityMsat: 100_000_000
        )
        XCTAssertEqual(zeroPrice, 0)

        let negativePrice = appState.calculateSettlementAmountMsat(
            dollarsFromPar: 50.0,
            price: -100_000.0,
            outboundCapacityMsat: 100_000_000
        )
        XCTAssertEqual(negativePrice, 0)
    }

    func testStabilityServiceCalculateSettlementAmountMsatPureFunctionalCore() {
        // Pure calculation with no AppState or nodeService dependency
        let amount = StabilityService.calculateSettlementAmountMsat(
            dollarsFromPar: 100.0,
            price: 100_000.0,
            outboundCapacityMsat: 75_000_000,
            nextOutboundHtlcLimitMsat: 50_000_000
        )
        XCTAssertEqual(amount, 50_000_000)

        // When capacity is higher than needed, uncapped binds
        let uncappedBinds = StabilityService.calculateSettlementAmountMsat(
            dollarsFromPar: 20.0,
            price: 100_000.0,
            outboundCapacityMsat: 75_000_000,
            nextOutboundHtlcLimitMsat: 50_000_000
        )
        XCTAssertEqual(uncappedBinds, 20_000_000)

        // Non-positive price or 0 dollarsFromPar returns 0
        XCTAssertEqual(StabilityService.calculateSettlementAmountMsat(dollarsFromPar: 0.0, price: 100_000.0), 0)
        XCTAssertEqual(StabilityService.calculateSettlementAmountMsat(dollarsFromPar: 10.0, price: 0.0), 0)
    }

    @MainActor
    func testEnsureNoUnsettledSurplusExactTargetBoundary() {
        let appState = AppState()
        appState.stableChannel.isStableReceiver = true
        appState.stableChannel.userChannelId = "test-channel"
        appState.stableChannel.expectedUSD = USD(amount: 50.0)
        appState.stableChannel.backingSats = 60_000
        appState.stableChannel.stableReceiverBTC = Bitcoin(sats: 100_000)

        // Native balance = 40,000 sats.
        // Target balance = $50 @ $100k/BTC = 50,000 sats.
        // Total allowed spend before touching surplus = 40,000 + 50,000 = 90,000 sats.

        // Exactly 90,000 sats: overflow is 50,000 sats ($50.00), which equals target USD.
        // The guard condition is strictly greater (overflowUsd > expectedUSD), so this spend passes.
        XCTAssertNoThrow(
            try appState.ensureNoUnsettledSurplus(amountSats: 90_000, price: 100_000.0)
        )

        // 90,001 sats: overflow is 50,001 sats ($50.001), which exceeds target USD into LSP surplus.
        // The guard must block this spend.
        XCTAssertThrowsError(
            try appState.ensureNoUnsettledSurplus(amountSats: 90_001, price: 100_000.0)
        )
    }

    @MainActor
    func testEnsureNoUnsettledSurplusSkipsForProviderAndEmptyChannel() {
        let appState = AppState()

        // Provider position (not stable receiver): surplus guard never applies
        appState.stableChannel.isStableReceiver = false
        appState.stableChannel.userChannelId = "test-channel"
        appState.stableChannel.expectedUSD = USD(amount: 50.0)
        appState.stableChannel.backingSats = 60_000
        appState.stableChannel.stableReceiverBTC = Bitcoin(sats: 100_000)
        XCTAssertNoThrow(try appState.ensureNoUnsettledSurplus(amountSats: 95_000, price: 100_000.0))

        // Empty userChannelId: no active channel, guard returns without throwing
        appState.stableChannel.isStableReceiver = true
        appState.stableChannel.userChannelId = ""
        XCTAssertNoThrow(try appState.ensureNoUnsettledSurplus(amountSats: 95_000, price: 100_000.0))
    }

    @MainActor
    func testDetectOnchainDepositDefersWhenSweepingOrSplicePending() {
        let appState = AppState()
        appState.depositBaseline.sats = 5_000
        appState.onchainBalanceSats = 100_000

        // When isSweeping is true, deposit detection defers and the baseline is NOT advanced
        appState.isSweeping = true
        appState.detectOnchainDeposit()
        XCTAssertEqual(appState.depositBaseline.sats, 5_000)

        // When pendingSplice exists, deposit detection defers and the baseline is NOT advanced
        appState.isSweeping = false
        appState.pendingSplice = PendingSplice(
            paymentType: .spliceOut,
            amountSats: 20_000,
            address: "tb1qtestaddress"
        )
        appState.detectOnchainDeposit()
        XCTAssertEqual(appState.depositBaseline.sats, 5_000)
    }

    @MainActor
    func testDetectOnchainDepositDustFluctuationIgnored() throws {
        let tempDir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tempDir) }
        let dbService = try DatabaseService(dataDir: tempDir)
        let appState = AppState()
        appState.databaseService = dbService
        appState.depositBaseline.sats = 5_000
        // Increase of only 500 sats (< 1000 sats threshold)
        appState.onchainBalanceSats = 5_500

        appState.detectOnchainDeposit()
        // Baseline advances to avoid re-triggering
        XCTAssertEqual(appState.depositBaseline.sats, 5_500)

        // No onchain payment row recorded
        let payments = try dbService.paymentRepo.getRecentPayments(limit: 50)
        XCTAssertTrue(payments.isEmpty)
    }

    // MARK: - USD.toMsats Overflow Boundary

    func testUSDToMsatsOverflowBoundaryAtMaxDouble() {
        // Double(UInt64.max) is 2^64 (18446744073709551616.0).
        // A huge USD amount that evaluates to >= 2^64 millisats must clamp to UInt64.max rather than trapping.
        let hugeUSD = USD(amount: 1.0e18)
        let msats = BitcoinUnits.msats(usd: hugeUSD.amount, price: 1.0)
        XCTAssertEqual(msats, UInt64.max)

        // Exact boundary check: amount / price * 1e11 = 2^64
        let twoToThe64 = 18_446_744_073_709_551_616.0
        let boundaryAmount = twoToThe64 / 100_000_000.0 / 1000.0 * 100_000.0
        let boundaryUSD = USD(amount: boundaryAmount)
        XCTAssertEqual(BitcoinUnits.msats(usd: boundaryUSD.amount, price: 100_000.0), UInt64.max)
    }

    // MARK: - Ordinary send priced at a trusted price

    /// A real 64-hex channel id: the signed settlement envelope refuses anything else.
    private static let sendChannelId = String(repeating: "ab", count: 32)

    /// $100 backed by 100,000 sats, after a 50,000-sat send left the channel.
    @MainActor
    private func appAfterSend(dataDir: URL) throws -> AppState {
        let app = AppState()
        app.databaseService = try DatabaseService(dataDir: dataDir)
        app.stableChannel.channelId = Self.sendChannelId
        app.stableChannel.userChannelId = "7"
        app.stableChannel.isStableReceiver = true
        app.stableChannel.expectedUSD = USD(amount: 100)
        app.stableChannel.backingSats = 100_000
        app.stableChannel.stableReceiverBTC = Bitcoin(sats: 100_000)
        app.stableChannel.latestPrice = 100_000
        app.hasReadyChannel = true
        app.saveChannelToDB()
        _ = try app.databaseService?.paymentRepo.recordPayment(
            paymentId: "send-1", paymentType: "lightning", direction: "sent",
            amountMsat: 50_000_000, amountUSD: nil, btcPrice: nil, counterparty: nil,
            status: "pending"
        )
        app.concreteNodeService.channelsOverride = [makeMockChannel(
            channelId: Self.sendChannelId, userChannelId: "7",
            outboundCapacityMsat: 50_000_000, unspendablePunishmentReserve: 0
        )]
        return app
    }

    @MainActor
    func testOrdinarySendWithoutATrustedPriceWaitsForOne() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let app = try appAfterSend(dataDir: dir)
        let db = try XCTUnwrap(app.databaseService)
        // A price the app shows but has not checked against its feeds.
        app.priceService.currentPrice = 100_000
        XCTAssertEqual(app.accountingBTCPrice, 0)

        app.handlePaymentSuccessful(paymentId: "send-1", paymentHash: "hash-1", feePaidMsat: 0)

        XCTAssertEqual(db.paymentRepo.payment(paymentId: "send-1")?.status, "completed")
        XCTAssertEqual(app.stableChannel.stableReceiverBTC.sats, 50_000)
        XCTAssertEqual(try db.channelRepo.loadChannel(userChannelId: "7")?.expectedUSD, 100)
        XCTAssertEqual(try db.channelRepo.loadChannel(userChannelId: "7")?.backingSats, 100_000)

        // The first trusted price, $50,000, prices the 50,000 sats that left at $25.
        app.priceService.setPriceForTesting(50_000)
        app.runStabilityCheck()
        let books = try XCTUnwrap(db.channelRepo.loadChannel(userChannelId: "7"))
        XCTAssertEqual(books.expectedUSD, 75, accuracy: 1e-9)
        XCTAssertEqual(books.backingSats, 50_000)
        XCTAssertEqual(app.stableChannel.expectedUSD.amount, 75, accuracy: 1e-9)
    }

    @MainActor
    func testOrdinarySendWithATrustedPriceIsDeductedRightAway() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let app = try appAfterSend(dataDir: dir)
        let db = try XCTUnwrap(app.databaseService)
        app.priceService.setPriceForTesting(80_000)

        app.handlePaymentSuccessful(paymentId: "send-1", paymentHash: "hash-1", feePaidMsat: 0)

        // 50,000 sats at $80,000 is $40.
        let books = try XCTUnwrap(db.channelRepo.loadChannel(userChannelId: "7"))
        XCTAssertEqual(books.expectedUSD, 60, accuracy: 1e-9)
        XCTAssertEqual(books.backingSats, 50_000)
    }

    @MainActor
    func testAReceiveHidesTheWaitingDeductionUntilTheLspSync() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let app = try appAfterSend(dataDir: dir)
        let db = try XCTUnwrap(app.databaseService)
        app.priceService.currentPrice = 100_000
        app.handlePaymentSuccessful(paymentId: "send-1", paymentHash: "hash-1", feePaidMsat: 0)

        // 60,000 sats arrive before a trusted price: the channel holds more than the books.
        app.concreteNodeService.channelsOverride = [makeMockChannel(
            channelId: Self.sendChannelId, userChannelId: "7",
            outboundCapacityMsat: 110_000_000, unspendablePunishmentReserve: 0
        )]
        app.priceService.setPriceForTesting(100_000)
        app.runStabilityCheck()
        XCTAssertEqual(try db.channelRepo.loadChannel(userChannelId: "7")?.expectedUSD, 100)

        // The LSP booked the forwarded 50,000 sats at $100,000 and syncs the result.
        let sync = TradeControlMessage.Sync(
            channelId: Self.sendChannelId, userChannelId: "7", expectedUSD: 50, backingSats: 50_000,
            syncVersion: 1, correlation: nil
        )
        XCTAssertEqual(db.channelRepo.applyUncorrelatedSyncIfNewer(sync, trustedPrice: 100_000).status, .applied)

        let books = try XCTUnwrap(db.channelRepo.loadChannel(userChannelId: "7"))
        XCTAssertEqual(books.expectedUSD, 50, accuracy: 1e-9)
        XCTAssertEqual(books.backingSats, 50_000)
    }

    @MainActor
    func testAPaymentToTheLspWaitsForTheLspsBooksOfAWaitingSend() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let app = try appAfterSend(dataDir: dir)
        let db = try XCTUnwrap(app.databaseService)
        var sentMsat: [UInt64] = []
        app.concreteNodeService.lightningSyncAgeSecsOverride = 0
        app.concreteNodeService.signMessageOverride = { _ in "sig" }
        app.concreteNodeService.sendStabilityPaymentOverride = { amountMsat, _, _ in
            sentMsat.append(amountMsat)
            return String(repeating: "e", count: 64)
        }
        app.priceService.currentPrice = 100_000
        app.handlePaymentSuccessful(paymentId: "send-1", paymentHash: "hash-1", feePaidMsat: 0)
        // The extension reads the same mark.
        let extensionDB = SQLitePaymentDatabase(dbPath: dir.appendingPathComponent(DatabaseService.dbFilename).path)
        XCTAssertEqual(extensionDB.awaitsLspBooks(), true)

        // The price rises 10% before the LSP's books for the send land.
        app.priceService.setPriceForTesting(110_000)
        app.runStabilityCheck()
        XCTAssertEqual(sentMsat, [])

        // The LSP booked the 50,000 sats at $100,000: $50 left, worth $55 now.
        let sync = TradeControlMessage.Sync(
            channelId: Self.sendChannelId, userChannelId: "7", expectedUSD: 50, backingSats: 50_000,
            syncVersion: 1, correlation: nil
        )
        XCTAssertEqual(db.channelRepo.applyUncorrelatedSyncIfNewer(sync, trustedPrice: 110_000).status, .applied)
        let books = try XCTUnwrap(db.channelRepo.loadChannel(userChannelId: "7"))
        app.stableChannel.expectedUSD = USD(amount: books.expectedUSD)
        app.stableChannel.backingSats = books.backingSats
        XCTAssertEqual(extensionDB.awaitsLspBooks(), false)
        app.runStabilityCheck()

        // The LSP is owed $5 at $110,000.
        XCTAssertEqual(sentMsat, [4_545_000])
    }

    @MainActor
    func testTheWaitForTheLspsBooksEndsAfterAnHour() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let app = try appAfterSend(dataDir: dir)
        let db = try XCTUnwrap(app.databaseService)
        app.priceService.currentPrice = 100_000
        app.handlePaymentSuccessful(paymentId: "send-1", paymentHash: "hash-1", feePaidMsat: 0)

        XCTAssertTrue(try db.channelRepo.awaitsLspBooks())
        let later = Date().addingTimeInterval(TimeInterval(SharedPaymentSQL.awaitLspBooksMaxSecs + 1))
        XCTAssertFalse(try db.channelRepo.awaitsLspBooks(now: later))
        // Dropped, so the next check does not wait either.
        XCTAssertFalse(try db.channelRepo.awaitsLspBooks())
    }

    /// Records the stability payments the app sends.
    @MainActor
    private func recordPayments(_ app: AppState) -> () -> [UInt64] {
        var sentMsat: [UInt64] = []
        app.concreteNodeService.lightningSyncAgeSecsOverride = 0
        app.concreteNodeService.signMessageOverride = { _ in "sig" }
        app.concreteNodeService.sendStabilityPaymentOverride = { amountMsat, _, _ in
            sentMsat.append(amountMsat)
            return String(repeating: "e", count: 64)
        }
        return { sentMsat }
    }

    /// The LSP's sync for the send ($50 backed by 50,000 sats) lands at [price].
    @MainActor
    private func lspBooksLand(_ app: AppState, _ db: DatabaseService, at price: Double = 110_000) throws {
        let sync = TradeControlMessage.Sync(
            channelId: Self.sendChannelId, userChannelId: "7", expectedUSD: 50, backingSats: 50_000,
            syncVersion: 1, correlation: nil
        )
        XCTAssertEqual(db.channelRepo.applyUncorrelatedSyncIfNewer(sync, trustedPrice: price).status, .applied)
        let books = try XCTUnwrap(db.channelRepo.loadChannel(userChannelId: "7"))
        app.stableChannel.expectedUSD = USD(amount: books.expectedUSD)
        app.stableChannel.backingSats = books.backingSats
    }

    @MainActor
    func testAPaymentToTheLspAfterAReceivePaysWhatTheLspsBooksOwe() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let app = try appAfterSend(dataDir: dir)
        let db = try XCTUnwrap(app.databaseService)
        let sent = recordPayments(app)
        app.priceService.currentPrice = 100_000
        app.handlePaymentSuccessful(paymentId: "send-1", paymentHash: "hash-1", feePaidMsat: 0)

        // 60,000 sats arrive: the books no longer sit above the channel balance.
        app.concreteNodeService.channelsOverride = [makeMockChannel(
            channelId: Self.sendChannelId, userChannelId: "7",
            outboundCapacityMsat: 110_000_000, unspendablePunishmentReserve: 0
        )]
        app.handlePaymentReceived(
            paymentId: "recv-1", amountMsat: 60_000_000, paymentHash: "hash-2", customRecords: []
        )
        app.priceService.setPriceForTesting(110_000)
        app.runStabilityCheck()
        XCTAssertEqual(sent(), [])

        try lspBooksLand(app, db)
        XCTAssertEqual(app.stableChannel.backingSats, 50_000)
        app.runStabilityCheck()

        // $55 of backing against $50: the LSP is owed $5 at $110,000.
        XCTAssertEqual(sent(), [4_545_000])
    }

    @MainActor
    func testAPaymentToTheLspAfterARepairAndAReceivePaysWhatTheLspsBooksOwe() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let app = try appAfterSend(dataDir: dir)
        let db = try XCTUnwrap(app.databaseService)
        let sent = recordPayments(app)
        app.priceService.currentPrice = 100_000
        app.handlePaymentSuccessful(paymentId: "send-1", paymentHash: "hash-1", feePaidMsat: 0)

        // The price returns at $110,000: the repair books the send at that price and the payment
        // waits. Then 60,000 sats arrive.
        app.priceService.setPriceForTesting(110_000)
        app.runStabilityCheck()
        app.concreteNodeService.channelsOverride = [makeMockChannel(
            channelId: Self.sendChannelId, userChannelId: "7",
            outboundCapacityMsat: 110_000_000, unspendablePunishmentReserve: 0
        )]
        app.handlePaymentReceived(
            paymentId: "recv-1", amountMsat: 60_000_000, paymentHash: "hash-2", customRecords: []
        )
        app.runStabilityCheck()
        XCTAssertEqual(sent(), [])

        // The LSP's books raise the target back to $50, on its 50,000 sats.
        try lspBooksLand(app, db)
        XCTAssertEqual(app.stableChannel.backingSats, 50_000)
        app.runStabilityCheck()

        XCTAssertEqual(sent(), [4_545_000])
    }

    @MainActor
    func testAfterAPriceFallTheLspsBooksSetTheBacking() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let app = try appAfterSend(dataDir: dir)
        let db = try XCTUnwrap(app.databaseService)
        let sent = recordPayments(app)
        app.priceService.currentPrice = 100_000
        app.handlePaymentSuccessful(paymentId: "send-1", paymentHash: "hash-1", feePaidMsat: 0)

        // The price returns 10% lower: the repair books the send at $90,000.
        app.priceService.setPriceForTesting(90_000)
        app.runStabilityCheck()

        try lspBooksLand(app, db, at: 90_000)
        XCTAssertEqual(app.stableChannel.backingSats, 50_000)

        // At $110,000 the LSP is owed $5, as its books say.
        app.priceService.setPriceForTesting(110_000)
        app.runStabilityCheck()
        XCTAssertEqual(sent(), [4_545_000])
    }

    @MainActor
    func testALaterCorrectionKeepsTheWalletsOwnBacking() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let app = try appAfterSend(dataDir: dir)
        let db = try XCTUnwrap(app.databaseService)
        try db.channelRepo.markAwaitingLspBooks(paymentId: "send", userChannelId: "7")
        try lspBooksLand(app, db, at: 100_000)

        // The send's mark is answered, though still stored: no payment check has dropped it.
        let correction = TradeControlMessage.Sync(
            channelId: Self.sendChannelId, userChannelId: "7", expectedUSD: 60, backingSats: 30_000,
            syncVersion: 2, correlation: nil
        )
        XCTAssertEqual(db.channelRepo.applyUncorrelatedSyncIfNewer(correction, trustedPrice: 100_000).status, .applied)

        // $10 more at $100,000 on the wallet's own 50,000, not the LSP's 30,000.
        XCTAssertGreaterThan(try XCTUnwrap(db.channelRepo.loadChannel(userChannelId: "7")).backingSats, 59_000)
    }

    @MainActor
    func testAPaymentToTheLspWaitsForItsBooksAfterARepair() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        // The notification extension handled the send's success, so the send left no mark.
        let app = try appAfterSend(dataDir: dir)
        let db = try XCTUnwrap(app.databaseService)
        try db.paymentRepo.updatePaymentStatus(paymentId: "send-1", status: "completed")
        let sent = recordPayments(app)
        app.priceService.setPriceForTesting(110_000)
        app.runStabilityCheck()
        XCTAssertEqual(sent(), [])

        try lspBooksLand(app, db)
        app.runStabilityCheck()

        XCTAssertEqual(sent(), [4_545_000])
    }

    @MainActor
    func testAWaitStampedWhileTheClockRanAheadDoesNotOutliveTheHour() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let app = try appAfterSend(dataDir: dir)
        let db = try XCTUnwrap(app.databaseService)
        try db.channelRepo.markAwaitingLspBooks(
            paymentId: "ahead", userChannelId: "7", now: Date().addingTimeInterval(86_400)
        )

        let extensionDB = SQLitePaymentDatabase(dbPath: dir.appendingPathComponent(DatabaseService.dbFilename).path)
        XCTAssertEqual(extensionDB.awaitsLspBooks(), false)
        XCTAssertFalse(try db.channelRepo.awaitsLspBooks())
    }

    // MARK: - Mock ChannelDetails Helper

    private func makeMockChannel(
        channelId: String = "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20",
        userChannelId: String = "test-chan-1",
        outboundCapacityMsat: UInt64,
        nextOutboundHtlcLimitMsat: UInt64? = nil,
        unspendablePunishmentReserve: UInt64 = 25_000,
        channelValueSats: UInt64 = 200_000,
        isChannelReady: Bool = true
    ) -> ChannelDetails {
        ChannelDetails(
            channelId: channelId,
            counterpartyNodeId: "020202020202020202020202020202020202020202020202020202020202020202",
            fundingTxo: nil,
            fundingRedeemScript: nil,
            shortChannelId: nil,
            outboundScidAlias: nil,
            inboundScidAlias: nil,
            channelValueSats: channelValueSats,
            unspendablePunishmentReserve: unspendablePunishmentReserve,
            userChannelId: userChannelId,
            feerateSatPer1000Weight: 253,
            outboundCapacityMsat: outboundCapacityMsat,
            inboundCapacityMsat: 100_000_000,
            confirmationsRequired: 1,
            confirmations: 6,
            isOutbound: true,
            isChannelReady: isChannelReady,
            isUsable: isChannelReady,
            isAnnounced: false,
            cltvExpiryDelta: 144,
            counterpartyUnspendablePunishmentReserve: 25_000,
            counterpartyOutboundHtlcMinimumMsat: 1_000,
            counterpartyOutboundHtlcMaximumMsat: 200_000_000,
            counterpartyForwardingInfoFeeBaseMsat: 1_000,
            counterpartyForwardingInfoFeeProportionalMillionths: 100,
            counterpartyForwardingInfoCltvExpiryDelta: 144,
            nextOutboundHtlcLimitMsat: nextOutboundHtlcLimitMsat ?? outboundCapacityMsat,
            nextOutboundHtlcMinimumMsat: 1_000,
            forceCloseSpendDelay: 144,
            inboundHtlcMinimumMsat: 1_000,
            inboundHtlcMaximumMsat: 200_000_000,
            config: ChannelConfig(
                forwardingFeeProportionalMillionths: 100,
                forwardingFeeBaseMsat: 1000,
                cltvExpiryDelta: 144,
                maxDustHtlcExposure: .fixedLimit(limitMsat: 5_000_000),
                forceCloseAvoidanceMaxFeeSatoshis: 10_000,
                acceptUnderpayingHtlcs: false
            ),
            channelShutdownState: nil
        )
    }

    @MainActor
    func testCalculateSettlementAmountMsatSelectsMatchingUserChannel() {
        let appState = AppState()
        appState.stableChannel.userChannelId = "target-chan"

        let otherChan = makeMockChannel(
            channelId: "other-chan-id",
            userChannelId: "other-chan",
            outboundCapacityMsat: 20_000_000
        )
        let targetChan = makeMockChannel(
            channelId: "target-chan-id",
            userChannelId: "target-chan",
            outboundCapacityMsat: 50_000_000
        )

        appState.concreteNodeService.channelsOverride = [otherChan, targetChan]

        // Dollars from par: $100 at $100k/BTC = 100,000,000 msat.
        // Should select targetChan (50_000_000 msat capacity), NOT otherChan (20_000_000 msat)
        let amount = appState.calculateSettlementAmountMsat(dollarsFromPar: 100.0, price: 100_000.0)
        XCTAssertEqual(amount, 50_000_000)
    }

    @MainActor
    func testRunStabilityCheckZeroTargetCappedWithReserveSettlesSuccessfully() throws {
        let tempDir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tempDir) }
        let dbService = try DatabaseService(dataDir: tempDir)

        let appState = AppState()
        appState.databaseService = dbService
        appState.priceService.setPriceForTesting(100_000.0)

        // Zero-target position with 100,000 backing sats residue (above-par surplus)
        let channelId = "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20"
        let userChannelId = "test-chan-1"
        let counterparty = "020202020202020202020202020202020202020202020202020202020202020202"

        appState.stableChannel.channelId = channelId
        appState.stableChannel.userChannelId = userChannelId
        appState.stableChannel.counterparty = counterparty
        appState.stableChannel.isStableReceiver = true
        appState.stableChannel.expectedUSD = USD(amount: 0.0)
        appState.stableChannel.backingSats = 100_000
        appState.stableChannel.stableReceiverBTC = Bitcoin(sats: 100_000)
        appState.stableChannel.lastStabilityPayment = 0
        appState.saveChannelToDB()

        // Ready channel with 75,000 sats spendable capacity and 25,000 sat reserve.
        // Total balance is 100,000 sats, but only 75,000 sats (75,000,000 msat) can be sent.
        let channel = makeMockChannel(
            channelId: channelId,
            userChannelId: userChannelId,
            outboundCapacityMsat: 75_000_000,
            unspendablePunishmentReserve: 25_000,
            channelValueSats: 200_000,
            isChannelReady: true
        )
        appState.concreteNodeService.channelsOverride = [channel]
        appState.concreteNodeService.lightningSyncAgeSecsOverride = 10
        appState.concreteNodeService.signMessageOverride = { _ in "mock-signature" }

        var paymentSentMsat: UInt64?
        var paymentSentTo: PublicKey?
        appState.concreteNodeService.sendStabilityPaymentOverride = { amountMsat, toNode, _ in
            paymentSentMsat = amountMsat
            paymentSentTo = toNode
            return "mock-payment-id-123"
        }

        // Execute runStabilityCheck
        appState.runStabilityCheck()

        // Verify: settlement was capped to 75,000,000 msat, post-claim recheck matched,
        // and payment was successfully sent!
        XCTAssertEqual(paymentSentMsat, 75_000_000)
        XCTAssertEqual(paymentSentTo, counterparty)

        // Verify happy path post-conditions:
        // 1. Payment recorded in paymentRepo
        let recorded = dbService.paymentRepo.payment(paymentId: "mock-payment-id-123")
        XCTAssertNotNil(recorded)
        XCTAssertEqual(recorded?.amountMsat, 75_000_000)
        XCTAssertEqual(recorded?.paymentType, "stability")
        XCTAssertEqual(recorded?.direction, "sent")

        // 2. Channel backing was decremented by 75,000 sats in DB (from 100,000 to 25,000 sats)
        let updatedChannel = try dbService.channelRepo.loadChannel(userChannelId: userChannelId)
        XCTAssertEqual(updatedChannel?.backingSats, 25_000)

        // 3. Pending send marker was successfully cleared upon DB commit
        XCTAssertNil(dbService.stabilityRepo.loadPendingSend())
        XCTAssertTrue(appState.stableChannel.paymentMade)
    }

    @MainActor
    func testRunStabilityCheckAbortsWhenBooksActuallyChangeAfterDecision() throws {
        let tempDir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tempDir) }
        let dbService = try DatabaseService(dataDir: tempDir)

        let appState = AppState()
        appState.databaseService = dbService
        appState.priceService.setPriceForTesting(100_000.0)

        let channelId = "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20"
        let userChannelId = "test-chan-changed"
        let counterparty = "020202020202020202020202020202020202020202020202020202020202020202"

        appState.stableChannel.channelId = channelId
        appState.stableChannel.userChannelId = userChannelId
        appState.stableChannel.counterparty = counterparty
        appState.stableChannel.isStableReceiver = true
        appState.stableChannel.expectedUSD = USD(amount: 0.0)
        appState.stableChannel.backingSats = 100_000
        appState.stableChannel.stableReceiverBTC = Bitcoin(sats: 100_000)
        appState.stableChannel.lastStabilityPayment = 0

        // In DB, save with backingSats = 0 (simulating concurrent rebalance / books changed)
        try dbService.channelRepo.saveChannel(
            channelId: channelId,
            userChannelId: userChannelId,
            expectedUSD: 0.0,
            backingSats: 0,
            nativeSats: 100_000,
            note: "",
            receiverSats: 100_000,
            latestPrice: 100_000.0
        )

        let channel = makeMockChannel(
            channelId: channelId,
            userChannelId: userChannelId,
            outboundCapacityMsat: 75_000_000,
            unspendablePunishmentReserve: 25_000,
            channelValueSats: 200_000,
            isChannelReady: true
        )
        appState.concreteNodeService.channelsOverride = [channel]
        appState.concreteNodeService.lightningSyncAgeSecsOverride = 10
        appState.concreteNodeService.signMessageOverride = { _ in "mock-signature" }

        var paymentAttempted = false
        appState.concreteNodeService.sendStabilityPaymentOverride = { _, _, _ in
            paymentAttempted = true
            return "unexpected-payment-id"
        }

        // Execute runStabilityCheck
        appState.runStabilityCheck()

        // Since DB books had backingSats = 0, recheck evaluates to 0 msat != 75_000_000 msat,
        // so it safely clears the send slot and does NOT send payment.
        XCTAssertFalse(paymentAttempted)
        XCTAssertNil(dbService.stabilityRepo.loadPendingSend())
    }

    @MainActor
    func testRunStabilityCheckCapsSettlementToNextOutboundHtlcLimitWhenLowerThanCapacity() throws {
        let tempDir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tempDir) }
        let dbService = try DatabaseService(dataDir: tempDir)

        let appState = AppState()
        appState.databaseService = dbService
        appState.priceService.setPriceForTesting(100_000.0)

        let channelId = "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20"
        let userChannelId = "test-chan-1"
        let counterparty = "020202020202020202020202020202020202020202020202020202020202020202"

        appState.stableChannel.channelId = channelId
        appState.stableChannel.userChannelId = userChannelId
        appState.stableChannel.counterparty = counterparty
        appState.stableChannel.isStableReceiver = true
        appState.stableChannel.expectedUSD = USD(amount: 0.0)
        appState.stableChannel.backingSats = 100_000
        appState.stableChannel.stableReceiverBTC = Bitcoin(sats: 100_000)
        appState.stableChannel.lastStabilityPayment = 0
        appState.saveChannelToDB()

        // Outbound capacity is 75,000 sats (75,000,000 msat), but nextOutboundHtlcLimitMsat is 50,000 sats (50,000,000
        // msat)
        let channel = makeMockChannel(
            channelId: channelId,
            userChannelId: userChannelId,
            outboundCapacityMsat: 75_000_000,
            nextOutboundHtlcLimitMsat: 50_000_000,
            unspendablePunishmentReserve: 25_000,
            channelValueSats: 200_000,
            isChannelReady: true
        )
        appState.concreteNodeService.channelsOverride = [channel]
        appState.concreteNodeService.lightningSyncAgeSecsOverride = 10
        appState.concreteNodeService.signMessageOverride = { _ in "mock-signature" }

        var paymentSentMsat: UInt64?
        appState.concreteNodeService.sendStabilityPaymentOverride = { amountMsat, _, _ in
            paymentSentMsat = amountMsat
            return "mock-payment-id-htlc-limit"
        }

        appState.runStabilityCheck()

        // Settlement was capped to nextOutboundHtlcLimitMsat (50,000,000 msat)
        XCTAssertEqual(paymentSentMsat, 50_000_000)

        let recorded = dbService.paymentRepo.payment(paymentId: "mock-payment-id-htlc-limit")
        XCTAssertNotNil(recorded)
        XCTAssertEqual(recorded?.amountMsat, 50_000_000)
        XCTAssertEqual(recorded?.amountUSD, 50.0)

        let updatedChannel = try dbService.channelRepo.loadChannel(userChannelId: userChannelId)
        XCTAssertEqual(updatedChannel?.backingSats, 50_000)
        XCTAssertNil(dbService.stabilityRepo.loadPendingSend())
        XCTAssertTrue(appState.stableChannel.paymentMade)
    }

    @MainActor
    func testDetectOnchainDepositConsumesMarkerDuringChannelClosing() throws {
        let tempDir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tempDir) }
        let dbService = try DatabaseService(dataDir: tempDir)

        let appState = AppState()
        appState.databaseService = dbService
        appState.isChannelClosing = true

        // Insert pending channel_close operation with expected 100,000 sats
        _ = dbService.pendingOpRepo.insertPendingOperation(
            opId: "close-op-1",
            opType: "channel_close",
            fundingOutpointTxid: "chan-txid",
            fundingOutpointVout: 0,
            balanceSats: 100_000,
            balanceUsd: 100.0,
            btcPrice: 100_000.0,
            counterparty: "node-1"
        )

        appState.depositBaseline.sats = 0
        appState.onchainBalanceSats = 99_000

        // Sweep arrives while channel is closing
        appState.detectOnchainDeposit()
        XCTAssertEqual(appState.depositBaseline.sats, 99_000)

        // Marker must be consumed in database
        let consumed = try dbService.rawSQL.query(
            "SELECT 1 FROM consumed_close_sweeps WHERE payment_id = 'close-op-1'"
        )
        XCTAssertFalse(consumed.isEmpty)

        // Now close finishes and later close txid resolves
        appState.isChannelClosing = false
        dbService.pendingOpRepo.updatePendingOperation(
            opId: "close-op-1",
            closingTxid: "close-txid",
            status: "completed"
        )
        try dbService.paymentRepo.recordPayment(
            paymentId: "close-op-1",
            paymentType: "channel_close",
            direction: "received",
            amountMsat: 100_000_000,
            amountUSD: 100.0,
            btcPrice: 100_000.0,
            counterparty: "node-1",
            status: "completed"
        )

        // An independent 100,000 sat deposit arrives later
        appState.onchainBalanceSats = 199_000
        appState.detectOnchainDeposit()

        // Because the close sweep was already consumed, this deposit is NOT swallowed as a sweep
        let depositPayments = (try? dbService.paymentRepo.getRecentPayments(limit: 10))?
            .filter { $0.paymentType == "onchain" && $0.direction == "received" } ?? []
        XCTAssertEqual(depositPayments.count, 1)
        XCTAssertEqual(depositPayments.first?.amountMsat, 100_000_000)
    }

    func testUpdateBalancesNoRowBranchTracksUnhedgedReceiverBalance() {
        // 1. Live channel differs from in-memory stable channel
        let staleUserChannelId = "stale_id"
        let liveUserChannelId = "live_id"
        let liveReceiverSats: UInt64 = 150_000

        let mockChannel = makeMockChannel(
            userChannelId: liveUserChannelId,
            outboundCapacityMsat: liveReceiverSats * 1000,
            unspendablePunishmentReserve: 0,
            channelValueSats: liveReceiverSats * 2,
            isChannelReady: true
        )

        // 2. Drive updateBalances with the mismatched channel IDs
        var sc = StableChannel.default
        sc.userChannelId = staleUserChannelId
        sc.expectedUSD = USD(amount: 100.0)
        sc.backingSats = 50_000
        sc.nativeChannelBTC = Bitcoin(sats: 10_000)

        _ = StabilityService.updateBalances(
            &sc,
            channels: [ChannelSnapshot(mockChannel)],
            onchainBalanceSats: 0,
            price: 100_000.0
        )

        // 3. Apply the no-row DB reset branch
        sc.expectedUSD = USD(amount: 0.0)
        sc.backingSats = 0
        sc.note = ""

        // 4. Call recomputeNative
        StabilityService.recomputeNative(&sc)

        // 5. Assert nativeChannelBTC == liveReceiverSats and expectedUSD == 0
        XCTAssertEqual(sc.expectedUSD.amount, 0.0, accuracy: 0.001)
        XCTAssertEqual(sc.nativeChannelBTC.sats, liveReceiverSats)
    }
}

// MARK: - Incoming stability allocation (#320)

extension StabilityServiceTests {
    private func incoming(_ current: Int64, _ expected: Double, _ price: Double, _ amount: Int64) -> Int64? {
        StabilityAllocation.backingAfterIncomingStability(
            currentBackingSats: current,
            expectedUSD: expected,
            price: price,
            amountSats: amount
        )
    }

    func testIncomingStabilityMatchesRustShortfallAndExcessRules() {
        XCTAssertEqual(incoming(9_000, 10.0, 100_000.0, 1_000), 10_000)
        XCTAssertEqual(incoming(9_000, 10.0, 100_000.0, 5_000), 10_000)
        XCTAssertEqual(incoming(10_000, 10.0, 110_000.0, 1_000), 10_000)
        XCTAssertEqual(incoming(10_001, 10.0, 100_000.0, 1_000), 10_001)
    }

    func testIncomingStabilityRejectsInvalidBooksAndUnrepresentableTargets() {
        for target in [-1.0, Double.nan, Double.infinity, Double.greatestFiniteMagnitude] {
            XCTAssertNil(incoming(9_000, target, 100_000.0, 500))
        }
        XCTAssertNil(incoming(-1, 10.0, 100_000.0, 500))
        XCTAssertNil(incoming(9_000, 10.0, 100_000.0, 0))
        XCTAssertNil(incoming(9_000, 10.0, 100_000.0, -1))
        XCTAssertNil(incoming(0, Double(Int64.max), 100_000_000.0, 1))
        for price in [0.0, -1.0, Double.nan, Double.infinity] {
            XCTAssertNil(incoming(9_000, 10.0, price, 500))
        }
    }

    func testIncomingStabilityCapsBeforeAddingToAvoidOverflow() {
        XCTAssertEqual(incoming(9_000, 10.0, 100_000.0, Int64.max), 10_000)
    }

    func testIncomingStabilityUsesWholeSatsEvenForSubCentTargets() {
        XCTAssertEqual(incoming(0, 0.0009, 100_000.0, 500), 0)
        XCTAssertEqual(incoming(0, 0.0099, 100_000.0, 500), 9)
        XCTAssertEqual(incoming(20, 0.0099, 100_000.0, 500), 20)
    }

    func testBackingAfterPaymentOnlyCapsIncomingStability() {
        let cap: (String, String, Int64) -> Int64? = { type, direction, delta in
            StabilityAllocation.backingAfterPayment(
                currentBackingSats: 9_000,
                expectedUSD: 10.0,
                price: 100_000.0,
                deltaSats: delta,
                paymentType: type,
                direction: direction
            )
        }
        XCTAssertEqual(cap("stability", "received", 5_000), 10_000)
        // Outgoing sats already moved: keep the floor-at-zero debit clamp.
        XCTAssertEqual(cap("stability", "sent", -4_000), 5_000)
        XCTAssertEqual(cap("stability", "sent", -20_000), 0)
        // A missing receipt price fails the incoming credit so the row is retried.
        XCTAssertNil(StabilityAllocation.backingAfterPayment(
            currentBackingSats: 9_000,
            expectedUSD: 10.0,
            price: nil,
            deltaSats: 5_000,
            paymentType: "stability",
            direction: "received"
        ))
    }

    func testBackingLimitWithoutNewDebtAllowsTheNewTargetPlusWhatWasOwed() {
        let limit: (UInt64, Double, Double, Double) -> UInt64? = { backing, current, new, price in
            StabilityAllocation.backingLimitWithoutNewDebt(
                currentBackingSats: backing,
                currentExpectedUSD: current,
                newExpectedUSD: new,
                price: price
            )
        }
        // Nothing owed before: only the new target's own sats.
        XCTAssertEqual(limit(10_000, 10.0, 0.0, 100_000.0), 0)
        XCTAssertEqual(limit(10_000, 10.0, 5.0, 100_000.0), 5_000)
        XCTAssertEqual(limit(10_000, 10.0, 20.0, 100_000.0), 20_000)
        // 500 sats owed before stay owed.
        XCTAssertEqual(limit(10_500, 10.0, 0.0, 100_000.0), 500)
        XCTAssertEqual(limit(10_500, 10.0, 5.0, 100_000.0), 5_500)
        // Backing below the target is a shortfall, not a debt.
        XCTAssertEqual(limit(9_000, 10.0, 5.0, 100_000.0), 5_000)

        for invalid in [-1.0, Double.nan, Double.infinity] {
            XCTAssertNil(limit(10_000, invalid, 5.0, 100_000.0))
            XCTAssertNil(limit(10_000, 10.0, invalid, 100_000.0))
        }
        for price in [0.0, -1.0, Double.nan] {
            XCTAssertNil(limit(10_000, 10.0, 5.0, price))
        }
        XCTAssertNil(limit(UInt64.max, 0.0, 10.0, 100_000.0))
    }

    func testDriftNeedsSettlementOnlyPastBothThresholds() {
        let settles = StabilizationPolicy.driftNeedsSettlement
        XCTAssertTrue(settles(0.25, 100.0))
        XCTAssertTrue(settles(-0.25, 100.0))
        XCTAssertFalse(settles(0.24, 100.0), "Under the dollar threshold")
        XCTAssertFalse(settles(0.90, 1_000.0), "Under the percent threshold")
        XCTAssertTrue(settles(1.10, 1_000.0))
        XCTAssertTrue(settles(0.25, 0.0), "A closed position still settles what is left")
        XCTAssertFalse(settles(.nan, 100.0))
    }

    func testSettlementAmountIsWholeSatsForEitherDirectionOfDrift() {
        XCTAssertEqual(StabilizationPolicy.settlementAmountMsat(dollarsFromPar: 1.0, price: 100_000.0), 1_000_000)
        XCTAssertEqual(StabilizationPolicy.settlementAmountMsat(dollarsFromPar: -1.0, price: 100_000.0), 1_000_000)
        XCTAssertEqual(StabilizationPolicy.settlementAmountMsat(dollarsFromPar: 1.0, price: 90_000.0), 1_111_000)
        XCTAssertEqual(StabilizationPolicy.settlementAmountMsat(dollarsFromPar: 1.0, price: 0.0), 0)
        XCTAssertEqual(StabilizationPolicy.settlementAmountMsat(dollarsFromPar: .nan, price: 100_000.0), 0)
    }

    func testSignedJSONKeepsTheExactBytesAndReadsNumbersStrictly() throws {
        XCTAssertEqual(SignedJSON.text(["b": "x/y", "a": 1]), #"{"a":1,"b":"x/y"}"#)
        let envelope = try SignedJSON.envelope(payload: "p", signature: "s")
        XCTAssertEqual(String(data: envelope, encoding: .utf8), #"{"payload":"p","signature":"s"}"#)
        XCTAssertNil(SignedJSON.text(["a": Double.nan]))
        XCTAssertEqual(SignedJSON.double(1.5), 1.5)
        XCTAssertNil(SignedJSON.double(true))
        XCTAssertEqual(SignedJSON.integer(7), 7)
        XCTAssertNil(SignedJSON.integer(1.5))
        XCTAssertNil(SignedJSON.integer(true))
    }

    // MARK: - Outgoing overflow repair (#318)

    func testOverflowRepairDeductsOnlyTheOverflowAndIsIdempotent() throws {
        let repair = try XCTUnwrap(StabilityService.overflowRepair(
            expectedUSD: 10.0,
            backingSats: 10_000,
            receiverSats: 9_000,
            price: 100_000.0
        ))
        XCTAssertEqual(repair.overflowSats, 1_000)
        XCTAssertEqual(repair.newExpectedUSD, 9.0, accuracy: 0.000001)
        XCTAssertEqual(repair.usdDeducted, 1.0, accuracy: 0.000001)
        XCTAssertNil(StabilityService.overflowRepair(
            expectedUSD: 9.0,
            backingSats: 9_000,
            receiverSats: 9_000,
            price: 100_000.0
        ))
        XCTAssertNil(StabilityService.overflowRepair(
            expectedUSD: 10.0,
            backingSats: 10_000,
            receiverSats: 9_000,
            price: 0
        ))
    }

    func testOverflowRepairReportsOnlyTheTargetDropPastZero() throws {
        let repair = try XCTUnwrap(StabilityService.overflowRepair(
            expectedUSD: 1.0,
            backingSats: 10_000,
            receiverSats: 5_000,
            price: 100_000.0
        ))
        XCTAssertEqual(repair.newExpectedUSD, 0.0)
        XCTAssertEqual(repair.usdDeducted, 1.0, accuracy: 0.000001)
    }
}

/// Shared unit conversion and price selection that replaced repeated inline formulas.
final class SharedUnitAndPriceRuleTests: XCTestCase {
    func testConversionsMatchTheInlineFormulasTheyReplaced() {
        XCTAssertEqual(BitcoinUnits.usd(sats: UInt64(150_000), price: 60000), 90, accuracy: 1e-9)
        XCTAssertEqual(BitcoinUnits.usd(msats: UInt64(150_000_000), price: 60000), 90, accuracy: 1e-9)
        XCTAssertEqual(BitcoinUnits.sats(usd: 90, price: 60000), 150_000, accuracy: 1e-6)
        XCTAssertEqual(Constants.satsInBTC, 100_000_000)
    }

    func testFloorTargetSatsRoundsDownAndRejectsUnrepresentableTargets() {
        XCTAssertEqual(BitcoinUnits.floorTargetSats(usd: 1, price: 3), 33_333_333)
        XCTAssertEqual(BitcoinUnits.floorTargetSats(usd: 0, price: 50000), 0)
        XCTAssertNil(BitcoinUnits.floorTargetSats(usd: 1, price: 0))
        XCTAssertNil(BitcoinUnits.floorTargetSats(usd: -1, price: 1))
        XCTAssertNil(BitcoinUnits.floorTargetSats(usd: .infinity, price: 1))
        XCTAssertNil(BitcoinUnits.floorTargetSats(usd: 1e30, price: 1))
    }

    func testFirstPositivePriceSkipsZeroNegativeAndNonFinite() {
        XCTAssertEqual(StabilityService.firstPositivePrice(0, -1, .nan, .infinity, 42, 7), 42)
        XCTAssertEqual(StabilityService.firstPositivePrice(0, 0), 0)
    }

    func testReceiptPriceUsesTheAccountingPriceOnlyForStabilityReceipts() {
        XCTAssertEqual(
            StabilityService.receiptPrice(isStabilityPayment: true, accountingPrice: 100, bookedPrice: 90), 100
        )
        XCTAssertEqual(
            StabilityService.receiptPrice(isStabilityPayment: false, accountingPrice: 100, bookedPrice: 90), 90
        )
    }

    func testReconcileOutgoingReportsTheSameDropAsTheOverflowRepair() {
        var sc = StableChannel.default
        sc.expectedUSD = USD(amount: 10)
        sc.backingSats = 10000
        sc.stableReceiverBTC = Bitcoin(sats: 9000)

        let deducted = StabilityService.reconcileOutgoing(&sc, price: 100_000)

        XCTAssertEqual(try XCTUnwrap(deducted), 1, accuracy: 1e-9)
        XCTAssertEqual(sc.expectedUSD.amount, 9, accuracy: 1e-9)
        XCTAssertEqual(sc.backingSats, 9000)
        XCTAssertNil(StabilityService.reconcileOutgoing(&sc, price: 100_000), "a retry deducts nothing")
    }

    func testChainLookupURLsPutTheConfiguredChainFirstWithoutDuplicates() {
        XCTAssertEqual(
            Constants.chainLookupURLs(preferred: "https://custom/api"),
            ["https://custom/api"] + Constants.esploraChainURLs
        )
        XCTAssertEqual(Constants.chainLookupURLs(preferred: Constants.primaryChainURL), Constants.esploraChainURLs)
    }

    // MARK: - settlementPaidUSD

    func testSettlementPaidUSDMatchesFormerInlineExpression() {
        let cases: [(gap: Double, msat: UInt64, price: Double)] = [
            (-10.0, 10_000_000, 100_000.0), // amount equals the gap
            (-10.0, 4_000_000, 100_000.0), // capped amount smaller than the gap
            (-10.0, 50_000_000, 100_000.0), // amount larger than the gap
            (10.0, 10_000_000, 100_000.0), // above par: sign dropped
            (-10.0, 10_000_000, 0.0), // zero price: amount values to 0
            (-10.0, 10_000_000, -100_000.0), // negative price: not guarded, goes negative
            (-1_000_000.0, UInt64.max, 100_000.0), // large msat value
            (.nan, 10_000_000, 100_000.0), // non-finite gap: NaN propagates
            (-10.0, 10_000_000, .infinity) // non-finite price
        ]
        for c in cases {
            let old = min(abs(c.gap), BitcoinUnits.usd(msats: c.msat, price: c.price))
            let new = StabilityService.settlementPaidUSD(dollarsFromPar: c.gap, amountMsat: c.msat, price: c.price)
            XCTAssertEqual(old.bitPattern, new.bitPattern, "\(c)")
        }
    }

    func testSettlementPaidUSDCases() {
        let price = 100_000.0
        XCTAssertEqual(
            StabilityService.settlementPaidUSD(dollarsFromPar: -10, amountMsat: 10_000_000, price: price),
            10,
            accuracy: 1e-9
        )
        XCTAssertEqual(
            StabilityService.settlementPaidUSD(dollarsFromPar: -10, amountMsat: 4_000_000, price: price),
            4,
            accuracy: 1e-9
        )
        XCTAssertEqual(
            StabilityService.settlementPaidUSD(dollarsFromPar: -10, amountMsat: 50_000_000, price: price),
            10
        )
        XCTAssertEqual(StabilityService.settlementPaidUSD(dollarsFromPar: 10, amountMsat: 50_000_000, price: price), 10)
        XCTAssertEqual(StabilityService.settlementPaidUSD(dollarsFromPar: -10, amountMsat: 10_000_000, price: 0), 0)
        XCTAssertEqual(
            StabilityService.settlementPaidUSD(dollarsFromPar: -1_000_000, amountMsat: UInt64.max, price: price),
            1_000_000
        )
        // Not guarded: a NaN gap propagates, a negative price gives a negative value.
        XCTAssertTrue(
            StabilityService.settlementPaidUSD(dollarsFromPar: .nan, amountMsat: 10_000_000, price: price).isNaN
        )
        XCTAssertLessThan(
            StabilityService.settlementPaidUSD(dollarsFromPar: -10, amountMsat: 10_000_000, price: -price),
            0
        )
    }
}

final class StableChannelForgetTests: XCTestCase {
    /// A closed channel leaves no channel and no position behind.
    func testForgettingTheChannelClearsItsIdsAndPosition() {
        var sc = StableChannel.default
        sc.channelId = "c1"
        sc.userChannelId = "u1"
        sc.expectedUSD = USD(amount: 10)
        sc.backingSats = 1_000
        sc.nativeSats = 2_000
        sc.nativeChannelBTC = Bitcoin(sats: 2_000)
        sc.stableReceiverBTC = Bitcoin(sats: 3_000)
        sc.stableReceiverUSD = USD(amount: 3)

        sc.forgetChannel()

        XCTAssertEqual(sc.channelId, "")
        XCTAssertEqual(sc.userChannelId, "")
        XCTAssertEqual(sc.expectedUSD, .zero)
        XCTAssertEqual(sc.backingSats, 0)
        XCTAssertEqual(sc.nativeSats, 0)
        XCTAssertEqual(sc.nativeChannelBTC, .zero)
        XCTAssertEqual(sc.stableReceiverBTC, .zero)
        XCTAssertEqual(sc.stableReceiverUSD, .zero)
    }
}
