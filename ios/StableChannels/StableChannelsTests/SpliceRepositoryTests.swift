import LDKNode
import SQLite3
import XCTest
@testable import StableChannels

/// Covers the persist-at-initiation splice flow (issue #279, port of Android
/// PR #252): beginSpliceOut/sweepToChannel write a pending NULL-txid row
/// before the native splice call, and spliceNegotiated stamps the txid onto
/// that row via the splice event recorder instead of creating it.
final class SpliceRepositoryTests: XCTestCase {
    private var service: DatabaseService!
    private var dataDir: URL!

    override func setUp() {
        super.setUp()
        dataDir = FileManager.default
            .temporaryDirectory
            .appendingPathComponent("SpliceRepositoryTests-\(UUID().uuidString)")
        try? FileManager.default.createDirectory(at: dataDir, withIntermediateDirectories: true)
        service = try? DatabaseService(dataDir: dataDir)
    }

    override func tearDown() {
        try? FileManager.default.removeItem(at: dataDir)
        service = nil
        super.tearDown()
    }

    private func recordPendingSplice(type: SplicePaymentType = .spliceOut, selfSend: Bool = false) throws {
        try service.spliceRepo.recordPendingSplice(
            paymentType: type,
            amountMsat: 50_000_000,
            amountUSD: 25.0,
            btcPrice: 50_000.0,
            address: type == .spliceOut ? "bc1qtestaddress" : nil,
            selfSend: selfSend,
            channel: SpliceChannelIdentity(userChannelId: "7", channelId: "channel", previousFundingTxid: nil)
        )
    }

    private func negotiate(_ txid: String) throws {
        try service.spliceRepo.recordEvent(SpliceEventReceipt(
            kind: .negotiated, userChannelId: "7", channelId: "channel",
            identityTxid: txid, funding: OutPoint(txid: txid, vout: 0)
        ))
    }

    /// Backdates every NULL-txid splice row past the 600s no-txid expiry
    /// window so the next hasPendingSplice() call runs the sweep against it.
    private func ageOutPendingSplices(by seconds: Int64 = 700) throws {
        try service.rawSQL.execute(
            """
            UPDATE payments
            SET created_at = created_at - ?
            WHERE payment_type IN ('splice_in', 'splice_out') AND txid IS NULL
            """,
            params: [.integer(seconds)]
        )
    }

    private func spliceRows() throws -> [(id: Int64, status: String, txid: String?)] {
        try service.rawSQL.query(
            """
            SELECT id, status, txid FROM payments
            WHERE payment_type IN ('splice_in', 'splice_out')
            ORDER BY id ASC
            """
        ).map { ($0.int64(0), $0.string(1), $0.optString(2)) }
    }

    // MARK: - Persist at initiation

    func testInitiationRowIsPendingWithNilTxid() throws {
        try recordPendingSplice()

        let rows = try spliceRows()
        XCTAssertEqual(rows.count, 1)
        XCTAssertEqual(rows[0].status, "pending")
        XCTAssertNil(rows[0].txid)
        XCTAssertTrue(try service.spliceRepo.hasPendingSplice())
    }

    // MARK: - Txid stamping

    func testNegotiationStampsPendingNullTxidRow() throws {
        try recordPendingSplice()

        try negotiate("txid-abc")

        let rows = try spliceRows()
        XCTAssertEqual(rows.count, 1)
        XCTAssertEqual(rows[0].status, "pending")
        XCTAssertEqual(rows[0].txid, "txid-abc")
    }

    func testNegotiationStampsSpliceInRowToo() throws {
        try recordPendingSplice(type: .spliceIn)

        try negotiate("txid-in")

        let rows = try spliceRows()
        XCTAssertEqual(rows.count, 1)
        XCTAssertEqual(rows[0].txid, "txid-in")
    }

    func testNegotiationNeverStampsFailedRow() throws {
        // A failed initiation row (native call threw) followed by a fresh
        // pending initiation row. The stamp must land on the pending row and
        // must never resurrect the failed one.
        try recordPendingSplice()
        service.spliceRepo.failPendingSplice()
        try recordPendingSplice()

        try negotiate("txid-def")

        let rows = try spliceRows()
        XCTAssertEqual(rows.count, 2)
        XCTAssertEqual(rows[0].status, "failed")
        XCTAssertNil(rows[0].txid)
        XCTAssertEqual(rows[1].status, "pending")
        XCTAssertEqual(rows[1].txid, "txid-def")
    }

    func testNegotiationOnlyFailedRowsIsNoOp() throws {
        try recordPendingSplice()
        service.spliceRepo.failPendingSplice()

        try negotiate("txid-ghi")

        let rows = try spliceRows()
        XCTAssertEqual(rows.count, 1)
        XCTAssertEqual(rows[0].status, "failed")
        XCTAssertNil(rows[0].txid)
    }

    func testReplayedTxidIsNotStampedOntoASecondRow() throws {
        try recordPendingSplice()
        try negotiate("txid-once")
        // A second operation starts, then the old spliceNegotiated replays.
        try recordPendingSplice()

        try negotiate("txid-once")

        let rows = try spliceRows()
        XCTAssertEqual(rows.count, 2)
        XCTAssertEqual(rows[0].txid, "txid-once")
        XCTAssertNil(rows[1].txid, "replayed txid must not bind to the newer row")
        XCTAssertEqual(rows[1].status, "pending")
    }

