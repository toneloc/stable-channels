import Foundation
import LDKNode
import XCTest
@testable import StableChannels

final class LdkPaymentHistoryTests: XCTestCase {
    private enum TestError: Error { case unreadable }

    private func payment(_ id: Int, status: PaymentStatus = .succeeded) -> PaymentDetails {
        PaymentDetails(
            id: String(id), kind: .spontaneous(hash: "hash", preimage: nil),
            amountMsat: 10_000, feePaidMsat: nil, direction: .outbound,
            status: status, latestUpdateTimestamp: 1
        )
    }

    func testReadsMoreThanFiftyPagesAndFindsAnOlderPendingPayment() throws {
        var page = 0
        let history = try LdkPaymentHistory.collect(fetchPage: { token in
            XCTAssertEqual(token.map { String(describing: $0) }, page == 0 ? nil : String(page))
            defer { page += 1 }
            return PaymentDetailsPage(
                payments: (0..<50).map { self.payment(page * 50 + $0, status: page == 51 ? .pending : .succeeded) },
                nextPageToken: page < 51 ? PageToken(token: String(page + 1)) : nil
            )
        })
        XCTAssertEqual(page, 52)
        XCTAssertEqual(history.count, 2_600)
        XCTAssertTrue(LDKPaymentStatusAdapter.hasOutgoingInFlight(history))
    }

    func testAnEmptyPageWithATokenDoesNotEndHistory() throws {
        var page = 0
        let history = try LdkPaymentHistory.collect(fetchPage: { _ in
            defer { page += 1 }
            return PaymentDetailsPage(
                payments: page == 0 ? [] : [self.payment(1)],
                nextPageToken: page == 0 ? PageToken(token: "next") : nil
            )
        })
        XCTAssertEqual(history.map(\.id), ["1"])
        XCTAssertEqual(page, 2)
    }

    func testALaterPageErrorNeverReturnsPartialHistory() {
        var page = 0
        XCTAssertThrowsError(try LdkPaymentHistory.collect(fetchPage: { _ in
            guard page == 0 else { throw TestError.unreadable }
            page += 1
            return PaymentDetailsPage(payments: [self.payment(1)], nextPageToken: PageToken(token: "next"))
        }))
    }

    func testRepeatedTokensAndScanLimitDoNotClaimCompletion() {
        XCTAssertThrowsError(try LdkPaymentHistory.scan(fetchPage: { _ in
            PaymentDetailsPage(payments: [], nextPageToken: PageToken(token: "same"))
        }, visit: { _ in false }))

        var page = 0
        XCTAssertThrowsError(try LdkPaymentHistory.scan(fetchPage: { _ in
            page += 1
            return PaymentDetailsPage(payments: [], nextPageToken: PageToken(token: String(page)))
        }, maxPages: 2, visit: { _ in false }))
        XCTAssertEqual(page, 2)
    }

    func testLookupFailureLeavesThatPaymentPendingAndStillRepairsOthers() {
        var applied: [String] = []
        let repaired = LightningPaymentRecovery.reconcilePending(
            paymentIds: ["unreadable", "confirmed"],
            lookup: { id in
                if id == "unreadable" { throw TestError.unreadable }
                return .succeeded(feeMsat: 3)
            },
            apply: { id, _ in applied.append(id); return true }
        )
        XCTAssertEqual(repaired, 1)
        XCTAssertEqual(applied, ["confirmed"])
    }

    @MainActor
    func testPaymentStoreErrorKeepsStabilityGuardClosed() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: dir) }
        let db = try DatabaseService(dataDir: dir)
        let adapter = LDKPaymentStatusAdapter(
            nodeService: NodeService(), databaseService: db,
            hasPendingNodePaymentCheck: { throw TestError.unreadable }
        )
        XCTAssertTrue(adapter.hasPendingOutgoingPayments())
    }

    @MainActor
    func testUnreadableHistoryPreservesTheBalanceAndDepositSnapshot() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: dir) }
        let db = try DatabaseService(dataDir: dir)
        let node = SnapshotNodeService(dataDir: dir)
        node.reportedBalance = BalanceDetails(
            totalOnchainBalanceSats: 100_000, spendableOnchainBalanceSats: 100_000,
            totalAnchorChannelsReserveSats: 0, totalLightningBalanceSats: 0,
            lightningBalances: [], pendingBalancesFromChannelClosures: []
        )
        let app = AppState(nodeService: node)
        app.databaseService = db
        let previousBaseline = app.depositBaseline
        let previousAddress = app.transactionLinkService.onchainReceiveAddress
        defer {
            app.depositBaseline = previousBaseline
            app.transactionLinkService.onchainReceiveAddress = previousAddress
        }
        app.transactionLinkService.onchainReceiveAddress = nil
        app.depositBaseline.sats = 5_000
        app.depositBaseline.txids = ["previous"]
        app.onchainBalanceSats = 5_000
        app.spendableOnchainSats = 5_000
        app.walletInbound = WalletInboundOnchain(txids: ["previous"], sats: ["previous": 5_000])

        app.refreshBalances(readOnchainPayments: { throw TestError.unreadable })
        app.detectOnchainDeposit()

        XCTAssertEqual(app.onchainBalanceSats, 5_000)
        XCTAssertEqual(app.spendableOnchainSats, 5_000)
        XCTAssertEqual(app.walletInbound.txids, ["previous"])
        XCTAssertEqual(app.depositBaseline.sats, 5_000)
        XCTAssertEqual(app.depositBaseline.txids, ["previous"])
    }

    func testUnreadableHistoryDoesNotClearAnExpiredNseSendMarker() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: dir) }
        let db = try DatabaseService(dataDir: dir)
        SQLitePaymentDatabase.didEnsureColumns = false
        let nse = SQLitePaymentDatabase(dbPath: dir.appendingPathComponent(DatabaseService.dbFilename).path)
        XCTAssertTrue(db.stabilityRepo.claimPendingSend(amountMsat: 10_000, price: 100_000))
        try db.rawSQL.execute("UPDATE pending_stability_send SET created_at = 1")
        XCTAssertFalse(nse.reconcilePendingOutgoingPayment(payments: { throw TestError.unreadable }))
        XCTAssertNotNil(db.stabilityRepo.loadPendingSend())
        XCTAssertTrue(nse.reconcilePendingOutgoingPayment(payments: { [] }))
        XCTAssertNil(db.stabilityRepo.loadPendingSend())
    }
}

private final class SnapshotNodeService: NodeService {
    var reportedBalance: BalanceDetails?
    override func balances() -> BalanceDetails? { reportedBalance }
}
