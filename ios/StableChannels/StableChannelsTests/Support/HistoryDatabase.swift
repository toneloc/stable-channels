import Foundation
import XCTest
@testable import StableChannels

/// An `AppState` with a real, empty database, a fake node and no network.
@MainActor
struct HistoryDatabase {
    let database: DatabaseService
    let appState: AppState

    init(_ test: XCTestCase) throws {
        database = try DatabaseService(dataDir: test.makeTemporaryDirectory())
        appState = AppState(
            nodeService: StubSpliceAppNodeService(),
            networkMonitor: MockNetworkMonitor(initialStatus: .offline),
            channelOpenStore: InMemoryChannelOpenStore()
        )
        appState.databaseService = database
        // Kept in the app's settings, so an earlier test may have left them.
        appState.transactionLinkService.onchainReceiveAddress = nil
        appState.lightningBalanceSats = 0
        appState.onchainBalanceSats = 0
        appState.hasReadyChannel = false
    }

    @discardableResult
    func addPayment(
        _ id: String,
        type: String = "lightning",
        direction: String = "received",
        sats: Int64 = 3000,
        usd: Double? = 3.47,
        price: Double? = 86000,
        status: String = "completed",
        confirmations: Int64 = 0
    ) throws -> Int64 {
        try database.rawSQL.executeReturningRowId(
            """
                INSERT INTO payments (payment_id, payment_type, direction, amount_msat, amount_usd, btc_price,
                                      status, confirmations)
                VALUES (?, ?, ?, ?, ?, ?, ?, ?)
            """,
            params: [
                .text(id), .text(type), .text(direction), .integer(sats * 1000),
                usd.map { .real($0) } ?? .null, price.map { .real($0) } ?? .null,
                .text(status), .integer(confirmations)
            ]
        )
    }

    func addConversion(paymentId: String) throws {
        _ = try database.channelRepo.recordTrade(
            channelId: "channel", action: "buy", amountUSD: 20, amountBTC: 0.0002, btcPrice: 100_000,
            feeUSD: 0.2, paymentId: paymentId, status: "accepted"
        )
    }
}
