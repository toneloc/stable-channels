import XCTest
@testable import StableChannels

/// One transaction as the explorer lists it.
private func tx(_ txid: String, outputs: [(String, Int64)], blockTime: Int64? = nil) -> [String: Any] {
    var status: [String: Any] = ["confirmed": blockTime != nil]
    if let blockTime { status["block_time"] = blockTime }
    return [
        "txid": txid,
        "vout": outputs.map { ["scriptpubkey_address": $0.0, "value": $0.1] },
        "status": status
    ]
}

private func json(_ txs: [[String: Any]]) throws -> Data {
    try JSONSerialization.data(withJSONObject: txs)
}

private extension DatabaseService {
    /// A balance-delta placeholder as KnownAddressDepositRecorder writes it. Returns its row id.
    @discardableResult
    func recordPlaceholder(_ sats: Int64, address: String = "addr", candidates: Set<String> = []) throws -> Int64 {
        let resolutionId = try XCTUnwrap(onchainRepo.insertOnchainReceiveResolution(address: address))
        let paymentId = "onchain_deposit_\(UUID().uuidString)"
        try onchainRepo.recordDepositCandidates(paymentId: paymentId, txids: candidates)
        XCTAssertTrue(onchainRepo.recordOnchainPaymentWithResolution(
            paymentId: paymentId,
            amountMsat: sats * 1000,
            amountUSD: nil,
            btcPrice: nil,
            resolutionId: resolutionId
        ))
        return try XCTUnwrap(rawSQL.query("SELECT MAX(id) FROM payments").first?.optInt64(0))
    }
}

/// Pure receive-recovery rules: Esplora parsing, merged placeholders, wallet-list adoption.
final class MissedReceiveRecoveryTests: XCTestCase {
    private let address = "bc1qaddr"
    private let now: Int64 = 1_800_000_000
    private let txA = String(repeating: "a", count: 64)
    private let txB = String(repeating: "b", count: 64)
    private let txC = String(repeating: "c", count: 64)

    // MARK: - Esplora parsing

    func testSumsOnlyOutputsPayingTheAddress() throws {
        let data = try json([tx(
            txA,
            outputs: [(address, 5_000), ("bc1qother", 9_000), (address, 2_000)],
            blockTime: now
        )])

        let receives = EsploraTransaction.recentReceives(json: data, address: address, nowSecs: now)

        XCTAssertEqual(receives, [.init(txid: txA, sats: 7_000, timeSecs: now)])
    }

    func testUnconfirmedCountsAsNow() throws {
        let data = try json([tx(txA, outputs: [(address, 5_000)])])

        let receives = EsploraTransaction.recentReceives(json: data, address: address, nowSecs: now)

        XCTAssertEqual(receives?.first?.timeSecs, now)
    }

    func testDropsOldDustUnrelatedAndInvalidTxids() throws {
        let window = MissedReceiveRecovery.windowSeconds
        let data = try json([
            tx(txA, outputs: [(address, 5_000)], blockTime: now - window - 1),
            tx(txB, outputs: [(address, DepositAttribution.minDepositSats - 1)], blockTime: now),
            tx(txC, outputs: [("bc1qother", 50_000)], blockTime: now),
            tx("not-a-txid", outputs: [(address, 50_000)], blockTime: now),
            tx(
                String(repeating: "d", count: 64),
                outputs: [(address, DepositAttribution.minDepositSats)],
                blockTime: now - window
            )
        ])

        let receives = EsploraTransaction.recentReceives(json: data, address: address, nowSecs: now)

        XCTAssertEqual(receives?.map(\.txid), [String(repeating: "d", count: 64)])
    }

    func testNonListBodyIsNil() {
        XCTAssertNil(EsploraTransaction.recentReceives(json: Data("{}".utf8), address: address, nowSecs: now))
        XCTAssertEqual(EsploraTransaction.recentReceives(json: Data("[]".utf8), address: address, nowSecs: now), [])
    }

    func testSatsPaidToRejectsOverflowAndNonPositiveValues() {
        XCTAssertEqual(
            EsploraTransaction.satsPaidTo(tx(txA, outputs: [(address, .max), (address, 1)]), address: address),
            0
        )
        XCTAssertEqual(EsploraTransaction.satsPaidTo(tx(txA, outputs: [(address, -5)]), address: address), 0)
        XCTAssertEqual(EsploraTransaction.satsPaidTo(["txid": txA], address: address), 0)
    }

    func testSatsPaidToRejectsTotalsAboveTheSupply() {
        let cap = OnchainAmount.maxSats
        XCTAssertEqual(EsploraTransaction.satsPaidTo(tx(txA, outputs: [(address, cap)]), address: address), cap)
        XCTAssertEqual(EsploraTransaction.satsPaidTo(tx(txA, outputs: [(address, cap + 1)]), address: address), 0)
        XCTAssertEqual(
            EsploraTransaction.satsPaidTo(tx(txA, outputs: [(address, cap), (address, 1)]), address: address),
            0
        )
    }

    func testCheckIsThrottled() {
        let interval = MissedReceiveRecovery.checkIntervalSeconds
        XCTAssertTrue(MissedReceiveRecovery.isCheckDue(lastCheckSecs: 0, nowSecs: now))
        XCTAssertFalse(MissedReceiveRecovery.isCheckDue(lastCheckSecs: now - interval + 1, nowSecs: now))
        XCTAssertTrue(MissedReceiveRecovery.isCheckDue(lastCheckSecs: now - interval, nowSecs: now))
    }

    // MARK: - Recording a pass

    private func receive(_ txid: String) -> MissedReceiveRecovery.Receive {
        .init(txid: txid, sats: 5_000, timeSecs: now)
    }

    func testRecordEachReadsTheSpliceFlagOnceAndReturnsOnlyCommittedReceives() {
        struct InsertFailed: Error {}
        var reads = 0
        var failures = 0

        let recorded = MissedReceiveRecovery.recordEach(
            [receive(txA), receive(txB), receive(txC)],
            spliceWithoutTxid: { reads += 1; return false },
            record: { receive in
                if receive.txid == txA { throw InsertFailed() }
                return receive.txid == txC
            },
            onFailure: { _ in failures += 1 }
        )

        XCTAssertEqual(reads, 1)
        XCTAssertEqual(failures, 1)
        XCTAssertEqual(recorded.map(\.txid), [txC], "a failed or already recorded receive is not returned")
    }