    // MARK: - The emergency close's move check (#456)

    func testOnlyAMoveThatHasNotFailedOrExpiredSpendsLdksFunding() throws {
        let channel = SpliceChannelIdentity(userChannelId: "7", channelId: "channel", previousFundingTxid: "old")
        let move = {
            try self.service.spliceRepo.recordPendingSplice(
                paymentType: .spliceOut, amountMsat: 50_000_000, amountUSD: 25.0, btcPrice: 50_000.0,
                address: "bc1qtestaddress", channel: channel
            )
        }
        let spends = { (user: String, funding: String) in
            try self.service.spliceRepo.moveSpends(userChannelId: user, fundingTxid: funding)
        }

        let failed = try move()
        XCTAssertTrue(try spends("7", "old"))
        XCTAssertFalse(try spends("8", "old"))
        // A later splice the app didn't record, such as one the LSP started, moved the funding on.
        XCTAssertFalse(try spends("7", "other"))
        XCTAssertTrue(service.spliceRepo.failPendingSplice(rowId: failed))
        XCTAssertFalse(try spends("7", "old"))

        _ = try move()
        try ageOutPendingSplices()
        XCTAssertFalse(try service.spliceRepo.hasPendingSplice())
        XCTAssertFalse(try spends("7", "old"))
    }

    // MARK: - Expiry sweep and late negotiation

    func testExpirySweepMarksRowExpiredNotFailed() throws {
        try recordPendingSplice()
        try ageOutPendingSplices()

        // hasPendingSplice runs the sweep; an expired row is no longer an
        // active pending splice.
        XCTAssertFalse(try service.spliceRepo.hasPendingSplice())

        let rows = try spliceRows()
        XCTAssertEqual(rows.count, 1)
        XCTAssertEqual(rows[0].status, "expired")
        XCTAssertNil(rows[0].txid)
    }

    func testLateNegotiationRecoversExpiredRowThroughToCompletion() throws {
        // Mainnet splice negotiation can outlast the 600s no-txid window: the
        // initiation row is swept to 'expired', then spliceNegotiated finally
        // arrives. The stamp must recover the row, and confirmation must
        // complete it.
        try recordPendingSplice()
        try ageOutPendingSplices()
        XCTAssertFalse(try service.spliceRepo.hasPendingSplice())
        XCTAssertEqual(try spliceRows()[0].status, "expired")

        try negotiate("txid-late")

        var rows = try spliceRows()
        XCTAssertEqual(rows.count, 1)
        XCTAssertEqual(rows[0].status, "pending", "stamping must recover the expired row")
        XCTAssertEqual(rows[0].txid, "txid-late")
        XCTAssertTrue(try service.spliceRepo.hasPendingSplice())

        XCTAssertTrue(service.spliceRepo.completeSplice(txid: "txid-late"))
        rows = try spliceRows()
        XCTAssertEqual(rows[0].status, "completed")
    }

    func testExplicitlyFailedRowIsNotRecoveredEvenAfterExpiryWindow() throws {
        // Explicit failure (native throw / spliceNegotiationFailed) is
        // terminal, unlike the passive expiry sweep: aging the row changes
        // nothing, and a late stamp must not resurrect it.
        try recordPendingSplice()
        service.spliceRepo.failPendingSplice()
        try ageOutPendingSplices()
        XCTAssertFalse(try service.spliceRepo.hasPendingSplice())

        try negotiate("txid-necro")

        let rows = try spliceRows()
        XCTAssertEqual(rows.count, 1)
        XCTAssertEqual(rows[0].status, "failed")
        XCTAssertNil(rows[0].txid)
    }

    func testExplicitFailureFinalizesExpiredRow() throws {
        // A late spliceNegotiationFailed for an already-expired initiation row
        // must make it terminal: failed, and no longer stampable.
        try recordPendingSplice()
        try ageOutPendingSplices()
        XCTAssertFalse(try service.spliceRepo.hasPendingSplice())

        service.spliceRepo.failPendingSplice()
        try negotiate("txid-after-fail")

        let rows = try spliceRows()
        XCTAssertEqual(rows.count, 1)
        XCTAssertEqual(rows[0].status, "failed")
        XCTAssertNil(rows[0].txid)
    }

    // MARK: - Failing the initiation row

    func testFailLatestPendingSpliceOnlyTouchesNullTxidRows() throws {
        // An older splice already negotiated (txid stamped, awaiting
        // confirmation) must survive a newer operation's pre-negotiation
        // failure.
        try recordPendingSplice()
        try negotiate("txid-live")
        try recordPendingSplice()

        service.spliceRepo.failPendingSplice()

        let rows = try spliceRows()
        XCTAssertEqual(rows.count, 2)
        XCTAssertEqual(rows[0].status, "pending")
        XCTAssertEqual(rows[0].txid, "txid-live")
        XCTAssertEqual(rows[1].status, "failed")
        XCTAssertNil(rows[1].txid)
    }

