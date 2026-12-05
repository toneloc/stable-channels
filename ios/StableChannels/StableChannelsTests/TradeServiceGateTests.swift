import Foundation
import LDKNode
@testable import StableChannels
import XCTest

final class TradeServiceGateTests: XCTestCase {
    private var tempDir: URL!
    private var databaseService: DatabaseService!
    private var nodeService: NodeService!
    private var tradeService: TradeService!
    private var sc: StableChannel!
    private let price: Double = 100_000.0

    override func setUpWithError() throws {
        try super.setUpWithError()
        tempDir = FileManager.default
            .temporaryDirectory
            .appendingPathComponent("TradeServiceGateTests-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
        databaseService = try DatabaseService(dataDir: tempDir)
        nodeService = NodeService(dataDir: tempDir)
        nodeService.channelsOverride = [
            ChannelDetailsFixture.channel(id: "c1", outboundSats: 100_000, inboundSats: 0)
        ]
        tradeService = TradeService(
            nodeService: nodeService,
            databaseService: databaseService,
            balanceCache: nil
        )
        sc = StableChannel.default
        sc.userChannelId = "c1"
        sc.channelId = "c1"
        sc.latestPrice = price
    }

    override func tearDownWithError() throws {
        tradeService = nil
        nodeService = nil
        databaseService = nil
        if let dir = tempDir {
            try? FileManager.default.removeItem(at: dir)
        }
        try super.tearDownWithError()
    }

    func testIncreaseIsRefusedWhileTheLspSideIsUnfunded() throws {
        nodeService.channelsOverride = [
            ChannelDetailsFixture.channel(id: "c1", outboundSats: 100_000, inboundSats: 0)
        ]
        XCTAssertThrowsError(
            try tradeService.executeSell(sc: sc, amountUSD: 10, feeUSD: 0, price: price)
        ) { error in
            XCTAssertEqual(error as? TradeValidationError, .lspSideUnfunded)
        }
        XCTAssertFalse(try databaseService.channelRepo.hasUnattachedPreparedTrade())
    }

    func testIncreaseIsCappedAtWhatTheLspSideCanBack() throws {
        nodeService.channelsOverride = [
            ChannelDetailsFixture.channel(id: "c1", outboundSats: 100_000, inboundSats: 1_000)
        ]
        XCTAssertThrowsError(
            try tradeService.executeSell(sc: sc, amountUSD: 30, feeUSD: 0, price: price)
        ) { error in
            XCTAssertEqual(error as? TradeValidationError, .exceedsLspBacking(1_010))
        }
        XCTAssertFalse(try databaseService.channelRepo.hasUnattachedPreparedTrade())
    }

    func testCapCountsTheWholePositionNotJustTheOrder() throws {
        nodeService.channelsOverride = [
            ChannelDetailsFixture.channel(id: "c1", outboundSats: 100_000, inboundSats: 10_000)
        ]
        sc.expectedUSD = USD(amount: 95)
        XCTAssertThrowsError(
            try tradeService.executeSell(sc: sc, amountUSD: 10, feeUSD: 0, price: price)
        ) { error in
            XCTAssertEqual(error as? TradeValidationError, .exceedsLspBacking(505))
        }
    }

    func testIncreaseWithinTheBackingPassesTheLspCheck() {
        nodeService.channelsOverride = [
            ChannelDetailsFixture.channel(id: "c1", outboundSats: 100_000, inboundSats: 1_000)
        ]
        do {
            _ = try tradeService.executeSell(sc: sc, amountUSD: 5, feeUSD: 0, price: price)
        } catch let error as TradeValidationError {
            XCTAssertNotEqual(error, .lspSideUnfunded)
            XCTAssertNotEqual(error, .exceedsLspBacking(1_010))
        } catch {
            // Later steps need a running node; only the LSP check matters here.
        }
    }

    func testDecreaseIsAllowedWithAnUnfundedLspSide() {
        nodeService.channelsOverride = [
            ChannelDetailsFixture.channel(id: "c1", outboundSats: 100_000, inboundSats: 0)
        ]
        sc.expectedUSD = USD(amount: 5)
        sc.backingSats = 5_000
        sc.channelId = String(repeating: "ab", count: 32)
        // No node runs here, so the send fails after the trade is prepared and recorded.
        _ = try? tradeService.executeBuy(sc: sc, amountUSD: 1, feeUSD: 0, price: price)
        XCTAssertEqual(try databaseService.channelRepo.getRecentTrades(limit: 5).count, 1)
    }

    func testMaxSellIsZeroUnfundedAndCappedByTheLspSide() {
        nodeService.channelsOverride = [
            ChannelDetailsFixture.channel(id: "c1", outboundSats: 100_000, inboundSats: 0)
        ]
        XCTAssertEqual(tradeService.maxSellCents(sc: sc, price: price), 0)

        nodeService.channelsOverride = [
            ChannelDetailsFixture.channel(id: "c1", outboundSats: 100_000, inboundSats: 1_000)
        ]
        XCTAssertEqual(tradeService.maxSellCents(sc: sc, price: price), 1_010)
    }

    func testMaxSellIsZeroWhenTheOnlyHeadroomIsTooSmallToTrade() {
        nodeService.channelsOverride = [
            ChannelDetailsFixture.channel(id: "c1", outboundSats: 100_000, inboundSats: 1)
        ]
        XCTAssertEqual(tradeService.maxSellCents(sc: sc, price: price), 0)
    }

    func testMaxSellAddsTheFeeBackOnTopOfTheHeadroom() {
        nodeService.channelsOverride = [
            ChannelDetailsFixture.channel(id: "c1", outboundSats: 100_000, inboundSats: 10_000)
        ]
        sc.expectedUSD = USD(amount: 95)
        XCTAssertEqual(tradeService.maxSellCents(sc: sc, price: price), 505)
    }

    func testOfflineWithoutACachedLspSideSaysItIsNotLoaded() throws {
        let suite = "TradeServiceGateTests-\(UUID().uuidString)"
        let cache = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { cache.removePersistentDomain(forName: suite) }
        cache.set(Int64(100_000), forKey: AppState.BalanceCacheKey.lightning)
        cache.set(true, forKey: AppState.BalanceCacheKey.hasReadyChannel)
        nodeService.channelsOverride = []
        let cachedOnly = TradeService(nodeService: nodeService, databaseService: databaseService, balanceCache: cache)
        XCTAssertEqual(cachedOnly.maxSellCents(sc: sc, price: price), 0)
        XCTAssertThrowsError(try cachedOnly.executeSell(sc: sc, amountUSD: 10, feeUSD: 0, price: price)) { error in
            XCTAssertEqual(error as? TradeValidationError, .lspSideNotLoaded)
        }
    }

    /// The form's own trade for the offered Max: fee = amount x rate, net = amount - fee.
    private func sellMaxPassesTheLspGate(price: Double) -> Bool {
        let maxCents = tradeService.maxSellCents(sc: sc, price: price)
        let amount = Double(maxCents) / 100
        do {
            _ = try tradeService.executeSell(
                sc: sc, amountUSD: amount, feeUSD: amount * Constants.stableChannelTradeFeeRate, price: price
            )
        } catch let error as TradeValidationError {
            if case .exceedsLspBacking = error { return false }
        } catch {}
        return maxCents > 0
    }

    func testOfferedMaxIsAcceptedWhenTheFeeLandsOnAWholeCent() {
        nodeService.channelsOverride = [
            ChannelDetailsFixture.channel(id: "c1", outboundSats: 1_000_000, inboundSats: 54_225)
        ]
        XCTAssertTrue(sellMaxPassesTheLspGate(price: 77_000))
    }

    func testBackingRefusalQuotesTheOfferedMax() {
        nodeService.channelsOverride = [
            ChannelDetailsFixture.channel(id: "c1", outboundSats: 1_000_000, inboundSats: 54_225)
        ]
        let offered = tradeService.maxSellCents(sc: sc, price: 77_000)
        XCTAssertThrowsError(try tradeService.executeSell(sc: sc, amountUSD: 500, feeUSD: 5, price: 77_000)) { error in
            XCTAssertEqual(error as? TradeValidationError, .exceedsLspBacking(offered))
        }
    }

    func testOfferedMaxStepsDownInsteadOfShowingZero() {
        nodeService.channelsOverride = [
            ChannelDetailsFixture.channel(id: "c1", outboundSats: 1_000_000, inboundSats: 5_258)
        ]
        XCTAssertGreaterThanOrEqual(tradeService.maxSellCents(sc: sc, price: 81_000), 4_300)
        XCTAssertTrue(sellMaxPassesTheLspGate(price: 81_000))
    }

    func testLspSideUnfundedCopy() {
        XCTAssertEqual(
            TradeValidationError.lspSideUnfunded.errorDescription,
            "Your Target USD feature will become available once the provider adds funds (approximately 1 hour)."
        )
    }

    func testExceedsLspBackingCopy() {
        XCTAssertEqual(
            TradeValidationError.exceedsLspBacking(500).errorDescription,
            "Maximum additional trade: $5.00\nThat is what Stable Channels can back right now."
        )
    }

    func testCachedBalanceNeverStandsInForTheLspSide() throws {
        let suite = "TradeServiceGateTests-\(UUID().uuidString)"
        let cache = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { cache.removePersistentDomain(forName: suite) }
        cache.set(100_000, forKey: AppState.BalanceCacheKey.lightning)
        cache.set(true, forKey: AppState.BalanceCacheKey.hasReadyChannel)
        nodeService.channelsOverride = []
        let cachedOnly = TradeService(
            nodeService: nodeService,
            databaseService: databaseService,
            balanceCache: cache
        )
        XCTAssertEqual(cachedOnly.maxSellCents(sc: sc, price: price), 0)
        XCTAssertThrowsError(try cachedOnly.executeSell(sc: sc, amountUSD: 10, feeUSD: 0, price: price))
    }

    func testOfflineUsesTheCachedLspSideEvenWhenStale() throws {
        let suite = "TradeServiceGateTests-\(UUID().uuidString)"
        let cache = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { cache.removePersistentDomain(forName: suite) }
        cache.set(Int64(100_000), forKey: AppState.BalanceCacheKey.lightning)
        cache.set(true, forKey: AppState.BalanceCacheKey.hasReadyChannel)
        cache.set(Int64(1_000), forKey: AppState.BalanceCacheKey.lspSpendable)
        nodeService.channelsOverride = []
        let cachedOnly = TradeService(
            nodeService: nodeService,
            databaseService: databaseService,
            balanceCache: cache
        )
        XCTAssertEqual(cachedOnly.maxSellCents(sc: sc, price: price), 1_010)
        XCTAssertThrowsError(try cachedOnly.executeSell(sc: sc, amountUSD: 30, feeUSD: 0, price: price)) { error in
            XCTAssertEqual(error as? TradeValidationError, .exceedsLspBacking(1_010))
        }
    }
}