    func testRecordEachSkipsOnlyTheReceiveWhoseSpliceReadFails() {
        struct ReadFailed: Error {}
        var reads = 0
        var failures = 0

        let recorded = MissedReceiveRecovery.recordEach(
            [receive(txA), receive(txB), receive(txC)],
            spliceWithoutTxid: {
                reads += 1
                if reads == 1 { throw ReadFailed() }
                return false
            },
            record: { _ in true },
            onFailure: { _ in failures += 1 }
        )

        XCTAssertEqual(failures, 1)
        XCTAssertEqual(reads, 2, "a failed read is retried for the next receive, then reused")
        XCTAssertEqual(recorded.map(\.txid), [txB, txC])
    }

    func testRecordEachRecordsNothingWhileASpliceHasNoTxid() {
        var records = 0

        let recorded = MissedReceiveRecovery.recordEach(
            [receive(txA), receive(txB)],
            spliceWithoutTxid: { true },
            record: { _ in records += 1; return true },
            onFailure: { _ in XCTFail("no failure expected") }
        )

        XCTAssertTrue(recorded.isEmpty)
        XCTAssertEqual(records, 0)
    }

    // MARK: - Wallet-list adoption

    func testCandidatesNeedARecordedCandidateTheWalletListsAtTheExactAmount() {
        let row = ReceiveTxidAdoption.Placeholder(
            id: 1,
            address: address,
            amountMsat: 2_323_000,
            candidateTxids: [txA, txB]
        )
        // txC pays the same amount but is not a candidate; txB is one, at another amount.
        let wallet = WalletInboundOnchain(txids: [txA, txB, txC], sats: [txA: 2_323, txB: 5_000, txC: 2_323])

        XCTAssertEqual(
            ReceiveTxidAdoption.candidates(placeholders: [row], wallet: wallet, recordedTxids: []),
            [.init(rowId: 1, txid: txA)]
        )
        XCTAssertEqual(
            ReceiveTxidAdoption.candidates(placeholders: [row], wallet: wallet, recordedTxids: [txA]),
            []
        )
        // A placeholder without candidates (written before they were recorded) is never adopted.
        let legacy = ReceiveTxidAdoption.Placeholder(id: 2, address: address, amountMsat: 2_323_000)
        XCTAssertEqual(ReceiveTxidAdoption.candidates(placeholders: [legacy], wallet: wallet, recordedTxids: []), [])
    }

    func testAdoptsOnlyRowsPaidByOneDistinctTxid() {
        let adoptions = ReceiveTxidAdoption.adoptions(paying: [
            .init(rowId: 1, txid: txA),
            .init(rowId: 1, txid: txA),
            .init(rowId: 2, txid: txB),
            .init(rowId: 2, txid: txC)
        ])

        XCTAssertEqual(adoptions, [1: txA])
    }

    // MARK: - Deposit baseline

    func testDepositBaselineSeedsFromBalanceCacheOnceThenPersists() throws {
        let suite = "MissedReceiveRecoveryTests-\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        func load(_ defaults: UserDefaults?) -> OnchainDepositBaseline {
            OnchainDepositBaselineStore.load(defaults: defaults, seedSatsKey: "cached", seedTxidsKey: "cachedTxids")
        }
        defaults.set(42_000, forKey: "cached")
        defaults.set([txA], forKey: "cachedTxids")

        XCTAssertEqual(load(defaults).sats, 42_000)
        XCTAssertEqual(load(defaults).txids, [txA])
        // The cache keeps refreshing while detection is deferred; the baseline must not follow it.
        defaults.set(99_000, forKey: "cached")
        defaults.set([txA, txB], forKey: "cachedTxids")
        XCTAssertEqual(load(defaults).sats, 42_000)
        XCTAssertEqual(load(defaults).txids, [txA])

        OnchainDepositBaselineStore.save(OnchainDepositBaseline(sats: 50_000, txids: [txB]), defaults: defaults)
        XCTAssertEqual(load(defaults).sats, 50_000)
        XCTAssertEqual(load(defaults).txids, [txB])

        OnchainDepositBaselineStore.save(OnchainDepositBaseline(sats: 0, txids: nil), defaults: defaults)
        XCTAssertEqual(load(defaults).sats, 0)
        XCTAssertNil(load(defaults).txids)
        XCTAssertEqual(load(nil).sats, 0)
        XCTAssertNil(load(nil).txids)
    }
}

/// Receive rows in SQLite: missed-receive recording, placeholder adoption, merged
/// placeholders (#317), wallet-list txid adoption. Ported from the Android
/// OnchainMissedReceiveDatabaseServiceTest.
final class OnchainReceiveRecoveryRepositoryTests: XCTestCase {
    private var service: DatabaseService!
    private var dataDir: URL!
    private var repo: OnchainReceiveRepository { service.onchainRepo }

    override func setUpWithError() throws {
        try super.setUpWithError()
        dataDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("OnchainReceiveRecoveryRepositoryTests-\(UUID().uuidString)")
        service = try DatabaseService(dataDir: dataDir)
    }

    override func tearDown() {
        service = nil
        try? FileManager.default.removeItem(at: dataDir)
        super.tearDown()
    }

    @discardableResult
    private func missed(_ txid: String, _ sats: Int64, address: String = "addr") throws -> Bool {
        try repo.recordMissedReceive(
            txid: txid,
            amountSats: sats,
            amountUSD: nil,
            btcPrice: nil,
            address: address,
            balanceCounted: true,
            hasSpliceWithoutTxid: try service.spliceRepo.hasPendingSpliceWithoutTxid()
        )
    }

    @discardableResult
    private func placeholder(_ sats: Int64, address: String = "addr", candidates: Set<String> = []) throws -> Int64 {
        try service.recordPlaceholder(sats, address: address, candidates: candidates)
    }

