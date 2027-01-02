import SQLite3
import XCTest
@testable import StableChannels

final class DatabaseServiceTests: XCTestCase {
    private var service: DatabaseService!
    private var dataDir: URL!

    override func setUp() {
        super.setUp()
        dataDir = FileManager.default
            .temporaryDirectory
            .appendingPathComponent("DatabaseServiceTests-\(UUID().uuidString)")
        try? FileManager.default.createDirectory(at: dataDir, withIntermediateDirectories: true)
        service = try? DatabaseService(dataDir: dataDir)
    }

    override func tearDown() {
        try? FileManager.default.removeItem(at: dataDir)
        service = nil
        super.tearDown()
    }

    // MARK: - Stale pending onchain rows

    private func insertRow(
        paymentId: String,
        type: String = "onchain",
        status: String = "pending",
        txid: String?,
        ageSeconds: Int64
    ) throws -> Int64 {
        _ = try service.paymentRepo.recordPayment(
            paymentId: paymentId,
            paymentType: type,
            direction: "sent",
            amountMsat: 1_000_000,
            amountUSD: nil,
            btcPrice: nil,
            counterparty: nil,
            status: status,
            txid: txid,
            address: "bc1qaddr"
        )
        let id = try XCTUnwrap(service.paymentRepo.payment(paymentId: paymentId)).id
        try service.rawSQL.execute(
            "UPDATE payments SET created_at = created_at - ? WHERE id = ?",
            params: [.integer(ageSeconds), .integer(id)]
        )
        return id
    }

    func testFailStaleTxidlessOnchainOnlyFailsOldPendingOnchainWithoutTxid() throws {
        let window = ConfirmationPolicy.stalePendingOnchainSeconds
        let old = try insertRow(paymentId: "old", txid: nil, ageSeconds: window + 60)
        let young = try insertRow(paymentId: "young", txid: nil, ageSeconds: window - 60)
        let withTxid = try insertRow(paymentId: "txid", txid: "tx1", ageSeconds: window + 60)
        let lightning = try insertRow(paymentId: "ln", type: "lightning", txid: nil, ageSeconds: window + 60)
        let done = try insertRow(paymentId: "done", status: "completed", txid: nil, ageSeconds: window + 60)

        let cutoff = ConfirmationPolicy.staleCutoff(now: Int64(Date().timeIntervalSince1970))
        XCTAssertEqual(try service.onchainRepo.failStalePlaceholders(createdBefore: cutoff), 1)
        XCTAssertEqual(try service.onchainRepo.failStalePlaceholders(createdBefore: cutoff), 0)

        XCTAssertEqual(try service.paymentRepo.getPayment(byId: old)?.status, "failed")
        XCTAssertEqual(try service.paymentRepo.getPayment(byId: young)?.status, "pending")
        XCTAssertEqual(try service.paymentRepo.getPayment(byId: withTxid)?.status, "pending")
        XCTAssertEqual(try service.paymentRepo.getPayment(byId: lightning)?.status, "pending")
        XCTAssertEqual(try service.paymentRepo.getPayment(byId: done)?.status, "completed")
    }

    func testFailDroppedOnchainTxKeepsConfirmedAndNonPendingRows() throws {
        let pending = try insertRow(paymentId: "pending", txid: "tx1", ageSeconds: 0)
        let confirmed = try insertRow(paymentId: "confirmed", txid: "tx2", ageSeconds: 0)
        try service.rawSQL.execute("UPDATE payments SET confirmations = 1 WHERE id = ?", params: [.integer(confirmed)])
        _ = try insertRow(paymentId: "completed", status: "completed", txid: "tx3", ageSeconds: 0)

        XCTAssertEqual(try service.paymentRepo.failDroppedOnchainTx(txid: "tx1").failedSends, 1)
        XCTAssertFalse(try service.paymentRepo.failDroppedOnchainTx(txid: "tx1").failedAny)
        XCTAssertFalse(try service.paymentRepo.failDroppedOnchainTx(txid: "tx2").failedAny)
        XCTAssertFalse(try service.paymentRepo.failDroppedOnchainTx(txid: "tx3").failedAny)
        XCTAssertFalse(try service.paymentRepo.failDroppedOnchainTx(txid: "missing").failedAny)
        XCTAssertEqual(try service.paymentRepo.getPayment(byId: pending)?.status, "failed")
        XCTAssertEqual(try service.paymentRepo.getPayment(byId: confirmed)?.status, "pending")
    }

    func testClearPaymentTxidResetsRowToUnresolvedPending() throws {
        let id = try insertRow(paymentId: "recv", status: "completed", txid: "tx1", ageSeconds: 0)
        try service.paymentRepo.updateConfirmations(paymentId: id, txBlockHeight: 100, currentBlockHeight: 101)

        XCTAssertTrue(try service.paymentRepo.clearPaymentTxid(id: id))
        let row = try XCTUnwrap(service.paymentRepo.getPayment(byId: id))
        XCTAssertNil(row.txid)
        XCTAssertNil(row.txBlockHeight)
        XCTAssertEqual(row.confirmations, 0)
        XCTAssertEqual(row.status, "pending")
        XCTAssertEqual(row.address, "bc1qaddr")
        XCTAssertFalse(try service.paymentRepo.clearPaymentTxid(id: 999_999))
    }

    // MARK: - Atomic backing updates

    func testBackingDeltaIsAtomicAndDuplicateReturnsStoredBacking() throws {
        try service.channelRepo.saveChannel(
            channelId: "channel-1",
            userChannelId: "user-channel-1",
            expectedUSD: 100,
            backingSats: 1_000,
            note: nil
        )

        let first = try service.paymentRepo.recordPaymentAndMaybeUpdateBacking(
            paymentId: "payment-1",
            paymentType: "stability",
            direction: "received",
            amountMsat: 100_000,
            amountUSD: 1,
            btcPrice: 100_000,
            status: "completed",
            userChannelId: "user-channel-1",
            backingDeltaSats: 100
        )
        XCTAssertTrue(first.isNewPayment)
        XCTAssertEqual(first.backingSats, 1_100)

        let duplicate = try service.paymentRepo.recordPaymentAndMaybeUpdateBacking(
            paymentId: "payment-1",
            paymentType: "stability",
            direction: "received",
            amountMsat: 100_000,
            amountUSD: 1,
            btcPrice: 100_000,
            status: "completed",
            userChannelId: "user-channel-1",
            backingDeltaSats: 100
        )
        XCTAssertFalse(duplicate.isNewPayment)
        XCTAssertEqual(duplicate.backingSats, 1_100)

        let second = try service.paymentRepo.recordPaymentAndMaybeUpdateBacking(
            paymentId: "payment-2",
            paymentType: "stability",
            direction: "received",
            amountMsat: 50_000,
            amountUSD: 0.5,
            btcPrice: 100_000,
            status: "completed",
            userChannelId: "user-channel-1",
            backingDeltaSats: 50
        )
        XCTAssertEqual(second.backingSats, 1_150)

        let outgoing = try service.paymentRepo.recordPaymentAndMaybeUpdateBacking(
            paymentId: "payment-outgoing",
            paymentType: "stability",
            direction: "sent",
            amountMsat: 200_000,
            amountUSD: 2,
            btcPrice: 100_000,
            status: "pending",
            userChannelId: "user-channel-1",
            backingDeltaSats: -200
        )
        XCTAssertTrue(outgoing.isNewPayment)
        XCTAssertEqual(outgoing.backingSats, 950)

        let outgoingReplay = try service.paymentRepo.recordPaymentAndMaybeUpdateBacking(
            paymentId: "payment-outgoing",
            paymentType: "stability",
            direction: "sent",
            amountMsat: 200_000,
            amountUSD: 2,
            btcPrice: 100_000,
            status: "pending",
            userChannelId: "user-channel-1",
            backingDeltaSats: -200
        )
        XCTAssertFalse(outgoingReplay.isNewPayment)
        XCTAssertEqual(outgoingReplay.backingSats, 950)

        try service.channelRepo.saveChannelPreservingBacking(
            channelId: "channel-1",
            userChannelId: "user-channel-1",
            expectedUSD: 125,
            note: "metadata-only"
        )
        let stored = try XCTUnwrap(service.channelRepo.loadChannel(userChannelId: "user-channel-1"))
        XCTAssertEqual(stored.backingSats, 950)
        XCTAssertEqual(stored.expectedUSD, 125)
    }

    func testDebitBelowZeroClampsToZeroAndSucceeds() throws {
        try service.channelRepo.saveChannel(
            channelId: "channel-1",
            userChannelId: "user-channel-1",
            expectedUSD: 100,
            backingSats: 500,
            note: nil
        )

        // A debit larger than the stored backing clamps to 0 and still records
        // the payment — it runs after a successful keysend, so refusing to
        // record would wedge reconcile forever.
        let clamped = try service.paymentRepo.recordPaymentAndMaybeUpdateBacking(
            paymentId: "payment-too-large",
            paymentType: "stability",
            direction: "sent",
            amountMsat: 2_000_000,
            amountUSD: 20,
            btcPrice: 100_000,
            status: "pending",
            userChannelId: "user-channel-1",
            backingDeltaSats: -2_000
        )
        XCTAssertTrue(clamped.isNewPayment)
        XCTAssertEqual(clamped.backingSats, 0)

        let stored = try XCTUnwrap(service.channelRepo.loadChannel(userChannelId: "user-channel-1"))
        XCTAssertEqual(stored.backingSats, 0)

        // Replay of the same payment dedups and reports the clamped backing.
        let replay = try service.paymentRepo.recordPaymentAndMaybeUpdateBacking(
            paymentId: "payment-too-large",
            paymentType: "stability",
            direction: "sent",
            amountMsat: 2_000_000,
            amountUSD: 20,
            btcPrice: 100_000,
            status: "pending",
            userChannelId: "user-channel-1",
            backingDeltaSats: -2_000
        )
        XCTAssertFalse(replay.isNewPayment)
        XCTAssertEqual(replay.backingSats, 0)
    }

    func testSettlementIdIsBurnedInTheSameTransactionAsBacking() throws {
        try service.channelRepo.saveChannel(
            channelId: "channel-1",
            userChannelId: "user-channel-1",
            expectedUSD: 100,
            backingSats: 1_000,
            note: nil
        )

        let settlementId = String(repeating: "a1", count: 32)
        XCTAssertFalse(service.paymentRepo.isSettlementSeen(settlementId: settlementId))

        let applied = try service.paymentRepo.recordPaymentAndMaybeUpdateBacking(
            paymentId: "payment-1",
            paymentType: "stability",
            direction: "received",
            amountMsat: 100_000,
            amountUSD: 1,
            btcPrice: 100_000,
            status: "completed",
            userChannelId: "user-channel-1",
            backingDeltaSats: 100,
            settlementId: settlementId
        )
        XCTAssertTrue(applied.isNewPayment)
        XCTAssertEqual(applied.backingSats, 1_100)
        // The commit that credited backing also burned the id — no separate write needed.
        XCTAssertTrue(service.paymentRepo.isSettlementSeen(settlementId: settlementId))

        // A replay under a fresh payment_id is refused by the settlement guard, not the dedup.
        let replay = try service.paymentRepo.recordPaymentAndMaybeUpdateBacking(
            paymentId: "payment-2",
            paymentType: "stability",
            direction: "received",
            amountMsat: 100_000,
            amountUSD: 1,
            btcPrice: 100_000,
            status: "completed",
            userChannelId: "user-channel-1",
            backingDeltaSats: 100,
            settlementId: settlementId
        )
        XCTAssertFalse(replay.isNewPayment)
        XCTAssertEqual(replay.backingSats, 1_100)

        let stored = try XCTUnwrap(service.channelRepo.loadChannel(userChannelId: "user-channel-1"))
        XCTAssertEqual(stored.backingSats, 1_100)
        XCTAssertNil(service.paymentRepo.payment(paymentId: "payment-2"))
    }

    func testDemotingASettlementToLightningMakesTheBackingCreditUnrecoverable() throws {
        // Regression for the receive-side classification bug: when local channel state was
        // unreadable, receivers recorded the settlement as an ordinary Lightning receipt. This
        // pins WHY that is unsafe — the payment_id is now taken, so the later retry that does
        // have channel state dedups and the backing credit is lost for good. Receivers must
        // leave the event unacked instead of demoting it.
        try service.channelRepo.saveChannel(
            channelId: "channel-1",
            userChannelId: "user-channel-1",
            expectedUSD: 100,
            backingSats: 1_000,
            note: nil
        )
        let settlementId = String(repeating: "b2", count: 32)

        // The demotion: same payment id, recorded as lightning with no backing delta.
        let demoted = try service.paymentRepo.recordPaymentAndMaybeUpdateBacking(
            paymentId: "payment-1",
            paymentType: "lightning",
            direction: "received",
            amountMsat: 25_000,
            amountUSD: nil,
            btcPrice: nil,
            status: "completed",
            userChannelId: nil,
            backingDeltaSats: nil
        )
        XCTAssertTrue(demoted.isNewPayment)

        // The retry, now with channel state available, cannot repair it: the payment id dedups.
        let retry = try service.paymentRepo.recordPaymentAndMaybeUpdateBacking(
            paymentId: "payment-1",
            paymentType: "stability",
            direction: "received",
            amountMsat: 25_000,
            amountUSD: nil,
            btcPrice: nil,
            status: "completed",
            userChannelId: "user-channel-1",
            backingDeltaSats: 25,
            settlementId: settlementId
        )
        XCTAssertFalse(retry.isNewPayment)

        let stored = try XCTUnwrap(service.channelRepo.loadChannel(userChannelId: "user-channel-1"))
        XCTAssertEqual(stored.backingSats, 1_000)
        XCTAssertFalse(service.paymentRepo.isSettlementSeen(settlementId: settlementId))
        XCTAssertEqual(service.paymentRepo.payment(paymentId: "payment-1")?.paymentType, "lightning")
    }

    func testBackingUpdateWithMissingChannelRowThrowsDedicatedError() throws {
        XCTAssertThrowsError(
            try service.paymentRepo.recordPaymentAndMaybeUpdateBacking(
                paymentId: "payment-no-row",
                paymentType: "stability",
                direction: "sent",
                amountMsat: 100_000,
                amountUSD: 1,
                btcPrice: 100_000,
                status: "pending",
                userChannelId: "no-such-channel",
                backingDeltaSats: -100
            )
        ) { error in
            guard case DatabaseError.missingChannelRow(let ucid) = error else {
                return XCTFail("Expected missingChannelRow, got \(error)")
            }
            XCTAssertEqual(ucid, "no-such-channel")
        }

        // The whole transaction rolled back: after the channel row is recreated,
        // the same payment id inserts as new (no orphan payments row).
        try service.channelRepo.saveChannel(
            channelId: "channel-1",
            userChannelId: "no-such-channel",
            expectedUSD: 100,
            backingSats: 1_000,
            note: nil
        )
        let retried = try service.paymentRepo.recordPaymentAndMaybeUpdateBacking(
            paymentId: "payment-no-row",
            paymentType: "stability",
            direction: "sent",
            amountMsat: 100_000,
            amountUSD: 1,
            btcPrice: 100_000,
            status: "pending",
            userChannelId: "no-such-channel",
            backingDeltaSats: -100
        )
        XCTAssertTrue(retried.isNewPayment)
        XCTAssertEqual(retried.backingSats, 900)
    }

    // MARK: - pending_stability_send

    func testClaimPendingSendClaimDenyClearCycle() throws {
        XCTAssertNil(service.stabilityRepo.loadPendingSend())

        // First claim wins the slot with an empty payment id.
        XCTAssertTrue(service.stabilityRepo.claimPendingSend(amountMsat: 123_000, price: 100_000))
        var pending = try XCTUnwrap(service.stabilityRepo.loadPendingSend())
        XCTAssertEqual(pending.paymentId, "")
        XCTAssertEqual(pending.amountMsat, 123_000)
        XCTAssertEqual(pending.price, 100_000)
        XCTAssertGreaterThan(pending.createdAt, 0)

        // Second claim is denied while the marker exists.
        XCTAssertFalse(service.stabilityRepo.claimPendingSend(amountMsat: 456_000, price: 100_000))
        pending = try XCTUnwrap(service.stabilityRepo.loadPendingSend())
        XCTAssertEqual(pending.amountMsat, 123_000, "Denied claim must not overwrite the marker")

        // The real payment id attaches once the keysend returns.
        XCTAssertTrue(service.stabilityRepo.setPendingSendPaymentId("payment-abc"))
        pending = try XCTUnwrap(service.stabilityRepo.loadPendingSend())
        XCTAssertEqual(pending.paymentId, "payment-abc")
        XCTAssertEqual(pending.amountMsat, 123_000)

        // Clear frees the slot for the next claim.
        service.stabilityRepo.clearPendingSend()
        XCTAssertNil(service.stabilityRepo.loadPendingSend())
        XCTAssertTrue(service.stabilityRepo.claimPendingSend(amountMsat: 456_000, price: 90_000))
    } // MARK: - pending_operations

    func testPendingOperationsInsertFetch() {
        let ok = service.pendingOpRepo.insertPendingOperation(
            opId: "close-abc",
            opType: "channel_close",
            fundingOutpointTxid: "deadbeef",
            fundingOutpointVout: 1
        )
        XCTAssertTrue(ok)

        let ops = service.pendingOpRepo.fetchPendingOperations()
        XCTAssertEqual(ops.count, 1)
        let op = ops[0]
        XCTAssertEqual(op.opId, "close-abc")
        XCTAssertEqual(op.opType, "channel_close")
        XCTAssertEqual(op.fundingOutpointTxid, "deadbeef")
        XCTAssertEqual(op.fundingOutpointVout, 1)
        XCTAssertEqual(op.status, "pending")
        XCTAssertNil(op.closingTxid)
        XCTAssertNil(op.resolvedAt)
    }

