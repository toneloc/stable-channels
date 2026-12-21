import XCTest
@testable import StableChannels

@MainActor
final class SpliceCoordinatorTests: XCTestCase {
    private let channelIdentity = SpliceChannelIdentity(
        userChannelId: "user-chan-1",
        channelId: "chan-1",
        previousFundingTxid: "fund-0"
    )

    func testBeginSpliceOutLocksStateAndRollsBackOnNativeFailure() throws {
        let node = FakeSpliceNode()
        let chain = FakeSpliceChain()
        let host = FakeSpliceStateHost()
        let store = host.fakeStore
        let coordinator = SpliceCoordinator(node: node, chain: chain, host: host)

        try coordinator.beginSpliceOut(amountSats: 25_000, address: "bc1qtest", channel: channelIdentity)

        XCTAssertTrue(host.isSweeping)
        XCTAssertEqual(host.pendingSplice?.rowId, 42)
        XCTAssertEqual(host.statusMessage, "Move pending...")
        XCTAssertEqual(coordinator.spliceGeneration, 1)

        enum Boom: Error { case failed }
        XCTAssertThrowsError(try coordinator.startLockedSplice { throw Boom.failed })

        XCTAssertFalse(host.isSweeping)
        XCTAssertNil(host.pendingSplice)
        XCTAssertEqual(store.failedRowIds, [42])
        XCTAssertEqual(host.statusMessage, "")
    }

    func testSweepToChannelChecksZeroConfStartsSpliceInAndRollsBackOnError() {
        let node = FakeSpliceNode()
        let chain = FakeSpliceChain()
        let host = FakeSpliceStateHost()
        let store = host.fakeStore
        var events: [(String, [String: String])] = []
        let coordinator = SpliceCoordinator(node: node, chain: chain, host: host, auditLog: { events.append(($0, $1)) })

        // Zero-conf ready channel refuses splice-in.
        node.channels[0] = SpliceChannelSnapshot(
            channelId: "chan-1",
            userChannelId: "user-chan-1",
            counterpartyNodeId: "02" + String(repeating: "22", count: 32),
            isChannelReady: true,
            outboundCapacityMsat: 100_000_000,
            nextOutboundHtlcLimitMsat: 100_000_000,
            confirmations: 0,
            fundingTxid: "fund-0",
            fundingVout: 0
        )
        coordinator.sweepToChannel()
        XCTAssertFalse(host.isSweeping)
        XCTAssertEqual(host.statusMessage, "Move is available once the channel confirms")

        // Confirmed channel starts splice-in successfully.
        node.channels[0] = SpliceChannelSnapshot(
            channelId: "chan-1",
            userChannelId: "user-chan-1",
            counterpartyNodeId: "02" + String(repeating: "22", count: 32),
            isChannelReady: true,
            outboundCapacityMsat: 100_000_000,
            nextOutboundHtlcLimitMsat: 100_000_000,
            confirmations: 3,
            fundingTxid: "fund-0",
            fundingVout: 0
        )
        coordinator.sweepToChannel()
        XCTAssertTrue(host.isSweeping)
        XCTAssertEqual(store.recordedStarts.first?.paymentType, .spliceIn)
        XCTAssertEqual(store.acceptedRowIds, [42])
        XCTAssertEqual(node.spliceInCalls.count, 1)
        XCTAssertTrue(events.contains { $0.0 == "SWEEP_TO_CHANNEL" })

        // Native error releases lock and logs SWEEP_FAILED.
        host.isSweeping = false
        host.pendingSplice = nil
        enum NativeErr: Error { case fail }
        node.spliceInError = NativeErr.fail
        coordinator.sweepToChannel()
        XCTAssertFalse(host.isSweeping)
        XCTAssertTrue(events.contains { $0.0 == "SWEEP_FAILED" })
    }