    private func complete(_ id: Int64) throws {
        try service.rawSQL.execute("UPDATE payments SET status = 'completed' WHERE id = ?", params: [.integer(id)])
    }

    private func record(_ paymentId: String, _ type: String, sats: Int64, status: String, txid: String? = nil) throws {
        _ = try service.paymentRepo.recordPayment(
            paymentId: paymentId,
            paymentType: type,
            direction: "received",
            amountMsat: UInt64(sats * 1000),
            amountUSD: nil,
            btcPrice: nil,
            counterparty: nil,
            status: status,
            txid: txid
        )
    }

    private struct Pending: Hashable {
        let txid: String?
        let sats: Int64
    }

    private func pending() throws -> Set<Pending> {
        let rows = try service.rawSQL.query(
            """
            SELECT txid, amount_msat FROM payments
            WHERE payment_type = 'onchain' AND direction = 'received' AND status = 'pending'
            """
        )
        return Set(rows.map { Pending(txid: $0.optString(0), sats: $0.int64(1) / 1000) })
    }

    // MARK: - Missed receives

    func testRecordsMissingDepositOnce() throws {
        XCTAssertTrue(try missed("tx1", 11_732))
        XCTAssertFalse(try missed("tx1", 11_732))
        XCTAssertEqual(try pending(), [Pending(txid: "tx1", sats: 11_732)])
        XCTAssertNotNil(service.paymentRepo.payment(paymentId: "onchain_receive_tx1"))
    }

    func testSkipsWhenACompletedPlaceholderListsTheTxid() throws {
        // The stale-placeholder sweep completed it without a txid; it already counts this deposit.
        let id = try placeholder(11_732, candidates: ["tx1"])
        // The sweep only completes rows this old.
        try service.rawSQL.execute(
            "UPDATE payments SET status = 'completed', created_at = created_at - ? WHERE id = ?",
            params: [.integer(ConfirmationPolicy.stalePendingOnchainSeconds + 1), .integer(id)]
        )

        XCTAssertFalse(try missed("tx1", 11_732))
    }

    func testRecordsADepositLargerThanTheCompletedRowListingIt() throws {
        // The row holds what the balance rose by, which is less when money left at the same time.
        try complete(placeholder(11_732, candidates: ["tx1", "tx2"]))

        XCTAssertTrue(try missed("tx1", 11_733))
        XCTAssertFalse(try missed("tx1", 11_733))
        XCTAssertFalse(try missed("tx2", 11_732))
        XCTAssertEqual(try pending(), [Pending(txid: "tx1", sats: 11_733)])
    }

    func testRecordsSameAmountDepositBesideACompletedRowWithoutATxid() throws {
        // An equal amount alone is no evidence: a different transaction paid the same sats.
        try record("old", "onchain", sats: 11_732, status: "completed")
        let placeholderId = try placeholder(11_732, candidates: ["tx0"])
        try complete(placeholderId)

        XCTAssertTrue(try missed("tx1", 11_732))
        XCTAssertEqual(try pending(), [Pending(txid: "tx1", sats: 11_732)])
        XCTAssertEqual(try receivedSats(), 3 * 11_732, "both earlier deposits and the new one are kept")
    }

    func testRecordsTxidOnlyAResolutionRowNamed() throws {
        // The resolver named it, but no placeholder took it: like the WebSocket path, only a
        // payment row carrying the txid counts as recorded.
        let id = try XCTUnwrap(repo.insertOnchainReceiveResolution(address: "addr"))
        XCTAssertTrue(repo.updateOnchainReceiveResolution(id: id, txid: "tx1"))

        XCTAssertTrue(try missed("tx1", 11_732))
        XCTAssertFalse(try missed("tx1", 11_732))
    }

    func testAdoptsPendingPlaceholderThatListsTheTxidInsteadOfDuplicating() throws {
        let id = try placeholder(11_732, candidates: ["tx1"])

        XCTAssertTrue(try missed("tx1", 11_732))

        XCTAssertEqual(try pending(), [Pending(txid: "tx1", sats: 11_732)])
        XCTAssertTrue(repo.fetchPendingOnchainReceives().isEmpty, "adoption resolves the resolution row")
        XCTAssertEqual(try service.paymentRepo.getPayment(byId: id)?.txid, "tx1")
    }

    func testDoesNotAdoptPlaceholderByAmountAlone() throws {
        // Written before candidates were recorded: an equal amount is no evidence.
        try placeholder(11_732)

        XCTAssertTrue(try missed("tx1", 11_732))

        XCTAssertEqual(try pending(), [Pending(txid: nil, sats: 11_732), Pending(txid: "tx1", sats: 11_732)])
    }

    func testRefusesAnAmountNoTransactionCanHave() throws {
        XCTAssertFalse(try missed("tx1", Int64.max))
        XCTAssertFalse(try missed("tx2", OnchainAmount.maxSats + 1))
        XCTAssertEqual(try pending(), [])
    }

    func testDoesNotAdoptPlaceholderOnAnotherAddressOrAmount() throws {
        try placeholder(11_732, address: "other")
        try placeholder(5_000)

        XCTAssertTrue(try missed("tx1", 11_732))

        XCTAssertEqual(try pending(), [
            Pending(txid: nil, sats: 11_732),
            Pending(txid: nil, sats: 5_000),
            Pending(txid: "tx1", sats: 11_732)
        ])
    }

    func testRecordsDepositWhenTxidlessRowOfSameAmountFailed() throws {
        try record("failed_x", "onchain", sats: 11_732, status: "failed")

        XCTAssertTrue(try missed("tx2", 11_732))
    }

    func testRecordsReplacementWhenSameAmountRowFailed() throws {
        try missed("tx1", 11_732)
        try service.paymentRepo.failPaymentByTxid(txid: "tx1")

        XCTAssertTrue(try missed("tx2", 11_732))
        XCTAssertEqual(try pending(), [Pending(txid: "tx2", sats: 11_732)])
    }