    func testCompleteSpliceDoesNotFindFailedNullTxidRow() throws {
        try recordPendingSplice()
        service.spliceRepo.failPendingSplice()

        XCTAssertFalse(service.spliceRepo.completeSplice(txid: "txid-jkl"))

        let rows = try spliceRows()
        XCTAssertEqual(rows[0].status, "failed")
    }

    // MARK: - Self-send reclaim (Android #316 review)

    private func recordWebSocketReceive(txid: String, address: String = "bc1qourownaddress") throws {
        _ = try service.paymentRepo.recordPayment(
            paymentId: "onchain_receive_\(txid)",
            paymentType: "onchain",
            direction: "received",
            amountMsat: 50_000_000,
            amountUSD: nil,
            btcPrice: nil,
            counterparty: nil,
            status: "pending",
            txid: txid,
            address: address
        )
    }

    private func rowCount(txid: String) throws -> Int {
        try service.rawSQL.query("SELECT 1 FROM payments WHERE txid = ?", params: [.text(txid)]).count
    }

    func testSelfSendReceiveRowIsReclaimedForTheSpliceRow() throws {
        // The websocket receive handler recorded a splice-out to our own address as a deposit
        // before the negotiated event could stamp the txid.
        try recordWebSocketReceive(txid: "self-send-tx")
        try recordPendingSplice(selfSend: true)

        try negotiate("self-send-tx")

        let rows = try spliceRows()
        XCTAssertEqual(rows.count, 1)
        XCTAssertEqual(rows[0].txid, "self-send-tx")
        XCTAssertEqual(try rowCount(txid: "self-send-tx"), 1, "the duplicate deposit row is dropped")
        XCTAssertEqual(try service.spliceRepo.isSelfSendSplice(txid: "self-send-tx"), true)
        XCTAssertTrue(service.spliceRepo.completeSplice(txid: "self-send-tx"))
    }

    func testReceiveRowSharingASpliceInTxidIsNeverReclaimed() throws {
        try recordWebSocketReceive(txid: "shared-tx")
        try recordPendingSplice(type: .spliceIn)

        try negotiate("shared-tx")
        XCTAssertNil(try spliceRows()[0].txid)
        XCTAssertEqual(try rowCount(txid: "shared-tx"), 1, "the receive row is kept")
    }

    func testReceiveRowSharingASpliceOutToAnotherWalletIsNeverReclaimed() throws {
        try recordWebSocketReceive(txid: "shared-tx")
        try recordPendingSplice(selfSend: false)

        try negotiate("shared-tx")
        XCTAssertNil(try spliceRows()[0].txid)
        XCTAssertEqual(try rowCount(txid: "shared-tx"), 1, "the receive row is kept")
    }

    func testCompletedReceiveRowSharingTheSpliceTxidIsAlsoReclaimed() throws {
        try recordWebSocketReceive(txid: "self-send-tx")
        try service.rawSQL.execute("UPDATE payments SET status = 'completed' WHERE txid = 'self-send-tx'")
        try recordPendingSplice(selfSend: true)

        try negotiate("self-send-tx")
        XCTAssertEqual(try spliceRows()[0].txid, "self-send-tx")
        XCTAssertEqual(try rowCount(txid: "self-send-tx"), 1)
    }

    func testReceiveRowSurvivesWhenNoSpliceRowCanTakeTheTxid() throws {
        try recordWebSocketReceive(txid: "plain-deposit-tx")

        try negotiate("plain-deposit-tx")
        XCTAssertEqual(try rowCount(txid: "plain-deposit-tx"), 1)
    }

    func testTxidOwnedByANonDepositRowIsNeverReclaimed() throws {
        _ = try service.paymentRepo.recordPayment(
            paymentId: "close-1",
            paymentType: "channel_close",
            direction: "received",
            amountMsat: 50_000_000,
            amountUSD: nil,
            btcPrice: nil,
            counterparty: nil,
            status: "pending",
            txid: "close-tx"
        )
        try recordPendingSplice()

        try negotiate("close-tx")
        XCTAssertNil(try spliceRows()[0].txid)
        XCTAssertEqual(try rowCount(txid: "close-tx"), 1)
    }

    func testTxidOnASpliceRowAndADepositRowIsNotReassigned() throws {
        try recordPendingSplice()
        try negotiate("txid-once")
        try recordWebSocketReceive(txid: "txid-once")
        try recordPendingSplice()

        try negotiate("txid-once")
        XCTAssertNil(try spliceRows()[1].txid)
        XCTAssertEqual(try rowCount(txid: "txid-once"), 2, "neither owner is deleted")
    }

    func testAnAddressWeHaveReceivedToIsOurs() throws {
        try recordWebSocketReceive(txid: "older-tx", address: "bc1qourownaddress")

        XCTAssertTrue(service.onchainRepo.isOwnReceiveAddress("bc1qourownaddress", currentReceiveAddress: nil))
    }