    func testHandleSplicePendingBranchesForUserMoveLspSpliceAndUnmatched() {
        let node = FakeSpliceNode()
        let chain = FakeSpliceChain()
        let host = FakeSpliceStateHost()
        let store = host.fakeStore
        var events: [(String, [String: String])] = []
        let coordinator = SpliceCoordinator(node: node, chain: chain, host: host, auditLog: { events.append(($0, $1)) })

        // Persist failure defers LDK acknowledgement.
        store.recordEventError = DatabaseError.executeFailed("disk")
        let failedAck = FakeSpliceAck()
        coordinator.handleSplicePending(
            channelId: "chan-1",
            userChannelId: "user-chan-1",
            outpoint: SpliceOutpoint(txid: "tx-fail", vout: 0),
            ackToken: failedAck
        )
        XCTAssertTrue(failedAck.didDefer)
        coordinator.stopMonitoring()

        // Matched LSP splice updates funding & balances without taking Move lock.
        store.recordEventError = nil
        store.lspSpliceTxids.insert("tx-lsp")
        let lspAck = FakeSpliceAck()
        coordinator.handleSplicePending(
            channelId: "chan-1",
            userChannelId: "user-chan-1",
            outpoint: SpliceOutpoint(txid: "tx-lsp", vout: 1),
            ackToken: lspAck
        )
        XCTAssertFalse(lspAck.didDefer)
        XCTAssertEqual(host.savedFundings.last, SpliceOutpoint(txid: "tx-lsp", vout: 1))
        XCTAssertFalse(host.isSweeping)
        XCTAssertNil(host.spliceTxid)

        // Matched user Move updates spliceTxid, clears pendingSplice, and starts monitor.
        store.pendingSpliceTxids.insert("tx-user")
        host.pendingSplice = PendingSplice(paymentType: .spliceOut, amountSats: 10_000, address: "bc1q", rowId: 1)
        coordinator.handleSplicePending(
            channelId: "chan-1",
            userChannelId: "user-chan-1",
            outpoint: SpliceOutpoint(txid: "tx-user", vout: 0),
            ackToken: nil
        )
        XCTAssertTrue(host.isSweeping)
        XCTAssertEqual(host.spliceTxid, "tx-user")
        XCTAssertNil(host.pendingSplice)
        XCTAssertEqual(host.statusMessage, "Splice pending")
        XCTAssertEqual(coordinator.monitoredSpliceTxid, "tx-user")
        coordinator.stopMonitoring()

        // Unmatched replay logs SPLICE_TXID_UNMATCHED without touching Move lock or saved funding.
        let fundingsBeforeUnmatched = host.savedFundings.count
        host.isSweeping = false
        host.spliceTxid = nil
        coordinator.handleSplicePending(
            channelId: "chan-1",
            userChannelId: "user-chan-1",
            outpoint: SpliceOutpoint(txid: "tx-unmatched", vout: 2),
            ackToken: nil
        )
        XCTAssertEqual(host.savedFundings.count, fundingsBeforeUnmatched)
        XCTAssertFalse(host.isSweeping)
        XCTAssertNil(coordinator.monitoredSpliceTxid)
        XCTAssertTrue(events.contains { $0.0 == "SPLICE_TXID_UNMATCHED" && $0.1["txid"] == "tx-unmatched" })
    }

    func testRetryPendingFailureChecksSkipsTeardownWhenGenerationChangesAcrossAwait() async {
        let node = FakeSpliceNode()
        let chain = FakeSpliceChain()
        let host = FakeSpliceStateHost()
        let store = host.fakeStore
        let coordinator = SpliceCoordinator(node: node, chain: chain, host: host)

        host.isSweeping = true
        host.spliceTxid = "tx-old"
        store.deferredFailureChecks = [
            PendingSpliceFailureCheck(txid: "tx-old", channelId: "chan-1", userChannelId: "user-chan-1")
        ]
        chain.broadcastStatusByTxid["tx-old"] = .notFound
        chain.onBroadcastCheck = { _ in
            coordinator.spliceGeneration &+= 1
            host.spliceTxid = "tx-new"
        }

        await coordinator.retryPendingSpliceFailureChecks()

        XCTAssertTrue(host.isSweeping)
        XCTAssertEqual(host.spliceTxid, "tx-new")
        XCTAssertTrue(store.failedUnbroadcastTxids.isEmpty)
    }