    func testRecordsSecondDepositOfSameAmountWithDifferentTxid() throws {
        try missed("tx1", 11_732)

        XCTAssertTrue(try missed("tx2", 11_732))
        XCTAssertEqual(try pending(), [Pending(txid: "tx1", sats: 11_732), Pending(txid: "tx2", sats: 11_732)])
    }

    func testWaitsWhileSpliceHasNoTxid() throws {
        try record("splice", "splice_out", sats: 25_000, status: "pending")

        XCTAssertFalse(try missed("tx1", 5_991))
        service.paymentRepo.updatePaymentTxid(paymentId: "splice", txid: "splicetx", status: "pending")
        XCTAssertTrue(try missed("tx1", 5_991))
        XCTAssertFalse(try missed("splicetx", 5_991))
        XCTAssertEqual(try pending(), [Pending(txid: "tx1", sats: 5_991)])
    }

    func testWaitsWhileSpliceInHasNoTxid() throws {
        try record("splice", "splice_in", sats: 25_000, status: "pending")

        XCTAssertFalse(try missed("tx1", 5_991))
    }

    // MARK: - Merged placeholders (#317)

    func testMergedPlaceholderIsSplitByItsCandidateTxids() throws {
        try placeholder(29_967, candidates: ["txA", "txB"])

        try missed("txA", 15_635)
        XCTAssertEqual(try pending(), [Pending(txid: nil, sats: 14_332), Pending(txid: "txA", sats: 15_635)])

        XCTAssertTrue(try missed("txB", 14_332))
        XCTAssertEqual(try pending(), [Pending(txid: "txA", sats: 15_635), Pending(txid: "txB", sats: 14_332)])
        XCTAssertTrue(repo.fetchPendingOnchainReceives().isEmpty, "the placeholder took the last txid")
    }

    func testPlaceholderWithoutCandidatesKeepsItsAmount() throws {
        // Rows that add up to it are not evidence either: it ages out by the stale-row rules.
        try placeholder(50_000)

        try missed("tx1", 20_000)
        try missed("tx2", 30_000)

        XCTAssertEqual(try pending(), [
            Pending(txid: nil, sats: 50_000),
            Pending(txid: "tx1", sats: 20_000),
            Pending(txid: "tx2", sats: 30_000)
        ])
    }

    func testEachPlaceholderTakesOnlyItsOwnCandidates() throws {
        try placeholder(29_967, candidates: ["txA", "txB"])
        try placeholder(10_000, candidates: ["txC"])

        try missed("txC", 10_000)
        try missed("txB", 14_332)
        try missed("txA", 15_635)

        XCTAssertEqual(try pending(), [
            Pending(txid: "txA", sats: 15_635),
            Pending(txid: "txB", sats: 14_332),
            Pending(txid: "txC", sats: 10_000)
        ])
    }

    private func receivedSats() throws -> Int64 {
        let rows = try service.rawSQL.query(
            """
            SELECT COALESCE(SUM(amount_msat), 0) FROM payments
            WHERE payment_type = 'onchain' AND direction = 'received' AND status != 'failed'
            """
        )
        return try XCTUnwrap(rows.first?.int64(0)) / 1000
    }

    func testRecoveredDepositSplitsTheMergedPlaceholderThatListsIt() throws {
        // A paid this address and B an older one, both inside one balance jump.
        try placeholder(80_000, candidates: ["txA", "txB"])

        XCTAssertTrue(try missed("txA", 50_000))

        XCTAssertEqual(try pending(), [Pending(txid: nil, sats: 30_000), Pending(txid: "txA", sats: 50_000)])
        XCTAssertEqual(try repo.completeStalePlaceholders(createdBefore: .max, walletTxids: ["txA", "txB"]), 1)
        XCTAssertEqual(try receivedSats(), 80_000, "history counts deposit A once")
    }

    func testRecoveredDepositDoesNotShrinkAPlaceholderThatDoesNotListIt() throws {
        try placeholder(80_000, candidates: ["txB"])
        try placeholder(80_000, address: "other", candidates: ["txA"])

        XCTAssertTrue(try missed("txA", 50_000))

        XCTAssertEqual(try pending(), [Pending(txid: nil, sats: 80_000), Pending(txid: "txA", sats: 50_000)])
        XCTAssertEqual(try receivedSats(), 210_000, "both placeholders keep their full amount")
    }

    // MARK: - Wallet-list adoption

    func testAddresslessPlaceholderIsNeverACandidate() throws {
        try record("onchain_deposit_x", "onchain", sats: 2_323, status: "pending")
        try repo.recordDepositCandidates(paymentId: "onchain_deposit_x", txids: ["tx1"])

        XCTAssertTrue(repo.placeholdersWithCandidates().isEmpty)
    }

    func testListsAddressedPlaceholdersWithTheirCandidates() throws {
        let id = try placeholder(2_323, address: "addrA", candidates: ["tx1", "tx2"])
        try placeholder(4_000, address: "addrA")
        try missed("tx9", 5_000, address: "addrA")

        XCTAssertEqual(repo.placeholdersWithCandidates(), [
            ReceiveTxidAdoption.Placeholder(
                id: id,
                address: "addrA",
                amountMsat: 2_323_000,
                candidateTxids: ["tx1", "tx2"]
            )
        ])
    }

    func testAttachTxidTakesOnlyACandidateOfTheExactAmountOnce() throws {
        let id = try placeholder(2_323, candidates: ["tx1", "tx2"])

        XCTAssertFalse(try repo.attachTxid(rowId: id, txid: "tx3", address: "addr", amountMsat: 2_323_000))
        XCTAssertFalse(try repo.attachTxid(rowId: id, txid: "tx1", address: "other", amountMsat: 2_323_000))
        XCTAssertFalse(try repo.attachTxid(rowId: id, txid: "tx1", address: "addr", amountMsat: 2_000_000))
        XCTAssertTrue(try repo.attachTxid(rowId: id, txid: "tx1", address: "addr", amountMsat: 2_323_000))
        XCTAssertFalse(try repo.attachTxid(rowId: id, txid: "tx2", address: "addr", amountMsat: 2_323_000))

        XCTAssertEqual(try pending(), [Pending(txid: "tx1", sats: 2_323)])
        let row = try XCTUnwrap(service.paymentRepo.getPayment(byId: id))
        XCTAssertEqual(row.status, "pending", "the confirmation poller completes it")
        XCTAssertTrue(row.paymentId?.hasPrefix("onchain_deposit_") == true, "the row keeps its id and candidates")
        XCTAssertTrue(repo.placeholdersWithCandidates().isEmpty)
        XCTAssertTrue(repo.fetchPendingOnchainReceives().isEmpty)
    }

