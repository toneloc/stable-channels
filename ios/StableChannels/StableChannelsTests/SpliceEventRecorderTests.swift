import LDKNode
import XCTest
@testable import StableChannels

/// Port of Android SpliceEventRecoveryTest (#319): operation identity is saved with the pending
/// row, both writers commit splice events before acking, and only the captured operation can
/// ever receive a txid.
final class SpliceEventRecorderTests: XCTestCase {
    private var dataDir: URL!
    private var service: DatabaseService!
    private let ucid = "42"
    private let cid = "chan-a"
    private let oldFunding = String(repeating: "0a", count: 32)
    private let newFunding = String(repeating: "0b", count: 32)

    override func setUpWithError() throws {
        SQLitePaymentDatabase.didEnsureColumns = false
        dataDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("SpliceEventRecorderTests-\(UUID().uuidString)")
        service = try DatabaseService(dataDir: dataDir)
    }

    override func tearDownWithError() throws {
        service = nil
        try? FileManager.default.removeItem(at: dataDir)
    }

    // MARK: - Helpers

    @discardableResult
    private func begin(
        _ type: SplicePaymentType = .spliceOut,
        userChannelId: String? = nil,
        channelId: String? = nil,
        previousFunding: String?? = .none,
        selfSend: Bool = false
    ) throws -> Int64 {
        try service.spliceRepo.recordPendingSplice(
            paymentType: type,
            amountMsat: 50_000_000,
            amountUSD: 25,
            btcPrice: 50000,
            address: type == .spliceOut ? "bc1qtest" : nil,
            selfSend: selfSend,
            channel: SpliceChannelIdentity(
                userChannelId: userChannelId ?? ucid,
                channelId: channelId ?? cid,
                previousFundingTxid: previousFunding ?? oldFunding
            )
        )
    }

    private func negotiated(
        _ txid: String, userChannelId: String? = nil, channelId: String? = nil, valueSats: UInt64? = nil
    ) -> SpliceEventReceipt {
        SpliceEventReceipt(
            kind: .negotiated, userChannelId: userChannelId ?? ucid, channelId: channelId ?? cid,
            identityTxid: txid, funding: OutPoint(txid: txid, vout: 1), channelValueSats: valueSats
        )
    }

    private func ready(eventFunding: String?, liveFunding: String? = nil, valueSats: UInt64? = nil)
        -> SpliceEventReceipt {
        let funding = (eventFunding ?? liveFunding).map { OutPoint(txid: $0, vout: 0) }
        return SpliceEventReceipt(
            kind: .ready, userChannelId: ucid, channelId: cid, identityTxid: eventFunding, funding: funding,
            channelValueSats: valueSats
        )
    }

    private func row(_ id: Int64) throws -> (status: String, txid: String?) {
        let rows = try service.rawSQL.query("SELECT status, txid FROM payments WHERE id = ?", params: [.integer(id)])
        return (rows[0].string(0), rows[0].optString(1))
    }

    private func eventCount() throws -> Int {
        try service.rawSQL.query("SELECT COUNT(*) FROM splice_events").first.map { Int($0.int64(0)) } ?? 0
    }

    private func ageOut(_ id: Int64) throws {
        try service.rawSQL.execute(
            "UPDATE payments SET created_at = created_at - 700 WHERE id = ?",
            params: [.integer(id)]
        )
    }

    // MARK: - Negotiation

    func testNegotiatedEventsAssignTheirOperationForBothDirectionsAndReplayIsIdempotent() throws {
        let out = try begin(.spliceOut)
        try service.spliceRepo.recordEvent(negotiated(newFunding))
        try service.spliceRepo.recordEvent(negotiated(newFunding))
        XCTAssertEqual(try row(out).txid, newFunding)
        XCTAssertEqual(try eventCount(), 1)

        XCTAssertTrue(service.spliceRepo.completeSplice(txid: newFunding))
        let into = try begin(.spliceIn, previousFunding: newFunding)
        let next = String(repeating: "0c", count: 32)
        try service.spliceRepo.recordEvent(negotiated(next))
        XCTAssertEqual(try row(into).txid, next)
        XCTAssertTrue(try service.spliceRepo.isPendingSplice(txid: next))
    }

    func testDelayedNegotiationRecoversItsExpiredOperation() throws {
        let id = try begin()
        try ageOut(id)
        XCTAssertFalse(try service.spliceRepo.hasPendingSplice())
        XCTAssertEqual(try row(id).status, "expired")

        try service.spliceRepo.recordEvent(negotiated(newFunding))

        XCTAssertEqual(try row(id).status, "pending")
        XCTAssertEqual(try row(id).txid, newFunding)
        XCTAssertTrue(try service.spliceRepo.hasPendingSplice())
    }

    func testUnrelatedChannelAndAmbiguousOperationsStayUnassigned() throws {
        let first = try begin()
        try service.spliceRepo.recordEvent(negotiated(newFunding, channelId: "other-channel"))
        XCTAssertNil(try row(first).txid)

        let second = try begin()
        try service.spliceRepo.recordEvent(negotiated(String(repeating: "0d", count: 32)))
        XCTAssertNil(try row(first).txid)
        XCTAssertNil(try row(second).txid)

        // A later operation never inherits an event saved before it existed.
        try service.spliceRepo.recoverAssignments()
        XCTAssertNil(try row(second).txid)
    }

    func testFailedOrCompletedOldEventsCannotClaimANewOperation() throws {
        let old = try begin()
        try service.spliceRepo.recordEvent(negotiated(newFunding))
        XCTAssertTrue(service.spliceRepo.completeSplice(txid: newFunding))

        let failed = try begin(previousFunding: newFunding)
        service.spliceRepo.failPendingSplice()
        let fresh = try begin(previousFunding: newFunding)
        try service.spliceRepo.recordEvent(negotiated(newFunding))

        XCTAssertEqual(try row(old).status, "completed")
        XCTAssertEqual(try row(failed).status, "failed")
        XCTAssertNil(try row(fresh).txid)
    }

    func testNegotiationForTheExistingFundingCannotClaimANewSplice() throws {
        let id = try begin()
        try service.spliceRepo.recordEvent(negotiated(oldFunding))
        XCTAssertNil(try row(id).txid)
    }

    func testTxidAlreadyOnAnotherRowIsNeverAssignedTwice() throws {
        // A row the assignment never reclaims (only on-chain received rows are) keeps the txid.
        _ = try service.paymentRepo.recordPayment(
            paymentId: "send", paymentType: "onchain", direction: "sent", amountMsat: 1000,
            amountUSD: nil, btcPrice: nil, counterparty: nil, status: "pending", txid: newFunding
        )
        let id = try begin()
        try service.spliceRepo.recordEvent(negotiated(newFunding))
        XCTAssertNil(try row(id).txid)
    }

    // MARK: - Retry after an overdue attempt

    func testRetriedSpliceAfterAnExpiredAttemptGetsItsTxid() throws {
        let first = try begin()
        try ageOut(first)
        XCTAssertFalse(try service.spliceRepo.hasPendingSplice())
        let retry = try begin()

        try service.spliceRepo.recordEvent(negotiated(newFunding))

        XCTAssertEqual(try row(retry).txid, newFunding, "the pending retry is preferred over the expired attempt")
        XCTAssertEqual(try row(first).status, "expired")
        XCTAssertNil(try row(first).txid)
    }