    func testPendingOperationsUpdatePreservesRow() {
        _ = service.pendingOpRepo.insertPendingOperation(
            opId: "close-xyz",
            opType: "channel_close",
            fundingOutpointTxid: "cafebabe",
            fundingOutpointVout: 0
        )
        let ok = service.pendingOpRepo.updatePendingOperation(
            opId: "close-xyz",
            closingTxid: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            status: "resolved"
        )
        XCTAssertTrue(ok)

        // fetchPendingOperations() filters by status='pending', so the
        // resolved row is excluded. Use the PK lookup instead.
        let op = service.pendingOpRepo.fetchPendingOperation(opId: "close-xyz")
        XCTAssertNotNil(op)
        guard let op else { return }
        XCTAssertEqual(op.opId, "close-xyz")
        XCTAssertEqual(op.opType, "channel_close")
        XCTAssertEqual(op.fundingOutpointTxid, "cafebabe")
        XCTAssertEqual(op.fundingOutpointVout, 0)
        XCTAssertEqual(op.closingTxid,
                       "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        XCTAssertEqual(op.status, "resolved")
        XCTAssertNotNil(op.resolvedAt)
    }

    func testUpdatePendingOperationOnlyUpdatesPending() {
        _ = service.pendingOpRepo.insertPendingOperation(
            opId: "close-q",
            opType: "channel_close",
            fundingOutpointTxid: nil,
            fundingOutpointVout: nil
        )
        // First update succeeds and flips status to resolved.
        let first = service.pendingOpRepo.updatePendingOperation(
            opId: "close-q",
            closingTxid: "first",
            status: "resolved"
        )
        XCTAssertTrue(first)

        // Second update must be a no-op because the row is no longer pending.
        let second = service.pendingOpRepo.updatePendingOperation(
            opId: "close-q",
            closingTxid: "second",
            status: "resolved"
        )
        XCTAssertFalse(second, "Second update must not clobber a resolved row")

        // fetchPendingOperations() filters by status='pending', so the resolved
        // row is excluded. Use the PK lookup to verify the first txid stuck.
        let op = service.pendingOpRepo.fetchPendingOperation(opId: "close-q")
        XCTAssertEqual(op?.closingTxid, "first")
    }

    // MARK: - onchain_receive_txids

    func testInsertOnchainReceiveResolution_returnsNonZeroId() {
        let id = service.onchainRepo.insertOnchainReceiveResolution(address: "bc1qexampleaddress")
        XCTAssertNotNil(id)
        let unwrapped = try? XCTUnwrap(id)
        XCTAssertGreaterThan(unwrapped ?? 0, 0)
    }

    func testFetchPendingOnchainReceives_returnsInsertedRow() {
        _ = try? XCTUnwrap(service.onchainRepo.insertOnchainReceiveResolution(address: "bc1qfirst"))
        _ = try? XCTUnwrap(service.onchainRepo.insertOnchainReceiveResolution(address: "bc1qsecond"))

        let pending = service.onchainRepo.fetchPendingOnchainReceives()
        XCTAssertEqual(pending.count, 2)
        XCTAssertEqual(pending[0].address, "bc1qfirst")
        XCTAssertEqual(pending[1].address, "bc1qsecond")
        XCTAssertEqual(pending[0].status, "pending")
        XCTAssertNil(pending[0].txid)
        XCTAssertNil(pending[0].resolvedAt)
    }

    func testUpdateOnchainReceiveResolution_setsTxidAndMarksResolved() {
        let id = try? XCTUnwrap(
            service.onchainRepo.insertOnchainReceiveResolution(address: "bc1qtoupdate")
        )
        let txid = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef"

        let ok = service.onchainRepo.updateOnchainReceiveResolution(
            id: id ?? 0,
            txid: txid
        )
        XCTAssertTrue(ok)

        let pending = service.onchainRepo.fetchPendingOnchainReceives()
        XCTAssertTrue(pending.isEmpty, "Resolved rows must not appear in pending fetch")

        // Re-insert another pending row so we can confirm via absence the resolved
        // row is no longer in the pending list.
        _ = try? XCTUnwrap(service.onchainRepo.insertOnchainReceiveResolution(address: "bc1qother"))
        let stillPending = service.onchainRepo.fetchPendingOnchainReceives()
        XCTAssertEqual(stillPending.count, 1)
        XCTAssertEqual(stillPending[0].address, "bc1qother")
    }

    func testFetchPendingOnchainReceives_excludesResolvedRows() {
        let id = try? XCTUnwrap(
            service.onchainRepo.insertOnchainReceiveResolution(address: "bc1qresolve")
        )
        XCTAssertTrue(
            service.onchainRepo.updateOnchainReceiveResolution(
                id: id ?? 0,
                txid: String(repeating: "f", count: 64)
            )
        )

        let pending = service.onchainRepo.fetchPendingOnchainReceives()
        XCTAssertTrue(pending.isEmpty)
    }

    func testUpdateOnchainReceiveResolution_onlyAffectsTargetRow() {
        let idA = try? XCTUnwrap(service.onchainRepo.insertOnchainReceiveResolution(address: "bc1qA"))
        let idB = try? XCTUnwrap(service.onchainRepo.insertOnchainReceiveResolution(address: "bc1qB"))
        let txidA = String(repeating: "a", count: 64)
        let txidB = String(repeating: "b", count: 64)

        XCTAssertTrue(
            service.onchainRepo.updateOnchainReceiveResolution(id: idA ?? 0, txid: txidA)
        )

        let pending = service.onchainRepo.fetchPendingOnchainReceives()
        XCTAssertEqual(pending.count, 1)
        XCTAssertEqual(pending[0].id, idB)
        XCTAssertEqual(pending[0].address, "bc1qB")
        XCTAssertNil(pending[0].txid)

        XCTAssertTrue(
            service.onchainRepo.updateOnchainReceiveResolution(id: idB ?? 0, txid: txidB)
        )
        let finalPending = service.onchainRepo.fetchPendingOnchainReceives()
        XCTAssertTrue(finalPending.isEmpty)
    }

    // MARK: - Onchain receive integration flow

    /// Full on-chain receive lifecycle: insert resolution -> verify pending ->
    /// update with real txid -> verify resolved (no longer in pending list) ->
    /// verify latest resolved txid is queryable.
    func testOnchainReceiveFlow_pendingRowGetsTxidOnUpdate() {
        let address = "tb1qfakeaddressforintegrationtest1234567890abcdef"

        // 1) Insert resolution row
        guard let resolutionId = service.onchainRepo.insertOnchainReceiveResolution(address: address) else {
            XCTFail("insertOnchainReceiveResolution returned nil")
            return
        }
        XCTAssertGreaterThan(resolutionId, 0)

        // 2) Verify the row is in pending state
        let pending = service.onchainRepo.fetchPendingOnchainReceives()
        XCTAssertEqual(pending.count, 1)
        XCTAssertEqual(pending[0].address, address)
        XCTAssertEqual(pending[0].id, resolutionId)
        XCTAssertNil(pending[0].txid)
        XCTAssertEqual(pending[0].status, "pending")

        // 3) Update with a real txid
        let txid = String(repeating: "a", count: 64)
        let updated = service.onchainRepo.updateOnchainReceiveResolution(id: resolutionId, txid: txid)
        XCTAssertTrue(updated)

        // 4) Verify the row is no longer in the pending fetch
        let stillPending = service.onchainRepo.fetchPendingOnchainReceives()
        XCTAssertEqual(stillPending.count, 0, "Resolved row should not appear in pending fetch")

        // 5) Latest resolved txid
        XCTAssertEqual(service.onchainRepo.fetchLatestResolvedOnchainTxid(), txid)
    }

    /// Dedup invariant: a second `updateOnchainReceiveResolution` on the same
    /// row must return false (the SQL is gated by `status = 'pending'`, so a
    /// resolved row is no longer updatable via this method).
    func testUpdateOnchainReceiveResolution_returnsFalseOnSecondCall() {
        guard let id = service.onchainRepo.insertOnchainReceiveResolution(address: "tb1qtest") else {
            XCTFail("insertOnchainReceiveResolution returned nil")
            return
        }
        let txidA = String(repeating: "a", count: 64)
        let txidB = String(repeating: "b", count: 64)

        XCTAssertTrue(service.onchainRepo.updateOnchainReceiveResolution(id: id, txid: txidA))
        XCTAssertFalse(
            service.onchainRepo.updateOnchainReceiveResolution(id: id, txid: txidB),
            "Second update must be a no-op (row is no longer pending)"
        )

        // The original txid must be preserved.
        XCTAssertEqual(service.onchainRepo.fetchLatestResolvedOnchainTxid(), txidA)
    }

    /// `fetchPendingOnchainReceiveRow` returns the row tied to a given
    /// `resolution_id`; a non-matching id returns nil.
    func testFetchPendingOnchainReceiveRow_returnsMatchingRow() {
        guard let resId = service.onchainRepo.insertOnchainReceiveResolution(address: "tb1qtest") else {
            XCTFail("insertOnchainReceiveResolution returned nil")
            return
        }

        let ok = service.onchainRepo.recordOnchainPaymentWithResolution(
            paymentId: "p1",
            amountMsat: 50_000_000,
            amountUSD: 100.0,
            btcPrice: 50_000.0,
            resolutionId: resId
        )
        XCTAssertTrue(ok)

        let row = service.onchainRepo.fetchPendingOnchainReceiveRow(resolutionId: resId)
        XCTAssertNotNil(row)
        XCTAssertEqual(row?.paymentId, "p1")
        XCTAssertEqual(row?.amountMsat, 50_000_000)

        // Different resolutionId returns nil (no row linked to it).
        XCTAssertNil(service.onchainRepo.fetchPendingOnchainReceiveRow(resolutionId: resId + 1))
    }

    /// `recordOnchainPaymentWithResolution` writes a row that is
    /// (a) visible in `fetchPendingOnchainReceives` for the same resolution,
    /// (b) survives rollback of the resolution row by the cleanup path
    /// (we just verify the write itself succeeds and is findable).
    func testRecordOnchainPaymentWithResolution_writesResolutionId() {
        guard let resId = service.onchainRepo.insertOnchainReceiveResolution(address: "tb1qtest") else {
            XCTFail("insertOnchainReceiveResolution returned nil")
            return
        }

        XCTAssertTrue(
            service.onchainRepo.recordOnchainPaymentWithResolution(
                paymentId: "p1",
                amountMsat: 1_000_000,
                amountUSD: nil,
                btcPrice: nil,
                resolutionId: resId
            )
        )

        // The payments row exists, linked to the resolution.
        let row = service.onchainRepo.fetchPendingOnchainReceiveRow(resolutionId: resId)
        XCTAssertNotNil(row, "Inserted payment must be findable via resolutionId")
        XCTAssertEqual(row?.paymentId, "p1")
        XCTAssertEqual(row?.amountMsat, 1_000_000)

        // And the resolution row itself is still in pending state.
        let pending = service.onchainRepo.fetchPendingOnchainReceives()
        XCTAssertEqual(pending.count, 1)
        XCTAssertEqual(pending[0].id, resId)
    }

    /// `deleteOnchainReceiveResolution` removes the resolution row; the
    /// payments row linked to it survives (resolution cleanup must not
    /// cascade — the resolution is a separate concern from the payment).
    func testDeleteOnchainReceiveResolution_removesResolutionRow() {
        guard let resId = service.onchainRepo.insertOnchainReceiveResolution(address: "tb1qtest") else {
            XCTFail("insertOnchainReceiveResolution returned nil")
            return
        }
        XCTAssertTrue(
            service.onchainRepo.recordOnchainPaymentWithResolution(
                paymentId: "p1",
                amountMsat: 1_000_000,
                amountUSD: nil,
                btcPrice: nil,
                resolutionId: resId
            )
        )

        // Delete the resolution row.
        XCTAssertTrue(service.onchainRepo.deleteOnchainReceiveResolution(id: resId))

        // The resolution is gone.
        let pending = service.onchainRepo.fetchPendingOnchainReceives()
        XCTAssertTrue(pending.isEmpty, "Resolution row must be deleted")

        // The payments row survives — it's the user-facing record.
        let row = service.onchainRepo.fetchPendingOnchainReceiveRow(resolutionId: resId)
        XCTAssertNotNil(row, "Payments row must survive resolution deletion")
    }

    /// `fetchLatestResolvedOnchainTxid` returns a resolved txid (the
    /// schema uses whole-second `strftime('%s','now')` for `resolved_at`,
    /// so we cannot reliably distinguish "most recent" within a single
    /// second — both txids are correct answers in that case. We assert
    /// the basic contract: a resolved txid is queryable, and after two
    /// distinct resolutions the call still returns one of them).
    func testFetchLatestResolvedOnchainTxid_returnsResolvedTxid() {
        let idA = try? XCTUnwrap(service.onchainRepo.insertOnchainReceiveResolution(address: "bc1qA"))
        let idB = try? XCTUnwrap(service.onchainRepo.insertOnchainReceiveResolution(address: "bc1qB"))
        let txidA = String(repeating: "a", count: 64)
        let txidB = String(repeating: "b", count: 64)

        XCTAssertTrue(service.onchainRepo.updateOnchainReceiveResolution(id: idA ?? 0, txid: txidA))
        let first = service.onchainRepo.fetchLatestResolvedOnchainTxid()
        XCTAssertTrue(
            first == txidA || first == txidB,
            "Expected a resolved txid, got \(first ?? "nil")"
        )

        XCTAssertTrue(service.onchainRepo.updateOnchainReceiveResolution(id: idB ?? 0, txid: txidB))
        let second = service.onchainRepo.fetchLatestResolvedOnchainTxid()
        XCTAssertTrue(
            second == txidA || second == txidB,
            "Expected a resolved txid, got \(second ?? "nil")"
        )

        // Sanity: with both resolved, fetchLatestResolvedOnchainTxid
        // must not return nil.
        XCTAssertNotNil(second)
    }

    func testPaymentByTxid() throws {
        let txid = String(repeating: "c", count: 64)
        let paymentId = "onchain_receive_\(txid)"
        let address = "tb1qtestaddress"

        let ok = try service.paymentRepo.recordPayment(
            paymentId: paymentId,
            paymentType: "onchain",
            direction: "received",
            amountMsat: 100_000_000,
            amountUSD: 60.0,
            btcPrice: 60_000.0,
            counterparty: nil,
            status: "pending",
            txid: txid,
            address: address
        )
        XCTAssertTrue(ok)

        let payment = service.paymentRepo.payment(txid: txid)
        XCTAssertNotNil(payment)
        XCTAssertEqual(payment?.paymentId, paymentId)
        XCTAssertEqual(payment?.amountMsat, 100_000_000)
        XCTAssertEqual(payment?.address, address)
    }

    // MARK: - Price History Pruning Tests

    func testPruneHistoricalDataPurgesStalePriceHistory() throws {
        let now = Int64(Date().timeIntervalSince1970)
        let freshTimestamp = now - 3600 // 1 hour ago
        let staleTimestamp = now - 10_000_000 // > 90 days ago (90 days = 7,776,000 sec)

        // Insert fresh and stale price history records
        try service.rawSQL.execute(
            "INSERT INTO price_history (price, source, timestamp) VALUES (?, ?, ?)",
            params: [.real(60_000), .text("test_fresh"), .integer(freshTimestamp)]
        )
        try service.rawSQL.execute(
            "INSERT INTO price_history (price, source, timestamp) VALUES (?, ?, ?)",
            params: [.real(50_000), .text("test_stale"), .integer(staleTimestamp)]
        )

        // Re-init DatabaseService to trigger pruneHistoricalData()
        service = nil
        let newService = try DatabaseService(dataDir: dataDir)

        let history = try newService.priceRepo.getPriceHistory(hours: 24 * 365) // Query 1 year
        XCTAssertEqual(history.count, 1)
        XCTAssertEqual(history.first?.price, 60_000)
    }

    func testBackfillDropsTimestampsThatWouldOverflowTheWindow() throws {
        let valid: Int64 = 1_700_000_000
        let candles: [(timestamp: Int64, price: Double)] = [
            (timestamp: .max, price: 50000.0),
            (timestamp: valid, price: 51000.0)
        ]
        XCTAssertEqual(try service.priceRepo.backfillHourlyPrices(candles), 1)
        XCTAssertEqual(try service.priceRepo.getLatestPriceHistoryTimestamp(), valid)
    }

    func testLatestPriceHistoryTimestampAndBackfillDeduplication() throws {
        XCTAssertNil(try service.priceRepo.getLatestPriceHistoryTimestamp())

        let now = Int64(Date().timeIntervalSince1970)
        let baseTs = now - 24 * 3600
        let candles: [(timestamp: Int64, price: Double)] = [
            (timestamp: baseTs, price: 50000.0),
            (timestamp: baseTs + 3600, price: 51000.0),
            (timestamp: baseTs + 7200, price: 52000.0)
        ]

        let inserted = try service.priceRepo.backfillHourlyPrices(candles)
        XCTAssertEqual(inserted, 3)

        let latest = try service.priceRepo.getLatestPriceHistoryTimestamp()
        XCTAssertEqual(latest, baseTs + 7200)

        // Re-inserting identical candles should insert 0 rows
        let reinserted = try service.priceRepo.backfillHourlyPrices(candles)
        XCTAssertEqual(reinserted, 0)

        // Inserting candle within 30 minutes should be ignored
        let nearDuplicate = [(timestamp: baseTs + 600, price: 50500.0)]
        let nearCount = try service.priceRepo.backfillHourlyPrices(nearDuplicate)
        XCTAssertEqual(nearCount, 0)

        // Inserting candle outside 30 minutes should be inserted
        let newCandle = [(timestamp: baseTs + 10800, price: 53000.0)]
        let newCount = try service.priceRepo.backfillHourlyPrices(newCandle)
        XCTAssertEqual(newCount, 1)
    }

    func testBackfillDailyPricesNewDateAccounting() throws {
        let formatter = DateFormatter()
        formatter.dateFormat = "yyyy-MM-dd"
        formatter.timeZone = TimeZone(secondsFromGMT: 0)
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = TimeZone(secondsFromGMT: 0) ?? .gmt
        let now = Date()
        let day1 = formatter.string(from: try XCTUnwrap(calendar.date(byAdding: .day, value: -3, to: now)))
        let day2 = formatter.string(from: try XCTUnwrap(calendar.date(byAdding: .day, value: -2, to: now)))
        let day3 = formatter.string(from: try XCTUnwrap(calendar.date(byAdding: .day, value: -1, to: now)))
        let day4 = formatter.string(from: now)

        let candles: [(date: String, open: Double, high: Double, low: Double, close: Double, volume: Double?)] = [
            (day1, 55000.0, 56000.0, 54000.0, 55500.0, 100.0),
            (day2, 55500.0, 57000.0, 55000.0, 56500.0, 150.0),
            (day3, 56500.0, 58000.0, 56000.0, 57500.0, 200.0)
        ]

        let inserted = try service.priceRepo.backfillDailyPrices(candles)
        XCTAssertEqual(inserted, 3)

        // Re-inserting existing dates with updated close price returns 0 newly inserted dates
        let updatedCandles: [(date: String, open: Double, high: Double, low: Double, close: Double, volume: Double?)] =
            [
                (day3, 56500.0, 58500.0, 56000.0, 58200.0, 250.0)
            ]
        let updatedCount = try service.priceRepo.backfillDailyPrices(updatedCandles)
        XCTAssertEqual(updatedCount, 0)

        // Verify the existing row's close price was refreshed
        let daily = try service.priceRepo.getDailyPrices(days: 10)
        let updatedRecord = daily.first { $0.date == day3 }
        XCTAssertNotNil(updatedRecord)
        XCTAssertEqual(updatedRecord?.close, 58200.0)

        // Inserting a new date returns 1
        let newDay: [(date: String, open: Double, high: Double, low: Double, close: Double, volume: Double?)] = [
            (day4, 58200.0, 59000.0, 58000.0, 58800.0, 180.0)
        ]
        let newDayCount = try service.priceRepo.backfillDailyPrices(newDay)
        XCTAssertEqual(newDayCount, 1)
    }

    func testBackfillHourlyPricesKeepsThirtyMinuteDedupAcrossStoredAndBatchRows() throws {
        let base: Int64 = 1_700_000_000
        for ts in [base, base + 7200] {
            try service.rawSQL.execute(
                "INSERT INTO price_history (price, source, timestamp) VALUES (1, 'live', ?)",
                params: [.integer(ts)]
            )
        }
        let candles: [(timestamp: Int64, price: Double)] = [
            (base + 10800, 4), // new
            (base + 1800, 2), // exactly 30 min from a stored row: skipped
            (base + 3601, 3), // 1801 s from both stored rows: new
            (base + 4000, 3), // within 30 min of the candle above: skipped
            (base - 1801, 1), // new
            (base + 10800, 4) // duplicate of the first candle in the batch: skipped
        ]

        XCTAssertEqual(try service.priceRepo.backfillHourlyPrices(candles), 3)
        let stamps = try service.rawSQL.query("SELECT timestamp FROM price_history ORDER BY timestamp")
            .map { $0.int64(0) }
        XCTAssertEqual(stamps, [base - 1801, base, base + 3601, base + 7200, base + 10800])
    }

    func testBackfillDailyPricesCountsADateRepeatedInTheBatchOnce() throws {
        let candles: [(date: String, open: Double, high: Double, low: Double, close: Double, volume: Double?)] = [
            ("2026-01-02", 1, 1, 1, 1, nil),
            ("2026-01-01", 2, 2, 2, 2, nil),
            ("2026-01-02", 3, 3, 3, 3, 9)
        ]
        XCTAssertEqual(try service.priceRepo.backfillDailyPrices(candles), 2)
        let rows = try service.rawSQL.query("SELECT date, close, volume FROM daily_prices ORDER BY date")
        XCTAssertEqual(rows.map { $0.string(0) }, ["2026-01-01", "2026-01-02"])
        XCTAssertEqual(rows.map { $0.double(1) }, [2, 3], "the last candle for a date wins")
        XCTAssertEqual(rows.last?.optDouble(2), 9)
    }

    /// Benchmark: 1,440 hourly candles over a table already holding every other hour.
    func testPerfBackfillHourlyPrices() throws {
        let base: Int64 = 1_700_000_000
        for size in [720, 1440] {
            let candles = (0..<size).map { (timestamp: base + Int64($0) * 3600, price: Double($0)) }
            let time = try medianRunTime(reset: {
                try service.rawSQL.execute("DELETE FROM price_history")
                _ = try service.priceRepo
                    .backfillHourlyPrices(candles.enumerated().filter { $0.offset.isMultiple(of: 2) }.map(\.element))
            }, {
                XCTAssertEqual(try service.priceRepo.backfillHourlyPrices(candles), size / 2)
            })
            print("PERF backfillHourlyPrices \(size) candles: \(time)")
        }
    }

    /// Benchmark: 720 daily candles over a table already holding half of them.
    func testPerfBackfillDailyPrices() throws {
        let day = Date(timeIntervalSince1970: 1_600_000_000)
        let candles: [(date: String, open: Double, high: Double, low: Double, close: Double, volume: Double?)] =
            (0..<720).map { (DailyPriceKey.string(from: day.addingTimeInterval(Double($0) * 86400)), 1, 1, 1, 1, nil) }
        let time = try medianRunTime(reset: {
            try service.rawSQL.execute("DELETE FROM daily_prices")
            _ = try service.priceRepo.backfillDailyPrices(Array(candles.prefix(360)))
        }, {
            XCTAssertEqual(try service.priceRepo.backfillDailyPrices(candles), 360)
        })
        print("PERF backfillDailyPrices 720 candles: \(time)")
    }

    // MARK: - Query Indexes & Deduplication Tests

    func testCustomQueryIndexesAndUniquePaymentIdCreated() throws {
        let indexRows = try service.rawSQL
            .query("SELECT name FROM sqlite_master WHERE type='index' AND name='idx_payments_payment_id_unique';")
        XCTAssertEqual(
            indexRows.count,
            1,
            "Expected unique payment index idx_payments_payment_id_unique to exist"
        )

        let statusIndexRows = try service.rawSQL
            .query("SELECT name FROM sqlite_master WHERE type='index' AND name='idx_payments_status';")
        XCTAssertEqual(
            statusIndexRows.count,
            1,
            "Expected payment status index idx_payments_status to exist"
        )
    }

    func testOpeningADatabaseWithoutTheDepositIndexesAddsThemAndKeepsItsPayments() throws {
        let indexes = ["idx_onchain_deposit_candidates_txid", "idx_payments_awaiting_confirmation"]
        let listed = String(repeating: "d", count: 64)
        XCTAssertEqual(try recordWebSocketReceive(sats: 50_000), .inserted)
        try recordPlaceholder(sats: 30_000, candidates: [listed])
        for index in indexes {
            try service.rawSQL.execute("DROP INDEX \(index)")
        }

        // The second open finds both indexes in place.
        for _ in 1...2 {
            service = try DatabaseService(dataDir: dataDir)
            let found = try service.rawSQL.query(
                "SELECT name FROM sqlite_master WHERE type = 'index' AND name IN (?, ?) ORDER BY name",
                params: indexes.map { .text($0) }
            )
            XCTAssertEqual(found.map { $0.optString(0) }, indexes)
            XCTAssertEqual(try service.paymentRepo.paymentsNeedingConfirmation().map(\.txid), [receiveTxid])
        }

        XCTAssertEqual(try completePlaceholder(), 1)
        XCTAssertEqual(try recordWebSocketReceive(sats: 30_000, txid: listed), .alreadyRecorded)
    }

    func testUpgradeFromLegacyDBWithDuplicatePaymentIdsSucceeds() throws {
        // Build a pre-unique-index DB by hand: old payments schema containing
        // duplicate payment_id rows (the pre-NodeDirLock multi-writer shape) plus
        // legitimate empty-string payment_ids. Init must dedup then index, not throw.
        let legacyDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("test_legacy_\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: legacyDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: legacyDir) }

        var legacyDB: OpaquePointer?
        let path = legacyDir.appendingPathComponent(DatabaseService.dbFilename).path
        XCTAssertEqual(sqlite3_open(path, &legacyDB), SQLITE_OK)
        let legacySQL = """
        CREATE TABLE payments (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            payment_id TEXT,
            payment_type TEXT NOT NULL DEFAULT 'manual',
            direction TEXT NOT NULL,
            amount_msat INTEGER NOT NULL,
            amount_usd REAL,
            btc_price REAL,
            counterparty TEXT,
            status TEXT NOT NULL DEFAULT 'pending',
            fee_msat INTEGER NOT NULL DEFAULT 0,
            txid TEXT,
            address TEXT,
            confirmations INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now'))
        );
        INSERT INTO payments (payment_id, direction, amount_msat, status) VALUES ('dup_pay', 'received', 1000, 'pending');
        INSERT INTO payments (payment_id, direction, amount_msat, status) VALUES ('dup_pay', 'received', 1000, 'completed');
        INSERT INTO payments (payment_id, direction, amount_msat, status) VALUES ('', 'received', 1, 'completed');
        INSERT INTO payments (payment_id, direction, amount_msat, status) VALUES ('', 'received', 2, 'completed');
        """
        XCTAssertEqual(sqlite3_exec(legacyDB, legacySQL, nil, nil, nil), SQLITE_OK)
        sqlite3_close(legacyDB)

        let upgraded = try DatabaseService(dataDir: legacyDir)

        // First-recorded row per payment_id survives.
        let dupRows = try upgraded.rawSQL.query(
            "SELECT status FROM payments WHERE payment_id = 'dup_pay'"
        )
        XCTAssertEqual(dupRows.count, 1)
        XCTAssertEqual(dupRows.first?.first as? String, "pending")

        // Empty-string payment_ids are outside the index predicate and untouched.
        let emptyCount = try upgraded.rawSQL.query(
            "SELECT COUNT(*) FROM payments WHERE payment_id = ''"
        )
        XCTAssertEqual(emptyCount.first?.first as? Int64, 2)

        // The unique index exists and enforces from now on.
        let indexRows = try upgraded.rawSQL.query(
            "SELECT 1 FROM sqlite_master WHERE type='index' AND name='idx_payments_payment_id_unique'"
        )
        XCTAssertEqual(indexRows.count, 1)
    }

    func testRecordPaymentIgnoresConcurrentDuplicate() throws {
        // Simulate losing the check-then-insert race: a row with the same
        // payment_id already exists when recordPayment's INSERT runs.
        XCTAssertTrue(try service.paymentRepo.recordPayment(
            paymentId: "race_pay", paymentType: "lightning", direction: "received",
            amountMsat: 5000, amountUSD: nil, btcPrice: nil, counterparty: nil, status: "completed"
        ))
        XCTAssertFalse(try service.paymentRepo.recordPayment(
            paymentId: "race_pay", paymentType: "lightning", direction: "received",
            amountMsat: 5000, amountUSD: nil, btcPrice: nil, counterparty: nil, status: "completed"
        ))
        let count = try service.rawSQL.query(
            "SELECT COUNT(*) FROM payments WHERE payment_id = 'race_pay'"
        )
        XCTAssertEqual(count.first?.first as? Int64, 1)
    }

    func testUniquePaymentIdIndexEnforcesDeduplication() throws {
        try service.rawSQL.execute(
            "INSERT INTO payments (payment_id, direction, amount_msat, status) VALUES ('unique_pay_1', 'sent', 100000, 'completed')"
        )

        // Second insert with exact same payment_id should throw a unique constraint error
        XCTAssertThrowsError(
            try service.rawSQL.execute(
                "INSERT INTO payments (payment_id, direction, amount_msat, status) VALUES ('unique_pay_1', 'sent', 100000, 'completed')"
            )
        )
    }

    // MARK: - Received-payment banner

    func testTheReceivedBannerSkipsAFailedDeposit() throws {
        func receive(_ id: String, status: String) throws {
            _ = try service.paymentRepo.recordPayment(
                paymentId: id, paymentType: "onchain", direction: "received", amountMsat: 5_000_000,
                amountUSD: nil, btcPrice: nil, counterparty: nil, status: status
            )
        }
        try receive("deposit-ok", status: "completed")
        try receive("deposit-failed", status: "failed")
        XCTAssertEqual(service.paymentRepo.latestReceivedPayment()?.paymentId, "deposit-ok")
    }

    func testTheReceivedBannerTapOpensTheRowItDescribes() {
        let banner = ReceivedPaymentBanner(message: "Payment received: $5.00", paymentRowId: 7)
        XCTAssertEqual(banner.paymentRowId(showing: "Payment received: $5.00"), 7)
        XCTAssertNil(banner.paymentRowId(showing: "Order confirmed"))
    }

    func testTheReceivedBannerIsStaleOnceItsShownPaymentFails() throws {
        func row(status: String) throws -> PaymentRecord? {
            _ = try service.paymentRepo.recordPayment(
                paymentId: "deposit-\(status)", paymentType: "onchain", direction: "received",
                amountMsat: 5_000_000, amountUSD: nil, btcPrice: nil, counterparty: nil, status: status
            )
            return service.paymentRepo.payment(paymentId: "deposit-\(status)")
        }
        let message = "Payment received: $5.00"
        let banner = ReceivedPaymentBanner(message: message, paymentRowId: 1)
        XCTAssertTrue(banner.isStale(showing: message, row: try row(status: "failed")))
        XCTAssertFalse(banner.isStale(showing: message, row: try row(status: "pending")))
        XCTAssertFalse(banner.isStale(showing: "Order confirmed", row: try row(status: "failed")))
    }

    // MARK: - Statement results

    func testAChangedRowCountBelongsToItsOwnStatement() throws {
        let (sql, arm) = try connectionWithInterference("UPDATE race SET grp = 2 WHERE grp = 2")
        arm()
        XCTAssertEqual(try sql.executeReturningChanges("UPDATE race SET grp = 1 WHERE grp = 1"), 1)
    }

    func testAnInsertedRowIdBelongsToItsOwnStatement() throws {
        let (sql, arm) = try connectionWithInterference("INSERT INTO race (grp) VALUES (9)")
        arm()
        XCTAssertEqual(try sql.executeReturningRowId("INSERT INTO race (grp) VALUES (1)"), 4)
    }

    /// An in-memory connection whose table `race` holds rows 1, 2, 2. Once armed, it runs
    /// `interference` the second time the handle is fetched, as another caller's statement would
    /// if a statement's result were read in a separate call.
    private func connectionWithInterference(_ interference: String) throws -> (RawSQL, arm: () -> Void) {
        var handle: OpaquePointer?
        guard sqlite3_open(":memory:", &handle) == SQLITE_OK, let db = handle else {
            throw DatabaseError.openFailed("in-memory database")
        }
        addTeardownBlock { sqlite3_close(db) }
        var fetchesSinceArmed: Int?
        let sql = RawSQL(getDB: {
            if let fetches = fetchesSinceArmed {
                fetchesSinceArmed = fetches + 1
                if fetches + 1 == 2 { sqlite3_exec(db, interference, nil, nil, nil) }
            }
            return db
        })
        try sql.execute("CREATE TABLE race (grp INTEGER)")
        try sql.execute("INSERT INTO race (grp) VALUES (1), (2), (2)")
        return (sql, { fetchesSinceArmed = 0 })
    }

    // MARK: - Statement reuse

    /// Statements are reused per SQL text: each call must leave none running (a running statement
    /// holds a read lock the notification extension would wait on), and closing must succeed.
    func testRawSQLReusedStatementsLeaveNoneRunningAndCloseCleanly() throws {
        var handle: OpaquePointer?
        guard sqlite3_open(":memory:", &handle) == SQLITE_OK, let db = handle else {
            throw DatabaseError.openFailed("in-memory database")
        }
        let sql = RawSQL(getDB: { db })
        func assertNoneRunning(line: UInt = #line) {
            var stmt = sqlite3_next_stmt(db, nil)
            while let current = stmt {
                XCTAssertEqual(sqlite3_stmt_busy(current), 0, "statement left running", line: line)
                stmt = sqlite3_next_stmt(db, current)
            }
        }
        let insert = "INSERT INTO t (a, b) VALUES (?, ?)"
        try sql.execute("CREATE TABLE t (a INTEGER UNIQUE, b TEXT)")
        try sql.execute(insert, params: [.integer(1), .text("x")])
        XCTAssertThrowsError(try sql.execute(insert, params: [.integer(1), .text("y")]))
        assertNoneRunning()
        XCTAssertEqual(try sql.executeReturningRowId(insert, params: [.integer(2), .null]), 2)
        try sql.execute("SELECT a FROM t ORDER BY a")
        assertNoneRunning()
        let select = "SELECT b FROM t WHERE a = ?"
        XCTAssertEqual(try sql.query(select, params: [.integer(1)]).first?.optString(0), "x")
        XCTAssertEqual(try sql.query(select, params: [.integer(2)]).first?.count, 1)
        XCTAssertNil(try sql.query(select, params: [.integer(2)]).first?.optString(0))
        XCTAssertEqual(try sql.query("SELECT a, b FROM t ORDER BY a").count, 2)
        assertNoneRunning()

        sql.finalizeStatements()
        XCTAssertNil(sqlite3_next_stmt(db, nil))
        XCTAssertEqual(sqlite3_close(db), SQLITE_OK)
    }

    /// Benchmark: 1,000 single-row reads and 1,000 inserts in one transaction through RawSQL.
    func testPerfRawSQLRepeatedStatements() throws {
        let rawSQL = service.rawSQL
        let reads = try medianRunTime(reset: {}, {
            for index in 0..<1000 {
                _ = try rawSQL.query(
                    "SELECT price FROM price_history WHERE timestamp > ? LIMIT 1",
                    params: [.integer(Int64(index))]
                )
            }
        })
        let writes = try medianRunTime(reset: { try rawSQL.execute("DELETE FROM price_history") }, {
            try rawSQL.inTransaction {
                for index in 0..<1000 {
                    try rawSQL.execute(
                        "INSERT INTO price_history (price, source, timestamp) VALUES (?, 'bench', ?)",
                        params: [.real(1), .integer(Int64(index))]
                    )
                }
            }
        })
        print("PERF RawSQL 1000 queries: \(reads)")
        print("PERF RawSQL 1000 inserts: \(writes)")
    }

    // MARK: - Mobile trade-result protocol

    /// Double(UInt64.max / 1000) rounds up, so a fee at that bound used to pass the guard and trap when multiplied.
    func testTradeFeeMsatRejectsSatsThatOverflowOnConversion() {
        XCTAssertNil(TradeProtocol.feeMsat(fromSats: Double(UInt64.max / 1000)))
        XCTAssertNil(TradeProtocol.feeMsat(fromSats: 0x1p64))
        XCTAssertEqual(TradeProtocol.feeMsat(fromSats: 1000.9), 1_000_000)
        XCTAssertEqual(TradeProtocol.feeMsat(fromSats: 0), 1)
    }

    func testTradeFeeMsatRejectsNegativeSats() {
        XCTAssertNil(TradeProtocol.feeMsat(fromSats: -0.5))
        XCTAssertNil(TradeProtocol.feeMsat(fromSats: -1))
    }

    func testTradeProtocolHashAndFeeVectorsMatchRust() {
        let payload = #"{"type":"TRADE_V1","user_channel_id":"7","expected_usd":25.0}"#
        XCTAssertEqual(
            TradeProtocol.requestHash(Data(payload.utf8)),
            "c07dcdff3aae2fc7ebd4fb19a7f1cd60b8e61c94a89acd35c5c600935d671602"
        )

        XCTAssertEqual(
            TradeProtocol.expectedTradeFeeMsat(
                oldExpectedUSD: 50, newExpectedUSD: 99.5, quotePrice: 100_000
            ),
            500_000
        )
        XCTAssertEqual(
            TradeProtocol.expectedTradeFeeMsat(
                oldExpectedUSD: 100, newExpectedUSD: 50, quotePrice: 100_000
            ),
            500_000
        )
        XCTAssertEqual(
            TradeProtocol.expectedTradeFeeMsat(
                oldExpectedUSD: 1, newExpectedUSD: 0, quotePrice: 1_000_000
            ),
            1_000
        )
        XCTAssertEqual(
            TradeProtocol.expectedTradeFeeMsat(
                oldExpectedUSD: 1, newExpectedUSD: 0.1, quotePrice: 1_000_000
            ),
            1
        )
        XCTAssertEqual(TradeProtocol.normalizeExpectedUSD(0.009), 0)
        XCTAssertEqual(
            TradeProtocol.expectedTradeFeeMsat(
                oldExpectedUSD: 0, newExpectedUSD: 0, quotePrice: 100_000
            ),
            1
        )
    }

    func testSignedTradeControlRequiresExactBytesAndCompleteCorrelation() throws {
        let identifier = String(repeating: "ab", count: 32)
        let payload = """
        {"type":"SYNC_V1","channel_id":"\(
            identifier
        )","user_channel_id":"7","expected_usd":25.0,"backing_sats":31250,"sync_version":4,"trade_id":"\(
            identifier
        )","trade_payment_id":"\(identifier)","request_hash":"\(identifier)"}
        """
        let envelope = try JSONSerialization.data(withJSONObject: [
            "payload": payload,
            "signature": "valid"
        ])
        let parsed = TradeProtocol.parseSignedControl(
            data: envelope,
            expectedCounterparty: "peer",
            verifySignature: { bytes, signature, peer in
                bytes == Array(payload.utf8) && signature == "valid" && peer == "peer"
            }
        )
        guard case .sync(let sync) = parsed else {
            return XCTFail("Expected correlated SYNC_V1")
        }
        XCTAssertEqual(sync.correlation?.tradeId, identifier)

        let partialPayload = payload.replacingOccurrences(
            of: ",\"request_hash\":\"\(identifier)\"",
            with: ""
        )
        let partialEnvelope = try JSONSerialization.data(withJSONObject: [
            "payload": partialPayload,
            "signature": "valid"
        ])
        XCTAssertNil(TradeProtocol.parseSignedControl(
            data: partialEnvelope,
            expectedCounterparty: "peer",
            verifySignature: { _, _, _ in true }
        ))
        XCTAssertNil(TradeProtocol.parseSignedControl(
            data: envelope,
            expectedCounterparty: "peer",
            verifySignature: { _, _, _ in false }
        ))

        let fractionalPayload = payload.replacingOccurrences(
            of: "\"sync_version\":4",
            with: "\"sync_version\":1.5"
        )
        let fractionalEnvelope = try JSONSerialization.data(withJSONObject: [
            "payload": fractionalPayload,
            "signature": "valid"
        ])
        XCTAssertNil(TradeProtocol.parseSignedControl(
            data: fractionalEnvelope,
            expectedCounterparty: "peer",
            verifySignature: { _, _, _ in true }
        ))

        let booleanPayload = payload.replacingOccurrences(
            of: "\"expected_usd\":25.0",
            with: "\"expected_usd\":true"
        )
        let booleanEnvelope = try JSONSerialization.data(withJSONObject: [
            "payload": booleanPayload,
            "signature": "valid"
        ])
        XCTAssertNil(TradeProtocol.parseSignedControl(
            data: booleanEnvelope,
            expectedCounterparty: "peer",
            verifySignature: { _, _, _ in true }
        ))
    }

    func testOversizeMalformedUtf8AndCoercedEnvelopesFailBeforeVerification() throws {
        let identifier = String(repeating: "ab", count: 32)
        let payload: [String: Any] = [
            "type": "TRADE_REJECTED_V1", "channel_id": identifier, "trade_id": identifier,
            "trade_payment_id": identifier, "request_hash": identifier,
            "reason_code": "invalid_amount", "decided_at": 1_786_310_000
        ]
        let payloadString = try XCTUnwrap(String(
            data: JSONSerialization.data(withJSONObject: payload, options: [.sortedKeys]),
            encoding: .utf8
        ))
        let valid = try JSONSerialization.data(withJSONObject: ["payload": payloadString, "signature": "sig"])
        XCTAssertNotNil(TradeProtocol.parseSignedControl(
            data: valid, expectedCounterparty: "peer", verifySignature: { _, _, _ in true }
        ))

        var invalidFields = payload
        invalidFields["reason_code"] = "future_code"
        let invalidFieldsString = try XCTUnwrap(String(
            data: JSONSerialization.data(withJSONObject: invalidFields),
            encoding: .utf8
        ))
        // A valid envelope with one malformed UTF-8 byte sequence in an unrelated field.
        var malformedEnvelope = Data("{\"x\":\"".utf8) + Data([0xC3, 0x28])
        malformedEnvelope += Data("\",".utf8) + valid.dropFirst()
        let invalid: [Data] = try [
            malformedEnvelope,
            Data(repeating: 32, count: TradeProtocol.maxControlTLVBytes + 1),
            Data([0xC3, 0x28]),
            Data("not JSON".utf8),
            JSONSerialization.data(withJSONObject: ["payload": payload, "signature": "sig"]),
            JSONSerialization.data(withJSONObject: ["payload": payloadString, "signature": 123]),
            JSONSerialization.data(withJSONObject: ["payload": invalidFieldsString, "signature": "sig"])
        ]
        for data in invalid {
            var verified = false
            XCTAssertNil(TradeProtocol.parseSignedControl(
                data: data,
                expectedCounterparty: "peer",
                verifySignature: { _, _, _ in
                    verified = true
                    return true
                }
            ))
            XCTAssertFalse(verified, "Invalid input must be rejected before signature work")
        }
    }

    func testTerminalTradeOutcomeReflectsResultsCommittedOutsideTheHandler() throws {
        let channelId = String(repeating: "ab", count: 32)
        try service.channelRepo.saveChannel(
            channelId: channelId,
            userChannelId: "7",
            expectedUSD: 50,
            backingSats: 55_000,
            nativeSats: 45_000,
            note: nil,
            receiverSats: 100_000,
            latestPrice: 100_000
        )

        // Rejected trade: outcome must surface with the persisted reason code.
        let rejectedTrade = try XCTUnwrap(TradeProtocol.prepare(
            channelId: channelId,
            userChannelId: "7",
            currentExpectedUSD: 50,
            currentBackingSats: 55_000,
            receiverSats: 100_000,
            spendableSats: 100_000,
            action: "sell",
            amountUSD: 10,
            amountBTC: 0.000099,
            feeUSD: 0.1,
            newExpectedUSD: 59.9,
            quotePrice: 100_000,
            now: 1_786_310_000,
            tradeId: String(repeating: "ef", count: 32)
        ))
        let rejectedDbId = try service.channelRepo.recordPreparedTrade(rejectedTrade)
        let rejectedPaymentId = String(repeating: "cd", count: 32)
        XCTAssertTrue(try service.channelRepo.attachTradePaymentId(
            tradeDbId: rejectedDbId, paymentId: rejectedPaymentId
        ))
        XCTAssertNil(try service.channelRepo.terminalTradeOutcome(paymentId: rejectedPaymentId))

        let rejection = TradeControlMessage.Rejected(
            channelId: channelId,
            correlation: TradeCorrelation(
                tradeId: rejectedTrade.tradeId,
                tradePaymentId: rejectedPaymentId,
                requestHash: rejectedTrade.requestHash
            ),
            reasonCode: "quote_deviation",
            decidedAt: 1_786_310_002
        )
        guard case .applied = service.channelRepo.applyTradeRejection(rejection).status else {
            return XCTFail("Expected rejection to commit")
        }
        let rejectedOutcome = try XCTUnwrap(
            service.channelRepo.terminalTradeOutcome(paymentId: rejectedPaymentId)
        )
        XCTAssertFalse(rejectedOutcome.accepted)
        XCTAssertEqual(rejectedOutcome.reasonCode, "quote_deviation")

        // Accepted trade: outcome must flip to accepted with no reason code.
        let acceptedTrade = try XCTUnwrap(TradeProtocol.prepare(
            channelId: channelId,
            userChannelId: "7",
            currentExpectedUSD: 50,
            currentBackingSats: 55_000,
            receiverSats: 100_000,
            spendableSats: 100_000,
            action: "sell",
            amountUSD: 10,
            amountBTC: 0.000099,
            feeUSD: 0.1,
            newExpectedUSD: 59.9,
            quotePrice: 100_000,
            now: 1_786_310_003,
            tradeId: String(repeating: "aa", count: 32)
        ))
        let acceptedDbId = try service.channelRepo.recordPreparedTrade(acceptedTrade)
        let acceptedPaymentId = String(repeating: "bb", count: 32)
        XCTAssertTrue(try service.channelRepo.attachTradePaymentId(
            tradeDbId: acceptedDbId, paymentId: acceptedPaymentId
        ))
        XCTAssertNil(try service.channelRepo.terminalTradeOutcome(paymentId: acceptedPaymentId))

        let sync = TradeControlMessage.Sync(
            channelId: channelId,
            userChannelId: "7",
            expectedUSD: acceptedTrade.newExpectedUSD,
            backingSats: acceptedTrade.newBackingSats,
            syncVersion: 1,
            correlation: TradeCorrelation(
                tradeId: acceptedTrade.tradeId,
                tradePaymentId: acceptedPaymentId,
                requestHash: acceptedTrade.requestHash
            )
        )
        guard case .applied = service.channelRepo.applyCorrelatedTradeAcceptance(sync).status else {
            return XCTFail("Expected correlated acceptance to commit")
        }
        let acceptedOutcome = try XCTUnwrap(
            service.channelRepo.terminalTradeOutcome(paymentId: acceptedPaymentId)
        )
        XCTAssertTrue(acceptedOutcome.accepted)
        XCTAssertNil(acceptedOutcome.reasonCode)
    }

    func testPreparedTradeWaitsForCorrelatedAcceptanceBeforeUpdatingAllocation() throws {
        let channelId = String(repeating: "ab", count: 32)
        let paymentId = String(repeating: "cd", count: 32)
        let tradeId = String(repeating: "ef", count: 32)
        try service.channelRepo.saveChannel(
            channelId: channelId,
            userChannelId: "7",
            expectedUSD: 50,
            backingSats: 55_000,
            nativeSats: 45_000,
            note: nil,
            receiverSats: 100_000,
            latestPrice: 100_000
        )
        let prepared = try XCTUnwrap(TradeProtocol.prepare(
            channelId: channelId,
            userChannelId: "7",
            currentExpectedUSD: 50,
            currentBackingSats: 55_000,
            receiverSats: 100_000,
            spendableSats: 100_000,
            action: "sell",
            amountUSD: 10,
            amountBTC: 0.000099,
            feeUSD: 0.1,
            newExpectedUSD: 59.9,
            quotePrice: 100_000,
            now: 1_786_310_000,
            tradeId: tradeId
        ))
        let tradeDbId = try service.channelRepo.recordPreparedTrade(prepared)
        let adopted = try XCTUnwrap(service.channelRepo.adoptUnattachedPreparedTrade(
            paymentId: paymentId,
            amountMsat: prepared.feeMsat,
            now: 1_786_310_001
        ))
        XCTAssertEqual(adopted.tradeDbId, tradeDbId)
        XCTAssertTrue(try service.channelRepo.tradePaymentExists(paymentId: paymentId))

        let beforeAcceptance = try XCTUnwrap(
            service.channelRepo.loadChannel(userChannelId: "7")
        )
        XCTAssertEqual(beforeAcceptance.expectedUSD, 50)
        XCTAssertEqual(beforeAcceptance.backingSats, 55_000)
        XCTAssertEqual(
            try service.channelRepo.unresolvedTradePayments()[paymentId]?.status,
            "fee_paid"
        )

        let sync = TradeControlMessage.Sync(
            channelId: channelId,
            userChannelId: "7",
            expectedUSD: prepared.newExpectedUSD,
            backingSats: prepared.newBackingSats + 1,
            syncVersion: 1,
            correlation: TradeCorrelation(
                tradeId: tradeId,
                tradePaymentId: paymentId,
                requestHash: prepared.requestHash
            )
        )
        XCTAssertTrue(try service.channelRepo.markTradeResponseNotCommittable(.sync(sync)))
        XCTAssertEqual(
            try service.channelRepo.unresolvedTradePayments()[paymentId]?.status,
            "uncertain"
        )
        let accepted = service.channelRepo.applyCorrelatedTradeAcceptance(sync)
        guard case .applied = accepted.status else {
            return XCTFail("Expected correlated acceptance to commit")
        }
        XCTAssertEqual(accepted.localBackingSats, prepared.newBackingSats)
        XCTAssertEqual(accepted.peerBackingSats, prepared.newBackingSats + 1)

        let afterAcceptance = try XCTUnwrap(
            service.channelRepo.loadChannel(userChannelId: "7")
        )
        XCTAssertEqual(afterAcceptance.expectedUSD, prepared.newExpectedUSD, accuracy: 0.000000001)
        XCTAssertEqual(afterAcceptance.backingSats, prepared.newBackingSats)
        XCTAssertEqual(afterAcceptance.syncVersion, 1)
        XCTAssertNil(try service.channelRepo.unresolvedTradePayments()[paymentId])

        let duplicate = service.channelRepo.applyCorrelatedTradeAcceptance(sync)
        guard case .duplicate = duplicate.status else {
            return XCTFail("Expected accepted response replay to be idempotent")
        }

        let superseded = try XCTUnwrap(TradeProtocol.prepare(
            channelId: channelId,
            userChannelId: "7",
            currentExpectedUSD: prepared.newExpectedUSD,
            currentBackingSats: prepared.newBackingSats,
            receiverSats: 100_000,
            spendableSats: 100_000,
            action: "buy",
            amountUSD: 1,
            amountBTC: 0.0000099,
            feeUSD: 0.01,
            newExpectedUSD: prepared.newExpectedUSD - 1,
            quotePrice: 100_000,
            now: 1_786_310_001,
            tradeId: String(repeating: "aa", count: 32)
        ))
        let supersededDbId = try service.channelRepo.recordPreparedTrade(superseded)
        let supersededPaymentId = String(repeating: "bb", count: 32)
        XCTAssertTrue(try service.channelRepo.attachTradePaymentId(
            tradeDbId: supersededDbId,
            paymentId: supersededPaymentId
        ))
        let staleAcceptance = TradeControlMessage.Sync(
            channelId: channelId,
            userChannelId: "7",
            expectedUSD: superseded.newExpectedUSD,
            backingSats: superseded.newBackingSats,
            syncVersion: 1,
            correlation: TradeCorrelation(
                tradeId: superseded.tradeId,
                tradePaymentId: supersededPaymentId,
                requestHash: superseded.requestHash
            )
        )
        let staleResult = service.channelRepo.applyCorrelatedTradeAcceptance(staleAcceptance)
        guard case .applied = staleResult.status else {
            return XCTFail("A superseded acceptance must still resolve its trade")
        }
        XCTAssertEqual(staleResult.allocationApplied, false)
        let afterSuperseded = try XCTUnwrap(
            service.channelRepo.loadChannel(userChannelId: "7")
        )
        XCTAssertEqual(afterSuperseded.expectedUSD, prepared.newExpectedUSD, accuracy: 0.000000001)
        XCTAssertEqual(afterSuperseded.backingSats, prepared.newBackingSats)
        XCTAssertEqual(afterSuperseded.syncVersion, 1)
        XCTAssertNil(try service.channelRepo.unresolvedTradePayments()[supersededPaymentId])
    }

    func testFailedPaymentRecoversPreparedTradeWhenPaymentIdAttachmentWasLost() throws {
        let channelId = String(repeating: "12", count: 32)
        let paymentId = String(repeating: "34", count: 32)
        let prepared = try XCTUnwrap(TradeProtocol.prepare(
            channelId: channelId,
            userChannelId: "9",
            currentExpectedUSD: 25,
            currentBackingSats: 25_000,
            receiverSats: 100_000,
            spendableSats: 100_000,
            action: "buy",
            amountUSD: 5,
            amountBTC: 0.0000495,
            feeUSD: 0.05,
            newExpectedUSD: 20,
            quotePrice: 100_000,
            now: 1_786_310_000,
            tradeId: String(repeating: "56", count: 32)
        ))
        let tradeDbId = try service.channelRepo.recordPreparedTrade(prepared)

        let failed = try XCTUnwrap(service.channelRepo.failUnattachedPreparedTrade(
            paymentId: paymentId,
            amountMsat: prepared.feeMsat,
            now: 1_786_310_001
        ))

        XCTAssertEqual(failed.tradeDbId, tradeDbId)
        XCTAssertEqual(failed.status, "send_failed")
        XCTAssertTrue(try service.channelRepo.tradePaymentExists(paymentId: paymentId))
        XCTAssertNil(try service.channelRepo.unresolvedTradePayments()[paymentId])
    }

    func testLegacyTradeSchemaMigratesWithoutLosingRows() throws {
        let legacyDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("test_trade_migration_\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: legacyDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: legacyDir) }

        var legacyDB: OpaquePointer?
        let path = legacyDir.appendingPathComponent(DatabaseService.dbFilename).path
        XCTAssertEqual(sqlite3_open(path, &legacyDB), SQLITE_OK)
        let legacySQL = """
        CREATE TABLE channels (
            channel_id TEXT PRIMARY KEY, user_channel_id TEXT UNIQUE,
            expected_usd REAL NOT NULL DEFAULT 0.0, stable_sats INTEGER NOT NULL DEFAULT 0,
            note TEXT, created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
            updated_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now'))
        );
        CREATE TABLE trades (
            id INTEGER PRIMARY KEY AUTOINCREMENT, channel_id TEXT NOT NULL,
            action TEXT NOT NULL, amount_usd REAL NOT NULL, amount_btc REAL NOT NULL DEFAULT 0.0,
            btc_price REAL NOT NULL, fee_usd REAL NOT NULL DEFAULT 0.0,
            payment_id TEXT, status TEXT NOT NULL DEFAULT 'pending',
            created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now'))
        );
        INSERT INTO channels (channel_id, user_channel_id, expected_usd, stable_sats)
            VALUES ('legacy-channel', 'legacy-user-channel', 25.0, 25000);
        INSERT INTO trades (channel_id, action, amount_usd, btc_price, status)
            VALUES ('legacy-channel', 'buy', 5.0, 100000.0, 'pending');
        """
        XCTAssertEqual(sqlite3_exec(legacyDB, legacySQL, nil, nil, nil), SQLITE_OK)
        sqlite3_close(legacyDB)

        let upgraded = try DatabaseService(dataDir: legacyDir)
        let channelColumns = try upgraded.rawSQL.query("PRAGMA table_info(channels)")
            .compactMap { $0[1] as? String }
        let tradeColumns = try upgraded.rawSQL.query("PRAGMA table_info(trades)")
            .compactMap { $0[1] as? String }
        XCTAssertTrue(channelColumns.contains("sync_version"))
        XCTAssertTrue(tradeColumns.contains("trade_id"))
        XCTAssertTrue(tradeColumns.contains("uncertainty_reason"))

        let legacyChannel = try XCTUnwrap(
            upgraded.channelRepo.loadChannel(userChannelId: "legacy-user-channel")
        )
        XCTAssertEqual(legacyChannel.expectedUSD, 25)
        XCTAssertEqual(legacyChannel.backingSats, 25_000)
        let legacyTradeCount = try upgraded.rawSQL.query("SELECT COUNT(*) FROM trades")
        XCTAssertEqual(legacyTradeCount.first?.first as? Int64, 1)
    }

    func testHasMatchingChannelClosePaymentMatchesWithinTolerance() throws {
        _ = try service.paymentRepo.recordPayment(
            paymentId: "close-payment-1",
            paymentType: "channel_close",
            direction: "received",
            amountMsat: 100_000_000,
            amountUSD: 100.0,
            btcPrice: 100_000.0,
            counterparty: nil,
            status: "completed"
        )

        // Exact match
        XCTAssertTrue(service.paymentRepo.hasMatchingChannelClosePayment(depositSats: 100_000))
        // Sweep slightly lower due to mining fees (within 15,000 sats tolerance)
        XCTAssertTrue(service.paymentRepo.hasMatchingChannelClosePayment(depositSats: 95_000))
        // Sweep slightly higher (within 15,000 sats tolerance)
        XCTAssertTrue(service.paymentRepo.hasMatchingChannelClosePayment(depositSats: 105_000))
        // Exact lower boundary (15,000 sats difference)
        XCTAssertTrue(service.paymentRepo.hasMatchingChannelClosePayment(depositSats: 85_000))
        // Exact upper boundary (15,000 sats difference)
        XCTAssertTrue(service.paymentRepo.hasMatchingChannelClosePayment(depositSats: 115_000))
        // Just beyond lower boundary (15,001 sats difference)
        XCTAssertFalse(service.paymentRepo.hasMatchingChannelClosePayment(depositSats: 84_999))
        // Just beyond upper boundary (15,001 sats difference)
        XCTAssertFalse(service.paymentRepo.hasMatchingChannelClosePayment(depositSats: 115_001))
        // Way outside tolerance
        XCTAssertFalse(service.paymentRepo.hasMatchingChannelClosePayment(depositSats: 50_000))
        XCTAssertFalse(service.paymentRepo.hasMatchingChannelClosePayment(depositSats: 200_000))
    }

    func testHasMatchingChannelClosePaymentIgnoresOtherTypes() throws {
        _ = try service.paymentRepo.recordPayment(
            paymentId: "onchain-payment-1",
            paymentType: "onchain",
            direction: "received",
            amountMsat: 100_000_000,
            amountUSD: 100.0,
            btcPrice: 100_000.0,
            counterparty: nil,
            status: "completed"
        )

        // Does not match non-channel_close payment
        XCTAssertFalse(service.paymentRepo.hasMatchingChannelClosePayment(depositSats: 100_000))
    }

    /// #456: the row recorded our close, then the LSP's close replaced it and confirmed.
    func testReplacesACloseThatAnotherCloseReplaced() throws {
        _ = try service.paymentRepo.recordPayment(
            paymentId: "close-1",
            paymentType: "channel_close",
            direction: "received",
            amountMsat: 500_000,
            amountUSD: nil,
            btcPrice: nil,
            counterparty: nil,
            status: "completed",
            txid: "our-close"
        )

        XCTAssertTrue(try service.paymentRepo.replaceChannelCloseTxid(paymentId: "close-1", txid: "lsp-close"))

        XCTAssertEqual(service.paymentRepo.payment(paymentId: "close-1")?.txid, "lsp-close")
        XCTAssertEqual(service.paymentRepo.payment(paymentId: "close-1")?.confirmations, 0)
        XCTAssertFalse(try service.paymentRepo.replaceChannelCloseTxid(paymentId: "close-1", txid: "lsp-close"))
    }

    func testReplacesOnlyChannelCloseRowsAndNeverDuplicatesATxid() throws {
        _ = try service.paymentRepo.recordPayment(
            paymentId: "onchain-1",
            paymentType: "onchain",
            direction: "received",
            amountMsat: 500_000,
            amountUSD: nil,
            btcPrice: nil,
            counterparty: nil,
            status: "pending",
            txid: "deposit"
        )
        _ = try service.paymentRepo.recordPayment(
            paymentId: "close-1",
            paymentType: "channel_close",
            direction: "received",
            amountMsat: 500_000,
            amountUSD: nil,
            btcPrice: nil,
            counterparty: nil,
            status: "completed",
            txid: "our-close"
        )

        XCTAssertFalse(try service.paymentRepo.replaceChannelCloseTxid(paymentId: "onchain-1", txid: "lsp-close"))
        XCTAssertFalse(try service.paymentRepo.replaceChannelCloseTxid(paymentId: "close-1", txid: "deposit"))
        XCTAssertEqual(service.paymentRepo.payment(paymentId: "close-1")?.txid, "our-close")
    }

    func testHasMatchingChannelClosePaymentIgnoresSentDirection() throws {
        _ = try service.paymentRepo.recordPayment(
            paymentId: "close-payment-sent",
            paymentType: "channel_close",
            direction: "sent",
            amountMsat: 100_000_000,
            amountUSD: 100.0,
            btcPrice: 100_000.0,
            counterparty: nil,
            status: "completed"
        )

        // Close payments sent (not received sweeps) are not matches
        XCTAssertFalse(service.paymentRepo.hasMatchingChannelClosePayment(depositSats: 100_000))
    }

    func testHasMatchingChannelClosePaymentHonorsTimeCutoff() throws {
        _ = try service.paymentRepo.recordPayment(
            paymentId: "close-payment-expired",
            paymentType: "channel_close",
            direction: "received",
            amountMsat: 100_000_000,
            amountUSD: 100.0,
            btcPrice: 100_000.0,
            counterparty: nil,
            status: "completed"
        )

        // Expired window (cutoff = 0 seconds)
        XCTAssertFalse(service.paymentRepo.hasMatchingChannelClosePayment(depositSats: 100_000, withinSecs: -10))
    }

    func testHasMatchingChannelClosePaymentOneTimeConsumption() throws {
        _ = try service.paymentRepo.recordPayment(
            paymentId: "close-payment-consume-test",
            paymentType: "channel_close",
            direction: "received",
            amountMsat: 100_000_000,
            amountUSD: 100.0,
            btcPrice: 100_000.0,
            counterparty: nil,
            status: "completed"
        )

        // Without consume, match is repeatable
        XCTAssertTrue(service.paymentRepo.hasMatchingChannelClosePayment(depositSats: 100_000, consume: false))
        XCTAssertTrue(service.paymentRepo.hasMatchingChannelClosePayment(depositSats: 100_000, consume: false))

        // First deposit with consume: true absorbs the close sweep
        XCTAssertTrue(service.paymentRepo.hasMatchingChannelClosePayment(depositSats: 99_000, consume: true))

        // Subsequent deposit within tolerance is NOT swallowed because the close sweep is already consumed
        XCTAssertFalse(service.paymentRepo.hasMatchingChannelClosePayment(depositSats: 100_000, consume: true))
        XCTAssertFalse(service.paymentRepo.hasMatchingChannelClosePayment(depositSats: 100_000, consume: false))
    }

    func testFindMatchingChannelClosePaymentIdAndMarkCloseSweepConsumedCQS() throws {
        _ = try service.paymentRepo.recordPayment(
            paymentId: "close-payment-cqs-test",
            paymentType: "channel_close",
            direction: "received",
            amountMsat: 100_000_000,
            amountUSD: 100.0,
            btcPrice: 100_000.0,
            counterparty: nil,
            status: "completed"
        )

        // Query: findMatchingChannelClosePaymentId does not mutate database
        let paymentId = service.paymentRepo.findMatchingChannelClosePaymentId(depositSats: 100_000)
        XCTAssertEqual(paymentId, "close-payment-cqs-test")
        XCTAssertEqual(
            service.paymentRepo.findMatchingChannelClosePaymentId(depositSats: 100_000),
            "close-payment-cqs-test"
        )

        // Command: markCloseSweepConsumed mutates database
        XCTAssertTrue(service.paymentRepo.markCloseSweepConsumed(paymentId: "close-payment-cqs-test"))

        // Query now returns nil because it is consumed
        XCTAssertNil(service.paymentRepo.findMatchingChannelClosePaymentId(depositSats: 100_000))
    }

    private func addClose(_ paymentId: String?, sats: UInt64 = 100_000) throws {
        _ = try service.paymentRepo.recordPayment(
            paymentId: paymentId, paymentType: "channel_close", direction: "received", amountMsat: sats * 1000,
            amountUSD: 100, btcPrice: 100_000, counterparty: nil, status: "completed"
        )
    }

    func testAUsedCloseLeavesAnotherOneToMatch() throws {
        try addClose("first")
        try addClose("second")

        let used = try XCTUnwrap(service.paymentRepo.findMatchingChannelClosePaymentId(depositSats: 100_000))
        service.paymentRepo.markCloseSweepConsumed(paymentId: used)

        let next = service.paymentRepo.findMatchingChannelClosePaymentId(depositSats: 100_000)
        XCTAssertEqual(Set([used, next]), ["first", "second"])
    }

    func testClosesWithoutAPaymentIdAreUsedOneByOne() throws {
        try addClose(nil)
        try addClose(nil)

        XCTAssertTrue(service.paymentRepo.hasMatchingChannelClosePayment(depositSats: 100_000, consume: true))
        XCTAssertTrue(service.paymentRepo.hasMatchingChannelClosePayment(depositSats: 100_000, consume: true))
        XCTAssertFalse(service.paymentRepo.hasMatchingChannelClosePayment(depositSats: 100_000, consume: true))
    }

    func testAnOlderCloseBehindFiveUsedOnesIsNotSearched() throws {
        for number in 0 ... 5 {
            try addClose("close-\(number)")
            try service.rawSQL.execute(
                "UPDATE payments SET created_at = created_at + ? WHERE payment_id = ?",
                params: [.integer(Int64(number)), .text("close-\(number)")]
            )
        }
        for number in 1 ... 5 {
            service.paymentRepo.markCloseSweepConsumed(paymentId: "close-\(number)")
        }

        XCTAssertNil(service.paymentRepo.findMatchingChannelClosePaymentId(depositSats: 100_000))
    }

    func testADepositMatchesACloseWithinTheMiningFee() throws {
        try addClose("close")
        for sats: UInt64 in [85000, 115_000] {
            XCTAssertEqual(service.paymentRepo.findMatchingChannelClosePaymentId(depositSats: sats), "close", "\(sats)")
        }
        for sats: UInt64 in [84999, 115_001] {
            XCTAssertNil(service.paymentRepo.findMatchingChannelClosePaymentId(depositSats: sats), "\(sats)")
        }
    }

    private func addOnchain(
        _ id: String, type: String = "onchain", status: String = "pending", txid: String? = UUID().uuidString,
        confirmations: Int64 = 0, height: Int64? = nil
    ) throws {
        try service.rawSQL.execute(
            """
                INSERT INTO payments (payment_id, payment_type, direction, amount_msat, status, txid, confirmations,
                                      tx_block_height)
                VALUES (?, ?, 'received', 1000000, ?, ?, ?, ?)
            """,
            params: [
                .text(id), .text(type), .text(status), txid.map { .text($0) } ?? .null,
                .integer(confirmations), height.map { .integer($0) } ?? .null
            ]
        )
    }

    func testOnlyUnfinishedOnchainPaymentsNeedConfirmation() throws {
        try addOnchain("new")
        try addOnchain("five", confirmations: 5)
        try addOnchain("close", type: "channel_close")
        try addOnchain("six", confirmations: 6)
        try addOnchain("splice", type: "splice_in")
        try addOnchain("failed", status: "failed")
        try addOnchain("no-txid", txid: nil)
        try addOnchain("empty-txid", txid: "")

        let waiting = try service.paymentRepo.paymentsNeedingConfirmation().map(\.paymentId)
        XCTAssertEqual(Set(waiting), ["new", "five", "close"])
    }

    func testRecentConfirmedPaymentsStartAtTheNewestBlock() throws {
        try addOnchain("older", status: "completed", height: 99)
        try addOnchain("first", status: "completed", height: 100)
        try addOnchain("newest", status: "completed", height: 102)
        try addOnchain("no-block", status: "completed")
        try addOnchain("still-pending", height: 101)

        let recent = try service.paymentRepo.recentConfirmedPayments(confirmedAfterHeight: 100)
        XCTAssertEqual(recent.map(\.paymentId), ["newest", "first"])
    }

    func testHasPendingOutgoingPayment() throws {
        // Initially no pending outgoing payments
        XCTAssertFalse(try service.paymentRepo.hasPendingOutgoingPayment())

        // Received payment pending does not count as outgoing
        _ = try service.paymentRepo.recordPayment(
            paymentId: "incoming-pending-1",
            paymentType: "lightning",
            direction: "received",
            amountMsat: 50_000_000,
            amountUSD: 50.0,
            btcPrice: 100_000.0,
            counterparty: nil,
            status: "pending"
        )
        XCTAssertFalse(try service.paymentRepo.hasPendingOutgoingPayment())

        // Completed sent payment does not count as pending
        _ = try service.paymentRepo.recordPayment(
            paymentId: "sent-completed-1",
            paymentType: "lightning",
            direction: "sent",
            amountMsat: 10_000_000,
            amountUSD: 10.0,
            btcPrice: 100_000.0,
            counterparty: nil,
            status: "completed"
        )
        XCTAssertFalse(try service.paymentRepo.hasPendingOutgoingPayment())

        // Pending sent payment returns true
        _ = try service.paymentRepo.recordPayment(
            paymentId: "sent-pending-1",
            paymentType: "lightning",
            direction: "sent",
            amountMsat: 20_000_000,
            amountUSD: 20.0,
            btcPrice: 100_000.0,
            counterparty: nil,
            status: "pending"
        )
        XCTAssertTrue(try service.paymentRepo.hasPendingOutgoingPayment())

        // Once updated to failed or completed, returns false
        try service.paymentRepo.updatePaymentStatus(paymentId: "sent-pending-1", status: "failed")
        XCTAssertFalse(try service.paymentRepo.hasPendingOutgoingPayment())
    }

    func testUpdatePaymentStatus_settleBeforeInsert_createsPlaceholderRowAndBackfillsDetails() throws {
        let paymentId = "race-payment-1"
        try service.paymentRepo.updatePaymentStatus(paymentId: paymentId, status: "completed", feeMsat: 1_500)

        let placeholder = try XCTUnwrap(service.paymentRepo.payment(paymentId: paymentId))
        XCTAssertEqual(placeholder.status, "completed")
        XCTAssertEqual(placeholder.feeMsat, 1_500)
        XCTAssertEqual(placeholder.amountMsat, 0)
        XCTAssertEqual(placeholder.paymentType, "lightning")
        XCTAssertEqual(placeholder.direction, "sent")

        // recordPayment should refuse duplicate insertion but backfill the real details (including type and direction)
        let recordResult = try service.paymentRepo.recordPayment(
            paymentId: paymentId,
            paymentType: "onchain",
            direction: "received",
            amountMsat: 50_000,
            amountUSD: 5.0,
            btcPrice: 100_000,
            counterparty: "node_pubkey_123",
            status: "pending"
        )
        XCTAssertFalse(recordResult)

        let populated = try XCTUnwrap(service.paymentRepo.payment(paymentId: paymentId))
        XCTAssertEqual(populated.status, "completed")
        XCTAssertEqual(populated.paymentType, "onchain")
        XCTAssertEqual(populated.direction, "received")
        XCTAssertEqual(populated.amountMsat, 50_000)
        XCTAssertEqual(populated.amountUSD, 5.0)
        XCTAssertEqual(populated.counterparty, "node_pubkey_123")
        XCTAssertEqual(populated.feeMsat, 1_500)
    }

    func testUpdatePaymentStatus_settleBeforeInsert_noFee_createsPlaceholderAndBackfillsDetails() throws {
        let paymentId = "race-payment-no-fee"
        // Payment failed before recordPayment runs, with no fee passed
        try service.paymentRepo.updatePaymentStatus(paymentId: paymentId, status: "failed", feeMsat: nil)

        let placeholder = try XCTUnwrap(service.paymentRepo.payment(paymentId: paymentId))
        XCTAssertEqual(placeholder.status, "failed")
        XCTAssertEqual(placeholder.feeMsat, 0)
        XCTAssertEqual(placeholder.amountMsat, 0)

        let recordResult = try service.paymentRepo.recordPayment(
            paymentId: paymentId,
            paymentType: "lightning",
            direction: "sent",
            amountMsat: 42_000,
            amountUSD: 4.2,
            btcPrice: 100_000,
            counterparty: "node_pubkey_456",
            status: "pending"
        )
        XCTAssertFalse(recordResult)

        let populated = try XCTUnwrap(service.paymentRepo.payment(paymentId: paymentId))
        XCTAssertEqual(populated.status, "failed")
        XCTAssertEqual(populated.amountMsat, 42_000)
        XCTAssertEqual(populated.amountUSD, 4.2)
        XCTAssertEqual(populated.counterparty, "node_pubkey_456")
        XCTAssertEqual(populated.feeMsat, 0)
    }

    func testUpdatePaymentStatus_terminalRowGetsFeeBackfilled() throws {
        let paymentId = "terminal-fee-backfill"
        _ = try service.paymentRepo.recordPayment(
            paymentId: paymentId,
            paymentType: "lightning",
            direction: "sent",
            amountMsat: 50_000,
            amountUSD: 5.0,
            btcPrice: 100_000,
            counterparty: "node_pubkey_123",
            status: "completed"
        )

        let initial = try XCTUnwrap(service.paymentRepo.payment(paymentId: paymentId))
        XCTAssertEqual(initial.feeMsat, 0)
        XCTAssertEqual(initial.status, "completed")

        try service.paymentRepo.updatePaymentStatus(paymentId: paymentId, status: "completed", feeMsat: 1_500)

        let updated = try XCTUnwrap(service.paymentRepo.payment(paymentId: paymentId))
        XCTAssertEqual(updated.status, "completed")
        XCTAssertEqual(updated.feeMsat, 1_500)
    }

    func testUpdatePaymentStatus_terminalStatusIsImmutable() throws {
        let completedId = "terminal-immutable-completed"
        _ = try service.paymentRepo.recordPayment(
            paymentId: completedId,
            paymentType: "lightning",
            direction: "sent",
            amountMsat: 30_000,
            amountUSD: 3.0,
            btcPrice: 100_000,
            counterparty: "node_pubkey_789",
            status: "completed"
        )

        // Attempting to downgrade or change status of a completed payment must be a no-op
        // Stale pending call with feeMsat must NOT backfill fee into a completed row
        try service.paymentRepo.updatePaymentStatus(paymentId: completedId, status: "pending", feeMsat: 200)
        var row = try XCTUnwrap(service.paymentRepo.payment(paymentId: completedId))
        XCTAssertEqual(row.status, "completed")
        XCTAssertEqual(row.feeMsat, 0)

        // Stale failed call with feeMsat must NOT backfill fee into a completed row
        try service.paymentRepo.updatePaymentStatus(paymentId: completedId, status: "failed", feeMsat: 300)
        row = try XCTUnwrap(service.paymentRepo.payment(paymentId: completedId))
        XCTAssertEqual(row.status, "completed")
        XCTAssertEqual(row.feeMsat, 0)

        // Matching completed status call CAN backfill fee if fee was 0
        try service.paymentRepo.updatePaymentStatus(paymentId: completedId, status: "completed", feeMsat: 500)
        row = try XCTUnwrap(service.paymentRepo.payment(paymentId: completedId))
        XCTAssertEqual(row.status, "completed")
        XCTAssertEqual(row.feeMsat, 500)

        let failedId = "terminal-immutable-failed"
        _ = try service.paymentRepo.recordPayment(
            paymentId: failedId,
            paymentType: "lightning",
            direction: "sent",
            amountMsat: 15_000,
            amountUSD: 1.5,
            btcPrice: 100_000,
            counterparty: "node_pubkey_789",
            status: "failed"
        )

        try service.paymentRepo.updatePaymentStatus(paymentId: failedId, status: "pending")
        row = try XCTUnwrap(service.paymentRepo.payment(paymentId: failedId))
        XCTAssertEqual(row.status, "failed")

        try service.paymentRepo.updatePaymentStatus(paymentId: failedId, status: "completed")
        row = try XCTUnwrap(service.paymentRepo.payment(paymentId: failedId))
        XCTAssertEqual(row.status, "failed")
    }

    func testRecordPaymentAndMaybeUpdateBacking_placeholderRow_healsDetails() throws {
        let paymentId = "race-stability-placeholder-1"
        try service.paymentRepo.updatePaymentStatus(paymentId: paymentId, status: "completed", feeMsat: 500)

        let placeholder = try XCTUnwrap(service.paymentRepo.payment(paymentId: paymentId))
        XCTAssertEqual(placeholder.status, "completed")
        XCTAssertEqual(placeholder.amountMsat, 0)
        XCTAssertEqual(placeholder.feeMsat, 500)

        let result = try service.paymentRepo.recordPaymentAndMaybeUpdateBacking(
            paymentId: paymentId,
            paymentType: "lightning",
            direction: "sent",
            amountMsat: 60_000,
            amountUSD: 6.0,
            btcPrice: 100_000,
            status: "pending",
            userChannelId: nil,
            backingDeltaSats: nil
        )
        XCTAssertFalse(result.isNewPayment)

        let populated = try XCTUnwrap(service.paymentRepo.payment(paymentId: paymentId))
        XCTAssertEqual(populated.status, "completed")
        XCTAssertEqual(populated.amountMsat, 60_000)
        XCTAssertEqual(populated.amountUSD, 6.0)
        XCTAssertEqual(populated.feeMsat, 500)
    }

    func testRawSQLConcurrentTransactionsDoNotCollide() throws {
        let paymentId = "concurrent-tx-test-1"
        try service.paymentRepo.recordPayment(
            paymentId: paymentId,
            paymentType: "lightning",
            direction: "sent",
            amountMsat: 50_000,
            amountUSD: 5.0,
            btcPrice: 100_000,
            counterparty: nil,
            status: "pending"
        )

        let expBackgroundStarted = expectation(description: "Background tx started")
        let expBackgroundFinish = expectation(description: "Background tx finished")
        let expMainFinish = expectation(description: "Main update finished")

        let rawSQL = service.rawSQL

        DispatchQueue.global(qos: .userInitiated).async {
            do {
                try rawSQL.inTransaction(mode: "DEFERRED") {
                    expBackgroundStarted.fulfill()
                    Thread.sleep(forTimeInterval: 0.1)
                }
                expBackgroundFinish.fulfill()
            } catch {
                XCTFail("Background transaction failed: \(error)")
            }
        }

        wait(for: [expBackgroundStarted], timeout: 5.0)

        // Concurrent update on caller thread while background transaction was running
        XCTAssertNoThrow(try service.paymentRepo.updatePaymentStatus(
            paymentId: paymentId,
            status: "completed",
            feeMsat: 1000
        ))
        expMainFinish.fulfill()

        wait(for: [expBackgroundFinish, expMainFinish], timeout: 5.0)

        let record = try XCTUnwrap(service.paymentRepo.payment(paymentId: paymentId))
        XCTAssertEqual(record.status, "completed")
        XCTAssertEqual(record.feeMsat, 1000)
    }

    func testRecordPaymentAndMaybeUpdateBacking_placeholderRow_appliesBackingDebitExactlyOnce() throws {
        let ucid = "ucid-placeholder-backing-test"
        try service.rawSQL.execute(
            """
            INSERT INTO channels (channel_id, user_channel_id, stable_sats)
            VALUES (?, ?, 50000)
            """,
            params: [.text("chan-placeholder-test"), .text(ucid)]
        )

        let paymentId = "race-stability-placeholder-backing"
        try service.paymentRepo.updatePaymentStatus(paymentId: paymentId, status: "completed", feeMsat: 500)

        let placeholder = try XCTUnwrap(service.paymentRepo.payment(paymentId: paymentId))
        XCTAssertEqual(placeholder.status, "completed")
        XCTAssertEqual(placeholder.amountMsat, 0)

        // First call: heal placeholder and apply backing debit
        let result1 = try service.paymentRepo.recordPaymentAndMaybeUpdateBacking(
            paymentId: paymentId,
            paymentType: "stability",
            direction: "sent",
            amountMsat: 20_000_000,
            amountUSD: 20.0,
            btcPrice: 100_000,
            status: "pending",
            userChannelId: ucid,
            backingDeltaSats: -20_000
        )
        XCTAssertFalse(result1.isNewPayment)
        XCTAssertEqual(result1.backingSats, 30_000)

        let rowsAfterFirst = try service.rawSQL.query(
            "SELECT stable_sats FROM channels WHERE user_channel_id = ?",
            params: [.text(ucid)]
        )
        XCTAssertEqual(rowsAfterFirst.first?.int64(0), 30_000)

        let paymentRow = try XCTUnwrap(service.paymentRepo.payment(paymentId: paymentId))
        XCTAssertEqual(paymentRow.amountMsat, 20_000_000)
        XCTAssertEqual(paymentRow.status, "completed")

        let backingAppliedRows = try service.rawSQL.query(
            "SELECT backing_applied, is_placeholder FROM payments WHERE payment_id = ?",
            params: [.text(paymentId)]
        )
        XCTAssertEqual(backingAppliedRows.first?.int64(0), 1)
        XCTAssertEqual(backingAppliedRows.first?.int64(1), 0)

        // Second call: must not apply debit twice
        let result2 = try service.paymentRepo.recordPaymentAndMaybeUpdateBacking(
            paymentId: paymentId,
            paymentType: "stability",
            direction: "sent",
            amountMsat: 20_000_000,
            amountUSD: 20.0,
            btcPrice: 100_000,
            status: "completed",
            userChannelId: ucid,
            backingDeltaSats: -20_000
        )
        XCTAssertFalse(result2.isNewPayment)
        XCTAssertEqual(result2.backingSats, 30_000)

        let rowsAfterSecond = try service.rawSQL.query(
            "SELECT stable_sats FROM channels WHERE user_channel_id = ?",
            params: [.text(ucid)]
        )
        XCTAssertEqual(rowsAfterSecond.first?.int64(0), 30_000)
    }

    func testRecordPaymentAndMaybeUpdateBacking_alreadyAppliedPlaceholder_doesNotApplyBackingDebitAgain() throws {
        let ucid = "ucid-already-applied-test"
        try service.rawSQL.execute(
            """
            INSERT INTO channels (channel_id, user_channel_id, stable_sats)
            VALUES (?, ?, 50000)
            """,
            params: [.text("chan-already-applied"), .text(ucid)]
        )

        let paymentId = "placeholder-already-applied"
        try service.rawSQL.execute(
            """
            INSERT INTO payments (payment_id, payment_type, direction, amount_msat, status, is_placeholder, backing_applied)
            VALUES (?, 'stability', 'sent', 0, 'completed', 1, 1)
            """,
            params: [.text(paymentId)]
        )

        let result = try service.paymentRepo.recordPaymentAndMaybeUpdateBacking(
            paymentId: paymentId,
            paymentType: "stability",
            direction: "sent",
            amountMsat: 10_000_000,
            amountUSD: 10.0,
            btcPrice: 100_000,
            status: "completed",
            userChannelId: ucid,
            backingDeltaSats: -10_000
        )
        XCTAssertFalse(result.isNewPayment)
        XCTAssertEqual(result.backingSats, 50_000)

        let rows = try service.rawSQL.query(
            "SELECT stable_sats FROM channels WHERE user_channel_id = ?",
            params: [.text(ucid)]
        )
        XCTAssertEqual(rows.first?.int64(0), 50_000)
    }

    func testRecordPaymentAndMaybeUpdateBacking_placeholderHealBurnsSettlementIdAndEnforcesReplayGuard() throws {
        let ucid = "ucid-settlement-heal-test"
        try service.rawSQL.execute(
            """
            INSERT INTO channels (channel_id, user_channel_id, stable_sats)
            VALUES (?, ?, 50000)
            """,
            params: [.text("chan-settlement-test"), .text(ucid)]
        )

        let paymentId = "placeholder-settlement-burn-test"
        let settlementId = "settlement-burn-key-1"
        try service.paymentRepo.updatePaymentStatus(paymentId: paymentId, status: "completed", feeMsat: 0)

        // Heal placeholder with settlementId: should debit backing and burn settlementId
        let result = try service.paymentRepo.recordPaymentAndMaybeUpdateBacking(
            paymentId: paymentId,
            paymentType: "stability",
            direction: "sent",
            amountMsat: 15_000_000,
            amountUSD: 15.0,
            btcPrice: 100_000,
            status: "completed",
            userChannelId: ucid,
            backingDeltaSats: -15_000,
            settlementId: settlementId
        )
        XCTAssertFalse(result.isNewPayment)
        XCTAssertEqual(result.backingSats, 35_000)
        XCTAssertTrue(service.paymentRepo.isSettlementSeen(settlementId: settlementId))

        // Replay attempt with same settlementId under different paymentId: must hit replay guard
        let replayResult = try service.paymentRepo.recordPaymentAndMaybeUpdateBacking(
            paymentId: "replay-payment-id",
            paymentType: "stability",
            direction: "sent",
            amountMsat: 15_000_000,
            amountUSD: 15.0,
            btcPrice: 100_000,
            status: "completed",
            userChannelId: ucid,
            backingDeltaSats: -15_000,
            settlementId: settlementId
        )
        XCTAssertFalse(replayResult.isNewPayment)
        XCTAssertEqual(replayResult.backingSats, 35_000)

        let rows = try service.rawSQL.query(
            "SELECT stable_sats FROM channels WHERE user_channel_id = ?",
            params: [.text(ucid)]
        )
        XCTAssertEqual(rows.first?.int64(0), 35_000)
    }

    func testNestedInTransactionReentrantNoOp() throws {
        var outerEntered = false
        var innerEntered = false
        try service.rawSQL.inTransaction(mode: "IMMEDIATE") {
            outerEntered = true
            try service.rawSQL.inTransaction(mode: "IMMEDIATE") {
                innerEntered = true
            }
        }
        XCTAssertTrue(outerEntered)
        XCTAssertTrue(innerEntered)
    }

    @MainActor
    func testPaymentLookupWithExcludePlaceholdersAndStatusMessage() throws {
        let paymentId = "placeholder-display-test"
        try service.paymentRepo.updatePaymentStatus(paymentId: paymentId, status: "completed", feeMsat: 0)

        // Give the placeholder non-zero amount so that excludePlaceholders is load-bearing
        // (if excludePlaceholders: false was passed at AppState:1163, payment.amountMsat > 0 would pass and change the
        // message)
        try service.rawSQL
            .execute("UPDATE payments SET amount_msat = 50000000, amount_usd = 50.0 WHERE payment_id = '\(paymentId)'")

        let rowWithPlaceholder = service.paymentRepo.payment(paymentId: paymentId, excludePlaceholders: false)
        XCTAssertNotNil(rowWithPlaceholder)
        XCTAssertEqual(rowWithPlaceholder?.amountMsat, 50_000_000)

        let rowExcludingPlaceholder = service.paymentRepo.payment(paymentId: paymentId, excludePlaceholders: true)
        XCTAssertNil(rowExcludingPlaceholder)

        let appState = AppState()
        appState.databaseService = service
        let msg = appState.sentPaymentStatusMessage(paymentId: paymentId)
        XCTAssertEqual(msg, "Payment sent")

        let realPaymentId = "real-display-test"
        _ = try service.paymentRepo.recordPayment(
            paymentId: realPaymentId,
            paymentType: "lightning",
            direction: "sent",
            amountMsat: 50_000_000,
            amountUSD: 50.0,
            btcPrice: 100_000,
            counterparty: nil,
            status: "completed"
        )
        let realMsg = appState.sentPaymentStatusMessage(paymentId: realPaymentId)
        XCTAssertEqual(realMsg, "Payment sent: $50.00")
    }

    func testRecordPayment_healsPlaceholder() throws {
        let paymentId = "placeholder-recent-payments-test"
        try service.paymentRepo.updatePaymentStatus(paymentId: paymentId, status: "completed", feeMsat: 1000)

        let placeholderRaw = try service.rawSQL.query(
            "SELECT is_placeholder, amount_msat FROM payments WHERE payment_id = ?",
            params: [.text(paymentId)]
        )
        XCTAssertEqual(placeholderRaw.first?.int64(0), 1)
        XCTAssertEqual(placeholderRaw.first?.int64(1), 0)
        XCTAssertNil(service.paymentRepo.payment(paymentId: paymentId, excludePlaceholders: true))

        let inserted = try service.paymentRepo.recordPayment(
            paymentId: paymentId,
            paymentType: "lightning",
            direction: "sent",
            amountMsat: 42_000_000,
            amountUSD: 42.0,
            btcPrice: 100_000,
            counterparty: "peer_node_123",
            status: "completed"
        )
        XCTAssertFalse(inserted)

        let healedRaw = try service.rawSQL.query(
            "SELECT is_placeholder, amount_msat, counterparty FROM payments WHERE payment_id = ?",
            params: [.text(paymentId)]
        )
        XCTAssertEqual(healedRaw.first?.int64(0), 0)
        XCTAssertEqual(healedRaw.first?.int64(1), 42_000_000)
        XCTAssertEqual(healedRaw.first?.string(2), "peer_node_123")

        let healedRecord = service.paymentRepo.payment(paymentId: paymentId, excludePlaceholders: true)
        XCTAssertNotNil(healedRecord)
        XCTAssertEqual(healedRecord?.amountMsat, 42_000_000)
    }

    func testRecordPaymentAndMaybeUpdateBacking_healedPlaceholderAppliesBackingDebit() throws {
        let ucid = "ucid-healed-placeholder-debit-test"
        try service.rawSQL.execute(
            """
            INSERT INTO channels (channel_id, user_channel_id, stable_sats)
            VALUES (?, ?, 50000)
            """,
            params: [.text("chan-healed-placeholder"), .text(ucid)]
        )

        let paymentId = "placeholder-healed-debit-test"
        try service.paymentRepo.updatePaymentStatus(paymentId: paymentId, status: "completed", feeMsat: 0)

        _ = try service.paymentRepo.recordPayment(
            paymentId: paymentId,
            paymentType: "stability",
            direction: "sent",
            amountMsat: 10_000_000,
            amountUSD: 10.0,
            btcPrice: 100_000,
            counterparty: nil,
            status: "completed"
        )

        let healedRaw = try service.rawSQL.query(
            "SELECT is_placeholder FROM payments WHERE payment_id = ?",
            params: [.text(paymentId)]
        )
        XCTAssertEqual(healedRaw.first?.int64(0), 0)

        let result = try service.paymentRepo.recordPaymentAndMaybeUpdateBacking(
            paymentId: paymentId,
            paymentType: "stability",
            direction: "sent",
            amountMsat: 10_000_000,
            amountUSD: 10.0,
            btcPrice: 100_000,
            status: "completed",
            userChannelId: ucid,
            backingDeltaSats: -10_000,
            settlementId: nil
        )
        XCTAssertFalse(result.isNewPayment)
        XCTAssertEqual(result.backingSats, 40_000)

        let rows = try service.rawSQL.query(
            "SELECT stable_sats FROM channels WHERE user_channel_id = ?",
            params: [.text(ucid)]
        )
        XCTAssertEqual(rows.first?.int64(0), 40_000)
    }

    func testRecordPaymentAndMaybeUpdateBacking_replayAgainstUnhealedPlaceholderRejectsDebit() throws {
        let ucid = "ucid-replay-placeholder-test"
        try service.rawSQL.execute(
            """
            INSERT INTO channels (channel_id, user_channel_id, stable_sats)
            VALUES (?, ?, 50000)
            """,
            params: [.text("chan-replay-placeholder"), .text(ucid)]
        )

        let burnedSettlementId = "settlement-already-burned"
        try service.rawSQL.execute(
            "INSERT INTO seen_stability_settlements (settlement_id) VALUES (?)",
            params: [.text(burnedSettlementId)]
        )

        let paymentId = "placeholder-replay-target"
        try service.paymentRepo.updatePaymentStatus(paymentId: paymentId, status: "completed", feeMsat: 0)

        let replayResult = try service.paymentRepo.recordPaymentAndMaybeUpdateBacking(
            paymentId: paymentId,
            paymentType: "stability",
            direction: "sent",
            amountMsat: 15_000_000,
            amountUSD: 15.0,
            btcPrice: 100_000,
            status: "completed",
            userChannelId: ucid,
            backingDeltaSats: -15_000,
            settlementId: burnedSettlementId
        )
        XCTAssertFalse(replayResult.isNewPayment)
        XCTAssertEqual(replayResult.backingSats, 50_000)

        let rows = try service.rawSQL.query(
            "SELECT stable_sats FROM channels WHERE user_channel_id = ?",
            params: [.text(ucid)]
        )
        XCTAssertEqual(rows.first?.int64(0), 50_000)

        let paymentRows = try service.rawSQL.query(
            "SELECT backing_applied FROM payments WHERE payment_id = ?",
            params: [.text(paymentId)]
        )
        XCTAssertEqual(paymentRows.first?.int64(0), 0)
    }

    func testUpdatePaymentStatus_failureLogsAudit() throws {
        var loggedEvent: String?
        var loggedData: [String: Any]?
        AuditService.onLog = { event, data in
            loggedEvent = event
            loggedData = data
        }
        defer { AuditService.onLog = nil }

        try service.rawSQL.execute(
            """
            CREATE TRIGGER fail_payments_insert BEFORE INSERT ON payments
            BEGIN
                SELECT RAISE(ABORT, 'forced audit test failure');
            END;
            """
        )

        XCTAssertThrowsError(
            try service.paymentRepo.updatePaymentStatus(paymentId: "audit-fail-id", status: "completed", feeMsat: 0)
        )

        XCTAssertEqual(loggedEvent, "UPDATE_PAYMENT_STATUS_FAILED")
        XCTAssertEqual(loggedData?["payment_id"] as? String, "audit-fail-id")
        XCTAssertEqual(loggedData?["status"] as? String, "completed")
    }

    func testMigration_backfillBackingApplied_preservesPlaceholderDebitsAndPreventsDoubleDebit() throws {
        let ucid = "ucid-migration-backfill-test"
        try service.rawSQL.execute(
            """
            INSERT INTO channels (channel_id, user_channel_id, stable_sats)
            VALUES (?, ?, 40000)
            """,
            params: [.text("chan-migration-test"), .text(ucid)]
        )

        // Legacy completed payment (is_placeholder = 0)
        let legacyCompletedPaymentId = "legacy-completed-stability"
        try service.paymentRepo.recordPayment(
            paymentId: legacyCompletedPaymentId,
            paymentType: "stability",
            direction: "sent",
            amountMsat: 10_000_000,
            amountUSD: 10.0,
            btcPrice: 100_000,
            counterparty: nil,
            status: "completed"
        )

        // Legacy placeholder payment (is_placeholder = 1)
        let legacyPlaceholderPaymentId = "legacy-owed-placeholder"
        try service.paymentRepo.updatePaymentStatus(
            paymentId: legacyPlaceholderPaymentId,
            status: "completed",
            feeMsat: 0
        )

        // Drop backing_applied column and migration tracking to simulate pre-migration database
        try service.rawSQL.execute("ALTER TABLE payments DROP COLUMN backing_applied")
        try service.rawSQL.execute("DELETE FROM schema_migrations WHERE name = 'migration_backing_applied_v1'")

        // Re-open DatabaseService on the same dataDir so migration runs
        let migratedService = try DatabaseService(dataDir: dataDir)

        // Probe M: completed row got backing_applied = 1
        let completedRows = try migratedService.rawSQL.query(
            "SELECT backing_applied, is_placeholder FROM payments WHERE payment_id = ?",
            params: [.text(legacyCompletedPaymentId)]
        )
        XCTAssertEqual(completedRows.first?.int64(0), 1)
        XCTAssertEqual(completedRows.first?.int64(1), 0)

        // Probe N: placeholder row kept backing_applied = 0
        let placeholderRows = try migratedService.rawSQL.query(
            "SELECT backing_applied, is_placeholder FROM payments WHERE payment_id = ?",
            params: [.text(legacyPlaceholderPaymentId)]
        )
        XCTAssertEqual(placeholderRows.first?.int64(0), 0)
        XCTAssertEqual(placeholderRows.first?.int64(1), 1)

        // Probe M execution: Reconciling legacy completed stability payment does NOT double debit (stays 40_000)
        let reconcileResult = try migratedService.paymentRepo.recordPaymentAndMaybeUpdateBacking(
            paymentId: legacyCompletedPaymentId,
            paymentType: "stability",
            direction: "sent",
            amountMsat: 10_000_000,
            amountUSD: 10.0,
            btcPrice: 100_000,
            status: "completed",
            userChannelId: ucid,
            backingDeltaSats: -10_000
        )
        XCTAssertFalse(reconcileResult.isNewPayment)
        XCTAssertEqual(reconcileResult.backingSats, 40_000)

        // Probe N execution: Healing legacy placeholder applies the owed debit (40_000 -> 30_000)
        let healResult = try migratedService.paymentRepo.recordPaymentAndMaybeUpdateBacking(
            paymentId: legacyPlaceholderPaymentId,
            paymentType: "stability",
            direction: "sent",
            amountMsat: 10_000_000,
            amountUSD: 10.0,
            btcPrice: 100_000,
            status: "completed",
            userChannelId: ucid,
            backingDeltaSats: -10_000
        )
        XCTAssertFalse(healResult.isNewPayment)
        XCTAssertEqual(healResult.backingSats, 30_000)
    }

    func testMigration_markerMissingWithExistingColumnPreservesOwedStabilityDebit() throws {
        let ucid = "ucid-existing-column-owed-debit"
        try service.rawSQL.execute(
            """
            INSERT INTO channels (channel_id, user_channel_id, stable_sats)
            VALUES (?, ?, 50000)
            """,
            params: [.text("chan-existing-column-owed-debit"), .text(ucid)]
        )

        let owedPaymentId = "owed-stability-debit-column-present"
        try service.paymentRepo.recordPayment(
            paymentId: owedPaymentId,
            paymentType: "stability",
            direction: "sent",
            amountMsat: 10_000_000,
            amountUSD: 10.0,
            btcPrice: 100_000,
            counterparty: nil,
            status: "completed"
        )

        // Simulate the only ambiguous state: backing_applied already exists and contains
        // a meaningful 0, but the schema marker is missing. The migration must not blanket
        // backfill this row as applied, because doing so permanently drops the owed debit.
        try service.rawSQL.execute("DELETE FROM schema_migrations WHERE name = 'migration_backing_applied_v1'")

        let migratedService = try DatabaseService(dataDir: dataDir)
        let rows = try migratedService.rawSQL.query(
            "SELECT backing_applied FROM payments WHERE payment_id = ?",
            params: [.text(owedPaymentId)]
        )
        XCTAssertEqual(
            rows.first?.int64(0),
            0,
            "migration must not stamp a column-present owed stability debit as applied"
        )

        let migrationRow = try migratedService.rawSQL.query(
            "SELECT 1 FROM schema_migrations WHERE name = 'migration_backing_applied_v1'"
        )
        XCTAssertEqual(migrationRow.count, 1)

        let reconcileResult = try migratedService.paymentRepo.recordPaymentAndMaybeUpdateBacking(
            paymentId: owedPaymentId,
            paymentType: "stability",
            direction: "sent",
            amountMsat: 10_000_000,
            amountUSD: 10.0,
            btcPrice: 100_000,
            status: "completed",
            userChannelId: ucid,
            backingDeltaSats: -10_000
        )
        XCTAssertFalse(reconcileResult.isNewPayment)
        XCTAssertEqual(
            reconcileResult.backingSats,
            40_000,
            "owed debit must still apply after a marker-only migration rerun"
        )
    }

    // MARK: - On-chain receive reconciliation

    private let receiveTxid = String(repeating: "c", count: 64)

    private func onchainReceiveCount() throws -> Int {
        try service.rawSQL.query(
            "SELECT COUNT(*) FROM payments WHERE payment_type = 'onchain' AND direction = 'received'"
        ).first.map { $0.int64(0) }.map(Int.init) ?? 0
    }

    private func recordWebSocketReceive(
        sats: UInt64,
        address: String = "bc1qws",
        txid: String? = nil,
        balanceCounted: Bool = false
    ) throws -> OnchainReceiveRepository.WebSocketReceiveOutcome {
        try service.onchainRepo.recordWebSocketReceive(
            txid: txid ?? receiveTxid,
            address: address,
            amountMsat: sats * 1000,
            amountUSD: nil,
            btcPrice: nil,
            balanceCounted: balanceCounted
        )
    }

    /// A balance-fallback row for a jump whose unexplained arrivals were [candidates].
    private func recordPlaceholder(sats: Int64, address: String = "bc1qws", candidates: Set<String>? = nil) throws {
        let resolutionId = try XCTUnwrap(service.onchainRepo.insertOnchainReceiveResolution(address: address))
        XCTAssertTrue(service.onchainRepo.recordOnchainPaymentWithResolution(
            paymentId: "onchain_deposit_1",
            amountMsat: sats * 1000,
            amountUSD: Double(sats) / 1000,
            btcPrice: nil,
            resolutionId: resolutionId
        ))
        try service.onchainRepo.recordDepositCandidates(
            paymentId: "onchain_deposit_1",
            txids: candidates ?? [receiveTxid]
        )
    }

    func testWebSocketReceiveIsRecordedOncePerTxid() throws {
        XCTAssertEqual(try recordWebSocketReceive(sats: 50_000), .inserted)
        XCTAssertEqual(try recordWebSocketReceive(sats: 50_000), .alreadyRecorded)

        XCTAssertEqual(try onchainReceiveCount(), 1)
        XCTAssertEqual(try service.onchainRepo.recordedReceiveSats(txids: [receiveTxid]), [receiveTxid: 50_000])
    }

    func testReconcilerSubtractsArrivedReceivesAtTheNodeAmount() throws {
        XCTAssertEqual(try recordWebSocketReceive(sats: 500_000), .inserted)
        let reconciler = OnchainDepositReconciler(repository: service.onchainRepo)
        let wallet = WalletInboundOnchain(txids: [receiveTxid], sats: [receiveTxid: 40000])

        // Inside the baseline already: none of the increase is this receive.
        XCTAssertEqual(
            reconciler.missedDeposit(
                depositSats: 110_000,
                wallet: wallet,
                baseline: OnchainDepositBaseline(sats: 0, txids: [receiveTxid])
            )?.sats,
            110_000
        )
        XCTAssertEqual(service.paymentRepo.payment(txid: receiveTxid)?.amountMsat, 500_000_000)

        // Arrived since the baseline: the node amount is subtracted and the row corrected to it.
        XCTAssertEqual(reconciler.missedDeposit(
            depositSats: 110_000,
            wallet: wallet,
            baseline: OnchainDepositBaseline(sats: 0, txids: [])
        )?.sats, 70000)
        XCTAssertEqual(service.paymentRepo.payment(txid: receiveTxid)?.amountMsat, 40_000_000)
    }

    func testUnknownBaselineGivesTheDepositItsOnlyMatchingWalletReceiveAsCandidate() throws {
        let other = String(repeating: "d", count: 64)
        let reconciler = OnchainDepositReconciler(repository: service.onchainRepo)
        let unknown = OnchainDepositBaseline(sats: 0, txids: nil)
        let wallet = WalletInboundOnchain(txids: [receiveTxid, other], sats: [receiveTxid: 50000, other: 20000])

        let missed = try XCTUnwrap(reconciler.missedDeposit(depositSats: 50000, wallet: wallet, baseline: unknown))

        XCTAssertEqual(missed.candidateTxids, [receiveTxid])
        XCTAssertNil(missed.txid, "an older receive could have the same amount, so the txid stays unproven")
        // A known baseline already names its arrivals.
        XCTAssertEqual(
            reconciler.missedDeposit(depositSats: 50000, wallet: wallet, baseline: .init(sats: 0, txids: [other]))?
                .candidateTxids,
            [receiveTxid]
        )
    }

    func testUnknownBaselineSubtractsOnlyReceivesRecordedSinceLaunch() throws {
        XCTAssertEqual(try recordWebSocketReceive(sats: 50_000), .inserted)
        let wallet = WalletInboundOnchain(txids: [receiveTxid], sats: [receiveTxid: 50_000])

        let reconciler = OnchainDepositReconciler(repository: service.onchainRepo)
        let sinceLaunch = OnchainDepositBaseline(sats: 0, txids: nil, since: .distantPast)
        XCTAssertEqual(reconciler.missedDeposit(depositSats: 50_000, wallet: wallet, baseline: sinceLaunch)?.sats, 0)

        let beforeLaunch = OnchainDepositBaseline(sats: 0, txids: nil, since: .distantFuture)
        XCTAssertEqual(
            reconciler.missedDeposit(depositSats: 50_000, wallet: wallet, baseline: beforeLaunch)?.sats,
            50_000
        )
    }

    func testFailingARemovedReceiveReturnsItsSatsOnce() throws {
        XCTAssertEqual(try recordWebSocketReceive(sats: 50_000), .inserted)

        XCTAssertEqual(try service.paymentRepo.failPaymentByTxid(txid: receiveTxid), 50_000)
        XCTAssertNil(try service.paymentRepo.failPaymentByTxid(txid: receiveTxid))
    }

    func testCorrectReceiveAmountUsesTheNodeAmountAndScalesUSD() throws {
        try service.onchainRepo.recordWebSocketReceive(
            txid: receiveTxid, address: "bc1qws", amountMsat: 500_000_000,
            amountUSD: 500, btcPrice: 100_000, balanceCounted: false
        )

        try service.onchainRepo.correctReceiveAmount(txid: receiveTxid, sats: 50_000)

        let row = try XCTUnwrap(service.paymentRepo.payment(txid: receiveTxid))
        XCTAssertEqual(row.amountMsat, 50_000_000)
        XCTAssertEqual(try XCTUnwrap(row.amountUSD), 50, accuracy: 0.001)
    }

    func testWebSocketReceiveAdoptsBalancePlaceholderOfSameAmount() throws {
        try recordPlaceholder(sats: 50_000)

        XCTAssertEqual(try recordWebSocketReceive(sats: 50_000, balanceCounted: true), .adoptedPlaceholder)

        XCTAssertEqual(try onchainReceiveCount(), 1)
        XCTAssertEqual(service.paymentRepo.payment(txid: receiveTxid)?.paymentId, "onchain_deposit_1")
        // The resolver for the placeholder is done: the deposit is identified.
        XCTAssertTrue(service.onchainRepo.fetchPendingOnchainReceives().isEmpty)
    }

    func testWebSocketReceiveDoesNotAdoptPlaceholderBeforeTheBalanceCountsIt() throws {
        try recordPlaceholder(sats: 50_000)

        // An equal amount is not evidence: this transaction is not in the balance yet, so the
        // placeholder must be some other deposit.
        XCTAssertEqual(try recordWebSocketReceive(sats: 50_000), .inserted)

        XCTAssertEqual(try onchainReceiveCount(), 2)
        XCTAssertEqual(service.onchainRepo.fetchPendingOnchainReceives().count, 1)
    }

    func testWebSocketReceiveDoesNotAdoptPlaceholderOfAnotherAddress() throws {
        try recordPlaceholder(sats: 50_000, address: "bc1qother")

        XCTAssertEqual(try recordWebSocketReceive(sats: 50_000, address: "bc1qws", balanceCounted: true), .inserted)

        XCTAssertEqual(try onchainReceiveCount(), 2)
    }

    func testTwoDepositsInOneBalanceJumpSplitThePlaceholder() throws {
        let other = String(repeating: "d", count: 64)
        try recordPlaceholder(sats: 80_000, candidates: [receiveTxid, other])

        XCTAssertEqual(try recordWebSocketReceive(sats: 50_000, balanceCounted: true), .splitFromPlaceholder)
        XCTAssertEqual(try recordWebSocketReceive(sats: 30_000, txid: other, balanceCounted: true), .adoptedPlaceholder)

        XCTAssertEqual(try onchainReceiveCount(), 2)
        XCTAssertEqual(service.paymentRepo.payment(txid: receiveTxid)?.amountMsat, 50_000_000)
        let rest = try XCTUnwrap(service.paymentRepo.payment(txid: other))
        XCTAssertEqual(rest.paymentId, "onchain_deposit_1")
        XCTAssertEqual(rest.amountMsat, 30_000_000)
        XCTAssertEqual(try XCTUnwrap(rest.amountUSD), 30, accuracy: 0.001)
    }

    func testWebSocketReceiveDoesNotTakeOverAPlaceholderOfAnotherBalanceJump() throws {
        // The baseline counts this txid, but the placeholder was written for a different jump.
        try recordPlaceholder(sats: 50_000, candidates: [String(repeating: "d", count: 64)])

        XCTAssertEqual(try recordWebSocketReceive(sats: 50_000, balanceCounted: true), .inserted)

        XCTAssertEqual(try onchainReceiveCount(), 2)
        XCTAssertEqual(service.paymentRepo.payment(paymentId: "onchain_deposit_1")?.amountMsat, 50_000_000)
        XCTAssertNil(service.paymentRepo.payment(paymentId: "onchain_deposit_1")?.txid)
    }

    func testWebSocketReceiveDoesNotShrinkALargerPlaceholderOfAnotherBalanceJump() throws {
        try recordPlaceholder(sats: 150_000, candidates: [String(repeating: "d", count: 64)])

        XCTAssertEqual(try recordWebSocketReceive(sats: 40_000, balanceCounted: true), .inserted)

        XCTAssertEqual(service.paymentRepo.payment(paymentId: "onchain_deposit_1")?.amountMsat, 150_000_000)
        XCTAssertEqual(service.paymentRepo.payment(txid: receiveTxid)?.amountMsat, 40_000_000)
    }

    func testWebSocketReceiveDoesNotTakeOverAPlaceholderWithoutCandidates() throws {
        // Rows written before this change, or after a crash between the row and its candidates.
        try recordPlaceholder(sats: 50_000, candidates: [])

        XCTAssertEqual(try recordWebSocketReceive(sats: 50_000, balanceCounted: true), .inserted)

        XCTAssertEqual(try onchainReceiveCount(), 2)
    }

    func testCompletedAggregateCountsEachOfItsTransactionsOnce() throws {
        let other = String(repeating: "d", count: 64)
        try recordPlaceholder(sats: 50_000, candidates: [receiveTxid, other])
        XCTAssertEqual(try completePlaceholder(), 1)

        XCTAssertEqual(try recordWebSocketReceive(sats: 25_000, balanceCounted: true), .alreadyRecorded)
        XCTAssertEqual(try recordWebSocketReceive(sats: 25_000, txid: other), .alreadyRecorded)
        XCTAssertEqual(try onchainReceiveCount(), 1)

        // Same amount and address, but a transaction the aggregate does not list.
        let second = String(repeating: "e", count: 64)
        XCTAssertEqual(try recordWebSocketReceive(sats: 25_000, txid: second, balanceCounted: true), .inserted)
        XCTAssertEqual(try onchainReceiveCount(), 2)
    }

    func testCompletedAggregateSmallerThanItsDepositDoesNotHideIt() throws {
        // 50,000 sats arrived while 20,000 left, so the balance rose by 30,000.
        try recordPlaceholder(sats: 30_000)
        XCTAssertEqual(try completePlaceholder(), 1)

        XCTAssertEqual(try recordWebSocketReceive(sats: 50_000, balanceCounted: true), .inserted)
        XCTAssertEqual(try recordWebSocketReceive(sats: 50_000, balanceCounted: true), .alreadyRecorded)

        XCTAssertEqual(service.paymentRepo.payment(txid: receiveTxid)?.amountMsat, 50_000_000)
        XCTAssertEqual(service.paymentRepo.payment(paymentId: "onchain_deposit_1")?.amountMsat, 30_000_000)
    }

    func testCompletedAggregateHidesADepositUpToItsOwnAmount() throws {
        let other = String(repeating: "d", count: 64)
        try recordPlaceholder(sats: 30_000, candidates: [receiveTxid, other])
        XCTAssertEqual(try completePlaceholder(), 1)

        XCTAssertEqual(try recordWebSocketReceive(sats: 30_000, balanceCounted: true), .alreadyRecorded)
        XCTAssertEqual(try recordWebSocketReceive(sats: 30_001, txid: other, balanceCounted: true), .inserted)
        XCTAssertEqual(try onchainReceiveCount(), 2)
    }

    func testFailedAggregateDoesNotHideAReceive() throws {
        try recordPlaceholder(sats: 50_000)
        XCTAssertEqual(try service.onchainRepo.failStalePlaceholders(createdBefore: .max), 1)

        XCTAssertEqual(try recordWebSocketReceive(sats: 25_000, balanceCounted: true), .inserted)
        XCTAssertEqual(try recordWebSocketReceive(sats: 25_000, balanceCounted: true), .alreadyRecorded)
    }

    func testAggregateThatTookOneTxidDoesNotHideItsOtherCandidate() throws {
        let other = String(repeating: "d", count: 64)
        try recordPlaceholder(sats: 50_000, candidates: [receiveTxid, other])
        XCTAssertEqual(try recordWebSocketReceive(sats: 50_000, balanceCounted: true), .adoptedPlaceholder)
        try service.rawSQL.execute("UPDATE payments SET status = 'completed'")

        XCTAssertEqual(try recordWebSocketReceive(sats: 25_000, txid: other, balanceCounted: true), .inserted)
    }

    func testDepositSplitOutOfAnAggregateIsNoLongerCountedByIt() throws {
        // The rest (50,000) is larger than the split deposit, so only the removed link tells them apart.
        let other = String(repeating: "d", count: 64)
        try recordPlaceholder(sats: 80_000, candidates: [receiveTxid, other])
        XCTAssertEqual(try recordWebSocketReceive(sats: 30_000, balanceCounted: true), .splitFromPlaceholder)
        XCTAssertEqual(try completePlaceholder(), 1)
        XCTAssertEqual(try recordWebSocketReceive(sats: 30_000, balanceCounted: true), .alreadyRecorded)
        XCTAssertEqual(try recordWebSocketReceive(sats: 50_000, txid: other), .alreadyRecorded)

        // The split row held the wrong address: its transaction is recorded for the one it pays.
        let split = try XCTUnwrap(service.paymentRepo.payment(txid: receiveTxid))
        XCTAssertTrue(try service.paymentRepo.clearPaymentTxid(id: split.id))
        XCTAssertEqual(try recordWebSocketReceive(sats: 30_000, address: "bc1qother"), .inserted)
        XCTAssertEqual(service.paymentRepo.payment(paymentId: "onchain_deposit_1")?.amountMsat, 50_000_000)
    }

    func testDepositLargerThanTheAggregateListingItLeavesTheAggregateAlone() throws {
        try recordPlaceholder(sats: 30_000, candidates: [receiveTxid, String(repeating: "d", count: 64)])

        XCTAssertEqual(try recordWebSocketReceive(sats: 50_000, balanceCounted: true), .inserted)

        XCTAssertEqual(service.paymentRepo.payment(paymentId: "onchain_deposit_1")?.amountMsat, 30_000_000)
        XCTAssertEqual(service.paymentRepo.payment(txid: receiveTxid)?.amountMsat, 50_000_000)
    }

    func testSplitKeepsTheOnlyEvidenceThatTheRestArrived() throws {
        try recordPlaceholder(sats: 80_000)
        XCTAssertEqual(try recordWebSocketReceive(sats: 50_000, balanceCounted: true), .splitFromPlaceholder)

        XCTAssertEqual(try completePlaceholder(), 1)
    }

    /// Ages the placeholder out while the wallet still lists every candidate.
    private func completePlaceholder() throws -> Int {
        try service.onchainRepo.completeStalePlaceholders(
            createdBefore: .max,
            walletTxids: [receiveTxid, String(repeating: "d", count: 64)]
        )
    }

    func testFailedReceiveIsNotSubtractedFromTheBalance() throws {
        XCTAssertEqual(try recordWebSocketReceive(sats: 50_000), .inserted)

        try service.paymentRepo.failPaymentByTxid(txid: receiveTxid)

        XCTAssertEqual(service.paymentRepo.payment(txid: receiveTxid)?.status, "failed")
        XCTAssertEqual(try service.onchainRepo.recordedReceiveSats(txids: [receiveTxid]), [:])
    }

    func testRemovedTxDoesNotFailConfirmedReceive() throws {
        XCTAssertEqual(try recordWebSocketReceive(sats: 50_000), .inserted)
        let row = try XCTUnwrap(service.paymentRepo.payment(txid: receiveTxid))
        try service.paymentRepo.updateConfirmations(
            paymentId: row.id,
            paymentType: "onchain",
            txBlockHeight: 800_000,
            currentBlockHeight: 800_001
        )

        try service.paymentRepo.failPaymentByTxid(txid: receiveTxid)

        XCTAssertEqual(service.paymentRepo.payment(txid: receiveTxid)?.status, "pending")
    }

    func testDroppedSendFailsOnlyThroughTheExplorerCheck() throws {
        XCTAssertTrue(try service.paymentRepo.recordPayment(
            paymentId: "send-1",
            paymentType: "onchain",
            direction: "sent",
            amountMsat: 50_000_000,
            amountUSD: nil,
            btcPrice: nil,
            counterparty: nil,
            status: "pending",
            txid: receiveTxid
        ))

        XCTAssertTrue(try service.paymentRepo.hasPendingOnchainTx(txid: receiveTxid))

        // The feed's report alone leaves it pending; the explorer's word fails it.
        try service.paymentRepo.failPaymentByTxid(txid: receiveTxid)
        XCTAssertEqual(service.paymentRepo.payment(paymentId: "send-1")?.status, "pending")

        XCTAssertEqual(try service.paymentRepo.failDroppedSend(txid: receiveTxid), 1)
        XCTAssertEqual(service.paymentRepo.payment(paymentId: "send-1")?.status, "failed")
        XCTAssertFalse(try service.paymentRepo.hasPendingOutgoingPayment())
        XCTAssertFalse(try service.paymentRepo.hasPendingOnchainTx(txid: receiveTxid))
    }

    func testRemovalCheckIsQueuedOnceUntilCleared() throws {
        try service.paymentRepo.deferRemovalCheck(txid: receiveTxid)
        try service.paymentRepo.deferRemovalCheck(txid: receiveTxid)
        XCTAssertEqual(try service.paymentRepo.pendingRemovalChecks(), [receiveTxid])

        try service.paymentRepo.clearRemovalCheck(txid: receiveTxid)
        XCTAssertEqual(try service.paymentRepo.pendingRemovalChecks(), [])
    }

    func testRemovedTxDoesNotFailOtherPaymentTypes() throws {
        XCTAssertTrue(try service.paymentRepo.recordPayment(
            paymentId: "splice-1",
            paymentType: "splice_in",
            direction: "sent",
            amountMsat: 50_000_000,
            amountUSD: nil,
            btcPrice: nil,
            counterparty: nil,
            status: "pending",
            txid: receiveTxid
        ))

        try service.paymentRepo.failPaymentByTxid(txid: receiveTxid)

        XCTAssertEqual(service.paymentRepo.payment(paymentId: "splice-1")?.status, "pending")
    }

    func testDetachedReceiveTxidCanBeRecordedAgain() throws {
        XCTAssertEqual(try recordWebSocketReceive(sats: 50_000), .inserted)
        let row = try XCTUnwrap(service.paymentRepo.payment(txid: receiveTxid))

        XCTAssertTrue(try service.paymentRepo.clearPaymentTxid(id: row.id))

        XCTAssertEqual(try recordWebSocketReceive(sats: 50_000, address: "bc1qother"), .inserted)
        XCTAssertEqual(service.paymentRepo.payment(txid: receiveTxid)?.address, "bc1qother")
    }

    func testSecondOnchainReceiveRowWithSameTxidIsRefused() throws {
        XCTAssertEqual(try recordWebSocketReceive(sats: 50_000), .inserted)

        let inserted = try service.paymentRepo.recordPayment(
            paymentId: "onchain_deposit_dup",
            paymentType: "onchain",
            direction: "received",
            amountMsat: 50_000_000,
            amountUSD: nil,
            btcPrice: nil,
            counterparty: nil,
            status: "pending",
            txid: receiveTxid
        )

        XCTAssertFalse(inserted)
        XCTAssertEqual(try onchainReceiveCount(), 1)
    }

    func testMigrationDedupesExistingOnchainReceiveRowsByTxid() throws {
        try service.rawSQL.execute("DROP INDEX idx_payments_onchain_receive_txid_unique")
        for paymentId in ["first", "second"] {
            try service.rawSQL.execute(
                """
                INSERT INTO payments (payment_id, payment_type, direction, amount_msat, status, txid)
                VALUES (?, 'onchain', 'received', 1000000, 'pending', ?)
                """,
                params: [.text(paymentId), .text(receiveTxid)]
            )
        }

        var removedRows: Any?
        AuditService.onLog = { event, data in
            if event == "DB_DUPLICATE_RECEIVES_REMOVED" { removedRows = data["rows"] }
        }
        defer { AuditService.onLog = nil }

        service = try DatabaseService(dataDir: dataDir)

        XCTAssertEqual(try onchainReceiveCount(), 1)
        XCTAssertEqual(service.paymentRepo.payment(txid: receiveTxid)?.paymentId, "first")
        XCTAssertEqual(removedRows as? Int, 1)
    }

    func testMigrationKeepsTheCompletedDuplicateOverAnEarlierPendingOne() throws {
        try service.rawSQL.execute("DROP INDEX idx_payments_onchain_receive_txid_unique")
        for (paymentId, status, confirmations) in [("first", "pending", 0), ("second", "completed", 3)] {
            try service.rawSQL.execute(
                """
                INSERT INTO payments (payment_id, payment_type, direction, amount_msat, status, confirmations, txid)
                VALUES (?, 'onchain', 'received', 1000000, ?, ?, ?)
                """,
                params: [.text(paymentId), .text(status), .integer(Int64(confirmations)), .text(receiveTxid)]
            )
        }

        service = try DatabaseService(dataDir: dataDir)

        XCTAssertEqual(try onchainReceiveCount(), 1)
        XCTAssertEqual(service.paymentRepo.payment(txid: receiveTxid)?.paymentId, "second")
    }

    func testMigrationKeepsTheLivePendingDuplicateOverAnEarlierFailedOne() throws {
        try service.rawSQL.execute("DROP INDEX idx_payments_onchain_receive_txid_unique")
        for (paymentId, status) in [("first", "failed"), ("second", "pending")] {
            try service.rawSQL.execute(
                """
                INSERT INTO payments (payment_id, payment_type, direction, amount_msat, status, txid)
                VALUES (?, 'onchain', 'received', 1000000, ?, ?)
                """,
                params: [.text(paymentId), .text(status), .text(receiveTxid)]
            )
        }

        service = try DatabaseService(dataDir: dataDir)

        XCTAssertEqual(try onchainReceiveCount(), 1)
        XCTAssertEqual(service.paymentRepo.payment(txid: receiveTxid)?.paymentId, "second")
    }

    func testMigrationKeepsTheSurvivorsBackingAndResolverLink() throws {
        try service.rawSQL.execute("DROP INDEX idx_payments_onchain_receive_txid_unique")
        let rows: [(String, String, Int64, Int64)] = [("first", "pending", 7, 0), ("second", "completed", 9, 1)]
        for (paymentId, status, resolutionId, backingApplied) in rows {
            try service.rawSQL.execute(
                """
                INSERT INTO payments (payment_id, payment_type, direction, amount_msat, status, txid,
                                      resolution_id, backing_applied)
                VALUES (?, 'onchain', 'received', 1000000, ?, ?, ?, ?)
                """,
                params: [.text(paymentId), .text(status), .text(receiveTxid),
                         .integer(resolutionId), .integer(backingApplied)]
            )
        }

        service = try DatabaseService(dataDir: dataDir)

        let survivor = try service.rawSQL.query(
            "SELECT payment_id, resolution_id, backing_applied FROM payments WHERE txid = ?",
            params: [.text(receiveTxid)]
        )
        XCTAssertEqual(survivor.count, 1)
        XCTAssertEqual(survivor.first?.string(0), "second")
        XCTAssertEqual(survivor.first?.int64(1), 9)
        XCTAssertEqual(survivor.first?.int64(2), 1)
        // The removed row's resolver finds nothing pending rather than a stale row.
        XCTAssertNil(service.onchainRepo.fetchPendingOnchainReceiveRow(resolutionId: 7))
    }
}

@MainActor
final class StabilizationPolicyTests: XCTestCase {
    func testUnbackedSatsIsTheReceiverSurplusOverBackingAndNeverNegative() {
        XCTAssertEqual(StabilizationPolicy.unbackedSats(receiverSats: 100_000, backingSats: 55_000), 45_000)
        XCTAssertEqual(StabilizationPolicy.unbackedSats(receiverSats: 55_000, backingSats: 55_000), 0)
        XCTAssertEqual(StabilizationPolicy.unbackedSats(receiverSats: 50_000, backingSats: 55_000), 0)
    }

    func testStoredPriceKeepsOnlyAKnownPrice() {
        XCTAssertEqual(OnchainAmount.storedPrice(100_000), 100_000)
        XCTAssertNil(OnchainAmount.storedPrice(0))
        XCTAssertNil(OnchainAmount.storedPrice(-1))
        XCTAssertNil(OnchainAmount.storedPrice(.nan))
    }

    func testReserveExplanationIsOnlyInOverLimitFeedback() {
        let maximum = StabilizationPolicy.maximumMessage(123)
        let feedback = StabilizationPolicy.limitExceededMessage(123)
        XCTAssertFalse(maximum.contains("\n"))
        XCTAssertTrue(feedback.hasPrefix(maximum + "\n"))
        XCTAssertEqual(TradeValidationError.stabilizationLimit(123).errorDescription, feedback)
    }

    // Mirrored verbatim from tests/fixtures/stabilization-limits.json (Rust and Kotlin share these).
    func testCanonicalVectors() {
        let vectors: [(UInt64, UInt64, UInt64, Double, Double, UInt64)] = [
            (100000, 100000, 0, 0, 100000, 9896),
            (200000, 195000, 50000, 50, 100000, 14301),
            (1000001, 1000001, 500000, 500, 100000, 48999),
            (200000, 195000, 50000, 50, 80000, 11000),
            (2050, 2050, 0, 0, 100000, 198),
            (5000, 5000, 0, 0, 100000, 490),
            (51, 51, 0, 0, 100000, 0),
            (100000, 100000, 99000, 99, 100000, 0),
            (51984, 51984, 39810, 25.407, 63304.4, 734),
            (51984, 51984, 39810, 25.407, 63321.94, 734),
            (51984, 51984, 39810, 25.407, 63425.91, 736),
            (150000, 150000, 100000, 100, 100000, 4845)
        ]
        for (receiver, spendable, backing, expected, price, maximum) in vectors {
            let s = StabilizationSnapshot(receiverSats: receiver, spendableSats: spendable,
                                          backingSats: backing, expectedUSD: expected, price: price)
            XCTAssertEqual(s.maxOrderCents(), maximum)
            if maximum > 0 { XCTAssertTrue(s.accepts(maximum)) }
            XCTAssertFalse(s.accepts(maximum + 1))
            func prepare(_ cents: UInt64) -> PreparedMobileTrade? {
                let amount = Double(cents) / 100
                let fee = amount * 0.01
                return TradeProtocol.prepare(channelId: String(repeating: "ab", count: 32), userChannelId: "7",
                                             currentExpectedUSD: expected, currentBackingSats: backing,
                                             receiverSats: receiver, spendableSats: spendable, action: "sell",
                                             amountUSD: amount, amountBTC: (amount - fee) / price, feeUSD: fee,
                                             newExpectedUSD: expected + (amount - fee), quotePrice: price)
            }
            if maximum > 0 { XCTAssertNotNil(prepare(maximum)) }
            XCTAssertNil(prepare(maximum + 1))
        }
    }

    func testIntegerAndFeeBoundaries() throws {
        XCTAssertEqual(StabilizationPolicy.backingCap(1_000_001), 990_000)
        XCTAssertEqual(StabilizationPolicy.backingCap(100_000), 99_000)
        XCTAssertEqual(StabilizationPolicy.backingCap(5_000), 4_950)
        XCTAssertEqual(StabilizationPolicy.backingCap(1_999), 1_979)
        XCTAssertEqual(StabilizationPolicy.backingCap(0), 0)
        XCTAssertNil(StabilizationPolicy.clientLimit(51))
        XCTAssertEqual(StabilizationPolicy.clientLimit(52), 1)
        XCTAssertLessThan(try XCTUnwrap(StabilizationPolicy.backingCap(UInt64.max)), UInt64.max)
        let original = StabilizationSnapshot(receiverSats: 200_000, spendableSats: 195_000,
                                             backingSats: 50_000, expectedUSD: 50, price: 100_000)
        let changed = StabilizationSnapshot(receiverSats: 200_000, spendableSats: 180_000,
                                            backingSats: 50_000, expectedUSD: 50, price: 100_000)
        XCTAssertFalse(changed.accepts(original.maxOrderCents()))
    }

    func testDirectPrepareRejectsIncreaseButAllowsReductionAndExit() {
        func prepare(target: Double, amount: Double, action: String) -> PreparedMobileTrade? {
            TradeProtocol.prepare(channelId: String(repeating: "ab", count: 32), userChannelId: "7",
                                  currentExpectedUSD: 99, currentBackingSats: 99_000, receiverSats: 100_000,
                                  spendableSats: 100_000, action: action, amountUSD: amount,
                                  amountBTC: amount * 0.99 / 100_000, feeUSD: amount * 0.01,
                                  newExpectedUSD: target, quotePrice: 100_000)
        }
        XCTAssertNil(prepare(target: 99.495, amount: 0.5, action: "sell"))
        XCTAssertNotNil(prepare(target: 98, amount: 1, action: "buy"))
        XCTAssertNotNil(prepare(target: 0, amount: 99, action: "buy"))
    }
}

// MARK: - Incoming stability allocation (#320)

extension DatabaseServiceTests {
    private func receiveStability(
        _ paymentId: String,
        sats: Int64,
        price: Double?
    ) throws -> PaymentPersistenceResult {
        try service.paymentRepo.recordPaymentAndMaybeUpdateBacking(
            paymentId: paymentId,
            paymentType: "stability",
            direction: "received",
            amountMsat: UInt64(sats) * 1000,
            amountUSD: nil,
            btcPrice: price,
            status: "completed",
            userChannelId: "user-channel-320",
            backingDeltaSats: sats
        )
    }

    private func saveIncomingBooks(backing: UInt64) throws {
        try service.channelRepo.saveChannel(
            channelId: "channel-320",
            userChannelId: "user-channel-320",
            expectedUSD: 10,
            backingSats: backing,
            note: nil,
            receiverSats: 20_000,
            latestPrice: 100_000
        )
    }

    private func paymentRowCount(_ paymentId: String) throws -> Int64? {
        try service.rawSQL.query(
            "SELECT COUNT(*) FROM payments WHERE payment_id = ?",
            params: [.text(paymentId)]
        ).first?.int64(0)
    }

    func testIncomingStabilityCreditsOnlyTheShortfallAndRecordsTheFullPayment() throws {
        try saveIncomingBooks(backing: 9_000)
        let result = try receiveStability("incoming-320-1", sats: 5_000, price: 100_000)
        XCTAssertTrue(result.isNewPayment)
        XCTAssertEqual(result.backingSats, 10_000)
        XCTAssertEqual(try service.channelRepo.loadChannel(userChannelId: "user-channel-320")?.backingSats, 10_000)
        let amount = try service.rawSQL.query(
            "SELECT amount_msat FROM payments WHERE payment_id = 'incoming-320-1'"
        ).first?.int64(0)
        XCTAssertEqual(amount, 5_000_000)
    }

    func testIncomingStabilityKeepsExistingSurplusAsBacking() throws {
        try saveIncomingBooks(backing: 10_001)
        let result = try receiveStability("incoming-320-2", sats: 1_000, price: 100_000)
        XCTAssertEqual(result.backingSats, 10_001)
    }

    func testIncomingStabilityWithoutPriceRollsBackSoTheEventIsRetried() throws {
        try saveIncomingBooks(backing: 9_000)
        XCTAssertThrowsError(try receiveStability("incoming-320-3", sats: 1_000, price: nil))
        XCTAssertEqual(try paymentRowCount("incoming-320-3"), 0)
        XCTAssertEqual(try service.channelRepo.loadChannel(userChannelId: "user-channel-320")?.backingSats, 9_000)

        let retried = try receiveStability("incoming-320-3", sats: 1_000, price: 100_000)
        XCTAssertTrue(retried.isNewPayment)
        XCTAssertEqual(retried.backingSats, 10_000)
    }
}

extension DatabaseServiceTests {
    func testRecordOutgoingPendingInsertsAPendingSentRow() throws {
        try service.paymentRepo.recordOutgoingPending(
            paymentId: "out-1", paymentType: "lightning", amountMsat: 5_000_000,
            amountUSD: 3, btcPrice: 60000, address: nil, txid: nil
        )
        let row = try XCTUnwrap(service.paymentRepo.payment(paymentId: "out-1"))
        XCTAssertEqual(row.status, "pending")
        XCTAssertEqual(row.direction, "sent")
    }

    func testRecordOutgoingPendingNeverDowngradesASettledRow() throws {
        try service.paymentRepo.recordOutgoingPending(
            paymentId: "out-2", paymentType: "lightning", amountMsat: 5_000_000,
            amountUSD: nil, btcPrice: nil, address: nil, txid: nil
        )
        try service.paymentRepo.updatePaymentStatus(paymentId: "out-2", status: "completed", feeMsat: 10)
        try service.paymentRepo.recordOutgoingPending(
            paymentId: "out-2", paymentType: "lightning", amountMsat: 5_000_000,
            amountUSD: 3, btcPrice: 60000, address: nil, txid: nil
        )
        XCTAssertEqual(service.paymentRepo.payment(paymentId: "out-2")?.status, "completed")
    }

    func testOwnAddressQueries() throws {
        _ = try service.paymentRepo.recordPayment(
            paymentId: nil, paymentType: "onchain", direction: "received", amountMsat: 1_000_000,
            amountUSD: nil, btcPrice: nil, counterparty: nil, status: "pending",
            txid: String(repeating: "d", count: 64), address: "bc1qold"
        )
        XCTAssertTrue(service.onchainRepo.isOwnReceiveAddress("bc1qold", currentReceiveAddress: "bc1qnew"))
        XCTAssertTrue(service.onchainRepo.isOwnReceiveAddress("bc1qnew", currentReceiveAddress: "bc1qnew"))
        XCTAssertFalse(service.onchainRepo.isOwnReceiveAddress("bc1qexternal", currentReceiveAddress: "bc1qnew"))
        XCTAssertFalse(service.onchainRepo.isOwnReceiveAddress(nil, currentReceiveAddress: "bc1qnew"))
    }
}

/// Median wall time of `work` over `runs` runs on the monotonic clock, calling `reset` before each.
func medianRunTime(runs: Int = 5, reset: () throws -> Void, _ work: () throws -> Void) rethrows -> Duration {
    let clock = ContinuousClock()
    var times: [Duration] = []
    for _ in 0..<runs {
        try reset()
        times.append(try clock.measure(work))
    }
    return times.sorted()[runs / 2]
}