    func testCompleteConfirmedSpliceDefersWithoutTrustedPriceAndCompletesWhenReady() {
        let node = FakeSpliceNode()
        let chain = FakeSpliceChain()
        let host = FakeSpliceStateHost()
        let store = host.fakeStore
        var events: [(String, [String: String])] = []
        let coordinator = SpliceCoordinator(
            node: node,
            chain: chain,
            host: host,
            auditLog: { events.append(($0, $1)) },
            nowSecs: { 1_700_000_000 }
        )

        host.isSweeping = true
        host.spliceTxid = "tx-1"
        host.accountingBTCPrice = 0

        XCTAssertFalse(coordinator.completeConfirmedSplice(txid: "tx-1", expectedGeneration: 0))
        XCTAssertTrue(host.isSweeping)
        XCTAssertTrue(events.contains { $0.0 == "SPLICE_RECONCILE_DEFERRED" && $0.1["reason"] == "no_trusted_price" })

        host.accountingBTCPrice = 100_000.0
        host.stableChannel.expectedUSD = USD(amount: 100.0)
        host.stableChannel.backingSats = 100_000
        store.reconcileHandler = { channel, _ in
            channel.expectedUSD = USD(amount: 90.0)
            channel.backingSats = 90_000
            return StabilityService.RepairResult(
                overflowSats: 10_000, usdDeducted: 10.0, oldExpectedUSD: 100.0, newExpectedUSD: 90.0
            )
        }
        store.selfSendBaselineResult = 75_000

        XCTAssertTrue(coordinator.completeConfirmedSplice(txid: "tx-1", expectedGeneration: 0))
        XCTAssertFalse(host.isSweeping)
        XCTAssertNil(host.spliceTxid)
        XCTAssertEqual(host.stableChannel.expectedUSD.amount, 90.0, accuracy: 1e-9)
        XCTAssertEqual(host.stableChannel.backingSats, 90_000)
        XCTAssertEqual(host.stableChannel.lastStabilityPayment, 1_700_000_000)
        XCTAssertEqual(host.saveChannelCalls, [true])
        XCTAssertEqual(host.absorbedBaselines.count, 1)
        XCTAssertEqual(host.absorbedBaselines.first?.sats, 75_000)
        XCTAssertEqual(store.completedTxids, ["tx-1"])
        XCTAssertEqual(host.statusMessage, "Move confirmed")
        XCTAssertEqual(host.clearStatusScheduledCount, 1)
    }

    func testStartSpliceConfirmationMonitorPassesLookupURLsAndCompletes() async throws {
        let node = FakeSpliceNode()
        let chain = FakeSpliceChain()
        chain.chainLookupURLs = ["https://explorer.example/api"]
        chain.confirmedTxids = ["tx-poll"]
        let host = FakeSpliceStateHost()
        let store = host.fakeStore
        let coordinator = SpliceCoordinator(
            node: node,
            chain: chain,
            host: host,
            confirmationPollIntervalNs: 1_000_000
        )

        host.isSweeping = true
        host.spliceTxid = "tx-poll"
        host.accountingBTCPrice = 100_000.0
        coordinator.startSpliceConfirmationMonitor(txid: "tx-poll")

        for _ in 0..<200 where host.isSweeping {
            try await Task.sleep(nanoseconds: 5_000_000)
        }
        XCTAssertFalse(host.isSweeping)
        XCTAssertEqual(node.syncCount, 1)
        XCTAssertEqual(store.completedTxids, ["tx-poll"])
        XCTAssertEqual(chain.confirmationCheckURLs, [["https://explorer.example/api"]])
    }

    func testCompleteConfirmedSpliceRecreatesMissingChannelRowBeforeNextCompletion() {
        let node = FakeSpliceNode()
        let chain = FakeSpliceChain()
        let host = FakeSpliceStateHost()
        let store = host.fakeStore
        let coordinator = SpliceCoordinator(node: node, chain: chain, host: host)

        host.isSweeping = true
        host.spliceTxid = "tx-missing-row"
        store.reconcileError = DatabaseError.missingChannelRow("user-chan-1")

        XCTAssertFalse(coordinator.completeConfirmedSplice(txid: "tx-missing-row", expectedGeneration: 0))
        XCTAssertEqual(host.saveChannelCalls, [false])
        XCTAssertTrue(host.isSweeping)

        store.reconcileError = nil
        XCTAssertTrue(coordinator.completeConfirmedSplice(txid: "tx-missing-row", expectedGeneration: 0))
        XCTAssertEqual(host.saveChannelCalls, [false, true])
        XCTAssertFalse(host.isSweeping)
        XCTAssertEqual(store.completedTxids, ["tx-missing-row"])
    }