    func testAPlaceholderAddressOnItsResolutionRowIsOurs() throws {
        let resolutionId = try XCTUnwrap(service.onchainRepo.insertOnchainReceiveResolution(address: "bc1qplaceholder"))
        XCTAssertTrue(service.onchainRepo.recordOnchainPaymentWithResolution(
            paymentId: "onchain_deposit_1",
            amountMsat: 50_000_000,
            amountUSD: nil,
            btcPrice: nil,
            resolutionId: resolutionId
        ))

        XCTAssertTrue(service.onchainRepo.isOwnReceiveAddress("bc1qplaceholder", currentReceiveAddress: nil))
    }

    func testAnAddressWeHaveNeverReceivedToIsNotOurs() throws {
        // A splice-out destination is recorded on the splice row, which must not count.
        try recordPendingSplice()

        XCTAssertFalse(service.onchainRepo.isOwnReceiveAddress("bc1qtestaddress", currentReceiveAddress: nil))
        XCTAssertFalse(service.onchainRepo.isOwnReceiveAddress("bc1qsomeoneelsesaddress", currentReceiveAddress: nil))
    }
}

private struct RecoverySpliceChecker: SpliceBroadcastChecking {
    let result: TxBroadcastStatus
    func checkStatus(txid _: String, endpointURLs _: [String]) async -> TxBroadcastStatus { result }
}

private struct CallbackSpliceChecker: SpliceBroadcastChecking {
    let check: @MainActor @Sendable () -> TxBroadcastStatus
    func checkStatus(txid _: String, endpointURLs _: [String]) async -> TxBroadcastStatus { await check() }
}

/// Answers per txid after a per-txid delay (50 ms by default).
private struct DelayedSpliceChecker: SpliceBroadcastChecking {
    var statuses: [String: TxBroadcastStatus] = [:]
    var delaysMs: [String: UInt64] = [:]
    func checkStatus(txid: String, endpointURLs _: [String]) async -> TxBroadcastStatus {
        try? await Task.sleep(nanoseconds: (delaysMs[txid] ?? 50) * 1_000_000)
        return statuses[txid] ?? .inconclusive
    }
}

@MainActor
final class SpliceFailureRecoveryTests: XCTestCase {
    private var dataDir: URL!
    private var db: DatabaseService!
    private var app: AppState!
    private let txid = String(repeating: "ab", count: 32)
    private let channel = SpliceChannelIdentity(userChannelId: "7", channelId: "channel", previousFundingTxid: nil)
    private let defaultsSuite = "SpliceFailureRecoveryTests-\(UUID().uuidString)"

    override func setUp() async throws {
        dataDir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        db = try DatabaseService(dataDir: dataDir)
        app = makeApp(.inconclusive)
    }

    override func tearDown() async throws {
        app = nil
        db = nil
        UserDefaults(suiteName: defaultsSuite)?.removePersistentDomain(forName: defaultsSuite)
        try FileManager.default.removeItem(at: dataDir)
    }

    private func makeApp(_ status: TxBroadcastStatus) -> AppState {
        makeApp(checker: RecoverySpliceChecker(result: status))
    }

    private func makeApp(checker: any SpliceBroadcastChecking) -> AppState {
        let value = AppState(spliceBroadcastChecker: checker)
        value.databaseService = db
        value.lspSpliceDefaults = UserDefaults(suiteName: defaultsSuite)
        return value
    }

    private func beginNegotiatedSplice() throws {
        try app.beginSpliceOut(amountSats: 50_000, address: "bc1qtest", channel: channel)
        try db.spliceRepo.recordEvent(SpliceEventReceipt(
            kind: .negotiated, userChannelId: "7", channelId: "channel",
            identityTxid: txid, funding: OutPoint(txid: txid, vout: 0)
        ))
        app.spliceTxid = txid
    }

    private func queueFailure() throws {
        try db.spliceRepo.deferFailureCheck(txid: txid, channelId: "channel", userChannelId: "7")
    }

    private func status(_ txid: String) throws -> String? {
        try db.rawSQL.query("SELECT status FROM payments WHERE txid = ?", params: [.text(txid)]).first?.string(0)
    }

    func testAFailedNegotiationWithNoMoveInFlightInsideThePushWindowFailsNoRow() throws {
        // A Move the app lost track of before negotiation: its row has no transaction, the app
        // holds no Move in memory and the LSP's splice is expected, so the failed negotiation is
        // taken to be the LSP's.
        let rowId = try db.spliceRepo.recordPendingSplice(
            paymentType: .spliceOut, amountMsat: 50_000_000, amountUSD: 25, btcPrice: 50000,
            address: "bc1qtest", selfSend: false, channel: channel
        )
        LspSpliceExpectation.note(app.lspSpliceDefaults)
        let ack = EventAckToken()
        app.handleSpliceNegotiationFailed(channelId: "channel", userChannelId: "7", ackToken: ack)
        XCTAssertTrue(ack.shouldAck)
        let status = try db.rawSQL.query("SELECT status FROM payments WHERE id = ?", params: [.integer(rowId)])
        XCTAssertEqual(status.first?.string(0), "pending")
        XCTAssertNotEqual(app.statusMessage, "Splice failed")
        XCTAssertFalse(app.isSweeping)
    }