    func testUnboundNegotiationBindsOnceTheLockedFundingProvesItAndOneOperationRemains() throws {
        let first = try begin()
        let second = try begin()
        try service.spliceRepo.recordEvent(negotiated(newFunding))
        XCTAssertNil(try row(first).txid, "ambiguous at receipt")
        // The node refuses the second attempt and it is failed: the first is the only candidate left.
        XCTAssertTrue(service.spliceRepo.failPendingSplice())
        XCTAssertEqual(try row(second).status, "failed")

        let unlocked = oldFunding
        try service.spliceRepo.recoverUnboundNegotiations { _, _ in (txid: unlocked, vout: 0) }
        XCTAssertNil(try row(first).txid, "unproven until the channel's funding is the event's txid")

        // Started after the lock, so its previous funding is the event's txid: never a candidate.
        let later = try begin(previousFunding: newFunding)
        let locked = newFunding
        try service.spliceRepo.recoverUnboundNegotiations { _, _ in (txid: locked, vout: 1) }
        XCTAssertEqual(try row(first).txid, newFunding)
        XCTAssertEqual(try row(first).status, "pending")
        XCTAssertNil(try row(later).txid)
    }

    func testUnboundNegotiationStaysUnboundWhileTwoOperationsCouldOwnIt() throws {
        let first = try begin()
        let second = try begin()
        try service.spliceRepo.recordEvent(negotiated(newFunding))
        let locked = newFunding
        try service.spliceRepo.recoverUnboundNegotiations { _, _ in (txid: locked, vout: 1) }
        XCTAssertNil(try row(first).txid)
        XCTAssertNil(try row(second).txid)
    }

    func testTwoExpiredAttemptsStayAmbiguous() throws {
        let first = try begin()
        let second = try begin()
        try ageOut(first)
        try ageOut(second)
        XCTAssertFalse(try service.spliceRepo.hasPendingSplice())

        try service.spliceRepo.recordEvent(negotiated(newFunding))

        XCTAssertNil(try row(first).txid)
        XCTAssertNil(try row(second).txid)
    }

    func testAcceptedSpliceRetiresOnlyOlderExpiredAttemptsOnItsChannel() throws {
        let stale = try begin()
        let otherChannel = try begin(userChannelId: "43", channelId: "chan-b")
        try ageOut(stale)
        try ageOut(otherChannel)
        XCTAssertFalse(try service.spliceRepo.hasPendingSplice())
        let accepted = try begin()

        try service.spliceRepo.retireSupersededSplices(byRowId: accepted)

        XCTAssertEqual(try row(stale).status, "failed")
        XCTAssertEqual(try row(otherChannel).status, "expired")
        XCTAssertEqual(try row(accepted).status, "pending")
    }

    func testSelfSendIsReadBackFromTheOperation() throws {
        let identity = SpliceChannelIdentity(userChannelId: ucid, channelId: cid, previousFundingTxid: oldFunding)
        let own = try service.spliceRepo.recordPendingSplice(
            paymentType: .spliceOut, amountMsat: 1000, amountUSD: nil, btcPrice: nil,
            address: "bc1qown", selfSend: true, channel: identity
        )
        try service.spliceRepo.recordEvent(negotiated(newFunding))
        XCTAssertEqual(try row(own).txid, newFunding)
        XCTAssertEqual(try service.spliceRepo.isSelfSendSplice(txid: newFunding), true)
        XCTAssertNil(try service.spliceRepo.isSelfSendSplice(txid: oldFunding), "no splice row carries it")
    }

    // MARK: - ChannelReady

    func testPeerOnlyReadyCannotClaimAMoveWaitingForItsNegotiation() throws {
        let id = try begin()
        try service.spliceRepo.recordEvent(ready(eventFunding: "peer-foreground"))
        XCTAssertTrue(backgroundDB.recordSpliceEvent(ready(eventFunding: "peer-background"), lspSplice: false))
        XCTAssertNil(try row(id).txid)

        try service.spliceRepo.recordEvent(negotiated(newFunding))
        try service.spliceRepo.recordEvent(ready(eventFunding: newFunding, liveFunding: oldFunding))
        XCTAssertEqual(try row(id).txid, newFunding)
        XCTAssertTrue(try service.spliceRepo.canCompleteConfirmedSplice(txid: newFunding) { _, _ in nil })
    }

    func testInitialChannelReadyCannotClaimAPendingSplice() throws {
        let id = try begin()
        try service.spliceRepo.recordEvent(ready(eventFunding: oldFunding))
        XCTAssertNil(try row(id).txid)
        let captured = try service.rawSQL.query("SELECT payment_row_id FROM splice_events WHERE event_type = 'ready'")
        XCTAssertEqual(captured.count, 1)
        XCTAssertNil(captured[0].optInt64(0), "the initial ready event must not capture the operation")
    }

    func testReadyWithoutKnownPreviousFundingCannotClaim() throws {
        let id = try begin(previousFunding: .some(nil))
        try service.spliceRepo.recordEvent(ready(eventFunding: newFunding))
        XCTAssertNil(try row(id).txid)
    }

    func testLegacyReadyWithoutFundingIsSavedThenResolvedAgainstTheSameChannel() throws {
        let id = try begin()
        try service.spliceRepo.recordEvent(negotiated(newFunding))
        try service.spliceRepo.recordEvent(ready(eventFunding: nil))
        XCTAssertEqual(try row(id).txid, newFunding)
        XCTAssertFalse(try service.spliceRepo.canCompleteConfirmedSplice(txid: newFunding) { _, _ in nil })

        try service.spliceRepo.recoverReadyEvents { userChannelId, channelId in
            userChannelId == self.ucid && channelId == self.cid ? (self.newFunding, 0) : nil
        }
        XCTAssertTrue(try service.spliceRepo.canCompleteConfirmedSplice(txid: newFunding) { _, _ in nil })
    }

    func testLegacyReadyForTheOriginalFundingReleasesItsCapture() throws {
        let id = try begin()
        try service.spliceRepo.recordEvent(ready(eventFunding: nil))
        try service.spliceRepo.recoverReadyEvents { _, _ in (self.oldFunding, 0) }

        XCTAssertNil(try row(id).txid)
        let captured = try service.rawSQL.query("SELECT payment_row_id FROM splice_events").first?[0]
        XCTAssertNil(captured ?? nil)
        try ageOut(id)
        XCTAssertFalse(try service.spliceRepo.hasPendingSplice(), "an abandoned operation must still expire")
    }

    func testLiveFundingLookupRequiresExactlyOneMatchingChannel() {
        XCTAssertNil(SpliceEventReceipt.liveFunding(in: [], userChannelId: ucid, channelId: cid))
    }

    func testEventKeyPrefersTheEventTxidThenTheResolvedFunding() {
        XCTAssertEqual(
            ready(eventFunding: oldFunding, liveFunding: newFunding).eventKey,
            "ready:42:chan-a:\(oldFunding)"
        )
        XCTAssertEqual(ready(eventFunding: nil, liveFunding: newFunding).eventKey, "ready:42:chan-a:\(newFunding)")
        XCTAssertEqual(ready(eventFunding: nil).eventKey, "ready:42:chan-a:unknown")
        XCTAssertEqual(negotiated(newFunding).eventKey, "negotiated:42:chan-a:\(newFunding)")
    }

