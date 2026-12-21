import LDKNode
import XCTest
@testable import StableChannels

@MainActor
final class StabilityCoordinatorTests: XCTestCase {
    private let channelId = String(repeating: "ab", count: 32)
    private let settlementId = String(repeating: "cd", count: 32)
    private let counterparty = "02" + String(repeating: "33", count: 32)

    private final class TestEnv {
        var priceSnapshot = StabilityPriceSnapshot(
            accountingPrice: 200_000.0,
            isQuarantined: false
        )
        var auditEvents: [(name: String, data: [String: String])] = []
        var now: TimeInterval = 1_700_000_500
        var lastSentTimestamps: [TimeInterval] = []
        var pendingPushFlags: [Bool] = []
        var nowSecs: Int64 { Int64(now) }
    }

    private struct Harness {
        let coordinator: StabilityCoordinator
        let lightning: FakeStabilityLightning
        let sendStore: FakeStabilitySendStore
        let paymentStore: FakeStabilityPaymentStore
        let bookHost: FakeStabilityBookHost
        let env: TestEnv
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
        let bookHost = FakeStabilityBookHost(channel: channel ?? makeChannel(), repos: repos)
        let env = TestEnv()
        let coordinator = StabilityCoordinator(
            node: lightning,
            bookHost: bookHost,
            priceSnapshot: { env.priceSnapshot },
            sharedMarkers: StabilitySharedMarkers(
                recordLastStabilitySent: { env.lastSentTimestamps.append($0) },
                setPendingPushPayment: { env.pendingPushFlags.append($0) }
            ),
            auditLog: { env.auditEvents.append(($0, $1)) },
            nowTimeInterval: { env.now }
        )
        return Harness(
            coordinator: coordinator,
            lightning: lightning,
            sendStore: sendStore,
            paymentStore: paymentStore,
            bookHost: bookHost,
            env: env
        )
    }

    func testPayTickSendsOnceAndBooksOnce() throws {
        let h = makeHarness()
        var afterDebit = makeChannel(expectedUSD: 100.0, backingSats: 50_000)
        afterDebit.stableReceiverBTC = Bitcoin(sats: 150_000)
        // First DB reload is the pre-send recheck (still pre-debit); second is after booking.
        h.bookHost.dbChannels = [h.bookHost.channel, afterDebit]

        h.coordinator.runStabilityCheck()

        XCTAssertEqual(h.sendStore.claimCalls.count, 1)
        XCTAssertEqual(h.sendStore.claimCalls.first?.amountMsat, 50_000_000)
        XCTAssertEqual(h.lightning.sentPayments.count, 1)
        XCTAssertEqual(h.lightning.sentPayments.first?.amountMsat, 50_000_000)
        XCTAssertEqual(h.lightning.sentPayments.first?.tlvs.first?.typeNum, Constants.signedStabilityTLVType)
        XCTAssertEqual(h.lightning.currentChannelReads, 1)
        XCTAssertEqual(h.lightning.syncAgeReads, 1)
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
        XCTAssertEqual(h.bookHost.channel.lastStabilityPayment, h.env.nowSecs)
        XCTAssertTrue(h.bookHost.channel.paymentMade)
        XCTAssertEqual(h.env.lastSentTimestamps, [h.env.now])
        XCTAssertTrue(h.env.auditEvents.contains { $0.name == "STABILITY_PAYMENT_SENT" })
    }

    func testNoActionTicksSkipChannelSizingAndSyncAgeReads() {
        let onPar = makeChannel(expectedUSD: 100.0, backingSats: 50_000)
        let h = makeHarness(channel: onPar)
        h.env.priceSnapshot = StabilityPriceSnapshot(
            accountingPrice: 200_000.0,
            isQuarantined: false
        )

        h.coordinator.runStabilityCheck()

        XCTAssertEqual(h.lightning.currentChannelReads, 0)
        XCTAssertEqual(h.lightning.syncAgeReads, 0)
        XCTAssertTrue(h.lightning.sentPayments.isEmpty)
    }

    func testClaimAlreadyHeldSkips() {
        let h = makeHarness()
        h.sendStore.claimResult = false

        h.coordinator.runStabilityCheck()

        XCTAssertTrue(h.lightning.sentPayments.isEmpty)
        XCTAssertTrue(h.paymentStore.recordedPayments.isEmpty)
        XCTAssertEqual(h.env.auditEvents.last?.name, "STABILITY_PAYMENT_SKIPPED")
        XCTAssertEqual(h.env.auditEvents.last?.data["reason"], "pending_send_already_claimed")
    }