    func testAFailedNegotiationAfterARelaunchOutsideThePushWindowFailsTheMoveAsBefore() throws {
        // After a relaunch the Move is only in the database. With no LSP splice expected, its
        // failed negotiation is its own, as on main.
        let rowId = try db.spliceRepo.recordPendingSplice(
            paymentType: .spliceOut, amountMsat: 50_000_000, amountUSD: 25, btcPrice: 50000,
            address: "bc1qtest", selfSend: false, channel: channel
        )
        app.isSweeping = true
        let ack = EventAckToken()
        app.handleSpliceNegotiationFailed(channelId: "channel", userChannelId: "7", ackToken: ack)
        XCTAssertTrue(ack.shouldAck)
        let status = try db.rawSQL.query("SELECT status FROM payments WHERE id = ?", params: [.integer(rowId)])
        XCTAssertEqual(status.first?.string(0), "failed")
        XCTAssertEqual(app.statusMessage, "Splice failed")
        XCTAssertFalse(app.isSweeping)
    }

    func testAFailedNegotiationOutsideThePushWindowLeavesAMoveTheLspsSpliceNamed() throws {
        // The Move's negotiation was recorded as the LSP's splice, so the failure is not its own:
        // it keeps waiting for the ready event.
        let rowId = try db.spliceRepo.recordPendingSplice(
            paymentType: .spliceOut, amountMsat: 50_000_000, amountUSD: 25, btcPrice: 50000,
            address: "bc1qtest", selfSend: false, channel: channel
        )
        try db.spliceRepo.recordEvent(SpliceEventReceipt(
            kind: .negotiated, userChannelId: "7", channelId: "channel",
            identityTxid: txid, funding: OutPoint(txid: txid, vout: 0), channelValueSats: 100_000
        ), lspSplice: true)
        let named = try db.rawSQL.query("SELECT move_row_id FROM lsp_splices WHERE txid = ?", params: [.text(txid)])
        XCTAssertEqual(named.first?.optInt64(0), rowId)
        app.isSweeping = true
        let ack = EventAckToken()
        app.handleSpliceNegotiationFailed(channelId: "channel", userChannelId: "7", ackToken: ack)
        XCTAssertTrue(ack.shouldAck)
        let status = try db.rawSQL.query("SELECT status FROM payments WHERE id = ?", params: [.integer(rowId)])
        XCTAssertEqual(status.first?.string(0), "pending")
        XCTAssertNotEqual(app.statusMessage, "Splice failed")
        XCTAssertTrue(app.isSweeping, "the Move still waits on the LSP's splice")
    }

    func testAFailedNegotiationKeepsTheMoveInMemoryAnLspSpliceNamed() throws {
        try app.beginSpliceOut(amountSats: 50_000, address: "bc1qtest", channel: channel)
        let move = try XCTUnwrap(app.pendingSplice?.rowId)
        try recordLspSplice()
        // A later leftover row: the hold is checked on the Move the failure would fail.
        let leftover = try recordLeftoverSpliceOut()
        try db.rawSQL.execute("UPDATE payments SET status = 'expired' WHERE id = ?", params: [.integer(leftover)])
        let ack = EventAckToken()
        app.handleSpliceNegotiationFailed(channelId: "channel", userChannelId: "7", ackToken: ack)
        XCTAssertTrue(ack.shouldAck)
        XCTAssertEqual(try rowStatus(move), "pending")
        XCTAssertNotEqual(app.statusMessage, "Splice failed")
        XCTAssertTrue(app.isSweeping)
        XCTAssertNotNil(app.pendingSplice)
    }

    func testAFailedNegotiationFailsAMoveTheLspSpliceNamedMoreThanADayAgo() throws {
        let age = SpliceEventRecorder.lspSplicePendingMaxAgeSecs + 60
        try assertAFailedNegotiationFailsTheMove(
            afterTheHoldEnds: "UPDATE lsp_splices SET created_at = created_at - \(age)"
        )
    }

    func testAFailedNegotiationFailsAMoveOnceTheLspSpliceThatNamedItLocked() throws {
        try assertAFailedNegotiationFailsTheMove(afterTheHoldEnds: "UPDATE lsp_splices SET status = 'locked'")
    }

    private func assertAFailedNegotiationFailsTheMove(afterTheHoldEnds endHold: String) throws {
        let rowId = try recordLeftoverSpliceOut()
        try recordLspSplice()
        try db.rawSQL.execute(endHold)
        app.isSweeping = true
        let ack = EventAckToken()
        app.handleSpliceNegotiationFailed(channelId: "channel", userChannelId: "7", ackToken: ack)
        XCTAssertTrue(ack.shouldAck)
        XCTAssertEqual(try rowStatus(rowId), "failed")
        XCTAssertEqual(app.statusMessage, "Splice failed")
        XCTAssertFalse(app.isSweeping)
    }

    private func recordLeftoverSpliceOut() throws -> Int64 {
        try db.spliceRepo.recordPendingSplice(
            paymentType: .spliceOut, amountMsat: 50_000_000, amountUSD: 25, btcPrice: 50000,
            address: "bc1qtest", selfSend: false, channel: channel
        )
    }

