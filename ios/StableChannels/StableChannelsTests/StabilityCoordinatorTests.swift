import XCTest
@testable import StableChannels

@MainActor
final class StabilityCoordinatorTests: XCTestCase {
    private let channelId = String(repeating: "ab", count: 32)
    private let settlementId = String(repeating: "cd", count: 32)
    private let counterparty = "02" + String(repeating: "33", count: 32)

    private struct Harness {
        let coordinator: StabilityCoordinator
        let lightning: FakeStabilityLightning
        let sendStore: FakeStabilitySendStore
        let paymentStore: FakeStabilityPaymentStore
        let bookSync: FakeStabilityBookSync
        let price: FakeStabilityPrice
        let audit: FakeStabilityAuditLogger
        let clock: FakeStabilityClock
        let shared: FakeStabilitySharedState
    }

    private func makeChannel(expectedUSD: Double = 100.0, backingSats: UInt64 = 100_000) -> StableChannel {
        var sc = StableChannel.default
        sc.channelId = channelId
        sc.userChannelId = "chan-1"
        sc.counterparty = counterparty
        sc.isStableReceiver = true
        sc.expectedUSD = USD(amount: expectedUSD)
        sc.backingSats = backingSats
        sc.stableReceiverBTC = Bitcoin(sats: 200_000)
        sc.lastStabilityPayment = 0
        return sc
    }

    private func makeHarness(channel: StableChannel? = nil) -> Harness {
        let lightning = FakeStabilityLightning()
        let sendStore = FakeStabilitySendStore()
        let paymentStore = FakeStabilityPaymentStore()
        let status = StaticStatusProvider()
        let repos = StabilityRepositories(
            stabilityRepo: sendStore,
            paymentRepo: paymentStore,
            makeRepairBooksUseCase: {
                RepairBooksUseCase(
                    paymentStatusProvider: status,
                    spliceStatusProvider: status,
                    stabilitySendStatusProvider: status
                )
            }
        )
        let bookSync = FakeStabilityBookSync(channel: channel ?? makeChannel())
        let price = FakeStabilityPrice()
        let audit = FakeStabilityAuditLogger()
        let clock = FakeStabilityClock()
        let shared = FakeStabilitySharedState()
        let coordinator = StabilityCoordinator(
            lightningSender: lightning,
            signatureVerifier: lightning,
            nodeState: lightning,
            repositoryProvider: FakeStabilityRepoProvider(repos: repos),
            priceProvider: price,
            bookSync: bookSync,
            auditLogger: audit,
            clock: clock,
            sharedState: shared
        )
        return Harness(
            coordinator: coordinator,
            lightning: lightning,
            sendStore: sendStore,
            paymentStore: paymentStore,
            bookSync: bookSync,
            price: price,
            audit: audit,
            clock: clock,
            shared: shared
        )
    }

    func testPayTickSendsOnceAndBooksOnce() throws {
        let h = makeHarness()
        var afterDebit = makeChannel(expectedUSD: 100.0, backingSats: 50_000)
        afterDebit.stableReceiverBTC = Bitcoin(sats: 150_000)
        // First DB reload is the pre-send recheck (still pre-debit); second is after booking.
        h.bookSync.dbChannels = [h.bookSync.channel, afterDebit]

        h.coordinator.runStabilityCheck()

        XCTAssertEqual(h.sendStore.claimCalls.count, 1)
        XCTAssertEqual(h.sendStore.claimCalls.first?.amountMsat, 50_000_000)
        XCTAssertEqual(h.lightning.sentPayments.count, 1)
        XCTAssertEqual(h.lightning.sentPayments.first?.amountMsat, 50_000_000)
        XCTAssertEqual(h.lightning.sentPayments.first?.tlvs.first?.typeNum, Constants.signedStabilityTLVType)
        XCTAssertEqual(h.sendStore.setIdCalls, ["pay-1"])
        XCTAssertEqual(h.paymentStore.recordedPayments.count, 1)
        let recorded = try XCTUnwrap(h.paymentStore.recordedPayments.first)
        XCTAssertEqual(recorded.paymentId, "pay-1")
        XCTAssertEqual(recorded.paymentType, "stability")
        XCTAssertEqual(recorded.direction, "sent")
        XCTAssertEqual(recorded.amountMsat, 50_000_000)
        XCTAssertEqual(try XCTUnwrap(recorded.amountUSD), 100.0, accuracy: 0.0001)
        XCTAssertEqual(recorded.status, "pending")
        XCTAssertEqual(recorded.backingDeltaSats, -50_000)
        XCTAssertNil(h.sendStore.pendingSend)
        XCTAssertEqual(h.bookSync.channel.lastStabilityPayment, h.clock.nowSecs())
        XCTAssertTrue(h.bookSync.channel.paymentMade)
        XCTAssertEqual(h.shared.lastSentTimestamps, [h.clock.now])
        XCTAssertTrue(h.audit.events.contains { $0.name == "STABILITY_PAYMENT_SENT" })
    }