    func testAttachTxidSkipsTxidAlreadyOnARow() throws {
        try missed("tx1", 2_323)
        let id = try placeholder(2_323, candidates: ["tx1"])

        XCTAssertFalse(try repo.attachTxid(rowId: id, txid: "tx1", address: "addr", amountMsat: 2_323_000))
        XCTAssertEqual(try pending(), [Pending(txid: "tx1", sats: 2_323), Pending(txid: nil, sats: 2_323)])
    }

    func testAttachTxidSkipsATxidACompletedRowOfTheSameAmountLists() throws {
        try complete(placeholder(2_323, candidates: ["tx1"]))
        let id = try placeholder(2_323, candidates: ["tx1"])

        XCTAssertFalse(try repo.attachTxid(rowId: id, txid: "tx1", address: "addr", amountMsat: 2_323_000))
        XCTAssertEqual(try pending(), [Pending(txid: nil, sats: 2_323)])
    }

    func testAttachTxidTakesATxidASmallerCompletedRowLists() throws {
        try complete(placeholder(2_322, candidates: ["tx1"]))
        let id = try placeholder(2_323, candidates: ["tx1"])

        XCTAssertTrue(try repo.attachTxid(rowId: id, txid: "tx1", address: "addr", amountMsat: 2_323_000))
        XCTAssertEqual(try pending(), [Pending(txid: "tx1", sats: 2_323)])
    }

    func testFindsThePendingPlaceholderOfAResolution() throws {
        let id = try placeholder(2_323, address: "addrA")
        let resolution = try XCTUnwrap(repo.fetchPendingOnchainReceives().first).id

        XCTAssertEqual(
            repo.pendingPlaceholder(resolutionId: resolution),
            ReceiveTxidAdoption.Placeholder(id: id, address: "addrA", amountMsat: 2_323_000)
        )
        XCTAssertNil(repo.pendingPlaceholder(resolutionId: resolution + 1))

        try service.rawSQL.execute("UPDATE payments SET txid = 'tx1' WHERE id = ?", params: [.integer(id)])
        XCTAssertNil(repo.pendingPlaceholder(resolutionId: resolution), "it already has its txid")
    }

    // MARK: - Bulk candidates

    private func candidateTxids(_ paymentId: String) throws -> Set<String> {
        Set(try service.rawSQL.query(
            "SELECT txid FROM onchain_deposit_candidates WHERE payment_id = ?",
            params: [.text(paymentId)]
        ).map { $0.string(0) })
    }

    func testRecordDepositCandidatesStoresEachTxidOnceAndKeepsEarlierOnes() throws {
        let first = Set((0..<200).map { "tx\($0)" })
        let second = Set((150..<250).map { "tx\($0)" })
        try repo.recordDepositCandidates(paymentId: "dep", txids: first)
        try repo.recordDepositCandidates(paymentId: "dep", txids: second)
        try repo.recordDepositCandidates(paymentId: "dep", txids: [])
        try repo.recordDepositCandidates(paymentId: "other", txids: ["tx1"])

        XCTAssertEqual(try candidateTxids("dep"), first.union(second))
        XCTAssertEqual(try candidateTxids("other"), ["tx1"])
    }

    func testRecordedReceiveSatsAndStaleCompletionMatchAnyTxidInALargeSet() throws {
        for index in 0..<200 {
            try missed("rx\(index)", Int64(1000 + index))
        }
        let asked = Set((100..<300).map { "rx\($0)" })
        let expected = Dictionary(uniqueKeysWithValues: (100..<200).map { ("rx\($0)", Int64(1000 + $0)) })
        XCTAssertEqual(try repo.recordedReceiveSats(txids: asked), expected)

        try placeholder(7_000, candidates: ["rx250", "rx260"])
        XCTAssertEqual(try repo.completeStalePlaceholders(createdBefore: .max, walletTxids: asked), 1)
    }

    /// Benchmark: 200 candidate txids for one deposit, then a 200-txid recorded-sats lookup.
    func testPerfRecordDepositCandidatesAndRecordedSats() throws {
        let txids = Set((0..<200).map { "tx\($0)" })
        let insert = try medianRunTime(reset: {
            try service.rawSQL.execute("DELETE FROM onchain_deposit_candidates")
        }, {
            try repo.recordDepositCandidates(paymentId: "dep", txids: txids)
        })
        for index in 0..<200 {
            try missed("tx\(index)", 1000)
        }
        let lookup = try medianRunTime(reset: {}, {
            XCTAssertEqual(try repo.recordedReceiveSats(txids: txids).count, 200)
        })
        print("PERF recordDepositCandidates 200 txids: \(insert)")
        print("PERF recordedReceiveSats 200 txids: \(lookup)")
    }

    func testCorrectReceiveAmountsReturnsTheCommittedCorrections() throws {
        try missed("batch_a", 4_000)
        try missed("batch_b", 6_500)

        let result = repo.correctReceiveAmounts([(txid: "batch_a", sats: 4_200), (txid: "batch_b", sats: 6_700)])

        XCTAssertEqual(result.corrected.map(\.txid), ["batch_a", "batch_b"])
        XCTAssertTrue(result.errors.isEmpty)
        XCTAssertEqual(service.paymentRepo.payment(txid: "batch_a")?.amountMsat, 4_200_000)
        XCTAssertEqual(service.paymentRepo.payment(txid: "batch_b")?.amountMsat, 6_700_000)
    }