    func testOutpointLessReadyAfterTheOpenStillReachesTheSplice() throws {
        try service.spliceRepo.recordEvent(ready(eventFunding: nil, liveFunding: oldFunding))
        let id = try begin()
        try service.spliceRepo.recordEvent(negotiated(newFunding))
        try service.spliceRepo.recordEvent(ready(eventFunding: nil, liveFunding: newFunding))

        XCTAssertEqual(try eventCount(), 3)
        XCTAssertEqual(try row(id).txid, newFunding)
        XCTAssertTrue(try service.spliceRepo.canCompleteConfirmedSplice(txid: newFunding) { _, _ in nil })
    }

    // MARK: - Legacy rows and identity

    func testLegacyRowIsMatchedOnlyWhenItIsTheSingleCandidateOnTheSavedChannel() throws {
        func legacyRow() throws {
            _ = try service.paymentRepo.recordPayment(
                paymentId: nil, paymentType: "splice_out", direction: "sent", amountMsat: 1000,
                amountUSD: nil, btcPrice: nil, counterparty: nil, status: "pending"
            )
        }
        try legacyRow()
        try service.spliceRepo.recordEvent(negotiated(newFunding))
        XCTAssertNil(try service.spliceRepo.getPendingSpliceTxid(), "no saved channel row")

        try service.rawSQL.execute(
            "INSERT INTO channels (channel_id, user_channel_id) VALUES (?, ?)", params: [.text(cid), .text(ucid)]
        )
        let txid = String(repeating: "0e", count: 32)
        try service.spliceRepo.recordEvent(negotiated(txid))
        XCTAssertEqual(try service.spliceRepo.getPendingSpliceTxid(), txid)

        try legacyRow()
        try legacyRow()
        try service.spliceRepo.recordEvent(negotiated(String(repeating: "0f", count: 32)))
        XCTAssertEqual(try service.spliceRepo.getPendingSpliceTxid(), txid, "ambiguous legacy rows stay unassigned")
    }

    func testIncompleteIdentityRecordsNothing() throws {
        XCTAssertThrowsError(try begin(channelId: ""))
        XCTAssertFalse(try service.spliceRepo.hasPendingSplice())
    }

    func testOperationIdentityFailureRollsBackThePaymentToo() throws {
        try service.rawSQL.execute("DROP TABLE splice_operations")
        XCTAssertThrowsError(try begin())
        XCTAssertTrue(try service.rawSQL.query("SELECT 1 FROM payments").isEmpty)
    }

    func testDuplicateTxidRowsAreNeverReportedPending() throws {
        let id = try begin()
        try service.spliceRepo.recordEvent(negotiated(newFunding))
        try service.rawSQL.execute(
            "INSERT INTO payments (payment_type, direction, amount_msat, status, txid) VALUES ('splice_in', 'received', 1, 'pending', ?)",
            params: [.text(newFunding)]
        )
        XCTAssertEqual(try row(id).txid, newFunding)
        XCTAssertFalse(try service.spliceRepo.isPendingSplice(txid: newFunding))
    }

    func testConfirmationPollingCannotBypassTheSpliceCompletionGuard() throws {
        let id = try begin()
        try service.spliceRepo.recordEvent(negotiated(newFunding))
        try service.paymentRepo.updateConfirmations(paymentId: id, txBlockHeight: 100, currentBlockHeight: 110)
        let pending = try XCTUnwrap(service.paymentRepo.getPayment(byId: id))
        XCTAssertEqual(pending.status, "pending")
        XCTAssertEqual(pending.confirmationProgress.label, "Waiting for channel lock")
        XCTAssertFalse(try service.spliceRepo.canCompleteConfirmedSplice(txid: newFunding) { _, _ in nil })
        try service.spliceRepo.recordEvent(ready(eventFunding: newFunding))
        XCTAssertTrue(service.spliceRepo.completeSplice(txid: newFunding))
        try service.paymentRepo.updateConfirmations(paymentId: id, txBlockHeight: 100, currentBlockHeight: 111)
        XCTAssertEqual(try row(id).status, "completed")
    }

    func testReadyRecoversAReplacementRecordedWhileTheChannelListingWasUnavailable() throws {
        let id = try begin()
        try service.spliceRepo.recordEvent(negotiated(newFunding))
        let replacement = String(repeating: "0c", count: 32)
        try service.spliceRepo.recordEvent(negotiated(replacement))
        XCTAssertEqual(try row(id).txid, newFunding)
        XCTAssertFalse(try service.spliceRepo.isLspSplice(txid: replacement))
        let locked = SpliceEventReceipt(
            kind: .ready,
            userChannelId: ucid,
            channelId: cid,
            identityTxid: replacement,
            funding: OutPoint(txid: replacement, vout: 1),
            liveFundingTxid: replacement
        )
        try service.spliceRepo.recordEvent(locked)
        XCTAssertEqual(try row(id).txid, replacement)
        XCTAssertTrue(try service.spliceRepo.canCompleteConfirmedSplice(txid: replacement) { _, _ in nil })
    }

    func testOneConfirmationCannotCompleteBeforeTheExactFundingLocks() throws {
        let id = try begin()
        try service.spliceRepo.recordEvent(negotiated(newFunding))
        try service.rawSQL.execute("UPDATE payments SET confirmations = 1 WHERE id = ?", params: [.integer(id)])
        XCTAssertFalse(try service.spliceRepo.canCompleteConfirmedSplice(txid: newFunding) { _, _ in nil })
        XCTAssertFalse(
            try service.spliceRepo.canCompleteConfirmedSplice(txid: newFunding) { _, _ in (self.oldFunding, 1) }
        )
        XCTAssertFalse(
            try service.spliceRepo.canCompleteConfirmedSplice(txid: newFunding) { _, _ in (self.newFunding, 0) }
        )
        XCTAssertTrue(try service.spliceRepo.canCompleteConfirmedSplice(txid: newFunding) { userId, channelId in
            XCTAssertEqual(userId, self.ucid)
            XCTAssertEqual(channelId, self.cid)
            return (self.newFunding, 1)
        })
        XCTAssertEqual(try row(id).status, "pending", "the guard does not mutate history")
        try service.spliceRepo.recordEvent(ready(eventFunding: oldFunding))
        XCTAssertFalse(try service.spliceRepo.canCompleteConfirmedSplice(txid: newFunding) { _, _ in nil })
        try service.spliceRepo.recordEvent(ready(eventFunding: newFunding))
        XCTAssertTrue(try service.spliceRepo.canCompleteConfirmedSplice(txid: newFunding) { _, _ in nil },
                      "a durable ready receipt survives restart and an absent channel listing")
    }

    func testOnlyAnExplicitCloseOfThisChannelPermitsConfirmedSpliceRecovery() throws {
        try begin()
        try service.spliceRepo.recordEvent(negotiated(newFunding))
        let other = Event.channelClosed(channelId: "other", userChannelId: ucid, counterpartyNodeId: "lsp", reason: nil)
        XCTAssertTrue(SpliceEventAcknowledgement.backgroundMayAcknowledge(other, db: backgroundDB) { [] })
        XCTAssertFalse(try service.spliceRepo.canCompleteConfirmedSplice(txid: newFunding) { _, _ in nil })
        let closed = Event.channelClosed(channelId: cid, userChannelId: ucid, counterpartyNodeId: "lsp", reason: nil)
        XCTAssertTrue(SpliceEventAcknowledgement.backgroundMayAcknowledge(closed, db: backgroundDB) { [] })
        XCTAssertTrue(try service.spliceRepo.canCompleteConfirmedSplice(txid: newFunding) { _, _ in nil })
        XCTAssertFalse(try service.spliceRepo.canCompleteConfirmedSplice(txid: oldFunding) { _, _ in nil })
        let boundCloses = try service.rawSQL.query(
            "SELECT 1 FROM splice_events WHERE event_type = 'closed' AND payment_row_id IS NOT NULL"
        )
        XCTAssertTrue(boundCloses.isEmpty, "a close receipt must never bind an unrelated funding transaction")
    }