    func testBeginSpliceOutRejectsSpendThatConsumesUnsettledLspSurplus() {
        let node = FakeSpliceNode()
        let chain = FakeSpliceChain()
        let host = FakeSpliceStateHost()
        let coordinator = SpliceCoordinator(node: node, chain: chain, host: host)

        host.stableChannel.expectedUSD = USD(amount: 50.0)
        host.stableChannel.backingSats = 100_000
        host.stableChannel.stableReceiverBTC = Bitcoin(sats: 100_000)

        XCTAssertThrowsError(try coordinator.beginSpliceOut(
            amountSats: 60_000,
            address: "bc1qtest",
            channel: channelIdentity
        )) { error in
            guard case StabilitySpendError.surplusSettling(let owedUSD) = error else {
                return XCTFail("Expected surplusSettling, got \(error)")
            }
            XCTAssertEqual(owedUSD, 50.0, accuracy: 1e-9)
        }
        XCTAssertFalse(host.isSweeping)
        XCTAssertTrue(host.fakeStore.recordedStarts.isEmpty)
    }

    func testResumePendingSpliceConfirmationReleasesStaleLockAndResumesActiveTxid() {
        let node = FakeSpliceNode()
        let chain = FakeSpliceChain()
        let host = FakeSpliceStateHost()
        let store = host.fakeStore
        let coordinator = SpliceCoordinator(node: node, chain: chain, host: host)

        // When DB has no pending splice row, stale sweep lock releases.
        host.isSweeping = true
        host.pendingSplice = PendingSplice(paymentType: .spliceOut, amountSats: 10_000, address: "bc1q", rowId: 9)
        store.hasPendingSpliceRow = false
        coordinator.resumePendingSpliceConfirmation()
        XCTAssertFalse(host.isSweeping)
        XCTAssertNil(host.pendingSplice)

        // When DB has a pending txid, sweeps lock stays held and monitor starts.
        store.hasPendingSpliceRow = true
        store.pendingTxid = "tx-resume"
        coordinator.resumePendingSpliceConfirmation()
        XCTAssertTrue(host.isSweeping)
        XCTAssertEqual(host.spliceTxid, "tx-resume")
        XCTAssertEqual(coordinator.monitoredSpliceTxid, "tx-resume")
        XCTAssertEqual(coordinator.spliceGeneration, 1)
        coordinator.stopMonitoring()
    }

    func testHandleChannelReadyPersistsAndHandleChannelClosedQueuesBroadcastCheck() {
        let node = FakeSpliceNode()
        let chain = FakeSpliceChain()
        let host = FakeSpliceStateHost()
        let store = host.fakeStore
        let coordinator = SpliceCoordinator(node: node, chain: chain, host: host)

        let ack = FakeSpliceAck()
        XCTAssertTrue(coordinator.handleChannelReady(
            channelId: "chan-1",
            userChannelId: "user-chan-1",
            outpoint: SpliceOutpoint(txid: "tx-ready", vout: 0),
            ackToken: ack
        ))
        XCTAssertFalse(ack.didDefer)
        XCTAssertEqual(store.recordedReadyEvents.count, 1)
        XCTAssertEqual(store.recordedReadyEvents.first?.outpoint?.txid, "tx-ready")

        store.pendingTxidByChannel["user-chan-1:chan-1"] = "tx-closed-splice"
        coordinator.handleChannelClosed(channelId: "chan-1", userChannelId: "user-chan-1")
        XCTAssertTrue(store.closedChannels.contains("user-chan-1:chan-1"))
        XCTAssertEqual(store.deferredFailureChecks.map(\.txid), ["tx-closed-splice"])
    }