    func testMissedReceiveWhoseInsertFailsRollsBackItsSplit() throws {
        // The split shrinks the placeholder, then its insert fails: the whole row must roll back.
        try placeholder(10_000, candidates: ["txFail"])
        try service.rawSQL.execute(
            """
            CREATE TRIGGER fail_insert BEFORE INSERT ON payments WHEN NEW.txid = 'txFail'
            BEGIN SELECT RAISE(ABORT, 'forced'); END
            """
        )

        XCTAssertThrowsError(try missed("txFail", 4_000))
        XCTAssertTrue(try missed("txOk", 2_500))

        XCTAssertEqual(try pending(), [Pending(txid: nil, sats: 10_000), Pending(txid: "txOk", sats: 2_500)])
    }
}

/// The recovery service end to end: explorer answers in, payment rows and log lines out.
@MainActor
final class OnchainReceiveRecoveryServiceTests: XCTestCase {
    private var db: DatabaseService!
    private var links: TransactionLinkService!
    private var checker: MockTxConfirmationProvider!
    private var recovery: OnchainReceiveRecoveryService!
    private var session: URLSession!
    private var now: Int64 = 1_800_000_000
    private var clientsMade = 0
    private var checkersMade = 0
    private var events: [String] = []
    private let address = "bc1qaddr"
    private let txA = String(repeating: "a", count: 64)
    private let txB = String(repeating: "b", count: 64)

    override func setUpWithError() throws {
        try super.setUpWithError()
        db = try DatabaseService(dataDir: makeTemporaryDirectory())
        links = TransactionLinkService(txidLinks: TxidLinkStore(defaults: makeIsolatedDefaults()))
        checker = MockTxConfirmationProvider()
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [MockURLProtocol.self]
        session = URLSession(configuration: config)
        MockURLProtocol.callCount = 0
        MockURLProtocol.seenURLs = []
        recovery = OnchainReceiveRecoveryService(
            transactionLinkService: links,
            makeClient: { [unowned self] in makeClient() },
            makeReceiveChecker: { [unowned self] in
                checkersMade += 1
                return checker
            },
            nowSecs: { [unowned self] in now }
        )
        recovery.databaseService = db
        AuditService.onLog = { [weak self] event, _ in
            // The service logs these on the main actor; other events can come from any thread.
            if event.hasPrefix("ONCHAIN_RECEIVE_") { self?.events.append(event) }
        }
    }

    override func tearDownWithError() throws {
        AuditService.onLog = nil
        MockURLProtocol.requestHandler = nil
        recovery = nil
        db = nil
        try super.tearDownWithError()
    }

    private func makeClient() -> ResilientEsploraClient {
        clientsMade += 1
        return ResilientEsploraClient(
            urlSession: session,
            config: .singlePass(chainURLs: ["https://mock.local/api"])
        )
    }

    /// The explorer lists one confirmed payment to the address per deposit.
    private func explorerLists(_ deposits: [(txid: String, sats: Int64)], status: Int = 200) throws {
        let body = try json(deposits.map { tx($0.txid, outputs: [(address, $0.sats)], blockTime: now) })
        MockURLProtocol.requestHandler = { request in
            (HTTPURLResponse(url: request.url!, statusCode: status, httpVersion: nil, headerFields: nil)!, body)
        }
    }

    private func recover() {
        recovery.recoverMissedReceive(address: address, price: 50_000, balanceCounts: { _ in true })
    }

    private func resolve(_ sats: [String: Int64]?) {
        recovery.resolvePlaceholderTxids(wallet: { sats.map { WalletInboundOnchain(txids: Set($0.keys), sats: $0) } })
    }

    /// Repeats [pass] until [done], for about two seconds at most. A pass that finds one running does nothing.
    private func run(_ pass: () -> Void = {}, until done: () -> Bool, line: UInt = #line) async throws {
        for _ in 0..<400 where !done() {
            pass()
            try await Task.sleep(for: .milliseconds(5))
        }
        XCTAssertTrue(done(), "logged \(events)", line: line)
    }

    private func count(_ event: String) -> Int {
        events.filter { $0 == event }.count
    }

    // MARK: - Missed receives

    func testRecordsADepositTheLivePathsMissed() async throws {
        try explorerLists([(txA, 11_732)])

        recover()
        try await run(until: { count("ONCHAIN_RECEIVE_RECOVERED") == 1 })

        let row = try XCTUnwrap(db.paymentRepo.payment(txid: txA))
        XCTAssertEqual(row.amountMsat, 11_732_000)
        XCTAssertEqual(try XCTUnwrap(row.amountUSD), 5.866, accuracy: 0.000_001)
        XCTAssertEqual(row.address, address)
        XCTAssertEqual(links.lastReceiveTxid, txA)
        XCTAssertEqual(MockURLProtocol.seenURLs.map(\.absoluteString), ["https://mock.local/api/address/bc1qaddr/txs"])
    }

    func testADepositInAnOldFinishedCombinedRowIsNotListedAgain() async throws {
        let combined = try db.recordPlaceholder(80_000, address: address, candidates: [txA, "other"])
        XCTAssertEqual(try db.onchainRepo.completeStalePlaceholders(createdBefore: .max, walletTxids: [txA]), 1)
        try db.rawSQL.execute(
            "UPDATE payments SET created_at = created_at - ? WHERE id = ?",
            params: [.integer(Int64(30 * 86400)), .integer(combined)]
        )
        try explorerLists([(txA, 50_000), (txB, 20_000)])

        recover()
        try await run(until: { count("ONCHAIN_RECEIVE_RECOVERED") == 1 })

        XCTAssertNil(db.paymentRepo.payment(txid: txA))
        XCTAssertEqual(db.paymentRepo.payment(txid: txB)?.amountMsat, 20_000_000)
        XCTAssertEqual(try db.paymentRepo.getPayment(byId: combined)?.amountMsat, 80_000_000)
        XCTAssertEqual(links.lastReceiveTxid, txB)
    }