    func testClaimAlreadyHeldSkips() {
        let h = makeHarness()
        h.sendStore.claimResult = false

        h.coordinator.runStabilityCheck()

        XCTAssertTrue(h.lightning.sentPayments.isEmpty)
        XCTAssertTrue(h.paymentStore.recordedPayments.isEmpty)
        XCTAssertEqual(h.audit.events.last?.name, "STABILITY_PAYMENT_SKIPPED")
        XCTAssertEqual(h.audit.events.last?.data["reason"], "pending_send_already_claimed")
    }

    func testRecheckThatChangedClearsClaimAndSkips() {
        let h = makeHarness()
        // Simulate concurrent settle committed in DB before post-claim recheck.
        h.bookSync.dbChannel = makeChannel(expectedUSD: 100.0, backingSats: 50_000)

        h.coordinator.runStabilityCheck()

        XCTAssertEqual(h.sendStore.clearCalls, 1)
        XCTAssertNil(h.sendStore.pendingSend)
        XCTAssertTrue(h.lightning.sentPayments.isEmpty)
        XCTAssertEqual(h.audit.events.last?.name, "STABILITY_SKIP")
        XCTAssertEqual(h.audit.events.last?.data["reason"], "books_changed_after_decision")
        XCTAssertEqual(h.audit.events.last?.data["claimed_amount_msat"], "50000000")
        XCTAssertEqual(h.audit.events.last?.data["rechecked_amount_msat"], "0")
    }

    func testFailedKeysendClearsClaim() {
        let h = makeHarness()
        h.lightning.sendResult = .failure(FakeSendError.routeFailed)

        h.coordinator.runStabilityCheck()

        XCTAssertEqual(h.sendStore.clearCalls, 1)
        XCTAssertNil(h.sendStore.pendingSend)
        XCTAssertTrue(h.paymentStore.recordedPayments.isEmpty)
        XCTAssertEqual(h.audit.events.last?.name, "STABILITY_PAYMENT_FAILED")
    }

    func testStaleSyncAtSendBoundaryClearsClaimAndLogsSkip() {
        let h = makeHarness()
        h.lightning.sendResult = .failure(NodeServiceError.staleLightningSync)

        h.coordinator.runStabilityCheck()

        XCTAssertEqual(h.sendStore.clearCalls, 1)
        XCTAssertNil(h.sendStore.pendingSend)
        XCTAssertEqual(h.audit.events.last?.name, "STABILITY_PAYMENT_SKIPPED")
        XCTAssertEqual(h.audit.events.last?.data["reason"], "stale_lightning_sync")
    }

    func testPersistenceFailureAfterSendKeepsClaimAndSetsPendingPushFlag() {
        let h = makeHarness()
        h.paymentStore.recordError = FakeRepoError.writeFailed

        h.coordinator.runStabilityCheck()

        XCTAssertNotNil(h.sendStore.pendingSend)
        XCTAssertEqual(h.sendStore.pendingSend?.paymentId, "pay-1")
        XCTAssertEqual(h.shared.pendingPushFlags, [true])
        XCTAssertTrue(h.bookSync.channel.paymentMade)
        XCTAssertEqual(h.audit.events.last?.name, "STABILITY_PAYMENT_PERSISTENCE_FAILED")
    }