    func testACloseBookedBeforeThisVersionAlsoPermitsConfirmedSpliceRecovery() throws {
        try begin()
        try service.spliceRepo.recordEvent(negotiated(newFunding))
        // An earlier version booked the close once its transaction was found, and wrote no receipt.
        func bookClose(_ paymentId: String) throws {
            try service.rawSQL.execute(
                """
                INSERT INTO payments (payment_id, payment_type, direction, amount_msat, status)
                VALUES (?, 'channel_close', 'received', 0, 'completed')
                """,
                params: [.text(paymentId)]
            )
        }
        try bookClose("close-other")
        XCTAssertFalse(try service.spliceRepo.channelExplicitlyClosed(forSplice: newFunding))
        XCTAssertFalse(try service.spliceRepo.canCompleteConfirmedSplice(txid: newFunding) { _, _ in nil })
        try bookClose("close-\(ucid)")
        XCTAssertTrue(try service.spliceRepo.channelExplicitlyClosed(forSplice: newFunding))
        XCTAssertTrue(try service.spliceRepo.canCompleteConfirmedSplice(txid: newFunding) { _, _ in nil })
        XCTAssertFalse(try service.spliceRepo.channelExplicitlyClosed(forSplice: oldFunding))
    }

    func testUnreadableActivationEvidenceDoesNotPermitCompletionOrCloseAcknowledgement() throws {
        try begin()
        try service.spliceRepo.recordEvent(negotiated(newFunding))
        try service.rawSQL.execute("DROP TABLE splice_events")
        XCTAssertThrowsError(
            try service.spliceRepo.canCompleteConfirmedSplice(txid: newFunding) { _, _ in (self.newFunding, 1) }
        )
        let missing = SQLitePaymentDatabase(dbPath: dataDir.appendingPathComponent("missing/none.db").path)
        let closed = Event.channelClosed(channelId: cid, userChannelId: ucid, counterpartyNodeId: "lsp", reason: nil)
        XCTAssertFalse(SpliceEventAcknowledgement.backgroundMayAcknowledge(closed, db: missing) { [] })
    }

    func testReplacementKeepsTheSameMoveAndKnownAliasesCannotRollItBack() throws {
        let id = try begin(selfSend: true)
        try service.spliceRepo.recordEvent(negotiated(newFunding))
        let replacement = String(repeating: "0c", count: 32)
        let receipt = SpliceEventReceipt(
            kind: .negotiated, userChannelId: ucid, channelId: cid, identityTxid: replacement,
            funding: OutPoint(txid: replacement, vout: 2), liveFundingTxid: oldFunding
        )
        XCTAssertTrue(backgroundDB.recordSpliceEvent(receipt, lspSplice: false))
        XCTAssertEqual(try row(id).txid, replacement)
        try service.paymentRepo.updateConfirmations(
            paymentId: id,
            txBlockHeight: 100,
            currentBlockHeight: 110,
            expectedTxid: newFunding
        )
        XCTAssertEqual(try service.paymentRepo.getPayment(byId: id)?.confirmations, 0,
                       "an explorer response for the replaced transaction cannot update its successor")
        XCTAssertEqual(try service.rawSQL.query("SELECT COUNT(*) FROM payments").first?.int64(0), 1)
        let amounts = try service.rawSQL.query("SELECT amount_msat FROM payments WHERE id = ?", params: [.integer(id)])
        XCTAssertEqual(amounts.first?.int64(0), 50_000_000)
        XCTAssertEqual(try service.spliceRepo.isSelfSendSplice(txid: replacement), true)
        try service.spliceRepo.recordEvent(negotiated(newFunding))
        XCTAssertEqual(try row(id).txid, replacement, "old negotiated aliases are not a fresh replacement")
        XCTAssertTrue(try service.spliceRepo.canCompleteConfirmedSplice(txid: replacement) { _, _ in (replacement, 2) })
        // A first ready event is authoritative if the original candidate won the race.
        try service.spliceRepo.recordEvent(ready(eventFunding: newFunding))
        XCTAssertEqual(try row(id).txid, newFunding)
        XCTAssertTrue(try service.spliceRepo.canCompleteConfirmedSplice(txid: newFunding) { _, _ in nil })
        XCTAssertTrue(backgroundDB.recordSpliceEvent(receipt, lspSplice: false))
        XCTAssertEqual(try row(id).txid, newFunding)
    }

    func testReplacementRequiresTheExactOperationBaseAndNoCompetingMove() throws {
        let id = try begin()
        try service.spliceRepo.recordEvent(negotiated(newFunding))
        func candidate(_ byte: String, base: String?) -> SpliceEventReceipt {
            let tx = String(repeating: byte, count: 32)
            return SpliceEventReceipt(
                kind: .negotiated,
                userChannelId: ucid,
                channelId: cid,
                identityTxid: tx,
                funding: OutPoint(txid: tx, vout: 0),
                liveFundingTxid: base
            )
        }
        try service.spliceRepo.recordEvent(candidate("0c", base: nil))
        try service.spliceRepo.recordEvent(candidate("0d", base: "wrong-base"))
        XCTAssertEqual(try row(id).txid, newFunding)
        try service.spliceRepo.recordEvent(candidate("0e", base: oldFunding), lspSplice: true)
        XCTAssertEqual(try row(id).txid, newFunding)
        let other = try begin()
        try service.spliceRepo.recordEvent(candidate("0f", base: oldFunding))
        XCTAssertEqual(try row(id).txid, newFunding, "never guess between two operations")
        XCTAssertNotEqual(try row(other).txid, newFunding)
    }

    // MARK: - Background writer

    private var backgroundDB: SQLitePaymentDatabase {
        SQLitePaymentDatabase(dbPath: dataDir.appendingPathComponent(DatabaseService.dbFilename).path)
    }

    // MARK: - The LSP's splice (#476)

    private func isLsp(_ txid: String) throws -> Bool {
        try service.spliceRepo.isLspSplice(txid: txid)
    }

    func testTheLspsSpliceIsKeptFromAMoveWaitingForItsTransaction() throws {
        let leftover = try begin()
        XCTAssertEqual(try service.spliceRepo.recordEvent(negotiated(newFunding), lspSplice: true), .negotiated)
        XCTAssertNil(try row(leftover).txid)
        XCTAssertTrue(try isLsp(newFunding))
        XCTAssertTrue(try service.spliceRepo.hasPendingLspSplice())

        XCTAssertEqual(try service.spliceRepo.recordEvent(ready(eventFunding: newFunding)), .locked)
        XCTAssertNil(try row(leftover).txid, "the ready on its funding cannot claim the Move either")
        XCTAssertFalse(try service.spliceRepo.hasPendingLspSplice())
        XCTAssertEqual(try service.rawSQL.query("SELECT COUNT(*) FROM payments").first?.int64(0), 1)
    }