    func testAsksOnlyWithAnAddressAndADatabaseAndOncePerInterval() async throws {
        try explorerLists([])
        recovery.recoverMissedReceive(address: nil, price: 1, balanceCounts: { _ in true })
        recovery.recoverMissedReceive(address: "", price: 1, balanceCounts: { _ in true })
        recovery.databaseService = nil
        recover()
        XCTAssertEqual(clientsMade, 0)

        recovery.databaseService = db
        recover()
        now += MissedReceiveRecovery.checkIntervalSeconds - 1
        recover()
        XCTAssertEqual(clientsMade, 1, "a skipped call does not use up the interval, a check does")
        now += 1
        recover()
        XCTAssertEqual(clientsMade, 2)

        try await run(until: { MockURLProtocol.callCount == 2 })
        XCTAssertEqual(events, [])
    }

    func testTheDefaultClockReadsTheSameSecondsAsTheExplorer() async throws {
        now = Int64(Date().timeIntervalSince1970)
        try explorerLists([(txA, 11_732)])
        recovery = OnchainReceiveRecoveryService(
            transactionLinkService: links,
            makeClient: { [unowned self] in makeClient() },
            makeReceiveChecker: { [unowned self] in checker }
        )
        recovery.databaseService = db

        recover()
        try await run(until: { count("ONCHAIN_RECEIVE_RECOVERED") == 1 })
    }

    func testAFailedLookupIsTriedAgainAtTheNextCheck() async throws {
        try explorerLists([(txA, 11_732)], status: 500)
        recover()
        try await run(until: { MockURLProtocol.callCount == 1 })
        XCTAssertNil(db.paymentRepo.payment(txid: txA))

        try explorerLists([(txA, 11_732)])
        now += MissedReceiveRecovery.checkIntervalSeconds
        recover()
        try await run(until: { count("ONCHAIN_RECEIVE_RECOVERED") == 1 })

        XCTAssertNotNil(db.paymentRepo.payment(txid: txA))
    }

    func testAnAnswerForAReplacedDatabaseIsDropped() async throws {
        try explorerLists([(txA, 11_732)])
        recover()
        // The lookup starts only once this test waits, so the database is replaced before its answer.
        let replaced = try XCTUnwrap(db)
        db = try DatabaseService(dataDir: makeTemporaryDirectory())
        recovery.databaseService = db

        try await run(until: { MockURLProtocol.callCount == 1 })
        try await Task.sleep(for: .milliseconds(50))

        XCTAssertNil(replaced.paymentRepo.payment(txid: txA))
        XCTAssertNil(db.paymentRepo.payment(txid: txA))
        XCTAssertEqual(events, [])
    }

    func testAFailedInsertIsLoggedAndTheOtherDepositsAreRecorded() async throws {
        try db.rawSQL.execute(
            """
            CREATE TRIGGER fail_insert BEFORE INSERT ON payments WHEN NEW.txid = '\(txA)'
            BEGIN SELECT RAISE(ABORT, 'forced'); END
            """
        )
        try explorerLists([(txA, 11_732), (txB, 20_000)])

        recover()
        try await run(until: { count("ONCHAIN_RECEIVE_RECOVERED") == 1 })

        XCTAssertEqual(events, ["ONCHAIN_RECEIVE_RECOVERY_FAILED", "ONCHAIN_RECEIVE_RECOVERED"])
        XCTAssertNil(db.paymentRepo.payment(txid: txA))
        XCTAssertNotNil(db.paymentRepo.payment(txid: txB))
    }

    // MARK: - Placeholder txids

    func testAPlaceholderTakesTheCandidateThatPaysItsAddress() async throws {
        let id = try db.recordPlaceholder(2_323, candidates: [txA, txB])
        checker.mismatchedTxids = [txB]

        resolve([txA: 2_323, txB: 2_323])
        try await run(until: { count("ONCHAIN_RECEIVE_TXID_RESOLVED") == 1 })

        XCTAssertEqual(try db.paymentRepo.getPayment(byId: id)?.txid, txA)
        XCTAssertEqual(checkersMade, 1)
    }

    func testATxidThatPaysAnotherAddressIsAskedAboutOnce() async throws {
        let wrong = try db.recordPlaceholder(2_323, candidates: [txB])
        checker.mismatchedTxids = [txB]
        resolve([txB: 2_323])
        try await run(until: { checker.lookupCount == 1 })

        let right = try db.recordPlaceholder(5_000, candidates: [txA])
        try await run {
            resolve([txA: 5_000, txB: 2_323])
        } until: {
            count("ONCHAIN_RECEIVE_TXID_RESOLVED") == 1
        }

        XCTAssertEqual(checker.lookupCount, 2, "one lookup for each txid")
        XCTAssertNil(try db.paymentRepo.getPayment(byId: wrong)?.txid)
        XCTAssertEqual(try db.paymentRepo.getPayment(byId: right)?.txid, txA)
    }

    func testATxidNoExplorerAnsweredForIsAskedAboutAgain() async throws {
        let id = try db.recordPlaceholder(2_323, candidates: [txA])
        checker.failingTxids = [txA]
        resolve([txA: 2_323])
        try await run(until: { checker.lookupCount == 1 })
        XCTAssertNil(try db.paymentRepo.getPayment(byId: id)?.txid)

        checker.failingTxids = []
        try await run {
            resolve([txA: 2_323])
        } until: {
            count("ONCHAIN_RECEIVE_TXID_RESOLVED") == 1
        }

        XCTAssertEqual(try db.paymentRepo.getPayment(byId: id)?.txid, txA)
    }

    func testOnlyOnePassRunsAtATime() async throws {
        try db.recordPlaceholder(2_323, candidates: [txA])
        let (gate, release) = AsyncStream<Void>.makeStream()
        checker.lookupGate = gate
        resolve([txA: 2_323])
        try await run(until: { checker.lookupCount == 1 })

        resolve([txA: 2_323])
        XCTAssertEqual(checkersMade, 1)

        release.finish()
        try await run(until: { count("ONCHAIN_RECEIVE_TXID_RESOLVED") == 1 })
    }

    func testAsksNothingWithoutAPlaceholderAWalletOrAMatchingAmount() throws {
        resolve([txA: 2_323])
        try db.recordPlaceholder(2_323, candidates: [txA])
        resolve(nil)
        resolve([txA: 2_324])
        recovery.databaseService = nil
        resolve([txA: 2_323])

        XCTAssertEqual(checkersMade, 0)
        XCTAssertEqual(events, [])
    }