    private func recordLspSplice() throws {
        try db.spliceRepo.recordEvent(SpliceEventReceipt(
            kind: .negotiated, userChannelId: "7", channelId: "channel",
            identityTxid: txid, funding: OutPoint(txid: txid, vout: 0), channelValueSats: 100_000
        ), lspSplice: true)
    }

    private func rowStatus(_ id: Int64) throws -> String? {
        try db.rawSQL.query("SELECT status FROM payments WHERE id = ?", params: [.integer(id)]).first?.string(0)
    }

    func testAFailedNegotiationOfTheAppsOwnMoveStillFailsItsRow() throws {
        try app.beginSpliceOut(amountSats: 50_000, address: "bc1qtest", channel: channel)
        LspSpliceExpectation.note(app.lspSpliceDefaults)
        let ack = EventAckToken()
        app.handleSpliceNegotiationFailed(channelId: "channel", userChannelId: "7", ackToken: ack)
        XCTAssertTrue(ack.shouldAck)
        let status = try db.rawSQL.query("SELECT status FROM payments WHERE payment_type = 'splice_out'")
        XCTAssertEqual(status.first?.string(0), "failed")
        XCTAssertEqual(app.statusMessage, "Splice failed")
    }

    func testFailureEventIsDurableBeforeAcknowledgement() throws {
        try beginNegotiatedSplice()
        let ack = EventAckToken()
        app.handleSpliceNegotiationFailed(channelId: "channel", userChannelId: "7", ackToken: ack)
        XCTAssertTrue(ack.shouldAck)
        XCTAssertEqual(try db.spliceRepo.pendingFailureChecks().map(\.txid), [txid])
    }

    func testQueueFailureKeepsLdkEventUnacknowledged() throws {
        try beginNegotiatedSplice()
        try db.rawSQL.execute("""
            CREATE TRIGGER fail_splice_inbox BEFORE INSERT ON pending_splice_failure_checks
            BEGIN SELECT RAISE(ABORT, 'injected disk failure'); END
        """)
        let ack = EventAckToken()
        app.handleSpliceNegotiationFailed(channelId: "channel", userChannelId: "7", ackToken: ack)
        XCTAssertFalse(ack.shouldAck)
        XCTAssertTrue(app.isSweeping)
        XCTAssertTrue(try db.spliceRepo.pendingFailureChecks().isEmpty)
    }

    func testInconclusiveCheckSurvivesRestartAndFinalizesExactRow() async throws {
        try beginNegotiatedSplice()
        try queueFailure()
        await app.retryPendingSpliceFailureChecks()
        XCTAssertTrue(app.isSweeping)
        XCTAssertEqual(try status(txid), "pending")
        XCTAssertEqual(try db.spliceRepo.pendingFailureChecks().count, 1)
        app = nil
        db = nil
        db = try DatabaseService(dataDir: dataDir)
        app = makeApp(.notFound)
        app.spliceTxid = txid
        await app.retryPendingSpliceFailureChecks()
        XCTAssertEqual(try status(txid), "failed")
        XCTAssertTrue(try db.spliceRepo.pendingFailureChecks().isEmpty)
        XCTAssertFalse(try db.spliceRepo.hasPendingSplice())
        XCTAssertFalse(app.isSweeping)
        XCTAssertNoThrow(try app.beginSpliceOut(amountSats: 10_000, address: "bc1qnext", channel: channel))
    }

    func testBroadcastTransactionKeepsConfirmationOwnership() async throws {
        app = makeApp(.exists)
        try beginNegotiatedSplice()
        try queueFailure()
        await app.retryPendingSpliceFailureChecks()
        XCTAssertTrue(app.isSweeping)
        XCTAssertEqual(try status(txid), "pending")
        XCTAssertTrue(try db.spliceRepo.pendingFailureChecks().isEmpty)
    }

    func testClosedChannelFailsItsSpliceThatWasNeverBroadcast() async throws {
        app = makeApp(.notFound)
        try beginNegotiatedSplice()
        let closed = try XCTUnwrap(db.spliceRepo.getPendingSpliceTxid(userChannelId: "7", channelId: "channel"))

        app.checkSpliceOfClosedChannel(txid: closed, channelId: "channel", userChannelId: "7")
        await app.retryPendingSpliceFailureChecks()

        XCTAssertEqual(try status(txid), "failed")
        XCTAssertTrue(try db.spliceRepo.pendingFailureChecks().isEmpty)
        XCTAssertFalse(app.isSweeping)
    }

    func testClosedChannelKeepsItsBroadcastSplice() async throws {
        app = makeApp(.exists)
        try beginNegotiatedSplice()

        app.checkSpliceOfClosedChannel(txid: txid, channelId: "channel", userChannelId: "7")
        await app.retryPendingSpliceFailureChecks()

        XCTAssertEqual(try status(txid), "pending")
        XCTAssertTrue(app.isSweeping)
    }