    func testRecheckThatChangedClearsClaimAndSkips() {
        let h = makeHarness()
        // Simulate concurrent settle committed in DB before post-claim recheck.
        h.bookHost.dbChannel = makeChannel(expectedUSD: 100.0, backingSats: 50_000)

        h.coordinator.runStabilityCheck()

        XCTAssertEqual(h.sendStore.clearCalls, 1)
        XCTAssertNil(h.sendStore.pendingSend)
        XCTAssertTrue(h.lightning.sentPayments.isEmpty)
        XCTAssertEqual(h.env.auditEvents.last?.name, "STABILITY_SKIP")
        XCTAssertEqual(h.env.auditEvents.last?.data["reason"], "books_changed_after_decision")
        XCTAssertEqual(h.env.auditEvents.last?.data["claimed_amount_msat"], "50000000")
        XCTAssertEqual(h.env.auditEvents.last?.data["rechecked_amount_msat"], "0")
    }

    func testFailedKeysendClearsClaim() {
        let h = makeHarness()
        h.lightning.sendResult = .failure(FakeSendError.routeFailed)

        h.coordinator.runStabilityCheck()

        XCTAssertEqual(h.sendStore.clearCalls, 1)
        XCTAssertNil(h.sendStore.pendingSend)
        XCTAssertTrue(h.paymentStore.recordedPayments.isEmpty)
        XCTAssertEqual(h.env.auditEvents.last?.name, "STABILITY_PAYMENT_FAILED")
    }

    func testStaleSyncAtSendBoundaryClearsClaimAndLogsSkip() {
        let h = makeHarness()
        h.lightning.sendResult = .failure(NodeServiceError.staleLightningSync)

        h.coordinator.runStabilityCheck()

        XCTAssertEqual(h.sendStore.clearCalls, 1)
        XCTAssertNil(h.sendStore.pendingSend)
        XCTAssertEqual(h.env.auditEvents.last?.name, "STABILITY_PAYMENT_SKIPPED")
        XCTAssertEqual(h.env.auditEvents.last?.data["reason"], "stale_lightning_sync")
    }

    func testPersistenceFailureAfterSendKeepsClaimAndSetsPendingPushFlag() {
        let h = makeHarness()
        h.paymentStore.recordError = FakeRepoError.writeFailed

        h.coordinator.runStabilityCheck()

        XCTAssertNotNil(h.sendStore.pendingSend)
        XCTAssertEqual(h.sendStore.pendingSend?.paymentId, "pay-1")
        XCTAssertEqual(h.env.pendingPushFlags, [true])
        XCTAssertTrue(h.bookHost.channel.paymentMade)
        XCTAssertEqual(h.env.auditEvents.last?.name, "STABILITY_PAYMENT_PERSISTENCE_FAILED")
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
        XCTAssertEqual(h.bookHost.channel.backingSats, 50_000)
        XCTAssertEqual(h.bookHost.refreshCount, 1)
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
        XCTAssertEqual(h.bookHost.channel.backingSats, 50_000)
        XCTAssertEqual(h.bookHost.loadCount, 1)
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
        XCTAssertEqual(h.env.auditEvents.last?.name, "STABILITY_PAYMENT_SEND_MARKER_CLEARED")
        XCTAssertEqual(h.env.auditEvents.last?.data["reason"], "payment_failed")
    }