    func testPaymentSuccessfulUpdatesBooksAndReturnsConfirmed() {
        let h = makeHarness()
        h.sendStore.pendingSend = PendingStabilitySend(
            paymentId: "pay-1",
            amountMsat: 50_000_000,
            price: 200_000.0,
            createdAt: 1_700_000_000
        )
        h.paymentStore.backingAfterDelta = 50_000

        let status = h.coordinator.handleStabilityPaymentSuccessful(paymentId: "pay-1", feePaidMsat: 120)

        XCTAssertEqual(status, "Payment confirmed")
        XCTAssertEqual(h.paymentStore.recordedPayments.first?.status, "completed")
        XCTAssertEqual(h.paymentStore.statusUpdates.last?.paymentId, "pay-1")
        XCTAssertEqual(h.paymentStore.statusUpdates.last?.status, "completed")
        XCTAssertEqual(h.paymentStore.statusUpdates.last?.feeMsat, 120)
        XCTAssertEqual(h.bookSync.channel.backingSats, 50_000)
        XCTAssertEqual(h.bookSync.refreshCount, 1)
        XCTAssertNil(h.sendStore.pendingSend)
    }

    func testReconcileLeftoverPendingSendUpdatesBooksAndClearsMarker() {
        let h = makeHarness()
        h.sendStore.pendingSend = PendingStabilitySend(
            paymentId: "leftover-1",
            amountMsat: 50_000_000,
            price: 200_000.0,
            createdAt: 1_700_000_000
        )
        h.paymentStore.backingAfterDelta = 50_000

        let cleared = h.coordinator.reconcilePendingOutgoingStabilityPayment()

        XCTAssertTrue(cleared)
        XCTAssertEqual(h.paymentStore.recordedPayments.first?.paymentId, "leftover-1")
        XCTAssertEqual(h.paymentStore.recordedPayments.first?.backingDeltaSats, -50_000)
        XCTAssertEqual(h.bookSync.channel.backingSats, 50_000)
        XCTAssertEqual(h.bookSync.loadCount, 1)
        XCTAssertNil(h.sendStore.pendingSend)
    }

    func testReconcileEmptyPaymentIdFailedSpontaneousClearsMarkerWithoutDebit() {
        let h = makeHarness()
        h.sendStore.pendingSend = PendingStabilitySend(
            paymentId: "",
            amountMsat: 50_000_000,
            price: 200_000.0,
            createdAt: 1_700_000_400
        )
        h.lightning.spontaneousMatches = [StabilitySpontaneousPayment(paymentId: "failed-1", status: .failed)]

        let cleared = h.coordinator.reconcilePendingOutgoingStabilityPayment()

        XCTAssertTrue(cleared)
        XCTAssertTrue(h.paymentStore.recordedPayments.isEmpty)
        XCTAssertNil(h.sendStore.pendingSend)
        XCTAssertEqual(h.audit.events.last?.name, "STABILITY_PAYMENT_SEND_MARKER_CLEARED")
        XCTAssertEqual(h.audit.events.last?.data["reason"], "payment_failed")
    }

    func testValidateIncomingSettlementCoversValidAndReplayAndStateUnavailable() throws {
        let h = makeHarness()
        let envelope = try XCTUnwrap(TradeProtocol.buildSignedStabilitySettlement(
            channelId: channelId,
            amountMsat: 25_000,
            direction: TradeProtocol.stabilityDirectionLspToUser,
            expectedUSD: 100.0,
            now: UInt64(h.clock.nowSecs()),
            settlementId: settlementId,
            sign: { _ in "sig" }
        ))
        let tlvs = [StabilityTLVRecord(typeNum: Constants.signedStabilityTLVType, value: envelope)]

        XCTAssertEqual(
            h.coordinator.validateIncomingStabilitySettlement(
                customRecords: tlvs, amountMsat: 25_000, paymentHash: "hash-1"
            ),
            .valid(settlementId: settlementId)
        )

        h.paymentStore.seenSettlements.insert(settlementId)
        XCTAssertEqual(
            h.coordinator.validateIncomingStabilitySettlement(
                customRecords: tlvs, amountMsat: 25_000, paymentHash: "hash-1"
            ),
            .replayed
        )

        h.bookSync.channel.channelId = ""
        XCTAssertEqual(
            h.coordinator.validateIncomingStabilitySettlement(
                customRecords: tlvs, amountMsat: 25_000, paymentHash: "hash-2"
            ),
            .stateUnavailable
        )
    }
}