    func testPendingSpliceIsFoundOnlyOnItsChannel() throws {
        try beginNegotiatedSplice()

        XCTAssertNil(try db.spliceRepo.getPendingSpliceTxid(userChannelId: "8", channelId: "other"))
        XCTAssertEqual(try db.spliceRepo.getPendingSpliceTxid(userChannelId: "7", channelId: "channel"), txid)
    }

    func testFinalizationFailureRetainsRecoveryObligation() async throws {
        app = makeApp(.notFound)
        try beginNegotiatedSplice()
        try queueFailure()
        try db.rawSQL.execute("""
            CREATE TRIGGER fail_splice_update BEFORE UPDATE OF status ON payments
            BEGIN SELECT RAISE(ABORT, 'injected disk failure'); END
        """)
        await app.retryPendingSpliceFailureChecks()
        XCTAssertEqual(try status(txid), "pending")
        XCTAssertEqual(try db.spliceRepo.pendingFailureChecks().count, 1)
        XCTAssertTrue(app.isSweeping)
        try db.rawSQL.execute("DROP TRIGGER fail_splice_update")
        await app.retryPendingSpliceFailureChecks()
        XCTAssertEqual(try status(txid), "failed")
        XCTAssertFalse(app.isSweeping)
    }

    func testChecksApplyInQueueOrderWhateverAnswersFirst() async throws {
        let stale = (0..<3).map { String(repeating: "c\($0)", count: 32) }
        app = makeApp(checker: DelayedSpliceChecker(
            statuses: [stale[0]: .exists, stale[1]: .inconclusive, stale[2]: .notFound, txid: .notFound],
            delaysMs: [stale[0]: 120, stale[1]: 60, stale[2]: 30, txid: 0]
        ))
        try beginNegotiatedSplice()
        for check in stale {
            try db.spliceRepo.deferFailureCheck(txid: check, channelId: "channel", userChannelId: "7")
        }
        try queueFailure()
        try db.rawSQL.execute("CREATE TABLE check_log(seq INTEGER PRIMARY KEY AUTOINCREMENT, txid TEXT)")
        try db.rawSQL.execute("""
            CREATE TRIGGER log_check AFTER DELETE ON pending_splice_failure_checks
            BEGIN INSERT INTO check_log(txid) VALUES (OLD.txid); END
        """)

        await app.retryPendingSpliceFailureChecks()

        let cleared = try db.rawSQL.query("SELECT txid FROM check_log ORDER BY seq").map { $0.string(0) }
        XCTAssertEqual(cleared, [stale[0], stale[2], txid])
        XCTAssertEqual(try db.spliceRepo.pendingFailureChecks().map(\.txid), [stale[1]])
        XCTAssertEqual(try status(txid), "failed")
        XCTAssertFalse(app.isSweeping)
    }

    func testTwentyChecksRunAFewAtATime() async throws {
        app = makeApp(checker: DelayedSpliceChecker())
        for index in 0..<20 {
            let check = String(format: "%064x", index)
            try db.spliceRepo.deferFailureCheck(txid: check, channelId: "channel", userChannelId: "7")
        }

        let start = ContinuousClock.now
        await app.retryPendingSpliceFailureChecks()
        let elapsed = ContinuousClock.now - start

        print("PERF splice failure checks 20 x 50ms: \(elapsed)")
        XCTAssertEqual(try db.spliceRepo.pendingFailureChecks().count, 20)
        XCTAssertLessThan(elapsed, .milliseconds(600), "one by one takes ~1000 ms")
    }

    func testNewSpliceDuringCheckIsNotFailedOrTornDown() async throws {
        app = AppState(spliceBroadcastChecker: CallbackSpliceChecker { [unowned self] in
            self.app.spliceTxid = nil
            self.app.cancelPendingSpliceStart()
            try! self.app.beginSpliceOut(amountSats: 10_000, address: "bc1qnew", channel: channel)
            return .notFound
        })
        app.databaseService = db
        try beginNegotiatedSplice()
        try queueFailure()
        await app.retryPendingSpliceFailureChecks()
        XCTAssertTrue(app.isSweeping)
        XCTAssertEqual(try status(txid), "pending")
        XCTAssertEqual(try db.spliceRepo.pendingFailureChecks().count, 1)
        let latest = try db.rawSQL.query("SELECT status, txid FROM payments ORDER BY id DESC LIMIT 1").first
        XCTAssertEqual(latest?.string(0), "pending")
        XCTAssertNil(latest?.optString(1))
    }

    func testExactTxidFinalizationLeavesNewInitiationAndCompletedRowsAlone() throws {
        try beginNegotiatedSplice()
        try queueFailure()
        app.spliceTxid = nil
        app.cancelPendingSpliceStart()
        try app.beginSpliceOut(amountSats: 10_000, address: "bc1qnew", channel: channel)
        XCTAssertTrue(try db.spliceRepo.failUnbroadcastSplice(txid: txid))
        XCTAssertTrue(try db.spliceRepo.hasPendingSplice(), "The newer NULL-txid splice is still pending")
        XCTAssertTrue(db.spliceRepo.completeSplice(txid: txid))
        try queueFailure()
        XCTAssertFalse(try db.spliceRepo.failUnbroadcastSplice(txid: txid))
        XCTAssertEqual(try status(txid), "completed")
        XCTAssertTrue(try db.spliceRepo.pendingFailureChecks().isEmpty)
    }