    func testWiredAppStateAndSQLiteRoundTripPersistsAcceptsAndCompletesSplice() throws {
        let tempDir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tempDir) }
        let db = try DatabaseService(dataDir: tempDir)

        let appState = AppState()
        appState.databaseService = db
        appState.priceService.setPriceForTesting(100_000.0)
        var sc = StableChannel.default
        sc.channelId = "chan-1"
        sc.userChannelId = "user-chan-1"
        sc.isStableReceiver = true
        sc.expectedUSD = USD(amount: 100.0)
        sc.backingSats = 100_000
        sc.stableReceiverBTC = Bitcoin(sats: 100_000)
        appState.stableChannel = sc
        appState.saveChannelToDB()

        try appState.beginSpliceOut(amountSats: 25_000, address: "bc1qtest", channel: channelIdentity)
        appState.spliceStartAccepted()
        XCTAssertTrue(appState.isSweeping)
        XCTAssertTrue(try db.spliceRepo.hasPendingSplice())

        let negotiatedTxid = String(repeating: "ab", count: 32)
        appState.spliceCoordinator.handleSplicePending(
            channelId: "chan-1",
            userChannelId: "user-chan-1",
            outpoint: SpliceOutpoint(txid: negotiatedTxid, vout: 0)
        )
        XCTAssertEqual(appState.spliceTxid, negotiatedTxid)
        XCTAssertNil(appState.pendingSplice)
        XCTAssertEqual(appState.statusMessage, "Splice pending")
        let generation = appState.spliceCoordinator.spliceGeneration
        appState.spliceCoordinator.stopMonitoring()

        XCTAssertFalse(appState.completeConfirmedSplice(txid: negotiatedTxid, expectedGeneration: generation))
        XCTAssertTrue(appState.spliceCoordinator.handleChannelReady(
            channelId: "chan-1", userChannelId: "user-chan-1",
            outpoint: SpliceOutpoint(txid: negotiatedTxid, vout: 0)
        ))
        XCTAssertTrue(appState.completeConfirmedSplice(txid: negotiatedTxid, expectedGeneration: generation))
        XCTAssertFalse(appState.isSweeping)
        XCTAssertNil(appState.spliceTxid)
        XCTAssertEqual(appState.statusMessage, "Move confirmed")
        XCTAssertFalse(try db.spliceRepo.hasPendingSplice())
        let rows = try db.rawSQL.query("SELECT status, txid FROM payments WHERE payment_type = 'splice_out'")
        XCTAssertEqual(rows.first?.string(0), "completed")
        XCTAssertEqual(rows.first?.string(1), negotiatedTxid)
    }

    func testMatchedMoveStartsMonitorDespiteUnneededLspLookupFailure() {
        let node = FakeSpliceNode()
        let chain = FakeSpliceChain()
        let host = FakeSpliceStateHost()
        let store = host.fakeStore
        var events: [(String, [String: String])] = []
        let coordinator = SpliceCoordinator(node: node, chain: chain, host: host, auditLog: { events.append(($0, $1)) })

        // User Move matches first: a failing isLspSplice lookup must not block takeover.
        store.pendingSpliceTxids.insert("tx-user-move")
        store.isLspSpliceError = DatabaseError.executeFailed("sqlite busy")
        host.pendingSplice = PendingSplice(paymentType: .spliceOut, amountSats: 10_000, address: "bc1q", rowId: 7)
        coordinator.handleSplicePending(
            channelId: "chan-1",
            userChannelId: "user-chan-1",
            outpoint: SpliceOutpoint(txid: "tx-user-move", vout: 0)
        )
        XCTAssertTrue(host.isSweeping)
        XCTAssertEqual(host.spliceTxid, "tx-user-move")
        XCTAssertNil(host.pendingSplice)
        XCTAssertEqual(coordinator.monitoredSpliceTxid, "tx-user-move")
        XCTAssertFalse(events.contains { $0.0 == "SPLICE_OWNERSHIP_LOOKUP_FAILED" })
        coordinator.stopMonitoring()

        // Unmatched txid must still query isLspSplice and log lookup failures.
        host.isSweeping = false
        host.spliceTxid = nil
        coordinator.handleSplicePending(
            channelId: "chan-1",
            userChannelId: "user-chan-1",
            outpoint: SpliceOutpoint(txid: "tx-other", vout: 0)
        )
        XCTAssertTrue(events.contains { $0.0 == "SPLICE_OWNERSHIP_LOOKUP_FAILED" && $0.1["txid"] == "tx-other" })
        XCTAssertFalse(host.isSweeping)
        XCTAssertNil(host.spliceTxid)
    }

    func testRetryPendingFailureChecksSkipsTeardownWhenNewSpliceReplacedTxid() async {
        let node = FakeSpliceNode()
        let chain = FakeSpliceChain()
        let host = FakeSpliceStateHost()
        let store = host.fakeStore
        var events: [(String, [String: String])] = []
        let coordinator = SpliceCoordinator(node: node, chain: chain, host: host, auditLog: { events.append(($0, $1)) })

        host.isSweeping = true
        host.spliceTxid = "tx-new"
        store.closedTxids.insert("tx-old")
        store.deferredFailureChecks = [
            PendingSpliceFailureCheck(txid: "tx-old", channelId: "chan-1", userChannelId: "user-chan-1")
        ]
        chain.broadcastStatusByTxid["tx-old"] = .notFound

        await coordinator.retryPendingSpliceFailureChecks()

        XCTAssertEqual(store.failedUnbroadcastTxids, ["tx-old"])
        XCTAssertTrue(host.isSweeping)
        XCTAssertEqual(host.spliceTxid, "tx-new")
        XCTAssertFalse(events.contains { $0.0 == "SPLICE_FAILED" })
    }

    func testResetStateClearsCachedStoreAndActiveLocks() {
        let node = FakeSpliceNode()
        let chain = FakeSpliceChain()
        let host = FakeSpliceStateHost()
        let coordinator = SpliceCoordinator(node: node, chain: chain, host: host)

        host.isSweeping = true
        host.spliceTxid = "tx-active"
        host.pendingSplice = PendingSplice(paymentType: .spliceOut, amountSats: 1_000, address: "bc1q", rowId: 1)
        coordinator.startSpliceConfirmationMonitor(txid: "tx-active")

        coordinator.resetState()

        XCTAssertFalse(host.isSweeping)
        XCTAssertNil(host.spliceTxid)
        XCTAssertNil(host.pendingSplice)
        XCTAssertNil(coordinator.monitoredSpliceTxid)
        XCTAssertEqual(host.clearStoreCacheCount, 1)
    }

    func testHandleChannelReadyWithoutOutpointResolvesLiveFundingFallbackKeyAndWiredSQLiteEvent() throws {
        let node = FakeSpliceNode()
        let chain = FakeSpliceChain()
        let host = FakeSpliceStateHost()
        host.storeUnavailable = true
        var events: [(String, [String: String])] = []
        let coordinator = SpliceCoordinator(node: node, chain: chain, host: host, auditLog: { events.append(($0, $1)) })

        let failedAck = FakeSpliceAck()
        XCTAssertFalse(coordinator.handleChannelReady(
            channelId: "chan-1",
            userChannelId: "user-chan-1",
            outpoint: nil,
            ackToken: failedAck
        ))
        XCTAssertTrue(failedAck.didDefer)
        XCTAssertTrue(events.contains {
            $0.0 == "SPLICE_EVENT_PERSIST_FAILED" && $0.1["event_key"] == "ready:user-chan-1:chan-1:fund-0"
        })

        // Wired SQLite check: outpoint == nil pulls live funding from AppNodeService and saves it.
        let tempDir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tempDir) }
        let db = try DatabaseService(dataDir: tempDir)
        let stubNode = StubSpliceAppNodeService()
        let liveTxid = String(repeating: "cd", count: 32)
        stubNode.channels = [ChannelDetailsFixture.channel(id: "chan-1", fundingTxid: liveTxid)]

        let appState = AppState(nodeService: stubNode)
        appState.databaseService = db
        let wiredAck = FakeSpliceAck()
        let recorded = appState.spliceCoordinator.handleChannelReady(
            channelId: "chan-1",
            userChannelId: "chan-1",
            outpoint: nil,
            ackToken: wiredAck
        )

        XCTAssertTrue(recorded)
        XCTAssertFalse(wiredAck.didDefer)
        let saved = try db.rawSQL.query("SELECT event_key, txid, vout FROM splice_events WHERE event_type = 'ready'")
        XCTAssertEqual(saved.first?.string(0), "ready:chan-1:chan-1:\(liveTxid)")
        XCTAssertEqual(saved.first?.string(1), liveTxid)
        XCTAssertEqual(saved.first?.int64(2), 0)
    }
}