    func testOnceTheLspsSpliceLocksTheLiveFundingDoesNotBindItToALeftoverMove() throws {
        let expired = try begin()
        try ageOut(expired)
        _ = try service.spliceRepo.hasPendingSplice()
        try service.spliceRepo.recordEvent(negotiated(newFunding), lspSplice: true)
        try service.spliceRepo.recordEvent(ready(eventFunding: newFunding))
        let locked = newFunding
        try service.spliceRepo.recoverUnboundNegotiations { _, _ in (txid: locked, vout: 1) }
        XCTAssertEqual(try row(expired).status, "expired")
        XCTAssertNil(try row(expired).txid)
        XCTAssertFalse(try service.spliceRepo.hasPendingSplice())
    }

    func testOnceTheLspsSpliceLocksAPendingLeftoverRecordedInTheBackgroundStaysWithoutIt() throws {
        let pending = try begin()
        XCTAssertTrue(backgroundDB.recordSpliceEvent(negotiated(newFunding), lspSplice: true))
        XCTAssertTrue(backgroundDB.recordSpliceEvent(ready(eventFunding: newFunding), lspSplice: true))
        let locked = newFunding
        try service.spliceRepo.recoverUnboundNegotiations { _, _ in (txid: locked, vout: 1) }
        XCTAssertNil(try row(pending).txid)
        XCTAssertNil(try service.spliceRepo.getPendingSpliceTxid())
    }

    func testAnExpiredMoveIsKeptFromTheLspsSpliceToo() throws {
        let leftover = try begin()
        try ageOut(leftover)
        _ = try service.spliceRepo.hasPendingSplice()
        XCTAssertEqual(try row(leftover).status, "expired")
        XCTAssertEqual(try service.spliceRepo.recordEvent(negotiated(newFunding), lspSplice: true), .negotiated)
        XCTAssertEqual(try row(leftover).status, "expired")
        XCTAssertNil(try row(leftover).txid)
    }

    func testWithoutThePushAMoveWaitingForItsTransactionStillTakesTheNegotiation() throws {
        let move = try begin()
        XCTAssertNil(try service.spliceRepo.recordEvent(negotiated(newFunding)))
        XCTAssertEqual(try row(move).txid, newFunding)
        XCTAssertFalse(try isLsp(newFunding))
    }

    func testANegotiationNothingClaimsIsTheLspsWhenNoMoveIsWaiting() throws {
        XCTAssertEqual(try service.spliceRepo.recordEvent(negotiated(newFunding)), .negotiated)
        XCTAssertTrue(try isLsp(newFunding))
        XCTAssertEqual(try service.rawSQL.query("SELECT COUNT(*) FROM payments").first?.int64(0), 0)
        XCTAssertNil(try service.spliceRepo.recordEvent(negotiated(newFunding)), "a replay changes nothing")
    }

    func testAMoveLeftAmbiguousIsNotTakenForTheLsps() throws {
        let first = try begin(), second = try begin()
        try ageOut(first)
        try ageOut(second)
        _ = try service.spliceRepo.hasPendingSplice()
        XCTAssertNil(try service.spliceRepo.recordEvent(negotiated(newFunding)))
        XCTAssertFalse(try isLsp(newFunding))
        XCTAssertNil(try service.spliceRepo.recordEvent(negotiated(newFunding), lspSplice: true), "nor on a replay")
        XCTAssertFalse(try isLsp(newFunding))
        XCTAssertTrue(backgroundDB.recordSpliceEvent(negotiated(newFunding), lspSplice: true))
        XCTAssertFalse(try isLsp(newFunding))
    }

    func testTheUsersOwnTransactionIsStillRecognisedWithinThePushWindow() throws {
        let move = try begin()
        try service.spliceRepo.recordEvent(negotiated(newFunding))
        XCTAssertEqual(try row(move).txid, newFunding)
        XCTAssertNil(try service.spliceRepo.recordEvent(ready(eventFunding: newFunding), lspSplice: true))
        XCTAssertFalse(try isLsp(newFunding))
        let captured = try service.rawSQL.query(
            "SELECT payment_row_id FROM splice_events WHERE event_type = 'ready'"
        )
        XCTAssertEqual(captured.first?.optInt64(0), move)
    }

    func testTheReadyOfAKnownLspSpliceCannotClaimALaterMove() throws {
        XCTAssertEqual(try service.spliceRepo.recordEvent(negotiated(newFunding)), .negotiated)
        let move = try begin()
        XCTAssertEqual(try service.spliceRepo.recordEvent(ready(eventFunding: newFunding)), .locked)
        XCTAssertNil(try row(move).txid)
    }

    func testANegotiatedLspSpliceHoldsTheRepairForADay() throws {
        let now = Date()
        try service.spliceRepo.recordEvent(negotiated(newFunding), lspSplice: true, now: now.addingTimeInterval(-3600))
        XCTAssertTrue(try service.spliceRepo.hasPendingLspSplice(now: now))
        XCTAssertFalse(try service.spliceRepo.hasPendingLspSplice(now: now.addingTimeInterval(24 * 3600)))
        XCTAssertTrue(DatabaseSpliceStatusAdapter(databaseService: service).hasPendingSplice())
    }

    func testBackgroundKeepsTheLspsSpliceFromAMoveWaitingForItsTransaction() throws {
        let leftover = try begin()
        XCTAssertTrue(backgroundDB.recordSpliceEvent(negotiated(newFunding), lspSplice: true))
        XCTAssertNil(try row(leftover).txid)
        XCTAssertTrue(try isLsp(newFunding))
        XCTAssertTrue(backgroundDB.recordSpliceEvent(ready(eventFunding: newFunding), lspSplice: false))
        XCTAssertFalse(try service.spliceRepo.hasPendingLspSplice())
        XCTAssertNil(try row(leftover).txid)
    }

    // MARK: - A splice-out negotiated inside the push window

    func testTheUsersOwnSpliceOutInsideThePushWindowIsItsOwnOnceTheChannelIsReadySmaller() throws {
        let move = try begin(.spliceOut)
        XCTAssertEqual(
            try service.spliceRepo.recordEvent(negotiated(newFunding, valueSats: 100_000), lspSplice: true),
            .negotiated
        )
        XCTAssertNil(try row(move).txid, "the negotiation alone cannot tell it from the LSP's")

        XCTAssertEqual(
            try service.spliceRepo.recordEvent(ready(eventFunding: newFunding, valueSats: 49_000), lspSplice: true),
            .wasSpliceOut
        )
        XCTAssertEqual(try row(move).status, "pending")
        XCTAssertEqual(try row(move).txid, newFunding)
        XCTAssertTrue(try service.spliceRepo.isPendingSplice(txid: newFunding))
        XCTAssertFalse(try isLsp(newFunding))
        XCTAssertFalse(try service.spliceRepo.hasPendingLspSplice())
        XCTAssertNil(
            try service.spliceRepo.recordEvent(ready(eventFunding: newFunding, valueSats: 49_000), lspSplice: true),
            "a replay changes nothing"
        )
    }