    func testAFailedReadOfTheRecordedTxidsIsLoggedAndAsksNothing() throws {
        try db.recordPlaceholder(2_323, candidates: [txA])
        try db.rawSQL.execute("ALTER TABLE onchain_receive_txids RENAME COLUMN txid TO moved")

        resolve([txA: 2_323])

        XCTAssertEqual(events, ["ONCHAIN_RECEIVE_TXID_RESOLVE_FAILED"])
        XCTAssertEqual(checkersMade, 0)
    }

    func testAFailedWriteOfTheTxidIsLogged() async throws {
        let id = try db.recordPlaceholder(2_323, candidates: [txA])
        try db.rawSQL.execute(
            """
            CREATE TRIGGER fail_update BEFORE UPDATE ON payments
            BEGIN SELECT RAISE(ABORT, 'forced'); END
            """
        )

        resolve([txA: 2_323])
        try await run(until: { count("ONCHAIN_RECEIVE_TXID_RESOLVE_FAILED") == 1 })

        XCTAssertNil(try db.paymentRepo.getPayment(byId: id)?.txid)
        XCTAssertEqual(count("ONCHAIN_RECEIVE_TXID_RESOLVED"), 0)
    }

    func testARowThatFailedDuringTheLookupIsLeftAlone() async throws {
        let failed = try db.recordPlaceholder(2_323, candidates: [txB])
        checker.afterLookup = { [db, txB] txid in
            guard txid == txB else { return }
            try? db?.rawSQL.execute("UPDATE payments SET status = 'failed' WHERE id = ?", params: [.integer(failed)])
        }
        resolve([txB: 2_323])
        try await run(until: { (try? db.paymentRepo.getPayment(byId: failed)?.status) == "failed" })

        try db.recordPlaceholder(5_000, candidates: [txA])
        try await run {
            resolve([txA: 5_000])
        } until: {
            count("ONCHAIN_RECEIVE_TXID_RESOLVED") == 1
        }

        XCTAssertNil(try db.paymentRepo.getPayment(byId: failed)?.txid)
        XCTAssertEqual(events, ["ONCHAIN_RECEIVE_TXID_RESOLVED"])
    }

    func testAPassForAReplacedDatabaseWritesNothing() async throws {
        let replaced = try XCTUnwrap(db)
        let old = try replaced.recordPlaceholder(2_323, candidates: [txA])
        let (gate, release) = AsyncStream<Void>.makeStream()
        checker.lookupGate = gate
        resolve([txA: 2_323])
        try await run(until: { checker.lookupCount == 1 })

        db = try DatabaseService(dataDir: makeTemporaryDirectory())
        recovery.databaseService = db
        let current = try db.recordPlaceholder(5_000, candidates: [txB])
        release.finish()
        checker.lookupGate = nil
        try await run {
            resolve([txB: 5_000])
        } until: {
            count("ONCHAIN_RECEIVE_TXID_RESOLVED") == 1
        }

        XCTAssertNil(try replaced.paymentRepo.getPayment(byId: old)?.txid)
        XCTAssertEqual(try db.paymentRepo.getPayment(byId: current)?.txid, txB)
    }
}

/// The one "outputs paying an address" rule, shared by recovery, txid resolution and the
/// confirmation address check.
final class AddressOutputMatchingTests: XCTestCase {
    /// The one-pass sum gives what the old filter, map and check gave, for every awkward body.
    func testOnePassSumMatchesTheListBasedRule() {
        func old(_ tx: [String: Any], _ address: String) -> Int64 {
            let values = (EsploraTransaction.outputsPaying(tx, address: address) ?? [])
                .map { $0["value"] as? Int64 ?? 0 }
            guard !values.contains(where: { $0 <= 0 }) else { return 0 }
            return OnchainAmount.total(of: values) ?? 0
        }
        let a = "bc1qaddr"
        let bodies: [[String: Any]] = [
            [:],
            ["vout": [[String: Any]]()],
            ["vout": [
                ["scriptpubkey_address": "BC1QADDR", "value": Int64(5000)],
                ["scriptpubkey_address": "bc1qother", "value": Int64(7)]
            ]],
            ["vout": [["scriptpubkey_address": a, "value": Int64(1)], ["scriptpubkey_address": a, "value": Int64(2)]]],
            ["vout": [["scriptpubkey_address": a, "value": Int64(0)], ["scriptpubkey_address": a, "value": Int64(9)]]],
            ["vout": [["scriptpubkey_address": a, "value": Int64(-3)]]],
            ["vout": [["scriptpubkey_address": a]]],
            ["vout": [["scriptpubkey_address": a, "value": "5000"]]],
            ["vout": [["scriptpubkey_address": a, "value": Int64.max], ["scriptpubkey_address": a, "value": Int64(1)]]],
            ["vout": [
                ["scriptpubkey_address": a, "value": OnchainAmount.maxSats],
                ["scriptpubkey_address": a, "value": Int64(1)]
            ]],
            ["vout": [["value": Int64(5)]]]
        ]
        for (index, tx) in bodies.enumerated() {
            for address in [a, " BC1QADDR ", "", "bc1qnone"] {
                XCTAssertEqual(
                    EsploraTransaction.satsPaidTo(tx, address: address),
                    old(tx, address),
                    "body \(index) \(address)"
                )
            }
        }
    }

    func testAddressCaseAndWhitespaceDoNotChangeTheMatch() {
        let tx: [String: Any] = ["vout": [["scriptpubkey_address": "BC1QADDR", "value": Int64(5000)]]]
        XCTAssertEqual(EsploraTransaction.satsPaidTo(tx, address: "bc1qaddr"), 5000)
        XCTAssertEqual(EsploraTransaction.satsPaidTo(tx, address: " BC1QADDR "), 5000)
        XCTAssertEqual(EsploraTransaction.satsPaidTo(tx, address: ""), 0)
        XCTAssertEqual(EsploraTransaction.satsPaidTo(tx, address: "bc1qother"), 0)
    }
}