    func testValidateIncomingSettlementCoversValidAndReplayAndStateUnavailable() throws {
        let h = makeHarness()
        let envelope = try XCTUnwrap(TradeProtocol.buildSignedStabilitySettlement(
            channelId: channelId,
            amountMsat: 25_000,
            direction: TradeProtocol.stabilityDirectionLspToUser,
            expectedUSD: 100.0,
            now: UInt64(h.env.nowSecs),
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

        h.bookHost.channel.channelId = ""
        XCTAssertEqual(
            h.coordinator.validateIncomingStabilitySettlement(
                customRecords: tlvs, amountMsat: 25_000, paymentHash: "hash-2"
            ),
            .stateUnavailable
        )
    }

    func testWiredAppStateAndSQLiteRoundTripSettlesAndMarksCompleted() throws {
        let tempDir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tempDir) }
        let db = try DatabaseService(dataDir: tempDir)

        let appState = AppState()
        appState.databaseService = db
        appState.priceService.setPriceForTesting(200_000.0)
        appState.stableChannel = makeChannel(expectedUSD: 100.0, backingSats: 100_000)
        appState.saveChannelToDB()

        appState.concreteNodeService.channelsOverride = [
            makeLDKChannel(channelId: channelId, userChannelId: "chan-1", outboundCapacityMsat: 200_000_000)
        ]
        appState.concreteNodeService.lightningSyncAgeSecsOverride = 5
        appState.concreteNodeService.signMessageOverride = { _ in "sig" }
        appState.concreteNodeService.sendStabilityPaymentOverride = { _, _, _ in "live-pay-1" }

        appState.runStabilityCheck()

        XCTAssertNil(db.stabilityRepo.loadPendingSend())
        XCTAssertEqual(try db.channelRepo.loadChannel(userChannelId: "chan-1")?.backingSats, 50_000)
        XCTAssertEqual(appState.stableChannel.backingSats, 50_000)
        XCTAssertEqual(db.paymentRepo.payment(paymentId: "live-pay-1")?.status, "pending")

        let status = appState.stabilityCoordinator.handleStabilityPaymentSuccessful(
            paymentId: "live-pay-1",
            feePaidMsat: 150
        )
        XCTAssertEqual(status, "Payment confirmed")
        let settled = db.paymentRepo.payment(paymentId: "live-pay-1")
        XCTAssertEqual(settled?.status, "completed")
        XCTAssertEqual(settled?.feeMsat, 150)
        XCTAssertEqual(try db.channelRepo.loadChannel(userChannelId: "chan-1")?.backingSats, 50_000)
    }

    func testAwaitingLspBooksSkipsWithoutReadingChannelsOrSyncAge() {
        let h = makeHarness()
        h.bookHost.awaitingLspBooks = true

        h.coordinator.runStabilityCheck()

        XCTAssertEqual(h.bookHost.awaitsLspBooksReads, 1)
        XCTAssertEqual(h.lightning.currentChannelReads, 0)
        XCTAssertEqual(h.lightning.syncAgeReads, 0)
        XCTAssertTrue(h.lightning.sentPayments.isEmpty)
        XCTAssertEqual(h.env.auditEvents.last?.name, "STABILITY_PAYMENT_SKIPPED")
        XCTAssertEqual(h.env.auditEvents.last?.data["reason"], "awaiting_lsp_books")

        // Non-pay ticks must not touch awaitsLspBooks either.
        var onParChannel = h.bookHost.channel
        onParChannel.backingSats = 50_000
        h.bookHost.applyStableChannel(onParChannel)
        h.coordinator.runStabilityCheck()
        XCTAssertEqual(h.bookHost.awaitsLspBooksReads, 1)
    }

    func testBookRepairMarksAwaitingLspBooksAndLogsOnFailure() {
        var channel = makeChannel()
        channel.backingSats = 100_000
        channel.stableReceiverBTC = Bitcoin(sats: 60_000)
        let h = makeHarness(channel: channel)
        h.env.priceSnapshot = StabilityPriceSnapshot(
            accountingPrice: 100_000.0,
            isQuarantined: false
        )
        h.env.now = 1_700_000_123

        h.coordinator.repairBooksAboveLiveBalance()

        XCTAssertEqual(h.bookHost.saveCalls, [false])
        XCTAssertEqual(h.bookHost.markedAwaitingLspBooks.count, 1)
        XCTAssertEqual(h.bookHost.markedAwaitingLspBooks.first?.paymentId, "repair:chan-1:1700000123")
        XCTAssertEqual(h.bookHost.markedAwaitingLspBooks.first?.userChannelId, "chan-1")

        // When marking throws, the failure is audited without blocking the repair save.
        var secondChannel = makeChannel()
        secondChannel.backingSats = 100_000
        secondChannel.stableReceiverBTC = Bitcoin(sats: 60_000)
        h.bookHost.applyStableChannel(secondChannel)
        h.bookHost.markAwaitingLspBooksError = FakeRepoError.writeFailed

        h.coordinator.repairBooksAboveLiveBalance()

        XCTAssertEqual(h.bookHost.saveCalls, [false, false])
        XCTAssertTrue(h.env.auditEvents.contains { $0.name == "LSP_BOOKS_WAIT_MARK_FAILED" })
    }