    func testTheBackgroundGivesAnExpiredSpliceOutItsSpliceBackTheSameWay() throws {
        let move = try begin(.spliceOut)
        try ageOut(move)
        _ = try service.spliceRepo.hasPendingSplice()
        XCTAssertEqual(try row(move).status, "expired")
        XCTAssertTrue(backgroundDB.recordSpliceEvent(negotiated(newFunding, valueSats: 100_000), lspSplice: true))
        XCTAssertTrue(try isLsp(newFunding))
        XCTAssertTrue(
            backgroundDB.recordSpliceEvent(ready(eventFunding: newFunding, valueSats: 49_000), lspSplice: true)
        )
        XCTAssertEqual(try row(move).status, "pending")
        XCTAssertEqual(try row(move).txid, newFunding)
        XCTAssertFalse(try isLsp(newFunding))
    }

    func testTheSpliceOutGetsItsSpliceBackWhenTheReadyEventComesAfterTheWindow() throws {
        let move = try begin(.spliceOut)
        try service.spliceRepo.recordEvent(negotiated(newFunding, valueSats: 100_000), lspSplice: true)
        XCTAssertEqual(
            try service.spliceRepo.recordEvent(ready(eventFunding: newFunding, valueSats: 49_000)), .wasSpliceOut
        )
        XCTAssertEqual(try row(move).txid, newFunding)
        XCTAssertFalse(try isLsp(newFunding))
        let captured = try service.rawSQL.query("SELECT payment_row_id FROM splice_events ORDER BY rowid")
        XCTAssertEqual(captured.map { $0.optInt64(0) }, [move, move], "both events are the splice-out's")
    }

    func testASpliceOutWaitingOnTheLspsSpliceDoesNotExpireAndStillHoldsTheCloseBack() throws {
        let move = try begin(.spliceOut)
        try service.spliceRepo.recordEvent(negotiated(newFunding, valueSats: 100_000), lspSplice: true)
        try ageOut(move)
        XCTAssertTrue(try service.spliceRepo.hasPendingSplice())
        XCTAssertEqual(try row(move).status, "pending")
        XCTAssertTrue(try service.spliceRepo.moveSpends(userChannelId: ucid, fundingTxid: oldFunding))

        try service.spliceRepo.recordEvent(ready(eventFunding: newFunding, valueSats: 49_000))
        XCTAssertEqual(try row(move).txid, newFunding)
        XCTAssertTrue(try service.spliceRepo.moveSpends(userChannelId: ucid, fundingTxid: oldFunding))
    }

    func testAMoveWaitingOnTheLspsSpliceExpiresOnceThatSpliceLocks() throws {
        let move = try begin(.spliceOut)
        try service.spliceRepo.recordEvent(negotiated(newFunding, valueSats: 100_000), lspSplice: true)
        try service.spliceRepo.recordEvent(ready(eventFunding: newFunding, valueSats: 100_000))
        try ageOut(move)
        XCTAssertFalse(try service.spliceRepo.hasPendingSplice())
        XCTAssertEqual(try row(move).status, "expired")
    }

    func testAMoveWaitsOnTheLspsSpliceNoLongerThanThatSpliceHoldsTheRepair() throws {
        let move = try begin(.spliceOut)
        let dayAgo = Date().addingTimeInterval(-TimeInterval(SpliceEventRecorder.lspSplicePendingMaxAgeSecs) - 60)
        try service.spliceRepo.recordEvent(negotiated(newFunding, valueSats: 100_000), lspSplice: true, now: dayAgo)
        try ageOut(move)
        XCTAssertFalse(try service.spliceRepo.hasPendingSplice())
        XCTAssertEqual(try row(move).status, "expired")
    }

    func testALaterLspSpliceNamingTheSameMoveDoesNotRestartItsDay() throws {
        // An RBF of the LSP's splice, or a new one, names the same Move again with a new txid. An
        // older LSP splice that named no Move does not count.
        let now = Date()
        let earlier = String(repeating: "0d", count: 32)
        try service.spliceRepo.recordEvent(
            negotiated(earlier), lspSplice: true, now: now.addingTimeInterval(-3 * 86400)
        )
        try service.spliceRepo.recordEvent(
            ready(eventFunding: earlier), now: now.addingTimeInterval(-2 * 86400)
        )
        let move = try begin(.spliceOut)
        let rbf = String(repeating: "0c", count: 32)
        try service.spliceRepo.recordEvent(
            negotiated(newFunding, valueSats: 100_000), lspSplice: true, now: now.addingTimeInterval(-7200)
        )
        try service.spliceRepo.recordEvent(
            negotiated(rbf, valueSats: 100_000), lspSplice: true, now: now.addingTimeInterval(-3600)
        )
        try ageOut(move)
        XCTAssertTrue(try service.spliceRepo.hasPendingSplice())
        XCTAssertEqual(try row(move).status, "pending")

        let dayAgo = TimeInterval(SpliceEventRecorder.lspSplicePendingMaxAgeSecs) + 60
        try service.rawSQL.execute(
            "UPDATE lsp_splices SET created_at = created_at - ? WHERE txid = ?",
            params: [.integer(Int64(dayAgo)), .text(newFunding)]
        )
        XCTAssertFalse(try service.spliceRepo.hasPendingSplice())
        XCTAssertEqual(try row(move).status, "expired", "the day counts from the first LSP splice that named it")
        XCTAssertFalse(try service.spliceRepo.moveSpends(userChannelId: ucid, fundingTxid: oldFunding))
    }

    func testWithTwoMovesWaitingNeitherIsKeptFromExpiring() throws {
        let first = try begin(.spliceOut)
        let second = try begin(.spliceOut)
        try service.spliceRepo.recordEvent(negotiated(newFunding, valueSats: 100_000), lspSplice: true)
        try ageOut(first)
        try ageOut(second)
        XCTAssertFalse(try service.spliceRepo.hasPendingSplice())
        XCTAssertEqual(try row(first).status, "expired", "two waiting, so the LSP's splice names neither")
        XCTAssertEqual(try row(second).status, "expired")
        XCTAssertFalse(try service.spliceRepo.moveSpends(userChannelId: ucid, fundingTxid: oldFunding))
    }

    func testAnExpiredSpliceOutTheLspsSpliceNamesStillHoldsTheCloseBackUntilThatSpliceLocks() throws {
        let move = try begin(.spliceOut)
        try ageOut(move)
        _ = try service.spliceRepo.hasPendingSplice()
        XCTAssertEqual(try row(move).status, "expired")
        XCTAssertFalse(try service.spliceRepo.moveSpends(userChannelId: ucid, fundingTxid: oldFunding))

        try service.spliceRepo.recordEvent(negotiated(newFunding, valueSats: 100_000), lspSplice: true)
        XCTAssertTrue(try service.spliceRepo.moveSpends(userChannelId: ucid, fundingTxid: oldFunding))
        try service.spliceRepo.recordEvent(ready(eventFunding: newFunding, valueSats: 100_000))
        XCTAssertFalse(try service.spliceRepo.moveSpends(userChannelId: ucid, fundingTxid: oldFunding))
    }

    func testASpliceInTheLspsSpliceNamesIsKeptUntilThatSpliceLocks() throws {
        // A sweep spends the funding output too, so it holds the close back the same way; the ready
        // event cannot give it the splice, since the LSP's grows the channel as well.
        let move = try begin(.spliceIn)
        try service.spliceRepo.recordEvent(negotiated(newFunding, valueSats: 100_000), lspSplice: true)
        try ageOut(move)
        XCTAssertTrue(try service.spliceRepo.hasPendingSplice())
        XCTAssertTrue(try service.spliceRepo.moveSpends(userChannelId: ucid, fundingTxid: oldFunding))
        XCTAssertEqual(
            try service.spliceRepo.recordEvent(ready(eventFunding: newFunding, valueSats: 150_000)), .locked
        )
        XCTAssertFalse(try service.spliceRepo.hasPendingSplice())
        XCTAssertEqual(try row(move).status, "expired")
    }

