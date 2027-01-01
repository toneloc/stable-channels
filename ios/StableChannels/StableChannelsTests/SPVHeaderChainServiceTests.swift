import Foundation
import XCTest
@testable import StableChannels

final class MockTxConfirmationProvider: TxConfirmationProvider, BlockHeightProvider {
    var heightMap: [String: UInt32] = [:]
    var mockCurrentHeight: UInt32 = 800_000
    var failingTxids: Set<String> = []
    /// Txids every explorer answers 404 for.
    var notFoundTxids: Set<String> = []
    /// Txids whose transaction does not pay the row's address.
    var mismatchedTxids: Set<String> = []
    var currentHeightFails = false
    var lookupDelayNanoseconds: UInt64 = 0
    /// Per-txid lookup latency, overriding `lookupDelayNanoseconds`.
    var delayByTxid: [String: UInt64] = [:]
    /// Called with each txid once its lookup has its answer.
    var afterLookup: ((String) -> Void)?
    /// When set, every tx lookup suspends until the stream finishes.
    var lookupGate: AsyncStream<Void>?
    private let lock = NSLock()
    private var _lookupCount = 0
    var lookupCount: Int { lock.withLock { _lookupCount } }
    private var _receiveCheckCount = 0
    var receiveCheckCount: Int { lock.withLock { _receiveCheckCount } }

    func receiveCheck(for txid: String, paysTo _: String) async throws -> EsploraLookup<ReceiveTxCheck> {
        lock.withLock { _receiveCheckCount += 1 }
        let paysToAddress = !mismatchedTxids.contains(txid)
        return try await status(for: txid).map { ReceiveTxCheck(paysToAddress: paysToAddress, status: $0) }
    }

    func status(for txid: String) async throws -> EsploraLookup<TxStatus> {
        // Snapshot the answer before any gate so a blocked lookup returns the state it started with.
        let height = heightMap[txid]
        let fails = failingTxids.contains(txid)
        let notFound = notFoundTxids.contains(txid)
        lock.withLock { _lookupCount += 1 }
        if let lookupGate {
            for await _ in lookupGate {}
        }
        try Task.checkCancellation()
        let delay = delayByTxid[txid] ?? lookupDelayNanoseconds
        if delay > 0 {
            try await Task.sleep(nanoseconds: delay)
        }
        afterLookup?(txid)
        if fails {
            return .unavailable
        }
        if notFound {
            return .notFound
        }
        return .found(TxStatus(blockHeight: height))
    }

    func currentHeight() async throws -> UInt32 {
        if currentHeightFails {
            throw URLError(.notConnectedToInternet)
        }
        return mockCurrentHeight
    }
}

private extension EsploraLookup {
    func map<T>(_ transform: (Value) -> T) -> EsploraLookup<T> {
        switch self {
        case .found(let value): .found(transform(value))
        case .notFound: .notFound
        case .unavailable: .unavailable
        }
    }
}

@MainActor
final class SPVHeaderChainServiceTests: XCTestCase {
    var db: DatabaseService!
    var blockHeightService: BlockHeightService!
    var confirmationService: ConfirmationService!
    var confirmationPollingService: ConfirmationPollingService!
    var spvService: SPVHeaderChainService!
    var mockProvider: MockTxConfirmationProvider!
    var dataDir: URL!

    override func setUpWithError() throws {
        try super.setUpWithError()
        let documents = try FileManager.default.url(
            for: .documentDirectory, in: .userDomainMask, appropriateFor: nil, create: true
        )
        dataDir = documents.appendingPathComponent("test_spv_\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dataDir, withIntermediateDirectories: true)

        db = try DatabaseService(dataDir: dataDir)

        mockProvider = MockTxConfirmationProvider()
        blockHeightService = BlockHeightService(provider: mockProvider)
        confirmationService = ConfirmationService(provider: mockProvider)
        confirmationPollingService = ConfirmationPollingService(
            databaseService: db,
            blockHeightService: blockHeightService,
            confirmationService: confirmationService
        )
        spvService = SPVHeaderChainService(
            databaseService: db,
            blockHeightService: blockHeightService,
            confirmationPollingService: confirmationPollingService
        )
    }

    override func tearDownWithError() throws {
        db = nil
        try? FileManager.default.removeItem(at: dataDir)
        try super.tearDownWithError()
    }

    // MARK: - Unverified WebSocket heights

    private func block(_ height: UInt32, _ hash: String, prev: String) -> MempoolWSBlock {
        MempoolWSBlock(height: height, id: hash, previousblockhash: prev, timestamp: 1_700_000_000)
    }

    func testReorgKeepsTheVerifiedTipWhenTheRefreshFails() async throws {
        blockHeightService.setHeightSilently(100)
        mockProvider.currentHeightFails = true
        await spvService.processBlockHeader(block(100, "hash_100", prev: "hash_99"))
        await spvService.processBlockHeader(block(104, "hash_104", prev: "hash_103"))

        // Same-or-next height with a different parent takes the reorg path.
        await spvService.processBlockHeader(block(105, "hash_105b", prev: "other_104"))

        XCTAssertEqual(try db.fetchLatestHeader()?.hash, "hash_105b")
        XCTAssertEqual(blockHeightService.currentHeight, 100, "an unverified WebSocket height must not become the tip")
    }

    func testMaximumHeightTipNeitherCrashesNorSticks() async throws {
        await spvService.processBlockHeader(block(UInt32.max, "poison", prev: "poison_parent"))
        XCTAssertEqual(try db.fetchLatestHeader()?.height, UInt32.max)

        blockHeightService.setHeightSilently(800_000)
        mockProvider.mockCurrentHeight = 800_000
        await spvService.processBlockHeader(block(800_001, "hash_800001", prev: "hash_800000"))

        let tip = try db.fetchLatestHeader()
        XCTAssertEqual(tip?.height, 800_001)
        XCTAssertEqual(tip?.hash, "hash_800001")
    }

    func testHeaderFarAheadOfTheVerifiedTipIsNotStored() async throws {
        blockHeightService.setHeightSilently(100)
        mockProvider.mockCurrentHeight = 100
        await spvService.processBlockHeader(block(100, "hash_100", prev: "hash_99"))

        await spvService.processBlockHeader(block(900_000, "fake", prev: "fake_parent"))

        XCTAssertEqual(try db.fetchLatestHeader()?.height, 100)
    }

    func testCatchUpBeyondTheLeadIsStoredOnceTheVerifiedTipRefreshes() async throws {
        blockHeightService.setHeightSilently(100)
        await spvService.processBlockHeader(block(100, "hash_100", prev: "hash_99"))

        mockProvider.mockCurrentHeight = 120
        await spvService.processBlockHeader(block(120, "hash_120", prev: "hash_119"))

        XCTAssertEqual(try db.fetchLatestHeader()?.height, 120)
        XCTAssertEqual(blockHeightService.currentHeight, 120)
    }

    // MARK: - Test 1: Ordinary Offline Gap

    func testOrdinaryOfflineGapAdvancesTipAndStoresHeader() async throws {
        // Seed initial tip at #100
        let seedBlock = MempoolWSBlock(
            height: 100,
            id: "hash_100",
            previousblockhash: "hash_99",
            timestamp: 1_700_000_000
        )
        await spvService.processBlockHeader(seedBlock)

        let initialTip = try db.fetchLatestHeader()
        XCTAssertEqual(initialTip?.height, 100)
        XCTAssertEqual(initialTip?.hash, "hash_100")

        // Simulate offline gap: app receives block #105 (gap of 5 blocks)
        mockProvider.mockCurrentHeight = 105
        let gapBlock = MempoolWSBlock(
            height: 105,
            id: "hash_105",
            previousblockhash: "hash_104",
            timestamp: 1_700_000_300
        )
        await spvService.processBlockHeader(gapBlock)

        // Verify tip advanced to #105 and header is stored in SQLite
        let newTip = try db.fetchLatestHeader()
        XCTAssertEqual(newTip?.height, 105)
        XCTAssertEqual(newTip?.hash, "hash_105")
        XCTAssertEqual(blockHeightService.currentHeight, 105)
    }

    // MARK: - Test 2: Orphaned Confirmed Payment Downgraded During Gap

    func testOrphanedConfirmedPaymentDowngradedDuringGap() async throws {
        // Record a payment and mark it completed at block height 100
        _ = try db.paymentRepo.recordPayment(
            paymentId: "tx_orphaned_001",
            paymentType: "onchain",
            direction: "received",
            amountMsat: 100_000_000,
            amountUSD: 50.0,
            btcPrice: 50_000,
            counterparty: nil,
            status: "completed",
            txid: "tx_orphaned_001"
        )
        let created = try XCTUnwrap(db.paymentRepo.getRecentPayments(limit: 1).first)
        try db.paymentRepo.updateConfirmations(
            paymentId: created.id,
            txBlockHeight: 100,
            currentBlockHeight: 105
        )

        // Verify payment is completed in SQLite
        var record = try db.paymentRepo.getPayment(byId: created.id)
        XCTAssertEqual(record?.status, "completed")
        XCTAssertEqual(record?.confirmations, 6)
        XCTAssertEqual(record?.txBlockHeight, 100)

        // Update mock Esplora provider: chain tip is at #105, but transaction 'tx_orphaned_001'
        // is no longer returned by Esplora (returns nil = orphaned in a reorg during offline gap)
        mockProvider.mockCurrentHeight = 105
        mockProvider.heightMap["tx_orphaned_001"] = nil

        // Seed initial tip at #100
        let seedBlock = MempoolWSBlock(
            height: 100,
            id: "hash_100",
            previousblockhash: "hash_99",
            timestamp: 1_700_000_000
        )
        await spvService.processBlockHeader(seedBlock)

        // Process offline gap block #105
        let gapBlock = MempoolWSBlock(
            height: 105,
            id: "hash_105",
            previousblockhash: "hash_104",
            timestamp: 1_700_000_300
        )
        await spvService.processBlockHeader(gapBlock)

        // Verify that the orphaned payment was downgraded to 'pending' with 0 confirmations
        record = try db.paymentRepo.getPayment(byId: created.id)
        XCTAssertEqual(record?.status, "pending")
        XCTAssertEqual(record?.confirmations, 0)
        XCTAssertNil(record?.txBlockHeight)
    }
}

// MARK: - Manual Confirmation Refresh (History pull-to-refresh)

@MainActor
final class ConfirmationPollingRefreshTests: XCTestCase {
    var db: DatabaseService!
    var blockHeightService: BlockHeightService!
    var pollingService: ConfirmationPollingService!
    var mockProvider: MockTxConfirmationProvider!
    var dataDir: URL!
    var updateCount = 0
    var droppedReceives: [String: Int64] = [:]