    // MARK: - Stale splice lock (Android c577ccb1 / 5fb6c459)

    private func expirePendingSplices() throws {
        try db.rawSQL.execute(
            "UPDATE payments SET created_at = created_at - 700 WHERE payment_type IN ('splice_in', 'splice_out')"
        )
    }

    func testStabilityTickReleasesALockWhosePreNegotiationRowExpired() throws {
        try app.beginSpliceOut(amountSats: 50_000, address: "bc1qtest", channel: channel)
        XCTAssertTrue(app.isSweeping)
        try expirePendingSplices()

        app.runStabilityCheck()

        XCTAssertFalse(app.isSweeping)
        XCTAssertNil(app.pendingSplice)
    }

    func testStabilityTickKeepsTheLockWhileThePreNegotiationRowIsPending() throws {
        try app.beginSpliceOut(amountSats: 50_000, address: "bc1qtest", channel: channel)

        app.runStabilityCheck()

        XCTAssertTrue(app.isSweeping)
        XCTAssertNotNil(app.pendingSplice)
    }

    func testStabilityTickKeepsTheLockOnceATxidWasNegotiated() throws {
        try app.beginSpliceOut(amountSats: 50_000, address: "bc1qtest", channel: channel)
        try expirePendingSplices()
        app.spliceTxid = txid

        app.runStabilityCheck()

        XCTAssertTrue(app.isSweeping)
    }

    func testFailingStaleLockCheckKeepsTheLock() throws {
        try app.beginSpliceOut(amountSats: 50_000, address: "bc1qtest", channel: channel)
        try expirePendingSplices()
        try db.rawSQL.execute(
            "CREATE TRIGGER refuse_expiry BEFORE UPDATE OF status ON payments BEGIN SELECT RAISE(ABORT, 'test'); END"
        )

        app.runStabilityCheck()
        XCTAssertTrue(app.isSweeping)

        try db.rawSQL.execute("DROP TRIGGER refuse_expiry")
        app.runStabilityCheck()
        XCTAssertFalse(app.isSweeping)
    }

    func testStartLockedSpliceThrowDiscardsUnstartedRowFromHistory() throws {
        try app.beginSpliceOut(amountSats: 50_000, address: "bc1qtest", channel: channel)
        XCTAssertEqual(try db.paymentRepo.getRecentPayments(limit: 10).count, 1)

        enum Boom: Error { case rejected }
        XCTAssertThrowsError(try app.startLockedSplice { throw Boom.rejected })

        XCTAssertFalse(app.isSweeping)
        XCTAssertNil(app.pendingSplice)
        XCTAssertTrue(try db.paymentRepo.getRecentPayments(limit: 10).isEmpty)
        let opCount = try db.rawSQL.query("SELECT COUNT(*) FROM splice_operations").first?.int64(0)
        XCTAssertEqual(opCount, 0)
        XCTAssertFalse(SpliceStartService(spliceRepo: db.spliceRepo).failed(rowId: nil))
    }

    func testDiscardPendingSpliceStartKeepsNegotiatedClaimedOrLspHeldRows() throws {
        let now = Date(timeIntervalSince1970: 2_000_000)

        try beginNegotiatedSplice()
        let negotiatedId = try XCTUnwrap(db.paymentRepo.getRecentPayments(limit: 10).first?.id)
        XCTAssertFalse(db.spliceRepo.discardPendingSpliceStart(rowId: negotiatedId, now: now))
        XCTAssertEqual(try rowStatus(negotiatedId), "pending")

        let eventClaimedId = try recordLeftoverSpliceOut()
        try db.rawSQL.execute(
            "INSERT INTO splice_events (event_key, event_type, user_channel_id, channel_id, payment_row_id) VALUES (?, ?, ?, ?, ?)",
            params: [
                .text("negotiated:7:channel:tx"), .text("negotiated"),
                .text("7"), .text("channel"), .integer(eventClaimedId)
            ]
        )
        XCTAssertFalse(db.spliceRepo.discardPendingSpliceStart(rowId: eventClaimedId, now: now))
        XCTAssertEqual(try rowStatus(eventClaimedId), "pending")

        // Retire the earlier NULL-txid row so recordEvent(..., lspSplice: true) tracks lspHeldId cleanly.
        try db.rawSQL.execute("UPDATE payments SET status = 'failed' WHERE id = ?", params: [.integer(eventClaimedId)])
        let lspHeldId = try recordLeftoverSpliceOut()
        let lspTxid = String(repeating: "cd", count: 32)
        try db.spliceRepo.recordEvent(SpliceEventReceipt(
            kind: .negotiated, userChannelId: "7", channelId: "channel",
            identityTxid: lspTxid, funding: OutPoint(txid: lspTxid, vout: 0), channelValueSats: 100_000
        ), lspSplice: true, now: now)
        XCTAssertFalse(db.spliceRepo.discardPendingSpliceStart(rowId: lspHeldId, now: now))
        XCTAssertEqual(try rowStatus(lspHeldId), "pending")
    }
}