    func testAChannelNoSmallerAtTheReadyEventKeepsTheSpliceTheLsps() throws {
        let move = try begin(.spliceOut)
        try service.spliceRepo.recordEvent(negotiated(newFunding, valueSats: 100_000), lspSplice: true)
        XCTAssertEqual(
            try service.spliceRepo.recordEvent(ready(eventFunding: newFunding, valueSats: 100_000)), .locked
        )
        XCTAssertNil(try row(move).txid)
    }

    func testAChannelNotListedAtTheReadyEventKeepsTheSpliceTheLsps() throws {
        let move = try begin(.spliceOut)
        try service.spliceRepo.recordEvent(negotiated(newFunding, valueSats: 100_000), lspSplice: true)
        XCTAssertEqual(try service.spliceRepo.recordEvent(ready(eventFunding: newFunding)), .locked)
        XCTAssertNil(try row(move).txid)
    }

    func testTheLspsSpliceInsideThePushWindowIsNotGivenToALeftoverSpliceOut() throws {
        let leftover = try begin(.spliceOut)
        try service.spliceRepo.recordEvent(negotiated(newFunding, valueSats: 100_000), lspSplice: true)
        XCTAssertEqual(
            try service.spliceRepo.recordEvent(ready(eventFunding: newFunding, valueSats: 150_000), lspSplice: true),
            .locked
        )
        XCTAssertNil(try row(leftover).txid)
        XCTAssertTrue(try isLsp(newFunding))
    }

    func testASpliceInWaitingIsNotGivenTheSpliceSinceTheLspsGrowsTheChannelToo() throws {
        let into = try begin(.spliceIn)
        try service.spliceRepo.recordEvent(negotiated(newFunding, valueSats: 100_000), lspSplice: true)
        XCTAssertEqual(
            try service.spliceRepo.recordEvent(ready(eventFunding: newFunding, valueSats: 49_000)), .locked
        )
        XCTAssertNil(try row(into).txid)
    }

    func testTwoSpliceOutsWaitingAreNotGivenTheSplice() throws {
        let first = try begin(.spliceOut), second = try begin(.spliceOut)
        try service.spliceRepo.recordEvent(negotiated(newFunding, valueSats: 100_000), lspSplice: true)
        XCTAssertEqual(
            try service.spliceRepo.recordEvent(ready(eventFunding: newFunding, valueSats: 49_000)), .locked
        )
        XCTAssertNil(try row(first).txid)
        XCTAssertNil(try row(second).txid)
    }

    func testAFailureLeavesAMoveTheLspsSpliceNamedAndAFailedOneIsNotGivenTheSplice() throws {
        let move = try begin(.spliceOut)
        try service.spliceRepo.recordEvent(negotiated(newFunding, valueSats: 100_000), lspSplice: true)
        XCTAssertTrue(service.spliceRepo.failPendingSplice(rowId: move))
        XCTAssertEqual(try row(move).status, "pending", "a negotiation was recorded for it, so the failure is not its")
        try service.rawSQL.execute("UPDATE payments SET status = 'failed' WHERE id = ?", params: [.integer(move)])
        XCTAssertEqual(
            try service.spliceRepo.recordEvent(ready(eventFunding: newFunding, valueSats: 49_000)), .locked
        )
        XCTAssertEqual(try row(move).status, "failed")
        XCTAssertTrue(try isLsp(newFunding))
    }

    func testWithoutTheValueBeforeTheSpliceStaysTheLsps() throws {
        let move = try begin(.spliceOut)
        try service.spliceRepo.recordEvent(negotiated(newFunding), lspSplice: true)
        XCTAssertEqual(
            try service.spliceRepo.recordEvent(ready(eventFunding: newFunding, valueSats: 49_000)), .locked
        )
        XCTAssertNil(try row(move).txid)
    }

    private func channel(funding: String, valueSats: UInt64) -> ChannelDetails {
        ChannelDetails(
            channelId: cid,
            counterparty: ChannelCounterparty(
                nodeId: "lsp",
                features: InitFeatures.fromBytes(bytes: Data()),
                unspendablePunishmentReserve: 1_000,
                forwardingInfo: CounterpartyForwardingInfo(
                    feeBaseMsat: 1_000,
                    feeProportionalMillionths: 0,
                    cltvExpiryDelta: 144
                ),
                outboundHtlcMinimumMsat: 1_000,
                outboundHtlcMaximumMsat: 200_000_000
            ),
            fundingTxo: OutPoint(txid: funding, vout: 0),
            fundingRedeemScript: nil,
            shortChannelId: nil,
            outboundScidAlias: nil,
            inboundScidAlias: nil,
            channelValueSats: valueSats,
            unspendablePunishmentReserve: 1_000,
            userChannelId: ucid,
            feerateSatPer1000Weight: 253,
            outboundCapacityMsat: 50_000_000,
            inboundCapacityMsat: 50_000_000,
            confirmationsRequired: 1,
            confirmations: 6,
            isOutbound: false,
            isChannelReady: true,
            isUsable: true,
            isAnnounced: false,
            cltvExpiryDelta: 144,
            nextOutboundHtlcLimitMsat: 50_000_000,
            nextOutboundHtlcMinimumMsat: 1_000,
            nextSpliceOutMaximumSat: 0,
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
            channelShutdownState: nil,
            reserveType: nil,
            channelType: nil,
            pendingInboundHtlcs: [],
            pendingOutboundHtlcs: [],
            currentDustExposureMsat: nil
        )
    }

    func testTheReceiptReadsTheValueBeforeANegotiationAndOnTheFundingOfAReadyEvent() {
        let before = [channel(funding: oldFunding, valueSats: 100_000)]
        let after = [channel(funding: newFunding, valueSats: 49_000)]
        func receipt(_ kind: SpliceEventReceipt.Kind, _ channels: [ChannelDetails]) -> SpliceEventReceipt {
            SpliceEventReceipt(
                kind: kind, userChannelId: ucid, channelId: cid, identityTxid: newFunding,
                funding: OutPoint(txid: newFunding, vout: 0), channels: channels
            )
        }
        XCTAssertEqual(receipt(.negotiated, before).channelValueSats, 100_000)
        XCTAssertNil(receipt(.negotiated, after).channelValueSats, "already locked: the value before is gone")
        XCTAssertEqual(receipt(.ready, after).channelValueSats, 49_000)
        XCTAssertNil(receipt(.ready, before).channelValueSats)
        XCTAssertNil(receipt(.ready, before + after).channelValueSats, "two listings with one identity")
        XCTAssertNil(receipt(.negotiated, []).channelValueSats)
    }