    override func setUpWithError() throws {
        try super.setUpWithError()
        dataDir = try FileManager.default.url(
            for: .documentDirectory, in: .userDomainMask, appropriateFor: nil, create: true
        )
        .appendingPathComponent("test_refresh_\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dataDir, withIntermediateDirectories: true)
        db = try DatabaseService(dataDir: dataDir)
        mockProvider = MockTxConfirmationProvider()
        blockHeightService = BlockHeightService(provider: mockProvider)
        pollingService = ConfirmationPollingService(
            databaseService: db,
            blockHeightService: blockHeightService,
            confirmationService: ConfirmationService(provider: mockProvider)
        )
        updateCount = 0
        pollingService.onUpdate = { [weak self] in self?.updateCount += 1 }
    }

    override func tearDownWithError() throws {
        db = nil
        try? FileManager.default.removeItem(at: dataDir)
        try super.tearDownWithError()
    }

    func testRemovedSendFailsOnlyWhenTheExplorerNoLongerKnowsIt() async throws {
        let txid = String(repeating: "d", count: 64)
        for (known, expected) in [(Bool?.some(false), "failed"), (true, "pending"), (nil, "pending")] {
            _ = try db.paymentRepo.recordPayment(
                paymentId: "send-\(String(describing: known))",
                paymentType: "onchain",
                direction: "sent",
                amountMsat: 50_000_000,
                amountUSD: nil,
                btcPrice: nil,
                counterparty: nil,
                status: "pending",
                txid: txid
            )
            let service = ConfirmationPollingService(
                databaseService: db,
                blockHeightService: blockHeightService,
                confirmationService: ConfirmationService(provider: mockProvider),
                presenceProvider: StubTxPresence(known: known)
            )

            await service.failIfDropped(txid: txid)

            XCTAssertEqual(
                db.paymentRepo.payment(paymentId: "send-\(String(describing: known))")?.status,
                expected,
                "explorer: \(String(describing: known))"
            )
            try db.rawSQL.execute("DELETE FROM payments")
        }
    }

    /// End to end through the real resolver: `/tx/:txid` 404s for a transaction the explorer dropped, even
    /// while `/tx/:txid/status` still answers 200, so the pending send fails.
    func testADroppedSendFailsThroughTheRealPresenceLookup() async throws {
        let txid = String(repeating: "e", count: 64)
        _ = try db.paymentRepo.recordPayment(
            paymentId: "send-dropped",
            paymentType: "onchain",
            direction: "sent",
            amountMsat: 50_000_000,
            amountUSD: nil,
            btcPrice: nil,
            counterparty: nil,
            status: "pending",
            txid: txid
        )
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [MockURLProtocol.self]
        MockURLProtocol.requestHandler = { req in
            let status = req.url?.path.hasSuffix("/status") == true ? 200 : 404
            let resp = HTTPURLResponse(url: req.url!, statusCode: status, httpVersion: nil, headerFields: nil)!
            return (resp, Data(#"{"confirmed":false}"#.utf8))
        }
        defer { MockURLProtocol.requestHandler = nil }
        let resolver = TxConfirmationResolver(
            chainURLs: ["https://primary.local"],
            urlSession: URLSession(configuration: config)
        )
        let service = ConfirmationPollingService(
            databaseService: db,
            blockHeightService: blockHeightService,
            confirmationService: ConfirmationService(provider: mockProvider),
            presenceProvider: resolver
        )

        await service.failIfDropped(txid: txid)

        XCTAssertEqual(db.paymentRepo.payment(paymentId: "send-dropped")?.status, "failed")
    }

    func testUnansweredRemovalIsRetriedByTheNextPoll() async throws {
        let txid = String(repeating: "d", count: 64)
        _ = try db.paymentRepo.recordPayment(
            paymentId: "send-1",
            paymentType: "onchain",
            direction: "sent",
            amountMsat: 50_000_000,
            amountUSD: nil,
            btcPrice: nil,
            counterparty: nil,
            status: "pending",
            txid: txid
        )
        let presence = SettableTxPresence()
        let service = ConfirmationPollingService(
            databaseService: db,
            blockHeightService: blockHeightService,
            confirmationService: ConfirmationService(provider: mockProvider),
            presenceProvider: presence
        )
        blockHeightService.setHeightSilently(105)

        await service.failIfDropped(txid: txid)
        await service.pollOnce()
        XCTAssertEqual(db.paymentRepo.payment(paymentId: "send-1")?.status, "pending")
        XCTAssertTrue(try db.paymentRepo.hasPendingOutgoingPayment())

        presence.known = false
        await service.pollOnce()
        XCTAssertEqual(db.paymentRepo.payment(paymentId: "send-1")?.status, "failed")
        XCTAssertFalse(try db.paymentRepo.hasPendingOutgoingPayment())
        XCTAssertEqual(try db.paymentRepo.pendingRemovalChecks(), [])
    }

    func testDroppedReceiveIsReportedOnceWithItsSats() async throws {
        let txid = String(repeating: "e", count: 64)
        _ = try db.paymentRepo.recordPayment(
            paymentId: "receive-1",
            paymentType: "onchain",
            direction: "received",
            amountMsat: 50_000_000,
            amountUSD: nil,
            btcPrice: nil,
            counterparty: nil,
            status: "pending",
            txid: txid
        )
        let presence = SettableTxPresence()
        let service = ConfirmationPollingService(
            databaseService: db,
            blockHeightService: blockHeightService,
            confirmationService: ConfirmationService(provider: mockProvider),
            presenceProvider: presence
        )
        service.onReceiveDropped = { [weak self] txid, sats in self?.droppedReceives[txid] = sats }

        // The explorer still knows it: the feed's report alone fails nothing.
        presence.known = true
        await service.failIfDropped(txid: txid)
        XCTAssertEqual(db.paymentRepo.payment(paymentId: "receive-1")?.status, "pending")

        presence.known = false
        await service.failIfDropped(txid: txid)
        await service.failIfDropped(txid: txid)
        XCTAssertEqual(db.paymentRepo.payment(paymentId: "receive-1")?.status, "failed")
        XCTAssertEqual(droppedReceives, [txid: 50000])
    }

    private func recordPendingPayment(txid: String) throws -> Int64 {
        _ = try db.paymentRepo.recordPayment(
            paymentId: txid,
            paymentType: "onchain",
            direction: "received",
            amountMsat: 100_000_000,
            amountUSD: 50.0,
            btcPrice: 50_000,
            counterparty: nil,
            status: "pending",
            txid: txid
        )
        return try XCTUnwrap(db.paymentRepo.getRecentPayments(limit: 1).first).id
    }

    private func recordConfirmedPayment(txid: String, height: UInt32) throws -> Int64 {
        let id = try recordPendingPayment(txid: txid)
        try db.paymentRepo.updateConfirmations(paymentId: id, txBlockHeight: height, currentBlockHeight: 105)
        return id
    }

    func testRevalidationAppliesOutcomesInPaymentOrderWhateverFinishesFirst() async throws {
        let moved = try recordConfirmedPayment(txid: "moved", height: 100)
        _ = try recordConfirmedPayment(txid: "failing", height: 99)
        let gone = try recordConfirmedPayment(txid: "gone", height: 98)
        _ = try recordConfirmedPayment(txid: "same", height: 97)
        let movedLate = try recordConfirmedPayment(txid: "moved_late", height: 96)
        let goneLate = try recordConfirmedPayment(txid: "gone_late", height: 95)
        mockProvider.mockCurrentHeight = 105
        mockProvider.heightMap = ["moved": 101, "same": 97, "moved_late": 99]
        mockProvider.failingTxids = ["failing"]
        mockProvider.notFoundTxids = ["gone", "gone_late"]
        // The first payment answers last, so a completion-ordered apply would write it last.
        mockProvider.delayByTxid = ["moved": 150_000_000, "gone": 80_000_000]
        try db.rawSQL.execute("CREATE TABLE update_log(seq INTEGER PRIMARY KEY AUTOINCREMENT, pid INTEGER)")
        try db.rawSQL.execute("""
            CREATE TRIGGER log_update AFTER UPDATE ON payments
            BEGIN INSERT INTO update_log(pid) VALUES (NEW.id); END
        """)
        var results: [ConfirmationRefreshResult] = []
        pollingService.onRefreshResult = { results.append($0) }

        await pollingService.revalidateRecentPayments()

        let logged = try db.rawSQL.query("SELECT pid FROM update_log ORDER BY seq").map { $0.int64(0) }
        let order = logged.reduce(into: [Int64]()) { if $0.last != $1 { $0.append($1) } }
        XCTAssertEqual(order, [moved, gone, movedLate, goneLate])
        XCTAssertEqual(results, [.completed(failedLookups: 1)])
        XCTAssertEqual(try db.paymentRepo.getPayment(byId: moved)?.txBlockHeight, 101)
        XCTAssertEqual(try db.paymentRepo.getPayment(byId: gone)?.status, "pending")
        XCTAssertEqual(updateCount, 1)
    }

    func testRevalidationChecksPaymentsAFewAtATime() async throws {
        for index in 0..<20 {
            _ = try recordConfirmedPayment(txid: "timed_\(index)", height: 100)
            mockProvider.heightMap["timed_\(index)"] = 100
        }
        mockProvider.mockCurrentHeight = 105
        mockProvider.lookupDelayNanoseconds = 50_000_000

        let start = ContinuousClock.now
        await pollingService.revalidateRecentPayments()
        let elapsed = ContinuousClock.now - start

        print("PERF revalidate 20 x 50ms lookups: \(elapsed)")
        XCTAssertEqual(mockProvider.lookupCount, 20)
        XCTAssertLessThan(elapsed, .milliseconds(600), "one by one takes ~1000 ms")
    }

    func testRevalidationChecksPendingPaymentsAFewAtATime() async throws {
        for index in 0..<20 {
            _ = try recordPendingPayment(txid: "pending_timed_\(index)")
            // Confirmed before the 12-block revalidation window so step 2 does not re-check them.
            mockProvider.heightMap["pending_timed_\(index)"] = 80
        }
        mockProvider.mockCurrentHeight = 105
        mockProvider.lookupDelayNanoseconds = 50_000_000

        let start = ContinuousClock.now
        await pollingService.revalidateRecentPayments()
        let elapsed = ContinuousClock.now - start

        print("PERF revalidate 20 pending x 50ms lookups: \(elapsed)")
        XCTAssertEqual(mockProvider.lookupCount, 20)
        XCTAssertLessThan(elapsed, .milliseconds(600), "one by one takes ~1000 ms")
    }

    func testRevalidationAppliesPendingOutcomesInPaymentOrder() async throws {
        let first = try recordPendingPayment(txid: "pending_first")
        _ = try recordPendingPayment(txid: "pending_failing")
        let second = try recordPendingPayment(txid: "pending_second")
        mockProvider.mockCurrentHeight = 105
        mockProvider.heightMap = ["pending_first": 102, "pending_second": 103]
        mockProvider.failingTxids = ["pending_failing"]
        mockProvider.delayByTxid = ["pending_first": 120_000_000]
        try db.rawSQL.execute("CREATE TABLE pending_update_log(seq INTEGER PRIMARY KEY AUTOINCREMENT, pid INTEGER)")
        try db.rawSQL.execute("""
            CREATE TRIGGER log_pending_update AFTER UPDATE ON payments
            BEGIN INSERT INTO pending_update_log(pid) VALUES (NEW.id); END
        """)
        var results: [ConfirmationRefreshResult] = []
        pollingService.onRefreshResult = { results.append($0) }

        await pollingService.revalidateRecentPayments()

        let logged = try db.rawSQL.query("SELECT pid FROM pending_update_log ORDER BY seq").map { $0.int64(0) }
        let order = logged.reduce(into: [Int64]()) { if $0.last != $1 { $0.append($1) } }
        XCTAssertEqual(order, [first, second])
        XCTAssertEqual(results, [.completed(failedLookups: 1)])
        XCTAssertEqual(try db.paymentRepo.getPayment(byId: first)?.confirmations, 4)
        XCTAssertEqual(try db.paymentRepo.getPayment(byId: second)?.confirmations, 3)
    }

    func testRefreshFetchesTipAndUpdatesConfirmations() async throws {
        let id = try recordPendingPayment(txid: "tx_refresh_ok")
        mockProvider.mockCurrentHeight = 105
        mockProvider.heightMap["tx_refresh_ok"] = 100

        let result = try await pollingService.refresh()

        XCTAssertEqual(result, .completed(failedLookups: 0))
        XCTAssertNil(result.errorMessage)
        XCTAssertEqual(blockHeightService.currentHeight, 105)
        XCTAssertEqual(try db.paymentRepo.getPayment(byId: id)?.confirmations, 6)
        XCTAssertEqual(updateCount, 1)
    }

    func testRefreshReportsChainTipFailure() async throws {
        _ = try recordPendingPayment(txid: "tx_tip_fail")
        mockProvider.currentHeightFails = true

        let result = try await pollingService.refresh()

        XCTAssertEqual(result, .chainTipUnavailable)
        XCTAssertNotNil(result.errorMessage)
        XCTAssertEqual(mockProvider.lookupCount, 0)
    }

    func testRefreshReportsFailedTransactionLookups() async throws {
        _ = try recordPendingPayment(txid: "tx_lookup_ok")
        _ = try recordPendingPayment(txid: "tx_lookup_fail")
        mockProvider.mockCurrentHeight = 105
        mockProvider.heightMap["tx_lookup_ok"] = 100
        mockProvider.failingTxids = ["tx_lookup_fail"]

        let result = try await pollingService.refresh()

        XCTAssertEqual(result, .completed(failedLookups: 1))
        XCTAssertNotNil(result.errorMessage)
        XCTAssertEqual(updateCount, 1)
    }

    func testRefreshWaitsForInFlightPollThenRunsFreshPass() async throws {
        let id = try recordPendingPayment(txid: "tx_overlap")
        mockProvider.mockCurrentHeight = 105
        blockHeightService.setHeightSilently(105)
        let (gate, release) = AsyncStream<Void>.makeStream()
        mockProvider.lookupGate = gate

        // Automatic poll starts and blocks inside its tx lookup (tx still unconfirmed).
        let poll = Task { await pollingService.pollOnce() }
        while mockProvider.lookupCount == 0 {
            await Task.yield()
        }

        var refreshFinished = false
        let refresh = Task { () -> ConfirmationRefreshResult in
            let result = try await pollingService.refresh()
            refreshFinished = true
            return result
        }
        for _ in 0..<20 {
            await Task.yield()
        }
        XCTAssertFalse(refreshFinished, "refresh must wait for the in-flight poll, not skip or overlap")
        XCTAssertEqual(mockProvider.lookupCount, 1)

        // The tx confirms while the automatic poll is still in flight; only a fresh pass sees it.
        mockProvider.heightMap["tx_overlap"] = 100
        release.finish()
        await poll.value
        let result = try await refresh.value

        XCTAssertEqual(result, .completed(failedLookups: 0))
        XCTAssertEqual(mockProvider.lookupCount, 2)
        XCTAssertEqual(try db.paymentRepo.getPayment(byId: id)?.confirmations, 6)
    }

    func testRefreshUsesManualProvidersWhenConfigured() async throws {
        let id = try recordPendingPayment(txid: "tx_manual")
        // The automatic providers are offline; the manual (fast-fail) ones answer.
        mockProvider.currentHeightFails = true
        mockProvider.failingTxids = ["tx_manual"]
        let manualProvider = MockTxConfirmationProvider()
        manualProvider.mockCurrentHeight = 105
        manualProvider.heightMap["tx_manual"] = 100
        pollingService = ConfirmationPollingService(
            databaseService: db,
            blockHeightService: blockHeightService,
            confirmationService: ConfirmationService(provider: mockProvider),
            manualTipProvider: manualProvider,
            manualConfirmationService: ConfirmationService(provider: manualProvider)
        )

        let result = try await pollingService.refresh()

        XCTAssertEqual(result, .completed(failedLookups: 0))
        XCTAssertEqual(blockHeightService.currentHeight, 105)
        XCTAssertEqual(mockProvider.lookupCount, 0)
        XCTAssertEqual(try db.paymentRepo.getPayment(byId: id)?.confirmations, 6)
    }

    /// Offline: a real single-attempt resolver must give up promptly rather than retrying with backoff.
    func testRefreshFailsFastWhenOffline() async throws {
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [MockURLProtocol.self]
        // A nil handler makes every request fail with a URLError, like having no network.
        MockURLProtocol.requestHandler = nil
        let session = URLSession(configuration: config)
        pollingService = ConfirmationPollingService(
            databaseService: db,
            blockHeightService: blockHeightService,
            confirmationService: ConfirmationService(provider: mockProvider),
            manualTipProvider: BlockHeightResolver(
                chainURLs: ["https://primary.local", "https://fallback.local"],
                urlSession: session,
                maxAttempts: 1
            )
        )

        let start = Date()
        let result = try await pollingService.refresh()

        XCTAssertEqual(result, .chainTipUnavailable)
        XCTAssertLessThan(Date().timeIntervalSince(start), 2)
    }

    func testStaleManualTipLeavesRowsAndTipUntouched() async throws {
        let id = try recordPendingPayment(txid: "stale_tip")
        blockHeightService.setHeightSilently(110)
        mockProvider.mockCurrentHeight = 105
        mockProvider.heightMap["stale_tip"] = 100
        for useManualProvider in [false, true] {
            pollingService = makePollingService(timeout: .seconds(1), manual: useManualProvider)
            let result = try await pollingService.refresh()
            XCTAssertEqual(result, .chainTipUnavailable)
            XCTAssertEqual(blockHeightService.currentHeight, 110)
            XCTAssertEqual(mockProvider.lookupCount, 0)
            XCTAssertEqual(try db.paymentRepo.getPayment(byId: id)?.confirmations, 0)
            XCTAssertNil(try db.paymentRepo.getPayment(byId: id)?.txBlockHeight)
        }
    }

    func testCancellationWhileWaitingDoesNotCancelAutomaticPoll() async throws {
        _ = try recordPendingPayment(txid: "waiting_cancel")
        blockHeightService.setHeightSilently(105)
        let (gate, release) = AsyncStream<Void>.makeStream()
        mockProvider.lookupGate = gate
        let poll = Task { await pollingService.pollOnce() }
        while mockProvider.lookupCount == 0 {
            await Task.yield()
        }
        let refresh = Task { try await pollingService.refresh() }
        let survivingRefresh = Task { try await pollingService.refresh() }
        try await Task.sleep(for: .milliseconds(20))
        let start = ContinuousClock.now
        refresh.cancel()
        do {
            _ = try await refresh.value
            XCTFail("Expected CancellationError")
        } catch {
            XCTAssertTrue(error is CancellationError)
        }
        XCTAssertLessThan(start.duration(to: .now), .seconds(1))
        XCTAssertFalse(poll.isCancelled)
        // The cancelled waiter must not release the automatic pass's ownership.
        await pollingService.pollOnce()
        XCTAssertEqual(mockProvider.lookupCount, 1)
        release.finish()
        await poll.value
        let result = try await survivingRefresh.value
        XCTAssertEqual(result, .completed(failedLookups: 0))
    }

    func testDeadlineIncludesWaitAndAllPendingRows() async throws {
        _ = try recordPendingPayment(txid: "deadline_one")
        _ = try recordPendingPayment(txid: "deadline_two")
        blockHeightService.setHeightSilently(105)
        mockProvider.mockCurrentHeight = 105
        let (gate, release) = AsyncStream<Void>.makeStream()
        let automaticProvider = MockTxConfirmationProvider()
        automaticProvider.lookupGate = gate
        mockProvider.lookupDelayNanoseconds = 500_000_000
        pollingService = ConfirmationPollingService(
            databaseService: db,
            blockHeightService: blockHeightService,
            confirmationService: ConfirmationService(provider: automaticProvider),
            manualTipProvider: mockProvider,
            manualConfirmationService: ConfirmationService(provider: mockProvider),
            manualRefreshTimeout: .seconds(1)
        )
        let poll = Task { await pollingService.pollOnce() }
        while automaticProvider.lookupCount == 0 {
            await Task.yield()
        }
        let start = ContinuousClock.now
        let refresh = Task { try await pollingService.refresh() }
        try await Task.sleep(for: .milliseconds(600))
        release.finish()
        let result = try await refresh.value
        XCTAssertEqual(result, .timedOut)
        XCTAssertNotNil(result.errorMessage)
        XCTAssertLessThan(start.duration(to: .now), .milliseconds(1300))
        XCTAssertEqual(mockProvider.lookupCount, 2, "Deadline spans waiting plus multiple pending lookups")
        await poll.value
        mockProvider.lookupDelayNanoseconds = 0
        let retry = try await pollingService.refresh()
        XCTAssertEqual(retry, .completed(failedLookups: 0))
    }

    func testTimeoutWhileWaitingLeavesAutomaticPassRunning() async throws {
        _ = try recordPendingPayment(txid: "waiting_timeout")
        blockHeightService.setHeightSilently(105)
        pollingService = makePollingService(timeout: .milliseconds(100))
        let (gate, release) = AsyncStream<Void>.makeStream()
        mockProvider.lookupGate = gate
        let poll = Task { await pollingService.pollOnce() }
        while mockProvider.lookupCount == 0 {
            await Task.yield()
        }
        let result = try await pollingService.refresh()
        XCTAssertEqual(result, .timedOut)
        await pollingService.pollOnce()
        XCTAssertEqual(mockProvider.lookupCount, 1)
        release.finish()
        await poll.value
    }

    func testDeadlineCancelsRealResolverRequestAndReleasesPass() async throws {
        let ids = try (0..<3).map { try recordPendingPayment(txid: "slow_\($0)") }
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [HangingConfirmationURLProtocol.self]
        let requestStopped = expectation(description: "Deadline cancels the underlying requests")
        requestStopped.expectedFulfillmentCount = ids.count
        requestStopped.assertForOverFulfill = true
        HangingConfirmationURLProtocol.reset(requestStopped: requestStopped)
        let session = URLSession(configuration: config)
        defer { session.invalidateAndCancel() }
        pollingService = ConfirmationPollingService(
            databaseService: db,
            blockHeightService: blockHeightService,
            confirmationService: ConfirmationService(provider: mockProvider),
            manualTipProvider: BlockHeightResolver(
                chainURLs: ["https://slow.local"],
                urlSession: session,
                maxAttempts: 1
            ),
            manualConfirmationService: ConfirmationService(provider: TxConfirmationResolver(
                chainURLs: ["https://slow.local"], urlSession: session, maxAttempts: 1
            )),
            manualRefreshTimeout: .milliseconds(150)
        )
        let start = ContinuousClock.now
        let result = try await pollingService.refresh()
        XCTAssertEqual(result, .timedOut)
        XCTAssertLessThan(start.duration(to: .now), .seconds(1))
        XCTAssertEqual(HangingConfirmationURLProtocol.startedCount, ids.count)
        // URLSession can resume data(for:) before its protocol queue delivers stopLoading.
        await fulfillment(of: [requestStopped], timeout: 1)
        XCTAssertEqual(HangingConfirmationURLProtocol.stoppedCount, ids.count)
        for id in ids {
            XCTAssertEqual(try db.paymentRepo.getPayment(byId: id)?.confirmations, 0)
        }
        // A fresh automatic pass proves isPolling was released after cancellation.
        await pollingService.pollOnce()
        XCTAssertEqual(mockProvider.lookupCount, 3)
    }

    func testManualRefreshKeepsOutcomesFinishedBeforeTheDeadline() async throws {
        let fast = try recordPendingPayment(txid: "deadline_fast")
        let slow = try recordPendingPayment(txid: "deadline_slow")
        // Newest first: the fast row comes before the slow one in payment order.
        try db.rawSQL.execute("UPDATE payments SET created_at = created_at + 10 WHERE id = ?", params: [.integer(fast)])
        blockHeightService.setHeightSilently(105)
        mockProvider.mockCurrentHeight = 105
        mockProvider.heightMap = ["deadline_fast": 103, "deadline_slow": 103]
        mockProvider.delayByTxid = ["deadline_slow": 5_000_000_000]
        pollingService = makePollingService(timeout: .milliseconds(300), manual: true)
        pollingService.onUpdate = { [weak self] in self?.updateCount += 1 }

        let result = try await pollingService.refresh()

        XCTAssertEqual(result, .timedOut)
        XCTAssertEqual(try db.paymentRepo.getPayment(byId: fast)?.confirmations, 3)
        XCTAssertEqual(
            try db.paymentRepo.getPayment(byId: slow)?.confirmations,
            0,
            "a cancelled lookup is never written"
        )
        XCTAssertEqual(updateCount, 1, "rows written before the deadline notify observers")
    }

    func testViewCancellationStopsRealRequestAndThrowsCancellation() async throws {
        _ = try recordPendingPayment(txid: "cancel_network")
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [HangingConfirmationURLProtocol.self]
        let requestStopped = expectation(description: "View cancellation stops the underlying request")
        requestStopped.assertForOverFulfill = true
        HangingConfirmationURLProtocol.reset(requestStopped: requestStopped)
        let session = URLSession(configuration: config)
        defer { session.invalidateAndCancel() }
        pollingService = ConfirmationPollingService(
            databaseService: db,
            blockHeightService: blockHeightService,
            confirmationService: ConfirmationService(provider: mockProvider),
            manualTipProvider: BlockHeightResolver(
                chainURLs: ["https://slow.local"],
                urlSession: session,
                maxAttempts: 1
            ),
            manualConfirmationService: ConfirmationService(provider: TxConfirmationResolver(
                chainURLs: ["https://slow.local"], urlSession: session, maxAttempts: 1
            ))
        )
        let refresh = Task { try await pollingService.refresh() }
        while HangingConfirmationURLProtocol.startedCount == 0 {
            await Task.yield()
        }
        let start = ContinuousClock.now
        refresh.cancel()
        do {
            _ = try await refresh.value
            XCTFail("Expected CancellationError")
        } catch {
            XCTAssertTrue(error is CancellationError)
        }
        XCTAssertLessThan(start.duration(to: .now), .seconds(1))
        await fulfillment(of: [requestStopped], timeout: 1)
        XCTAssertEqual(HangingConfirmationURLProtocol.stoppedCount, 1)
        await pollingService.pollOnce()
        XCTAssertEqual(mockProvider.lookupCount, 1)
    }

    func testHistoryPreservesGoodRowsAndNetworkErrorAcrossReloads() throws {
        let id = try recordPendingPayment(txid: "history_preserve")
        var history = HistoryContent()
        func reloadFromDatabase() {
            history.reload(
                loadTrades: { try db.channelRepo.getRecentTrades(limit: 50) },
                loadPayments: { try db.paymentRepo.getRecentPayments(limit: 50) }
            )
        }
        reloadFromDatabase()
        history.networkError = ConfirmationRefreshResult.timedOut.errorMessage
        let networkError = history.networkError
        history.reload(loadTrades: { throw DatabaseError.openFailed("none") }, loadPayments: { [] })
        XCTAssertEqual(history.payments.map(\.id), [id])
        XCTAssertNotNil(history.errorMessage)
        history.reload(loadTrades: { [] }, loadPayments: { throw URLError(.unknown) })
        XCTAssertEqual(history.payments.map(\.id), [id])
        XCTAssertNotNil(history.loadError)
        reloadFromDatabase()
        XCTAssertNil(history.loadError)
        XCTAssertEqual(history.errorMessage, networkError)
        history.networkError = ConfirmationRefreshResult.completed(failedLookups: 0).errorMessage
        XCTAssertNil(history.errorMessage)
        history.networkError = networkError
        history.clearErrors()
        XCTAssertNil(history.errorMessage)
        XCTAssertEqual(history.payments.map(\.id), [id])
    }

    func testAutomaticPollPublishesPartialFailureAndLaterSuccess() async throws {
        _ = try recordPendingPayment(txid: "poll_result")
        blockHeightService.setHeightSilently(105)
        mockProvider.failingTxids = ["poll_result"]
        var results: [ConfirmationRefreshResult] = []
        pollingService.onRefreshResult = { results.append($0) }

        await pollingService.pollOnce()
        mockProvider.failingTxids = []
        mockProvider.heightMap["poll_result"] = 100
        await pollingService.pollOnce()

        XCTAssertEqual(results, [.completed(failedLookups: 1), .completed(failedLookups: 0)])
    }

    func testAutomaticPollWithNothingPendingPublishesNothing() async {
        blockHeightService.setHeightSilently(105)
        var results: [ConfirmationRefreshResult] = []
        pollingService.onRefreshResult = { results.append($0) }

        await pollingService.pollOnce()

        XCTAssertTrue(results.isEmpty)
        XCTAssertEqual(mockProvider.lookupCount, 0)
    }

    func testHistoryBannerSetByTipFailureAndKeptUntilCleanResult() {
        var history = HistoryContent()
        history.apply(refreshResult: .chainTipUnavailable)
        XCTAssertEqual(history.errorMessage, ConfirmationRefreshResult.chainTipUnavailable.errorMessage)
        XCTAssertNotNil(history.errorMessage)

        history.apply(refreshResult: .timedOut)
        XCTAssertNotNil(history.errorMessage)
        history.apply(refreshResult: .completed(failedLookups: 1))
        XCTAssertNotNil(history.errorMessage)

        history.apply(refreshResult: .completed(failedLookups: 0))
        XCTAssertNil(history.errorMessage)
    }

    func testRevalidationDoesNotReportSuccessWhenTipRefreshFails() async {
        blockHeightService.setHeightSilently(105)
        mockProvider.currentHeightFails = true
        var results: [ConfirmationRefreshResult] = []
        pollingService.onRefreshResult = { results.append($0) }

        await pollingService.revalidateRecentPayments()

        XCTAssertEqual(results, [.chainTipUnavailable])
    }

    // MARK: - Fair share of confirmation lookups

    /// Unconfirmed deposits, each a second newer than the one before.
    private func recordDeposits(_ count: Int) throws {
        for index in 0..<count {
            XCTAssertEqual(try db.onchainRepo.recordWebSocketReceive(
                txid: "flood_\(index)", address: "bc1qtracked", amountMsat: 1_000_000,
                amountUSD: nil, btcPrice: nil, balanceCounted: false
            ), .inserted)
            try db.rawSQL.execute(
                "UPDATE payments SET created_at = created_at + ? WHERE txid = ?",
                params: [.integer(Int64(index)), .text("flood_\(index)")]
            )
        }
    }

    func testNewerUnconfirmedDepositsDoNotStarveAnOlderSend() async throws {
        let passes: [(String, (ConfirmationPollingService) async throws -> Void)] = [
            ("poll", { await $0.pollOnce() }),
            ("refresh", { _ = try await $0.refresh() }),
            ("revalidation", { await $0.revalidateRecentPayments() })
        ]
        try recordDeposits(60)
        blockHeightService.setHeightSilently(105)
        mockProvider.mockCurrentHeight = 105
        for (name, pass) in passes {
            let send = try recordOnchain(paymentId: name, txid: "old_\(name)", ageSeconds: 60)
            mockProvider.heightMap["old_\(name)"] = 100
            // Each pass has a better than even chance of asking, so 60 misses in a row do not happen.
            for _ in 0..<60 where try db.paymentRepo.getPayment(byId: send)?.status == "pending" {
                try await pass(pollingService)
            }
            XCTAssertEqual(try db.paymentRepo.getPayment(byId: send)?.status, "completed", name)
        }
        XCTAssertFalse(try db.paymentRepo.hasPendingOutgoingPayment())
    }

    func testEveryPassAsksForTheNewestRowsWithinTheLimitAndReachesAllOthers() throws {
        try recordDeposits(120)
        let newest = (120 - ConfirmationPolicy.newestPerPass..<120).reversed().map { "flood_\($0)" }
        var seen = Set<String>()
        for _ in 0..<150 {
            let rows = try db.paymentRepo.paymentsNeedingConfirmation()
            XCTAssertEqual(rows.count, ConfirmationPolicy.maxLookupsPerPass)
            XCTAssertEqual(Array(rows.compactMap(\.txid).prefix(newest.count)), newest)
            XCTAssertEqual(rows.map(\.createdAt), rows.map(\.createdAt).sorted(by: >), "newest first")
            seen.formUnion(rows.compactMap(\.txid))
        }
        XCTAssertEqual(seen.count, 120)
    }

    func testPaymentsOfOneSecondKeepTheirSavedOrderAndOnlyWaitingOnesAreAsked() throws {
        func record(_ id: String, _ type: String, status: String = "pending", txid: String?) throws {
            XCTAssertTrue(try db.paymentRepo.recordPayment(
                paymentId: id, paymentType: type, direction: "received", amountMsat: 1_000_000,
                amountUSD: nil, btcPrice: nil, counterparty: nil, status: status, txid: txid
            ))
        }
        for index in 0..<60 {
            try record("same_\(index)", index.isMultiple(of: 2) ? "onchain" : "channel_close", txid: "same_\(index)")
        }
        // Saved last, so any of these would be among the newest if it counted as waiting.
        try record("failed", "onchain", status: "failed", txid: "failed")
        try record("splice", "splice_in", txid: "splice")
        try record("no_txid", "onchain", txid: nil)
        try record("empty_txid", "onchain", txid: "")
        try record("confirmed", "onchain", status: "completed", txid: "confirmed")
        try db.rawSQL.execute(
            "UPDATE payments SET confirmations = ? WHERE payment_id = 'confirmed'",
            params: [.integer(Int64(ConfirmationPolicy.defaultRequiredConfirmations))]
        )
        try db.rawSQL.execute("UPDATE payments SET created_at = 1000")

        let newest = Set((60 - ConfirmationPolicy.newestPerPass..<60).map { "same_\($0)" })
        for _ in 0..<20 {
            let rows = try db.paymentRepo.paymentsNeedingConfirmation()
            let txids = rows.compactMap(\.txid)
            XCTAssertEqual(rows.count, ConfirmationPolicy.maxLookupsPerPass)
            XCTAssertEqual(rows.map(\.id), rows.map(\.id).sorted(), "saved order")
            XCTAssertTrue(newest.isSubset(of: txids), "the last saved ones count as the newest")
            XCTAssertTrue(txids.allSatisfy { $0.hasPrefix("same_") })
        }
    }

    // MARK: - Stale pending onchain rows and receive address check

    private static let fifteenDays: Int64 = 15 * 86400
    private static let thirteenDays: Int64 = 13 * 86400

    private func recordOnchain(
        paymentId: String,
        direction: String = "sent",
        txid: String?,
        address: String? = nil,
        ageSeconds: Int64 = 0
    ) throws -> Int64 {
        _ = try db.paymentRepo.recordPayment(
            paymentId: paymentId,
            paymentType: "onchain",
            direction: direction,
            amountMsat: 100_000_000,
            amountUSD: 50.0,
            btcPrice: 50_000,
            counterparty: nil,
            status: "pending",
            txid: txid,
            address: address
        )
        let id = try XCTUnwrap(db.paymentRepo.payment(paymentId: paymentId)).id
        try db.rawSQL.execute(
            "UPDATE payments SET created_at = created_at - ? WHERE id = ?",
            params: [.integer(ageSeconds), .integer(id)]
        )
        return id
    }

    func testPassFailsStaleTxidlessOnchainRowsEvenWithoutTip() async throws {
        let stale = try recordOnchain(paymentId: "stale_no_txid", txid: nil, ageSeconds: Self.fifteenDays)
        let young = try recordOnchain(paymentId: "young_no_txid", txid: nil, ageSeconds: Self.thirteenDays)
        pollingService.walletReceiveTxids = { [] }

        // No chain tip yet: the age-out still runs and is published.
        await pollingService.pollOnce()

        XCTAssertEqual(try db.paymentRepo.getPayment(byId: stale)?.status, "failed")
        XCTAssertEqual(try db.paymentRepo.getPayment(byId: young)?.status, "pending")
        XCTAssertEqual(updateCount, 1)
        XCTAssertEqual(mockProvider.lookupCount, 0)
    }

    func testStaleFallbackReceiveCompletesWhileTheWalletListsItsCandidate() async throws {
        let arrived = try recordFallbackDeposit(id: "arrived", candidates: ["tx_kept", "tx_other"])
        let dropped = try recordFallbackDeposit(id: "dropped", candidates: ["tx_gone"])
        let unknown = try recordFallbackDeposit(id: "unknown", candidates: [])
        pollingService.walletReceiveTxids = { ["tx_kept"] }

        await pollingService.pollOnce()

        XCTAssertEqual(try db.paymentRepo.getPayment(byId: arrived)?.status, "completed")
        XCTAssertEqual(try db.paymentRepo.getPayment(byId: dropped)?.status, "failed")
        XCTAssertEqual(try db.paymentRepo.getPayment(byId: unknown)?.status, "failed")
    }

    func testStaleTxidlessRowsWaitForAReadableWallet() async throws {
        // The default wallet reader is unreadable until AppState wires the node in.
        let id = try recordFallbackDeposit(id: "waiting", candidates: ["tx_kept"])

        await pollingService.pollOnce()

        XCTAssertEqual(try db.paymentRepo.getPayment(byId: id)?.status, "pending")
    }

    private func recordFallbackDeposit(id: String, candidates: Set<String>) throws -> Int64 {
        let deposit = DepositRecordInput(
            depositId: id, depositSats: 50000, amountUSD: 25, btcPrice: 50000, candidateTxids: candidates
        )
        XCTAssertTrue(UnknownAddressDepositRecorder(databaseService: db).record(deposit: deposit, address: nil))
        let row = try XCTUnwrap(db.paymentRepo.payment(paymentId: id)).id
        try db.rawSQL.execute(
            "UPDATE payments SET created_at = created_at - ? WHERE id = ?",
            params: [.integer(Self.fifteenDays), .integer(row)]
        )
        return row
    }

    func testRefreshFailsStaleRowOnlyWhenEveryExplorerReturns404() async throws {
        let id = try recordOnchain(paymentId: "gone", txid: "tx_gone", ageSeconds: Self.fifteenDays)
        mockProvider.mockCurrentHeight = 105
        mockProvider.notFoundTxids = ["tx_gone"]

        let result = try await pollingService.refresh()

        XCTAssertEqual(result, .completed(failedLookups: 0))
        XCTAssertEqual(try db.paymentRepo.getPayment(byId: id)?.status, "failed")
        XCTAssertEqual(updateCount, 1)
    }

    func testAbsentRowIsLookedUpAgainBeforeItFails() async throws {
        let slow = try recordOnchain(paymentId: "slow", txid: "tx_slow", ageSeconds: Self.fifteenDays)
        let back = try recordOnchain(
            paymentId: "back",
            direction: "received",
            txid: "tx_back",
            address: "bc1qexpected",
            ageSeconds: Self.fifteenDays
        )
        // Newest first: the slow row comes before the one that reappears.
        try db.rawSQL.execute("UPDATE payments SET created_at = created_at + 10 WHERE id = ?", params: [.integer(slow)])
        pollingService.onReceiveDropped = { [weak self] txid, sats in self?.droppedReceives[txid] = sats }
        mockProvider.mockCurrentHeight = 105
        mockProvider.notFoundTxids = ["tx_back"]
        mockProvider.delayByTxid = ["tx_slow": 100_000_000]
        // tx_back is back in the mempool by the time the slow lookup answers.
        mockProvider.afterLookup = { [mockProvider] txid in
            if txid == "tx_slow" { mockProvider?.notFoundTxids = [] }
        }

        let result = try await pollingService.refresh()

        XCTAssertEqual(result, .completed(failedLookups: 0))
        XCTAssertEqual(try db.paymentRepo.getPayment(byId: slow)?.status, "pending")
        XCTAssertEqual(try db.paymentRepo.getPayment(byId: back)?.status, "pending")
        XCTAssertEqual(droppedReceives, [:])
    }

    func testOutageLeavesStaleRowPollable() async throws {
        let id = try recordOnchain(paymentId: "outage", txid: "tx_outage", ageSeconds: Self.fifteenDays)
        mockProvider.mockCurrentHeight = 105
        mockProvider.failingTxids = ["tx_outage"]

        let result = try await pollingService.refresh()

        XCTAssertEqual(result, .completed(failedLookups: 1))
        XCTAssertEqual(try db.paymentRepo.getPayment(byId: id)?.status, "pending")
        XCTAssertEqual(updateCount, 0)
    }

    func testNotFoundYoungOrConfirmedRowStaysPending() async throws {
        let young = try recordOnchain(paymentId: "young", txid: "tx_young", ageSeconds: Self.thirteenDays)
        let confirmed = try recordOnchain(paymentId: "conf", txid: "tx_conf", ageSeconds: Self.fifteenDays)
        try db.rawSQL.execute("UPDATE payments SET confirmations = 2 WHERE id = ?", params: [.integer(confirmed)])
        mockProvider.mockCurrentHeight = 105
        mockProvider.notFoundTxids = ["tx_young", "tx_conf"]

        let result = try await pollingService.refresh()

        XCTAssertEqual(result, .completed(failedLookups: 0), "not indexed yet is pending, not a failed lookup")
        XCTAssertEqual(try db.paymentRepo.getPayment(byId: young)?.status, "pending")
        XCTAssertEqual(try db.paymentRepo.getPayment(byId: confirmed)?.status, "pending")
    }

    func testReceiveAddressMismatchClearsTxid() async throws {
        let id = try recordOnchain(
            paymentId: "recv_mismatch", direction: "received", txid: "tx_other", address: "bc1qexpected"
        )
        mockProvider.mockCurrentHeight = 105
        mockProvider.heightMap["tx_other"] = 100
        mockProvider.mismatchedTxids = ["tx_other"]
        pollingService.walletReceiveTxids = { [] }
        var mismatched: [String] = []
        pollingService.onReceiveTxidMismatch = { mismatched.append($0) }

        let result = try await pollingService.refresh()

        XCTAssertEqual(result, .completed(failedLookups: 0))
        let row = try XCTUnwrap(db.paymentRepo.getPayment(byId: id))
        XCTAssertNil(row.txid)
        XCTAssertEqual(row.status, "pending")
        XCTAssertEqual(row.confirmations, 0)
        XCTAssertEqual(mismatched, ["tx_other"])
        XCTAssertEqual(updateCount, 1)
    }

    /// The balance path records a deposit the node identified with the then-current receive address,
    /// not the earlier one the payer used. The wallet proves the txid is ours, so it is kept.
    func testWalletIdentifiedDepositToAnEarlierAddressKeepsItsTxidAndConfirms() async throws {
        let txid = String(repeating: "7e", count: 32)
        let currentAddress = "bc1qcurrentreceiveaddress"
        let row = try recordIdentifiedDeposit(txid: txid, address: currentAddress)
        mockProvider.mockCurrentHeight = 105
        mockProvider.heightMap[txid] = 100
        mockProvider.mismatchedTxids = [txid]
        pollingService.walletReceiveTxids = { [txid] }
        var mismatched: [String] = []
        pollingService.onReceiveTxidMismatch = { mismatched.append($0) }

        let result = try await pollingService.refresh()

        XCTAssertEqual(result, .completed(failedLookups: 0))
        let updated = try XCTUnwrap(db.paymentRepo.getPayment(byId: row))
        XCTAssertEqual(updated.txid, txid, "the deposit lost its txid")
        XCTAssertEqual(updated.confirmations, 6)
        XCTAssertEqual(mismatched, [])
        // A later splice-out to it, after the receive address rotated, is still a self-send.
        XCTAssertTrue(db.onchainRepo.isOwnReceiveAddress(
            currentAddress,
            currentReceiveAddress: "bc1qnewerreceiveaddress"
        ))
    }

    func testMismatchedReceiveTxidIsKeptWhileTheWalletIsUnreadable() async throws {
        let txid = String(repeating: "7f", count: 32)
        let row = try recordIdentifiedDeposit(txid: txid, address: "bc1qcurrentreceiveaddress")
        mockProvider.mockCurrentHeight = 105
        mockProvider.heightMap[txid] = 100
        mockProvider.mismatchedTxids = [txid]
        pollingService.walletReceiveTxids = { nil }

        let result = try await pollingService.refresh()

        XCTAssertEqual(result, .completed(failedLookups: 0))
        let updated = try XCTUnwrap(db.paymentRepo.getPayment(byId: row))
        XCTAssertEqual(updated.txid, txid)
        XCTAssertEqual(updated.confirmations, 0)
    }

    private func recordIdentifiedDeposit(txid: String, address: String) throws -> Int64 {
        let recorder = IdentifiedDepositRecorder(
            txid: txid,
            databaseService: db,
            fallback: UnknownAddressDepositRecorder(databaseService: db)
        )
        let deposit = DepositRecordInput(
            depositId: "onchain_deposit_\(txid)", depositSats: 50000, amountUSD: 25, btcPrice: 50000
        )
        XCTAssertTrue(recorder.record(deposit: deposit, address: address))
        let paymentId = OnchainReceiveRepository.receivePaymentId(txid: txid)
        return try XCTUnwrap(db.paymentRepo.payment(paymentId: paymentId)).id
    }

    func testReceiveCheckStatusIsReusedWithoutSecondLookup() async throws {
        let id = try recordOnchain(
            paymentId: "recv_ok", direction: "received", txid: "tx_recv", address: "bc1qexpected"
        )
        mockProvider.mockCurrentHeight = 105
        mockProvider.heightMap["tx_recv"] = 100

        let result = try await pollingService.refresh()

        XCTAssertEqual(result, .completed(failedLookups: 0))
        XCTAssertEqual(try db.paymentRepo.getPayment(byId: id)?.confirmations, 6)
        XCTAssertEqual(mockProvider.receiveCheckCount, 1)
        XCTAssertEqual(mockProvider.lookupCount, 1)
    }

    func testStaleReceiveNotFoundOnAddressCheckFailsRow() async throws {
        let id = try recordOnchain(
            paymentId: "recv_gone",
            direction: "received",
            txid: "tx_recv_gone",
            address: "bc1qexpected",
            ageSeconds: Self.fifteenDays
        )
        mockProvider.mockCurrentHeight = 105
        mockProvider.notFoundTxids = ["tx_recv_gone"]

        let result = try await pollingService.refresh()

        XCTAssertEqual(result, .completed(failedLookups: 0))
        XCTAssertEqual(try db.paymentRepo.getPayment(byId: id)?.status, "failed")
    }

    func testStaleReceiveNotFoundIsReportedDropped() async throws {
        pollingService.onReceiveDropped = { [weak self] txid, sats in self?.droppedReceives[txid] = sats }
        let id = try recordOnchain(
            paymentId: "recv_gone",
            direction: "received",
            txid: "tx_recv_gone",
            address: "bc1qexpected",
            ageSeconds: Self.fifteenDays
        )
        mockProvider.mockCurrentHeight = 105
        mockProvider.notFoundTxids = ["tx_recv_gone"]

        _ = try await pollingService.refresh()

        XCTAssertEqual(try db.paymentRepo.getPayment(byId: id)?.status, "failed")
        XCTAssertEqual(droppedReceives, ["tx_recv_gone": 100_000])
    }

    func testRefreshResolvesMultiplePendingPaymentsConcurrently() async throws {
        let txids = (0 ..< 8).map { "refresh_concurrent_\($0)" }
        let ids = try txids.map { try recordPendingPayment(txid: $0) }
        blockHeightService.setHeightSilently(105)
        mockProvider.mockCurrentHeight = 105
        for txid in txids {
            mockProvider.heightMap[txid] = 103
        }
        mockProvider.lookupDelayNanoseconds = 100_000_000
        pollingService = makePollingService(timeout: .seconds(5), manual: true)

        let start = ContinuousClock.now
        let result = try await pollingService.refresh()
        let elapsed = start.duration(to: .now)

        XCTAssertEqual(result, .completed(failedLookups: 0))
        XCTAssertLessThan(elapsed, .milliseconds(550), "Expected concurrent bounded resolution, took \(elapsed)")
        for id in ids {
            XCTAssertEqual(try db.paymentRepo.getPayment(byId: id)?.confirmations, 3)
        }
    }

    func testQueuedRemovalKeepsReceiveThatReappearedDuringEarlierLookup() async throws {
        let first = String(repeating: "a", count: 64)
        let second = String(repeating: "b", count: 64)
        for txid in [first, second] {
            _ = try db.paymentRepo.recordPayment(
                paymentId: "receive-\(txid)",
                paymentType: "onchain",
                direction: "received",
                amountMsat: 50_000_000,
                amountUSD: nil,
                btcPrice: nil,
                counterparty: nil,
                status: "pending",
                txid: txid
            )
            try db.paymentRepo.deferRemovalCheck(txid: txid)
        }
        let service = ConfirmationPollingService(
            databaseService: db,
            blockHeightService: blockHeightService,
            confirmationService: ConfirmationService(provider: mockProvider),
            presenceProvider: ReappearingTxPresence(slowTxid: first)
        )
        service.onReceiveDropped = { [weak self] txid, sats in self?.droppedReceives[txid] = sats }

        await service.retryRemovalChecks()

        XCTAssertEqual(db.paymentRepo.payment(paymentId: "receive-\(second)")?.status, "pending")
        XCTAssertEqual(droppedReceives, [:], "an absence seen before the receive came back fails nothing")
    }

    private func makePollingService(timeout: Duration, manual: Bool = false) -> ConfirmationPollingService {
        ConfirmationPollingService(
            databaseService: db,
            blockHeightService: blockHeightService,
            confirmationService: ConfirmationService(provider: mockProvider),
            manualTipProvider: manual ? mockProvider : nil,
            manualConfirmationService: manual ? ConfirmationService(provider: mockProvider) : nil,
            manualRefreshTimeout: timeout
        )
    }
}

private final class HangingConfirmationURLProtocol: URLProtocol {
    private static let lock = NSLock()
    private static var started = 0
    private static var stopped = 0
    private static var requestStopped: XCTestExpectation?
    private var cancellationExpectation: XCTestExpectation?
    static var startedCount: Int { lock.withLock { started } }
    static var stoppedCount: Int { lock.withLock { stopped } }

    static func reset(requestStopped: XCTestExpectation) {
        lock.withLock {
            started = 0
            stopped = 0
            Self.requestStopped = requestStopped
        }
    }

    override class func canInit(with _: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        if request.url!.path == "/blocks/tip/height" {
            let response = HTTPURLResponse(url: request.url!, statusCode: 200, httpVersion: nil, headerFields: nil)!
            client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
            client?.urlProtocol(self, didLoad: Data("105".utf8))
            client?.urlProtocolDidFinishLoading(self)
        } else {
            Self.lock.withLock {
                Self.started += 1
                cancellationExpectation = Self.requestStopped
            }
        }
    }

    override func stopLoading() {
        if request.url?.path != "/blocks/tip/height" {
            let requestStopped = Self.lock.withLock {
                Self.stopped += 1
                return cancellationExpectation
            }
            requestStopped?.fulfill()
        }
    }
}

private final class SettableTxPresence: TxPresenceProviding, @unchecked Sendable {
    var known: Bool?
    func isKnown(txid _: String) async -> Bool? { known }
}

private struct StubTxPresence: TxPresenceProviding {
    let known: Bool?
    func isKnown(txid _: String) async -> Bool? { known }
}

/// The slow txid's lookup is known; every other transaction is absent until it returns, as if it
/// reappeared in the mempool while that lookup ran.
private final class ReappearingTxPresence: TxPresenceProviding, @unchecked Sendable {
    let slowTxid: String
    private let lock = NSLock()
    private var reappeared = false

    init(slowTxid: String) {
        self.slowTxid = slowTxid
    }

    func isKnown(txid: String) async -> Bool? {
        guard txid == slowTxid else { return lock.withLock { reappeared } }
        try? await Task.sleep(nanoseconds: 50_000_000)
        lock.withLock { reappeared = true }
        return true
    }
}

final class HeaderChainPolicyTests: XCTestCase {
    func testStepClassifiesAppendCatchUpAndReorg() {
        XCTAssertEqual(
            HeaderChainPolicy.step(tipHeight: 100, tipHash: "a", incomingHeight: 101, incomingPrevHash: "a"),
            .append
        )
        XCTAssertEqual(
            HeaderChainPolicy.step(tipHeight: 100, tipHash: "a", incomingHeight: 105, incomingPrevHash: "x"),
            .catchUp
        )
        XCTAssertEqual(
            HeaderChainPolicy.step(tipHeight: 100, tipHash: "a", incomingHeight: 101, incomingPrevHash: "x"),
            .reorg
        )
        XCTAssertEqual(
            HeaderChainPolicy.step(tipHeight: 100, tipHash: "a", incomingHeight: 99, incomingPrevHash: "x"),
            .reorg
        )
    }

    func testStepDoesNotOverflowOnAMaximumHeightTip() {
        XCTAssertEqual(
            HeaderChainPolicy.step(tipHeight: .max, tipHash: "a", incomingHeight: 800_001, incomingPrevHash: "x"),
            .reorg
        )
        XCTAssertEqual(
            HeaderChainPolicy.step(tipHeight: .max - 1, tipHash: "a", incomingHeight: .max, incomingPrevHash: "x"),
            .reorg
        )
    }

    func testCanStoreLimitsTheLeadOverTheVerifiedTip() {
        let lead = HeaderChainPolicy.maxLeadOverVerifiedTip
        XCTAssertTrue(HeaderChainPolicy.canStore(incomingHeight: 900_000, verifiedTip: 0))
        XCTAssertTrue(HeaderChainPolicy.canStore(incomingHeight: 90, verifiedTip: 100))
        XCTAssertTrue(HeaderChainPolicy.canStore(incomingHeight: 100 + lead, verifiedTip: 100))
        XCTAssertFalse(HeaderChainPolicy.canStore(incomingHeight: 101 + lead, verifiedTip: 100))
        XCTAssertFalse(HeaderChainPolicy.canStore(incomingHeight: .max, verifiedTip: 100))
    }
}