    func testBookRepairDefersWhenAccountingPriceExpiresDuringRefresh() {
        var channel = makeChannel()
        channel.backingSats = 100_000
        channel.stableReceiverBTC = Bitcoin(sats: 60_000)
        let h = makeHarness(channel: channel)
        h.env.priceSnapshot = StabilityPriceSnapshot(accountingPrice: 100_000.0, isQuarantined: false)
        h.bookHost.onRefresh = {
            h.env.priceSnapshot = StabilityPriceSnapshot(accountingPrice: 0.0, isQuarantined: false)
        }

        h.coordinator.runStabilityCheck()

        XCTAssertTrue(h.bookHost.saveCalls.isEmpty)
        XCTAssertEqual(h.bookHost.channel.expectedUSD.amount, 100.0, accuracy: 1e-9)
        XCTAssertEqual(h.bookHost.channel.backingSats, 100_000)
        XCTAssertTrue(h.bookHost.markedAwaitingLspBooks.isEmpty)
    }

    func testEmptyIdPendingSendWithPendingAndFailedCandidatesBlocksInsteadOfClearing() {
        let h = makeHarness()
        h.sendStore.pendingSend = PendingStabilitySend(
            paymentId: "",
            amountMsat: 50_000_000,
            price: 200_000.0,
            createdAt: 1_700_000_400
        )
        h.lightning.spontaneousMatches = [
            StabilitySpontaneousPayment(paymentId: "still-pending", status: .pending),
            StabilitySpontaneousPayment(paymentId: "earlier-failed", status: .failed)
        ]

        let cleared = h.coordinator.reconcilePendingOutgoingStabilityPayment()

        XCTAssertFalse(cleared)
        XCTAssertNotNil(h.sendStore.pendingSend)
        XCTAssertEqual(h.sendStore.clearCalls, 0)
        XCTAssertTrue(h.paymentStore.recordedPayments.isEmpty)
    }

    func testEmptyIdMarkerDoesNotAdoptMismatchedAmountSuccess() {
        let h = makeHarness()
        h.sendStore.pendingSend = PendingStabilitySend(
            paymentId: "",
            amountMsat: 50_000_000,
            price: 200_000.0,
            createdAt: 1_700_000_400
        )
        h.lightning.outboundAmountsByPaymentId["other-pay"] = 25_000_000

        let status = h.coordinator.handleStabilityPaymentSuccessful(paymentId: "other-pay", feePaidMsat: 50)

        XCTAssertEqual(status, "Payment confirmed; syncing stability payment")
        XCTAssertEqual(h.sendStore.pendingSend?.paymentId, "")
        XCTAssertEqual(h.sendStore.clearCalls, 0)
        XCTAssertTrue(h.paymentStore.recordedPayments.isEmpty)
        XCTAssertEqual(h.env.pendingPushFlags, [true])
        XCTAssertEqual(h.paymentStore.statusUpdates.last?.paymentId, "other-pay")
    }

    private func makeLDKChannel(
        channelId: String,
        userChannelId: String,
        outboundCapacityMsat: UInt64
    ) -> ChannelDetails {
        ChannelDetails(
            channelId: channelId,
            counterparty: ChannelCounterparty(
                nodeId: counterparty,
                features: InitFeatures.fromBytes(bytes: Data()),
                unspendablePunishmentReserve: 25_000,
                forwardingInfo: CounterpartyForwardingInfo(
                    feeBaseMsat: 1_000,
                    feeProportionalMillionths: 100,
                    cltvExpiryDelta: 144
                ),
                outboundHtlcMinimumMsat: 1_000,
                outboundHtlcMaximumMsat: 200_000_000
            ),
            fundingTxo: nil,
            fundingRedeemScript: nil,
            shortChannelId: nil,
            outboundScidAlias: nil,
            inboundScidAlias: nil,
            channelValueSats: 200_000,
            unspendablePunishmentReserve: 25_000,
            userChannelId: userChannelId,
            feerateSatPer1000Weight: 253,
            outboundCapacityMsat: outboundCapacityMsat,
            inboundCapacityMsat: 100_000_000,
            confirmationsRequired: 1,
            confirmations: 6,
            isOutbound: true,
            isChannelReady: true,
            isUsable: true,
            isAnnounced: false,
            cltvExpiryDelta: 144,
            nextOutboundHtlcLimitMsat: outboundCapacityMsat,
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
}