    func testOneRuleSaysWhenASpliceIsExpectedToBeTheLsps() {
        let suite = "SpliceOwnershipTests-\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: suite)
        defer { defaults?.removePersistentDomain(forName: suite) }
        let pushed = Date(timeIntervalSince1970: 5_000)
        let inWindow = pushed.addingTimeInterval(60)
        XCTAssertFalse(SpliceOwnership.expectsLspSplice(defaults, at: inWindow))
        XCTAssertTrue(SpliceOwnership.expectsLspSplice(defaults, handlingSplicePush: true, at: inWindow))
        LspSpliceExpectation.note(defaults, at: pushed)
        XCTAssertTrue(SpliceOwnership.expectsLspSplice(defaults, at: inWindow))
        XCTAssertFalse(SpliceOwnership.expectsLspSplice(defaults, moveInFlight: true, at: inWindow))
        XCTAssertFalse(
            SpliceOwnership.expectsLspSplice(defaults, handlingSplicePush: true, moveInFlight: true, at: inWindow)
        )
        XCTAssertFalse(SpliceOwnership.expectsLspSplice(defaults, at: pushed.addingTimeInterval(600)))
    }

    private func recreateLspSplicesWithoutTheNewColumns() throws {
        try service.rawSQL.execute("DROP TABLE lsp_splices")
        try service.rawSQL.execute(
            """
            CREATE TABLE lsp_splices (
                txid TEXT PRIMARY KEY, user_channel_id TEXT NOT NULL, channel_id TEXT NOT NULL,
                status TEXT NOT NULL, created_at INTEGER NOT NULL, locked_at INTEGER
            )
            """
        )
    }

    func testBothWritersAddTheNewColumnsToAnLspSplicesTableMadeWithoutThem() throws {
        let move = try begin(.spliceOut)
        try recreateLspSplicesWithoutTheNewColumns()
        XCTAssertTrue(backgroundDB.recordSpliceEvent(negotiated(newFunding, valueSats: 100_000), lspSplice: true))
        let saved = try service.rawSQL.query("SELECT move_row_id, value_before_sats FROM lsp_splices")
        XCTAssertEqual(saved.first?.optInt64(0), move)
        XCTAssertEqual(saved.first?.optInt64(1), 100_000)

        try recreateLspSplicesWithoutTheNewColumns()
        service = nil
        service = try DatabaseService(dataDir: dataDir)
        let next = String(repeating: "0c", count: 32)
        XCTAssertEqual(try service.spliceRepo.recordEvent(negotiated(next), lspSplice: true), .negotiated)
        XCTAssertEqual(
            try service.rawSQL.query("SELECT move_row_id FROM lsp_splices").first?.optInt64(0), move
        )
    }

    func testThePushWindowStartsAtThePushAndLastsTenMinutes() {
        XCTAssertFalse(LspSpliceExpectation.expectedWithin(pushedAt: 0, now: 100))
        XCTAssertTrue(LspSpliceExpectation.expectedWithin(pushedAt: 1_000, now: 1_000))
        XCTAssertTrue(LspSpliceExpectation.expectedWithin(pushedAt: 1_000, now: 1_599))
        XCTAssertFalse(LspSpliceExpectation.expectedWithin(pushedAt: 1_000, now: 1_600))
        XCTAssertFalse(LspSpliceExpectation.expectedWithin(pushedAt: 1_000, now: 999), "clock set back")

        let suite = "LspSpliceExpectationTests-\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: suite)
        defer { defaults?.removePersistentDomain(forName: suite) }
        let pushed = Date(timeIntervalSince1970: 5_000)
        XCTAssertFalse(LspSpliceExpectation.isExpected(defaults, at: pushed))
        LspSpliceExpectation.note(defaults, at: pushed)
        XCTAssertTrue(LspSpliceExpectation.isExpected(defaults, at: pushed.addingTimeInterval(60)))
        XCTAssertFalse(LspSpliceExpectation.isExpected(defaults, at: pushed.addingTimeInterval(600)))
    }

    func testOnlyTheLspsSplicePushIsNoted() {
        XCTAssertTrue(LspSpliceExpectation.isSplicePush(["stability": ["direction": "lsp_splice_in"]]))
        XCTAssertTrue(LspSpliceExpectation.isSplicePush(["stability": #"{"direction":"lsp_splice_in"}"#]))
        XCTAssertFalse(LspSpliceExpectation.isSplicePush(["stability": ["direction": "lsp_to_user"]]))
        XCTAssertFalse(LspSpliceExpectation.isSplicePush(["stability": "not json"]))
        XCTAssertFalse(LspSpliceExpectation.isSplicePush([:]))
    }

    func testBackgroundCommitsNegotiatedAndReadyBeforeAcknowledging() throws {
        let id = try begin()
        XCTAssertTrue(backgroundDB.recordSpliceEvent(ready(eventFunding: nil), lspSplice: false))
        XCTAssertTrue(backgroundDB.recordSpliceEvent(negotiated(newFunding), lspSplice: false))
        XCTAssertTrue(backgroundDB.recordSpliceEvent(negotiated(newFunding), lspSplice: false))

        XCTAssertEqual(try row(id).txid, newFunding)
        XCTAssertEqual(try eventCount(), 2)
    }

    func testBackgroundReclaimsASelfSendDepositForTheSpliceRow() throws {
        // The websocket recorded a splice-out to our own address as a deposit first (#316).
        _ = try service.paymentRepo.recordPayment(
            paymentId: "deposit", paymentType: "onchain", direction: "received", amountMsat: 1000,
            amountUSD: nil, btcPrice: nil, counterparty: nil, status: "pending", txid: newFunding
        )
        let id = try begin(selfSend: true)
        XCTAssertTrue(backgroundDB.recordSpliceEvent(negotiated(newFunding), lspSplice: false))

        XCTAssertEqual(try row(id).txid, newFunding)
        XCTAssertEqual(try service.spliceRepo.isSelfSendSplice(txid: newFunding), true)
        XCTAssertEqual(
            try service.rawSQL.query("SELECT 1 FROM payments WHERE txid = ?", params: [.text(newFunding)]).count,
            1
        )
    }

    func testBackgroundKeepsADepositSharingTheTxidOfASpliceOutToAnotherWallet() throws {
        _ = try service.paymentRepo.recordPayment(
            paymentId: "deposit", paymentType: "onchain", direction: "received", amountMsat: 1000,
            amountUSD: nil, btcPrice: nil, counterparty: nil, status: "pending", txid: newFunding
        )
        let id = try begin(selfSend: false)
        XCTAssertTrue(backgroundDB.recordSpliceEvent(negotiated(newFunding), lspSplice: false))

        XCTAssertNil(try row(id).txid)
        XCTAssertEqual(
            try service.rawSQL.query("SELECT 1 FROM payments WHERE txid = ?", params: [.text(newFunding)]).count,
            1
        )
    }

    func testBackgroundDatabaseFailureLeavesTheEventUnacknowledged() {
        let missing = SQLitePaymentDatabase(dbPath: dataDir.appendingPathComponent("missing/none.db").path)
        XCTAssertFalse(missing.recordSpliceEvent(negotiated(newFunding), lspSplice: false))
        XCTAssertNil(missing.hasPendingSplice())
    }

    func testBackgroundLeavesASpliceFailureForTheForegroundOnlyWhileAnOperationIsPending() throws {
        let failure = Event.spliceNegotiationFailed(
            channelId: cid,
            userChannelId: ucid,
            counterpartyNodeId: "peer",
            reason: nil,
            parameters: nil
        )
        func mayAcknowledge() -> Bool {
            SpliceEventAcknowledgement.backgroundMayAcknowledge(failure, db: backgroundDB, channels: { [] })
        }
        XCTAssertTrue(mayAcknowledge())
        try begin()
        XCTAssertFalse(mayAcknowledge(), "the foreground owns a failure while a splice is pending")
    }
}
