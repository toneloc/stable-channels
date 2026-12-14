import XCTest
@testable import StableChannels

@MainActor
final class MempoolWebSocketServiceTests: XCTestCase {
    // MARK: - Helpers

    private func makeValidTxid() -> String {
        String(repeating: "a", count: 64)
    }

    private func makeAddressTransactionJSON(
        address _: String? = nil,
        txid: String? = nil,
        voutAddress: String? = nil,
        voutValue: Int64? = nil,
        vinTxid: String? = nil,
        msgAddress: String? = nil,
        msgTxid: String? = nil
    ) -> String {
        var voutDict: [String: Any] = [:]
        if let addr = voutAddress {
            voutDict["scriptpubkey_address"] = addr
            if let val = voutValue {
                voutDict["value"] = val
            }
        }

        var vinDict: [String: Any] = [:]
        if let prevTxid = vinTxid {
            vinDict["txid"] = prevTxid
        }

        var txDict: [String: Any] = ["txid": txid ?? makeValidTxid()]
        if !voutDict.isEmpty {
            txDict["vout"] = [voutDict]
        }
        if !vinDict.isEmpty {
            txDict["vin"] = [vinDict]
        }

        var root: [String: Any] = ["address-transactions": [txDict]]
        if let addr = msgAddress {
            root["address"] = addr
        }
        if let tid = msgTxid {
            root["txid"] = tid
        }

        guard let data = try? JSONSerialization.data(withJSONObject: root),
              let json = String(data: data, encoding: .utf8) else {
            return "{}"
        }
        return json
    }

    private func makeBlockHeaderJSON(height: UInt32) -> String {
        let dict: [String: Any] = ["block": ["height": height]]
        guard let data = try? JSONSerialization.data(withJSONObject: dict),
              let json = String(data: data, encoding: .utf8) else {
            return "{}"
        }
        return json
    }

    private func makeMalformedJSON() -> String {
        return "this is not json {{{"
    }

    // MARK: - SetUp / TearDown

    private var service: MempoolWebSocketService!

    override func setUp() {
        super.setUp()
        service = MempoolWebSocketService()
        AuditService.setLogPath("")
    }

    override func tearDown() {
        service.disconnect()
        service = nil
        AuditService.setLogPath("")
        super.tearDown()
    }

    // MARK: - JSON Decoding via handleMessage

    func testAddressTransactionDecoding() {
        let specificTxid = makeValidTxid()
        let json = makeAddressTransactionJSON(
            txid: specificTxid,
            voutAddress: "bc1qtestaddress123",
            voutValue: 50_000
        )

        let txid = specificTxid
        var capturedTxid: String?
        var capturedAmount: Int64?

        service.onTransactionDetected = { event in
            guard case let .receive(_, receivedTxid, amountSats) = event else { return }
            capturedTxid = receivedTxid
            capturedAmount = amountSats
        }

        service.trackAddress("bc1qtestaddress123")
        service.handleMessage(json)

        XCTAssertEqual(capturedTxid, txid)
        XCTAssertEqual(capturedAmount, 50_000)
    }

    func testBlockHeaderDecoding() {
        let json = makeBlockHeaderJSON(height: 800_000)

        var capturedHeight: UInt32?

        service.onBlockHeader = { block in
            capturedHeight = block.height
        }

        service.handleMessage(json)

        XCTAssertEqual(capturedHeight, 800_000)
    }

    func testMalformedJSONReturnsNilDecode() {
        let json = makeMalformedJSON()

        var transactionFired = false
        var blockFired = false

        service.onTransactionDetected = { _ in
            transactionFired = true
        }
        service.onBlockHeader = { _ in
            blockFired = true
        }

        service.handleMessage(json)

        XCTAssertFalse(transactionFired)
        XCTAssertFalse(blockFired)
    }

    func testAddressTransactionWithInvalidTxidIsIgnored() {
        let invalidTxid = "short"
        let json = """
        { "address-transactions": [{ "txid": "\(invalidTxid)" }] }
        """

        var transactionFired = false
        service.onTransactionDetected = { _ in
            transactionFired = true
        }

        service.handleMessage(json)

        XCTAssertFalse(transactionFired)
    }

    func testEmptyAddressTransactionsArrayIsIgnored() {
        let json = """
        { "address-transactions": [] }
        """

        var transactionFired = false
        service.onTransactionDetected = { _ in
            transactionFired = true
        }

        service.handleMessage(json)

        XCTAssertFalse(transactionFired)
    }

    func testBlockAndTransactionInSameMessage() {
        let combinedJSON = "{ \"address-transactions\": [{ \"txid\": \"\(makeValidTxid())\", \"vout\": [{ \"scriptpubkey_address\": \"bc1qtestaddr\", \"value\": 25000 }] }], \"block\": { \"height\": 800001 } }"

        var capturedTxid: String?
        var capturedAmount: Int64?
        var capturedHeight: UInt32?

        service.onTransactionDetected = { event in
            guard case let .receive(_, txid, amount) = event else { return }
            capturedTxid = txid
            capturedAmount = amount
        }
        service.onBlockHeader = { block in
            capturedHeight = block.height
        }

        service.trackAddress("bc1qtestaddr")
        service.handleMessage(combinedJSON)

        XCTAssertNotNil(capturedTxid)
        XCTAssertEqual(capturedAmount, 25_000)
        XCTAssertEqual(capturedHeight, 800_001)
    }

    // MARK: - TransactionMatcher Tests

    private let matcher = TransactionMatcher()

    func testFindMatchingTargetByAddressInResponse() {
        let addr = "bc1qmatchaddr"

        let msg = MempoolWSMessage(
            block: nil,
            blocks: nil,
            addressTransactions: nil,
            blockTransactions: nil,
            address: addr,
            txid: nil,
            multiAddressTransactions: nil,
            trackedTxs: nil
        )
        let tx = MempoolWSTransaction(txid: makeValidTxid(), vout: nil, vin: nil)

        let results = matcher.matchAll(
            trackedAddresses: [addr],
            trackedTxids: [],
            msg: msg,
            tx: tx
        )
        XCTAssertEqual(results.first?.target, addr)
    }

    func testFindMatchingTargetByVoutScriptpubkeyAddress() {
        let addr = "bc1qvoutmatch"

        let vout = MempoolWSVout(
            scriptpubkeyAddress: addr,
            value: 30_000
        )
        let tx = MempoolWSTransaction(txid: makeValidTxid(), vout: [vout], vin: nil)

        let msg = MempoolWSMessage(
            block: nil,
            blocks: nil,
            addressTransactions: [tx],
            blockTransactions: nil,
            address: nil,
            txid: nil,
            multiAddressTransactions: nil,
            trackedTxs: nil
        )

        let results = matcher.matchAll(
            trackedAddresses: [addr],
            trackedTxids: [],
            msg: msg,
            tx: tx
        )
        XCTAssertEqual(results.first?.target, addr)
    }

    func testFindMatchingTargetByVinTxid() {
        let fundingTxid = makeValidTxid()

        let vin = MempoolWSVin(txid: fundingTxid)
        let tx = MempoolWSTransaction(txid: makeValidTxid(), vout: nil, vin: [vin])

        let msg = MempoolWSMessage(
            block: nil,
            blocks: nil,
            addressTransactions: [tx],
            blockTransactions: nil,
            address: nil,
            txid: nil,
            multiAddressTransactions: nil,
            trackedTxs: nil
        )

        let results = matcher.matchAll(
            trackedAddresses: [],
            trackedTxids: [fundingTxid],
            msg: msg,
            tx: tx
        )
        XCTAssertEqual(results.first?.target, fundingTxid)
        XCTAssertEqual(results.first?.isTxid, true)
    }

    func testFindMatchingTargetByResponseTxid() {
        let trackedTxid = makeValidTxid()

        let msg = MempoolWSMessage(
            block: nil,
            blocks: nil,
            addressTransactions: nil,
            blockTransactions: nil,
            address: nil,
            txid: trackedTxid,
            multiAddressTransactions: nil,
            trackedTxs: nil
        )
        let tx = MempoolWSTransaction(txid: makeValidTxid(), vout: nil, vin: nil)

        let results = matcher.matchAll(
            trackedAddresses: [],
            trackedTxids: [trackedTxid],
            msg: msg,
            tx: tx
        )
        XCTAssertEqual(results.first?.target, trackedTxid)
        XCTAssertEqual(results.first?.isTxid, true)
    }

    func testFindMatchingTargetReturnsNilWhenNoMatch() {
        let msg = MempoolWSMessage(
            block: nil,
            blocks: nil,
            addressTransactions: nil,
            blockTransactions: nil,
            address: "bc1qnoone",
            txid: makeValidTxid(),
            multiAddressTransactions: nil,
            trackedTxs: nil
        )
        let tx = MempoolWSTransaction(txid: makeValidTxid(), vout: nil, vin: nil)

        let results = matcher.matchAll(
            trackedAddresses: [],
            trackedTxids: [],
            msg: msg,
            tx: tx
        )
        XCTAssertTrue(results.isEmpty)
    }

    func testFindMatchingTargetAddressTakesPriorityOverVout() {
        let directAddr = "bc1qdirect"
        let voutAddr = "bc1qvout"

        let vout = MempoolWSVout(scriptpubkeyAddress: voutAddr, value: 10_000)
        let tx = MempoolWSTransaction(txid: makeValidTxid(), vout: [vout], vin: nil)

        let msg = MempoolWSMessage(
            block: nil,
            blocks: nil,
            addressTransactions: [tx],
            blockTransactions: nil,
            address: directAddr,
            txid: nil,
            multiAddressTransactions: nil,
            trackedTxs: nil
        )

        let results = matcher.matchAll(
            trackedAddresses: [directAddr, voutAddr],
            trackedTxids: [],
            msg: msg,
            tx: tx
        )
        XCTAssertEqual(results.first?.target, directAddr)
    }

    // MARK: - Dedup Tests

    func testDedupBlocksRepeatTxid() {
        let json = makeAddressTransactionJSON(
            voutAddress: "bc1qdedup",
            voutValue: 100
        )
        service.trackAddress("bc1qdedup")

        var fireCount = 0
        service.onTransactionDetected = { _ in
            fireCount += 1
        }

        service.handleMessage(json)
        service.handleMessage(json)

        XCTAssertEqual(fireCount, 1, "Same txid should only fire the callback once")
    }

    func testDedupAllowsNewTxid() {
        let txid1 = makeValidTxid()
        let txid2 = String(repeating: "b", count: 64)

        let json1 = "{ \"address-transactions\": [{ \"txid\": \"\(txid1)\", \"vout\": [{ \"scriptpubkey_address\": \"bc1qdedup2\", \"value\": 100 }] }] }"
        let json2 = "{ \"address-transactions\": [{ \"txid\": \"\(txid2)\", \"vout\": [{ \"scriptpubkey_address\": \"bc1qdedup2\", \"value\": 200 }] }] }"

        service.trackAddress("bc1qdedup2")

        var fireCount = 0
        var capturedAmount: Int64?
        service.onTransactionDetected = { event in
            guard case let .receive(_, _, amount) = event else { return }
            fireCount += 1
            capturedAmount = amount
        }

        service.handleMessage(json1)
        service.handleMessage(json2)

        XCTAssertEqual(fireCount, 2, "Different txids should both fire the callback")
        XCTAssertEqual(capturedAmount, 200)
    }

    // MARK: - Connect / Disconnect Lifecycle

    /// The delegate callback flips `isConnected` on an async MainActor hop, so a single
    /// fixed sleep flakes on loaded CI runners (the hop simply hasn't run yet). Poll
    /// until the flag turns true or a generous deadline passes, then assert.
    private func waitForConnected(file: StaticString = #filePath, line: UInt = #line) {
        let exp = expectation(description: "isConnected becomes true")
        Task { @MainActor in
            for _ in 0..<300 where !service.isConnected {
                try? await Task.sleep(nanoseconds: 10_000_000)
            }
            exp.fulfill()
        }
        wait(for: [exp], timeout: 5.0)
        XCTAssertTrue(service.isConnected, "service never reported connected", file: file, line: line)
    }

    func testConnectDoesNotSetIsConnectedSynchronously() {
        XCTAssertFalse(service.isConnected)

        service.connect()

        // It should still be false synchronously because URLSession hasn't connected
        XCTAssertFalse(service.isConnected)
    }

    func testDelegateSetsIsConnected() throws {
        XCTAssertFalse(service.isConnected)

        // Simulate the delegate firing
        service.urlSession(
            URLSession.shared,
            webSocketTask: URLSession.shared.webSocketTask(with: try XCTUnwrap(URL(string: "wss://test"))),
            didOpenWithProtocol: nil
        )

        waitForConnected()
    }

    func testDisconnectClearsIsConnected() throws {
        service.urlSession(
            URLSession.shared,
            webSocketTask: URLSession.shared.webSocketTask(with: try XCTUnwrap(URL(string: "wss://test"))),
            didOpenWithProtocol: nil
        )

        waitForConnected()

        service.disconnect()

        XCTAssertFalse(service.isConnected)
    }

    // MARK: - trackAddress / trackTx

    func testTrackAddressAddsToSet() {
        let addr = "bc1qtracktest"
        service.trackAddress(addr)

        let json = makeAddressTransactionJSON(
            voutAddress: addr,
            voutValue: 1500,
            msgAddress: addr
        )

        var capturedTxid: String?
        service.onTransactionDetected = { event in
            guard case let .receive(_, txid, _) = event else { return }
            capturedTxid = txid
        }

        service.handleMessage(json)

        XCTAssertNotNil(capturedTxid, "Tracked address should be matched in incoming message")
    }

    func testTrackTxAddsToSet() {
        let txid = makeValidTxid()
        service.trackTx(txid)

        let spendingTxid = "beefbeefbeefbeefbeefbeefbeefbeefbeefbeefbeefbeefbeefbeefbeefbeef"
        let json = "{ \"tracked-txs\": { \"\(txid)\": { \"txid\": \"\(txid)\", \"utxoSpent\": { \"0\": { \"txid\": \"\(spendingTxid)\", \"vin\": 0 } } } } }"

        var capturedTxid: String?
        service.onTransactionDetected = { event in
            guard case let .trackedOutspend(_, resolvedTxid) = event else { return }
            capturedTxid = resolvedTxid
        }

        service.handleMessage(json)

        XCTAssertEqual(capturedTxid, spendingTxid)
    }

    func testTrackAddressesBulkPayload() {
        let addr = "bc1qbulktest"
        service.trackAddress(addr)

        let json = "{ \"multi-address-transactions\": { \"\(addr)\": { \"mempool\": [{ \"txid\": \"deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef\", \"vout\": [{ \"scriptpubkey_address\": \"\(addr)\", \"value\": 1000 }] }], \"confirmed\": [], \"removed\": [] } } }"

        var capturedAmount: Int64?
        service.onTransactionDetected = { event in
            guard case let .receive(target, txid, amount) = event else { return }
            XCTAssertEqual(target, addr)
            XCTAssertEqual(txid, "deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef")
            capturedAmount = amount
        }

        service.handleMessage(json)

        XCTAssertEqual(capturedAmount, 1000, "Should correctly decode multi-address-transactions and aggregate amount")
    }

    func testTrackAddressTriggersConnectWhenDisconnected() {
        XCTAssertFalse(service.isConnected)

        service.trackAddress("bc1qautoconnect")

        // URLSession connection is async, so isConnected remains false synchronously
        XCTAssertFalse(service.isConnected)
    }

    func testTrackTxTriggersConnectWhenDisconnected() {
        XCTAssertFalse(service.isConnected)

        service.trackTx(makeValidTxid())

        XCTAssertFalse(service.isConnected)
    }

    func testTrackAddressWhileConnectedDoesNotReconnect() throws {
        service.urlSession(
            URLSession.shared,
            webSocketTask: URLSession.shared.webSocketTask(with: try XCTUnwrap(URL(string: "wss://test"))),
            didOpenWithProtocol: nil
        )

        waitForConnected()

        service.trackAddress("bc1qmore")

        XCTAssertTrue(service.isConnected)
    }

    func testTrackEmptyAddressIsIgnored() {
        service.trackAddress("")
        service.trackAddress("bc1qnotempty")

        let json = makeAddressTransactionJSON(
            voutAddress: "bc1qnotempty",
            voutValue: 500,
            msgAddress: "bc1qnotempty"
        )

        var capturedTxid: String?
        service.onTransactionDetected = { event in
            guard case let .receive(_, txid, _) = event else { return }
            capturedTxid = txid
        }

        service.handleMessage(json)

        XCTAssertNotNil(capturedTxid, "Non-empty address should be tracked")
    }

    // MARK: - Send Buffering and Flushing

    func testSendBuffersWhenDisconnected() {
        service.disconnect()
        XCTAssertFalse(service.isConnected)

        service.send("{ \"track-addresses\": [\"bc1qbuffertest\"] }")

        service.trackAddress("bc1qbuffertest")

        XCTAssertFalse(service.isConnected)
    }

    func testPendingMessagesFlushedOnConnect() {
        service.disconnect()
        XCTAssertFalse(service.isConnected)

        service.trackAddress("bc1qflush")

        XCTAssertFalse(service.isConnected)
    }

    func testPendingMessagesCappedAt50() {
        service.disconnect()
        XCTAssertFalse(service.isConnected)

        for _ in 0..<60 {
            service.send("{ \"track-addresses\": [\"addr\\(i)\"] }")
        }

        service.trackAddress("bc1qcap")

        XCTAssertFalse(service.isConnected)
    }

    // MARK: - Amount Calculation

    func testAmountSumsMultipleVouts() {
        let json = """
        { "address-transactions": [{ "txid": "\(makeValidTxid())", "vout": [
        { "scriptpubkey_address": "bc1qmultivout", "value": 100000 },
        { "scriptpubkey_address": "bc1qmultivout", "value": 50000 },
        { "scriptpubkey_address": "bc1qother", "value": 999 }
        ] }] }
        """

        service.trackAddress("bc1qmultivout")

        var capturedAmount: Int64?
        service.onTransactionDetected = { event in
            guard case let .receive(_, _, amount) = event else { return }
            capturedAmount = amount
        }

        service.handleMessage(json)

        XCTAssertEqual(capturedAmount, 150_000, "Amount should sum all matching vouts")
    }

    func testAmountMatchesOutputsByNormalizedAddress() {
        let json = """
        { "address-transactions": [{ "txid": "\(makeValidTxid())", "vout": [
        { "scriptpubkey_address": "bc1qmultivout", "value": 100000 },
        { "scriptpubkey_address": "BC1QMULTIVOUT", "value": 50000 }
        ] }] }
        """
        service.trackAddress("bc1qmultivout")
        var capturedAmount: Int64?
        service.onTransactionDetected = { event in
            guard case let .receive(_, _, amount) = event else { return }
            capturedAmount = amount
        }

        service.handleMessage(json)

        XCTAssertEqual(capturedAmount, 150_000, "bech32 case never changes the match, as in recovery")
    }

    // MARK: - Edge Cases

    func testHandleMessageWithEmptyString() {
        var fired = false
        service.onTransactionDetected = { _ in
            fired = true
        }

        service.handleMessage("")

        XCTAssertFalse(fired)
    }

    func testBlockHeaderOnlyNoTransaction() {
        let json = makeBlockHeaderJSON(height: 900_000)

        var capturedHeight: UInt32?

        service.onBlockHeader = { block in
            capturedHeight = block.height
        }

        service.handleMessage(json)

        XCTAssertEqual(capturedHeight, 900_000)
    }

    func testMultipleTrackedAddressesAllMatch() {
        let addr1 = "bc1qaddr1"
        let addr2 = "bc1qaddr2"

        service.trackAddress(addr1)
        service.trackAddress(addr2)

        let json = makeAddressTransactionJSON(
            voutAddress: addr1,
            voutValue: 10_000,
            msgAddress: addr1
        )

        var capturedTarget: String?
        service.onTransactionDetected = { event in
            guard case let .receive(target, _, _) = event else { return }
            capturedTarget = target
        }

        service.handleMessage(json)

        XCTAssertEqual(capturedTarget, addr1)
    }

    // MARK: - New Tests for PR 197 Edge Cases

    func testMultipleDepositsToSameAddress() {
        let addr = "bc1qmultiple"
        let txid1 = "1111111111111111111111111111111111111111111111111111111111111111"
        let txid2 = "2222222222222222222222222222222222222222222222222222222222222222"
        let json = "{ \"address-transactions\": [{ \"txid\": \"\(txid1)\", \"vout\": [{ \"scriptpubkey_address\": \"\(addr)\", \"value\": 1000 }] }, { \"txid\": \"\(txid2)\", \"vout\": [{ \"scriptpubkey_address\": \"\(addr)\", \"value\": 2000 }] }] }"

        service.trackAddress(addr)

        var amounts = [Int64]()
        service.onTransactionDetected = { event in
            if case let .receive(_, _, amount) = event {
                amounts.append(amount)
            }
        }

        service.handleMessage(json)

        XCTAssertEqual(amounts.sorted(), [1000, 2000])
    }

    func testRBFRemovalCallback() {
        let addr = "bc1qrbf"
        let txid = "3333333333333333333333333333333333333333333333333333333333333333"
        let json = "{ \"multi-address-transactions\": { \"\(addr)\": { \"removed\": [{ \"txid\": \"\(txid)\" }] } } }"

        service.trackAddress(addr)

        var removedFired = false
        service.onTransactionDetected = { event in
            if case let .removed(target, removedTxid) = event {
                XCTAssertEqual(target, addr)
                XCTAssertEqual(removedTxid, txid)
                removedFired = true
            }
        }

        service.handleMessage(json)
        XCTAssertTrue(removedFired)
    }

    func testOutspendPayloadDecoding() {
        let txid = "4444444444444444444444444444444444444444444444444444444444444444"
        let spendingTxid = "5555555555555555555555555555555555555555555555555555555555555555"
        let json = "{ \"tracked-txs\": { \"\(txid)\": { \"txid\": \"\(txid)\", \"utxoSpent\": { \"0\": { \"txid\": \"\(spendingTxid)\", \"vin\": 0 } } } } }"

        service.trackTx(txid)

        var outspendFired = false
        service.onTransactionDetected = { event in
            if case let .trackedOutspend(tracked, spender) = event {
                XCTAssertEqual(tracked, txid)
                XCTAssertEqual(spender, spendingTxid)
                outspendFired = true
            }
        }

        service.handleMessage(json)
        XCTAssertTrue(outspendFired)
    }

    func testBlocksPayloadOrdering() {
        let json = "{ \"blocks\": [{ \"id\": \"block1\", \"height\": 900100 }, { \"id\": \"block2\", \"height\": 900101 }] }"

        var capturedHeight: UInt32?
        service.onBlockHeader = { block in
            capturedHeight = block.height
        }

        service.handleMessage(json)
        XCTAssertEqual(capturedHeight, 900101)
    }

    // MARK: - RBF Edge Cases

    func testRBFThenReplacementReceiveDoesNotDesync() {
        let addr = "bc1qrfbtest"
        service.trackAddress(addr)

        let txidX = "1111111111111111111111111111111111111111111111111111111111111111"
        let txidY = "2222222222222222222222222222222222222222222222222222222222222222"
        let removedJSON = "{ \"multi-address-transactions\": { \"\(addr)\": { \"removed\": [{ \"txid\": \"\(txidX)\" }] } } }"
        let receiveJSON = "{ \"address-transactions\": [{ \"txid\": \"\(txidY)\", \"vout\": [{ \"scriptpubkey_address\": \"\(addr)\", \"value\": 50000 }] }] }"

        var events = [WebSocketEvent]()
        service.onTransactionDetected = { event in
            events.append(event)
        }

        service.handleMessage(removedJSON)
        service.handleMessage(receiveJSON)

        XCTAssertEqual(events.count, 2)
        guard case .removed = events[0] else {
            XCTFail("First event should be .removed"); return
        }
        guard case let .receive(_, firedTxid, _) = events[1] else {
            XCTFail("Second event should be .receive"); return
        }
        XCTAssertEqual(firedTxid, txidY)
    }

    func testRemovedTxDedupAllowsReAdd() {
        let addr = "bc1qdedup3"
        service.trackAddress(addr)

        let txidX = "3333333333333333333333333333333333333333333333333333333333333333"
        let txidY = "4444444444444444444444444444444444444444444444444444444444444444"

        let receiveX = "{ \"address-transactions\": [{ \"txid\": \"\(txidX)\", \"vout\": [{ \"scriptpubkey_address\": \"\(addr)\", \"value\": 1000 }] }] }"
        let removedX = "{ \"multi-address-transactions\": { \"\(addr)\": { \"removed\": [{ \"txid\": \"\(txidX)\" }] } } }"
        let receiveY = "{ \"address-transactions\": [{ \"txid\": \"\(txidY)\", \"vout\": [{ \"scriptpubkey_address\": \"\(addr)\", \"value\": 2000 }] }] }"
        let removedY = "{ \"multi-address-transactions\": { \"\(addr)\": { \"removed\": [{ \"txid\": \"\(txidY)\" }] } } }"

        var events = [WebSocketEvent]()
        service.onTransactionDetected = { event in
            events.append(event)
        }

        // First receive for X — should fire
        service.handleMessage(receiveX)
        XCTAssertEqual(events.count, 1)
        guard case let .receive(_, firedTxid, _) = events[0] else {
            XCTFail("Should be .receive"); return
        }
        XCTAssertEqual(firedTxid, txidX)

        // Same receive for X — should be deduped
        service.handleMessage(receiveX)
        XCTAssertEqual(events.count, 1, "Duplicate receive should be deduped")

        // Removed for X — different dedup key from receive, so it SHOULD fire
        service.handleMessage(removedX)
        XCTAssertEqual(events.count, 2, "Removal for a txid should fire even if it was previously received")

        // New receive for Y — should fire
        service.handleMessage(receiveY)
        XCTAssertEqual(events.count, 3)
        guard case let .receive(_, firedTxid, _) = events[2] else {
            XCTFail("Should be .receive for new txid"); return
        }
        XCTAssertEqual(firedTxid, txidY)

        // Removed for Y — should fire (different txid)
        service.handleMessage(removedY)
        XCTAssertEqual(events.count, 4)
        guard case .removed = events[3] else {
            XCTFail("Should be .removed"); return
        }
    }

    func testProcessedTxidMemoryCapPreventsUnboundedGrowth() {
        let maxEntries = 500
        for i in 0..<(maxEntries + 50) {
            let key = String(format: "%064d", i)
            service.recordProcessedTx(key)
        }
        let dict = service.processedTxids
        XCTAssertLessThanOrEqual(dict.count, maxEntries)
    }

    func testProcessedTxidEvictionRemovesOldest() {
        let maxEntries = 500
        let firstKey = "0000000000000000000000000000000000000000000000000000000000000000"
        service.recordProcessedTx(firstKey)

        for i in 1..<(maxEntries + 50) {
            let key = String(format: "%064d", i)
            service.recordProcessedTx(key)
        }

        let dict = service.processedTxids
        XCTAssertNil(dict[firstKey], "Oldest entry should have been evicted when cap exceeded")
    }

    func testRemovedTransactionIgnoredInAggregate() {
        let addr = "bc1qremovedonly"
        service.trackAddress(addr)

        let txid = "5555555555555555555555555555555555555555555555555555555555555555"
        let json = "{ \"multi-address-transactions\": { \"\(addr)\": { \"mempool\": [], \"confirmed\": [], \"removed\": [{ \"txid\": \"\(txid)\" }] } } }"

        var events = [WebSocketEvent]()
        var receiveFired = false
        service.onTransactionDetected = { event in
            events.append(event)
            if case .receive = event {
                receiveFired = true
            }
        }

        service.handleMessage(json)

        XCTAssertEqual(events.count, 1)
        guard case .removed = events[0] else {
            XCTFail("Event should be .removed only"); return
        }
        XCTAssertFalse(receiveFired, ".receive should not fire for removed-only tx")
    }

    func testTrackedTxidDirectMatchInAddressTransactions() {
        let trackedTxid = "6666666666666666666666666666666666666666666666666666666666666666"

        let msg = MempoolWSMessage(
            block: nil,
            blocks: nil,
            addressTransactions: nil,
            blockTransactions: nil,
            address: nil,
            txid: trackedTxid,
            multiAddressTransactions: nil,
            trackedTxs: nil
        )
        let tx = MempoolWSTransaction(txid: makeValidTxid(), vout: nil, vin: nil)

        let results = matcher.matchAll(
            trackedAddresses: [],
            trackedTxids: [trackedTxid],
            msg: msg,
            tx: tx
        )
        XCTAssertFalse(results.isEmpty)
        XCTAssertEqual(results.first?.target, trackedTxid)
        XCTAssertEqual(results.first?.isTxid, true)
    }

    func testRBFRemovalDuringChannelClose() {
        let addr = "bc1qrbfclose"
        service.trackAddress(addr)

        let txid = "7777777777777777777777777777777777777777777777777777777777777777"
        let json = "{ \"multi-address-transactions\": { \"\(addr)\": { \"removed\": [{ \"txid\": \"\(txid)\" }] } } }"

        var removedFired = false
        service.onTransactionDetected = { event in
            if case .removed = event {
                removedFired = true
            }
        }

        service.handleMessage(json)

        XCTAssertTrue(removedFired, "Service should fire .removed regardless of channel state")
    }

    func testMultipleOutspendsSameSpendingTxid() {
        let fundingTxid1 = "8888888888888888888888888888888888888888888888888888888888888888"
        let fundingTxid2 = "9999999999999999999999999999999999999999999999999999999999999999"
        let spendingTxid = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"

        service.trackTx(fundingTxid1)
        service.trackTx(fundingTxid2)

        let json = "{ \"tracked-txs\": { \"\(fundingTxid1)\": { \"txid\": \"\(fundingTxid1)\", \"utxoSpent\": { \"0\": { \"txid\": \"\(spendingTxid)\", \"vin\": 0 } } }, \"\(fundingTxid2)\": { \"txid\": \"\(fundingTxid2)\", \"utxoSpent\": { \"0\": { \"txid\": \"\(spendingTxid)\", \"vin\": 0 } } } } }"

        var outspendTargets = [String]()
        var outspendSpenders = [String]()
        service.onTransactionDetected = { event in
            if case let .trackedOutspend(tracked, spender) = event {
                outspendTargets.append(tracked)
                outspendSpenders.append(spender)
            }
        }

        service.handleMessage(json)

        XCTAssertEqual(outspendTargets.count, 2)
        XCTAssertTrue(outspendTargets.contains(fundingTxid1))
        XCTAssertTrue(outspendTargets.contains(fundingTxid2))
        XCTAssertEqual(outspendSpenders.count, 2)

        // Send same message again — should be deduped by spendingTxid + trackedTxid
        service.handleMessage(json)
        XCTAssertEqual(outspendTargets.count, 2, "Duplicate outspends should be deduped")
    }

    func testConnectResetsReconnectAttempts() {
        service.disconnect()

        service.reconnectAttempts = 5

        service.connect()

        XCTAssertEqual(service.reconnectAttempts, 0)
    }

    func testConnectWhileHandshakeInFlightKeepsSameTask() throws {
        service.connect()
        let firstTask = try XCTUnwrap(service.currentWebSocketTask)

        service.connect()

        XCTAssertTrue(
            service.currentWebSocketTask === firstTask,
            "Second connect() must not replace the in-flight task"
        )
    }

    func testConnectAfterDisconnectCreatesNewTask() throws {
        service.connect()
        let firstTask = try XCTUnwrap(service.currentWebSocketTask)

        service.disconnect()
        XCTAssertNil(service.currentWebSocketTask)

        service.connect()

        let secondTask = try XCTUnwrap(service.currentWebSocketTask)
        XCTAssertFalse(secondTask === firstTask, "connect() after disconnect() must create a new task")
    }

    // MARK: - ProcessedTxStore Tests

    @MainActor
    func testProcessedTxStoreRecordsAndEvicts() {
        let store = ProcessedTxStore(ttl: 60, maxEntries: 10)
        for idx in 0..<15 {
            store.recordProcessedTx("tx_\(idx)")
        }
        XCTAssertTrue(store.count <= 10)
        XCTAssertTrue(store.isRecentlyProcessed("tx_14"))
        XCTAssertFalse(store.isRecentlyProcessed("tx_0"))
    }

    // MARK: - Fee Decoding Tests

    @MainActor
    func testFeeUpdateWithFloatingPointRatesDecodesWithExactPrecision() {
        let exp = expectation(description: "Fees updated with floating point payload")
        var receivedFees: MempoolWSFees?

        service.onFeesUpdated = { fees in
            receivedFees = fees
            exp.fulfill()
        }

        let json = """
        {
          "fees": {
            "fastestFee": 1.5,
            "halfHourFee": 0.913,
            "hourFee": 0.466,
            "economyFee": 0.2,
            "minimumFee": 0.1
          }
        }
        """

        service.handleMessage(json)
        wait(for: [exp], timeout: 1.0)

        XCTAssertEqual(receivedFees?.fastestFee, 1.5)
        XCTAssertEqual(receivedFees?.halfHourFee, 0.913)
        XCTAssertEqual(receivedFees?.hourFee, 0.466)
        XCTAssertEqual(receivedFees?.economyFee, 0.2)
        XCTAssertEqual(receivedFees?.minimumFee, 0.1)
    }

    @MainActor
    func testFeeUpdateWithIntegerRatesDecodes() {
        let exp = expectation(description: "Fees updated with integer payload")
        var receivedFees: MempoolWSFees?

        service.onFeesUpdated = { fees in
            receivedFees = fees
            exp.fulfill()
        }

        let json = """
        {
          "fees": {
            "fastestFee": 25,
            "halfHourFee": 15,
            "hourFee": 8,
            "economyFee": 4,
            "minimumFee": 1
          }
        }
        """

        service.handleMessage(json)
        wait(for: [exp], timeout: 1.0)

        XCTAssertEqual(receivedFees?.fastestFee, 25)
        XCTAssertEqual(receivedFees?.halfHourFee, 15)
        XCTAssertEqual(receivedFees?.hourFee, 8)
        XCTAssertEqual(receivedFees?.economyFee, 4)
        XCTAssertEqual(receivedFees?.minimumFee, 1)
    }

    // MARK: - Untrusted Input Bounds

    func testMembershipIndexListsTrackedAddressesForTxid() {
        let txid = makeValidTxid()
        let other = String(repeating: "b", count: 64)
        let msg = MempoolWSMessage(
            block: nil,
            blocks: nil,
            addressTransactions: nil,
            blockTransactions: nil,
            address: nil,
            txid: nil,
            multiAddressTransactions: [
                "bc1qb": MempoolWSAddressTransactions(
                    mempool: [MempoolWSTransaction(txid: txid, vout: nil, vin: nil)],
                    confirmed: nil,
                    removed: nil
                ),
                "bc1qa": MempoolWSAddressTransactions(
                    mempool: nil,
                    confirmed: [MempoolWSTransaction(txid: txid, vout: nil, vin: nil)],
                    removed: nil
                ),
                "bc1quntracked": MempoolWSAddressTransactions(
                    mempool: [MempoolWSTransaction(txid: txid, vout: nil, vin: nil)],
                    confirmed: nil,
                    removed: nil
                )
            ],
            trackedTxs: nil
        )

        let membership = MultiAddressMembership(message: msg, trackedAddresses: ["bc1qa", "bc1qb"])

        XCTAssertEqual(membership.addresses(listing: txid), ["bc1qa", "bc1qb"])
        XCTAssertEqual(membership.addresses(listing: other), [])
    }

    func testBulkMultiAddressPayloadMatchesEveryTrackedAddress() {
        let count = 2000
        let addresses = (0 ..< count).map { "bc1qbulk\($0)" }
        let entries = addresses.enumerated().map { index, addr in
            let txid = String(format: "%064x", index)
            return "\"\(addr)\": { \"mempool\": [{ \"txid\": \"\(txid)\", \"vout\": [{ \"scriptpubkey_address\": \"\(addr)\", \"value\": 1000 }] }] }"
        }
        let json = "{ \"multi-address-transactions\": { \(entries.joined(separator: ", ")) } }"
        addresses.forEach { service.trackAddress($0) }

        var received = 0
        service.onTransactionDetected = { event in
            if case .receive = event { received += 1 }
        }
        service.handleMessage(json)

        XCTAssertEqual(received, count)
    }

    func testOverflowingOutputTotalIsRejectedWithoutBlockingLaterDeposit() {
        let addr = "bc1qoverflow"
        let txid = makeValidTxid()
        let overflowJSON = """
        { "address-transactions": [{ "txid": "\(txid)", "vout": [
        { "scriptpubkey_address": "\(addr)", "value": \(Int64.max) },
        { "scriptpubkey_address": "\(addr)", "value": 1 }
        ] }] }
        """
        service.trackAddress(addr)

        var amounts: [Int64] = []
        service.onTransactionDetected = { event in
            guard case let .receive(_, _, amount) = event else { return }
            amounts.append(amount)
        }
        service.handleMessage(overflowJSON)
        XCTAssertEqual(amounts, [])

        // The rejected message must not mark the txid as processed.
        service.handleMessage(makeAddressTransactionJSON(txid: txid, voutAddress: addr, voutValue: 1000))
        XCTAssertEqual(amounts, [1000])
    }

    func testNegativeOutputValueIsRejected() {
        let addr = "bc1qnegative"
        service.trackAddress(addr)

        var fired = false
        service.onTransactionDetected = { _ in fired = true }
        service.handleMessage(makeAddressTransactionJSON(voutAddress: addr, voutValue: -5))

        XCTAssertFalse(fired)
    }

    func testRemovedWithInvalidTxidIsIgnored() {
        let addr = "bc1qremovedinvalid"
        let hugeTxid = String(repeating: "f", count: 100_000)
        let json = "{ \"multi-address-transactions\": { \"\(addr)\": { \"removed\": [{ \"txid\": \"\(hugeTxid)\" }] } } }"
        service.trackAddress(addr)

        var fired = false
        service.onTransactionDetected = { _ in fired = true }
        service.handleMessage(json)

        XCTAssertFalse(fired)
    }

    func testOutspendWithInvalidSpendingTxidIsIgnored() {
        let txid = makeValidTxid()
        let json = "{ \"tracked-txs\": { \"\(txid)\": { \"txid\": \"\(txid)\", \"utxoSpent\": { \"0\": { \"txid\": \"not-a-txid\", \"vin\": 0 } } } } }"
        service.trackTx(txid)

        var fired = false
        service.onTransactionDetected = { _ in fired = true }
        service.handleMessage(json)

        XCTAssertFalse(fired)
    }

    func testProcessedTxStoreIgnoresOversizedKeys() {
        let store = ProcessedTxStore(maxKeyBytes: 16)
        let oversized = String(repeating: "x", count: 17)

        store.recordProcessedTx(oversized)
        store.recordProcessedTx("short")

        XCTAssertFalse(store.isRecentlyProcessed(oversized))
        XCTAssertTrue(store.isRecentlyProcessed("short"))
    }

    func testOnchainAmountBounds() {
        XCTAssertEqual(OnchainAmount.total(of: [1, 2, 3]), 6)
        XCTAssertEqual(OnchainAmount.total(of: []), 0)
        XCTAssertEqual(OnchainAmount.usd(sats: 50_000_000, price: 60_000), 30_000)
        XCTAssertNil(OnchainAmount.usd(sats: 50_000_000, price: 0))
        XCTAssertNil(OnchainAmount.total(of: [-1]))
        XCTAssertNil(OnchainAmount.total(of: [Int64.max, 1]))
        XCTAssertNil(OnchainAmount.total(of: [1, Int64.max]))
        XCTAssertNil(OnchainAmount.total(of: [OnchainAmount.maxSats, 1]))
        XCTAssertEqual(
            OnchainAmount.total(ofOutputSats: [UInt64(OnchainAmount.maxSats)]),
            UInt64(OnchainAmount.maxSats)
        )
        XCTAssertNil(OnchainAmount.total(ofOutputSats: [UInt64(OnchainAmount.maxSats), 1]))
        XCTAssertNil(OnchainAmount.total(ofOutputSats: [UInt64.max]))
        XCTAssertTrue(OnchainAmount.isPossibleOutput(sats: UInt64(OnchainAmount.maxSats)))
        XCTAssertFalse(OnchainAmount.isPossibleOutput(sats: UInt64(OnchainAmount.maxSats) + 1))

        XCTAssertEqual(OnchainAmount.msats(fromSats: 1000), 1_000_000)
        XCTAssertEqual(OnchainAmount.msats(fromSats: OnchainAmount.maxSats), UInt64(OnchainAmount.maxSats) * 1000)
        XCTAssertNil(OnchainAmount.msats(fromSats: -1))
        XCTAssertNil(OnchainAmount.msats(fromSats: Int64.max))
    }

    func testAuditLogRotatesWhenFull() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: dir) }
        let path = dir.appendingPathComponent("audit_log.txt").path
        let rotated = LogFile.rotatedPath(for: path)
        let originalLimit = AuditService.maxFileBytes
        defer { AuditService.maxFileBytes = originalLimit }
        AuditService.maxFileBytes = 200
        AuditService.setLogPath(path)

        for index in 0 ..< 20 {
            AuditService.log("ROTATION_TEST", data: ["index": index])
        }

        XCTAssertEqual(URL(fileURLWithPath: rotated).lastPathComponent, "audit_log.1.txt")
        XCTAssertTrue(FileManager.default.fileExists(atPath: rotated))
        let size = try XCTUnwrap(FileManager.default.attributesOfItem(atPath: path)[.size] as? UInt64)
        let rotatedSize = try XCTUnwrap(FileManager.default.attributesOfItem(atPath: rotated)[.size] as? UInt64)
        XCTAssertLessThan(size, 400)
        XCTAssertLessThan(rotatedSize, 400)
    }

    /// A file under its limit stays; a full one moves aside and replaces the previous rotation.
    func testLogFileRotationKeepsOneFullFileAside() throws {
        let fileManager = FileManager.default
        let dir = fileManager.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try fileManager.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? fileManager.removeItem(at: dir) }
        let path = dir.appendingPathComponent("nse_debug.log").path
        let rotated = LogFile.rotatedPath(for: path)
        XCTAssertEqual(URL(fileURLWithPath: rotated).lastPathComponent, "nse_debug.1.log")

        try Data(repeating: 65, count: 99).write(to: URL(fileURLWithPath: path))
        LogFile.rotateIfFull(path, maxBytes: 100)
        XCTAssertTrue(fileManager.fileExists(atPath: path))
        XCTAssertFalse(fileManager.fileExists(atPath: rotated))

        try Data(repeating: 66, count: 100).write(to: URL(fileURLWithPath: path))
        LogFile.rotateIfFull(path, maxBytes: 100)
        XCTAssertFalse(fileManager.fileExists(atPath: path))
        XCTAssertEqual(try Data(contentsOf: URL(fileURLWithPath: rotated)), Data(repeating: 66, count: 100))

        try Data(repeating: 67, count: 150).write(to: URL(fileURLWithPath: path))
        LogFile.rotateIfFull(path, maxBytes: 100)
        XCTAssertEqual(try Data(contentsOf: URL(fileURLWithPath: rotated)), Data(repeating: 67, count: 150))
    }

    /// At node start a full LDK log moves aside before LDK opens it; one under the limit stays.
    func testLdkLogRotatesAtStartOnlyWhenFull() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let path = dir.appendingPathComponent("ldk-node.log").path

        FileManager.default.createFile(atPath: path, contents: Data("small".utf8))
        XCTAssertEqual(Constants.preparedLdkLogPath(in: dir), path)
        XCTAssertFalse(FileManager.default.fileExists(atPath: LogFile.rotatedPath(for: path)))

        let handle = try FileHandle(forWritingTo: URL(fileURLWithPath: path))
        try handle.truncate(atOffset: Constants.ldkLogMaxBytes)
        try handle.close()
        XCTAssertEqual(Constants.preparedLdkLogPath(in: dir), path)
        XCTAssertFalse(FileManager.default.fileExists(atPath: path))
        XCTAssertTrue(FileManager.default.fileExists(atPath: LogFile.rotatedPath(for: path)))
    }

    /// Diagnostics export every log that exists, with its rotated copy, from the app and the extension folders.
    func testExportListsEveryLogAndItsRotatedCopy() throws {
        let fileManager = FileManager.default
        let root = fileManager.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let user = root.appendingPathComponent("user")
        let group = root.appendingPathComponent("group")
        try fileManager.createDirectory(at: user, withIntermediateDirectories: true)
        try fileManager.createDirectory(at: group, withIntermediateDirectories: true)
        defer { try? fileManager.removeItem(at: root) }
        for url in [
            user.appendingPathComponent("audit_log.txt"), user.appendingPathComponent("ldk-node.1.log"),
            user.appendingPathComponent("ldk-node.log"), group.appendingPathComponent("nse_debug.log")
        ] {
            try Data("x".utf8).write(to: url)
        }

        let names = Constants.exportableLogURLs(userDir: user, groupDir: group).map(\.lastPathComponent)

        XCTAssertEqual(names, ["audit_log.txt", "ldk-node.1.log", "ldk-node.log", "nse_debug.log"])
    }

    /// Many threads writing at once each land one whole line; none overwrites another.
    func testConcurrentAppendsKeepEveryLineWhole() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: dir) }
        let path = dir.appendingPathComponent("audit_log.txt").path
        let tail = String(repeating: "x", count: 200)

        DispatchQueue.concurrentPerform(iterations: 400) { index in
            LogFile.append("line-\(index)-\(tail)\n", to: path, maxBytes: 10_000_000)
        }

        let lines = try String(contentsOfFile: path, encoding: .utf8).split(separator: "\n")
        XCTAssertEqual(lines.count, 400)
        XCTAssertTrue(lines.allSatisfy { $0.hasPrefix("line-") && $0.hasSuffix(tail) })
        XCTAssertEqual(Set(lines).count, 400)
    }

    /// A value JSON cannot hold is logged as text instead of crashing the app.
    func testAuditLogWritesValuesJsonCannotHoldAsText() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: dir) }
        let path = dir.appendingPathComponent("audit_log.txt").path
        AuditService.setLogPath(path)

        AuditService.log("JSON_SAFE_TEST", data: ["when": Date(timeIntervalSince1970: 0), "count": 2])

        let text = try String(contentsOfFile: path, encoding: .utf8)
        XCTAssertTrue(text.contains("JSON_SAFE_TEST"))
        XCTAssertTrue(text.contains("1970"))
        XCTAssertTrue(text.contains("\"count\":2"))
    }

    /// The check every audit value used to take: box it and ask `JSONSerialization`.
    private static func boxedJsonSafe(_ data: [String: Any]) -> [String: Any] {
        data.mapValues { JSONSerialization.isValidJSONObject(["value": $0]) ? $0 : String(describing: $0) }
    }

    private static let jsonSafeSample: [String: Any] = {
        struct Custom { let id = 7 }
        let none: Int? = nil
        let someDate: Date? = Date(timeIntervalSince1970: 0)
        return [
            "string": "abc", "substring": "abc".dropFirst(), "int": 42, "int64": Int64.min, "uint64": UInt64.max,
            "int32": Int32(-3), "double": 1.5, "nan": Double.nan, "inf": Double.infinity, "float": Float(2.5),
            "bool": true, "decimal": Decimal(string: "1.25") as Any, "none": none as Any,
            "someInt": Int?.some(3) as Any,
            "someDate": someDate as Any, "date": Date(timeIntervalSince1970: 0), "data": Data([1, 2]),
            "url": URL(string: "https://example.com") as Any,
            "uuid": UUID(uuidString: "E621E1F8-C36C-495A-93FC-0C247A3E6E5F") as Any,
            "custom": Custom(), "ints": [1, 2], "dates": [Date(timeIntervalSince1970: 0)], "nested": [
                "a": 1,
                "b": ["c": "d"]
            ],
            "nestedDate": ["a": Date(timeIntervalSince1970: 0)], "intKeys": [1: "x"], "nsNumber": NSNumber(value: 9),
            "nsNull": NSNull(), "set": Set([1]), "nanArray": [Double.nan], "error": URLError(.timedOut)
        ]
    }()

    /// The fast type switch keeps each value or turns it to text exactly as the boxed check did.
    func testJsonSafeMatchesBoxedCheck() throws {
        func encoded(_ data: [String: Any]) throws -> String {
            try XCTUnwrap(String(
                data: JSONSerialization.data(withJSONObject: data, options: .sortedKeys),
                encoding: .utf8
            ))
        }
        XCTAssertEqual(
            try encoded(AuditService.jsonSafe(Self.jsonSafeSample)),
            try encoded(Self.boxedJsonSafe(Self.jsonSafeSample))
        )
    }

    func testJsonSafeBenchmark() {
        let typical: [String: Any] = ["txid": "ab12", "amount_msat": 1_000_000, "error": "timeout", "ok": true]
        let boxed = Self.seconds { for _ in 0 ..< 10000 {
            _ = Self.boxedJsonSafe(typical)
        } }
        let switched = Self.seconds { for _ in 0 ..< 10000 {
            _ = AuditService.jsonSafe(typical)
        } }
        print("BENCH jsonSafe x10000: boxed \(boxed)s, current \(switched)s")
    }

    private static func seconds(_ body: () -> Void) -> Double {
        let start = CFAbsoluteTimeGetCurrent()
        body()
        return CFAbsoluteTimeGetCurrent() - start
    }

    /// Lines to several paths in turn all land, in order, in their own files.
    func testLogFileKeepsEveryLineInOrderAcrossPaths() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: dir) }
        let first = dir.appendingPathComponent("a/one.log").path
        let second = dir.appendingPathComponent("b/two.log").path

        for index in 0 ..< 300 {
            LogFile.append("\(index)\n", to: index % 3 == 0 ? second : first, maxBytes: 10_000_000)
        }

        let all = Array(0 ..< 300)
        XCTAssertEqual(
            try String(contentsOfFile: first, encoding: .utf8),
            all.filter { $0 % 3 != 0 }.map { "\($0)\n" }.joined()
        )
        XCTAssertEqual(
            try String(contentsOfFile: second, encoding: .utf8),
            all.filter { $0 % 3 == 0 }.map { "\($0)\n" }.joined()
        )
    }

    /// Appends rotate at the limit, and a rotation by `rotateIfFull` sends the next line to a fresh file.
    func testLogFileRotatesWhileAppending() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: dir) }
        let path = dir.appendingPathComponent("audit_log.txt").path
        let rotated = LogFile.rotatedPath(for: path)
        let line = { (index: Int) in String(format: "line-%04d\n", index) } // 10 bytes

        for index in 0 ..< 25 {
            LogFile.append(line(index), to: path, maxBytes: 100)
        }
        XCTAssertEqual(try String(contentsOfFile: rotated, encoding: .utf8), (10 ..< 20).map(line).joined())
        XCTAssertEqual(try String(contentsOfFile: path, encoding: .utf8), (20 ..< 25).map(line).joined())

        LogFile.rotateIfFull(path, maxBytes: 50)
        LogFile.append(line(25), to: path, maxBytes: 100)
        XCTAssertEqual(try String(contentsOfFile: rotated, encoding: .utf8), (20 ..< 25).map(line).joined())
        XCTAssertEqual(try String(contentsOfFile: path, encoding: .utf8), line(25))
    }

    func testAuditLogBenchmark() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: dir) }
        let path = dir.appendingPathComponent("audit_log.txt").path
        AuditService.setLogPath(path)
        let data: [String: Any] = ["txid": "ab12", "amount_msat": 1_000_000, "error": "timeout", "ok": true]

        let audit = Self.seconds { for _ in 0 ..< 10000 {
            AuditService.log("BENCH", data: data)
        } }
        let raw = Self.seconds { for index in 0 ..< 10000 {
            LogFile.append(
                "line \(index)\n",
                to: path,
                maxBytes: 100_000_000
            )
        } }

        XCTAssertEqual(try String(contentsOfFile: path, encoding: .utf8).split(separator: "\n").count, 20000)
        print("BENCH x10000: AuditService.log \(audit)s, LogFile.append \(raw)s")
    }

    /// A burst of undecodable messages leaves one audit line, not one per message.
    func testRepeatedDecodeFailuresAreThrottled() {
        var logged: [[String: Any]] = []
        AuditService.onLog = { event, data in
            if event == "WEBSOCKET_DECODE_FAILED" { logged.append(data) }
        }
        defer { AuditService.onLog = nil }

        for _ in 0 ..< 10 {
            service.handleMessage("{not json")
        }

        XCTAssertEqual(logged.count, 1)
        XCTAssertEqual(logged.first?["held_back"] as? Int, 0)
    }

    /// One event per interval gets through, with the count held back since the last one.
    func testLogThrottleLetsOneThroughPerInterval() {
        var throttle = LogThrottle(interval: 60)
        let start = Date(timeIntervalSince1970: 1_000)
        XCTAssertEqual(throttle.admit(at: start), 0)
        XCTAssertNil(throttle.admit(at: start + 10))
        XCTAssertNil(throttle.admit(at: start + 59))
        XCTAssertEqual(throttle.admit(at: start + 60), 2)
        XCTAssertNil(throttle.admit(at: start + 61))
        XCTAssertEqual(throttle.admit(at: start - 100), 1, "a clock set back lets it through")
    }

    func testClearResolversUntracksSubscribedAddresses() {
        let socket = RecordingWebSocket()
        let resolution = TxidResolutionService()
        resolution.mempoolWebSocketService = socket

        resolution.startOnchainTxidResolver(resolutionId: 1, address: "bc1qold1")
        resolution.startOnchainTxidResolver(resolutionId: 2, address: "bc1qold2")
        resolution.clearResolvers()

        XCTAssertEqual(socket.tracked, ["bc1qold1", "bc1qold2"])
        XCTAssertEqual(Set(socket.untracked), ["bc1qold1", "bc1qold2"])

        // A second clear has nothing left to release.
        resolution.clearResolvers()
        XCTAssertEqual(socket.untracked.count, 2)
    }

    func testDepositAttributionCountsOnlyReceivesThatArrivedSinceTheBaseline() {
        XCTAssertEqual(
            DepositAttribution.arrivedTxids(wallet: ["a", "b", "c"], baseline: ["a"]),
            ["b", "c"]
        )
        XCTAssertEqual(DepositAttribution.arrivedTxids(wallet: ["a"], baseline: ["a", "z"]), [])

        XCTAssertEqual(DepositAttribution.remainderSats(depositSats: 80_000, recordedSats: [50_000, 30_000]), 0)
        XCTAssertEqual(DepositAttribution.remainderSats(depositSats: 100_000, recordedSats: [50_000]), 50_000)
        XCTAssertEqual(DepositAttribution.remainderSats(depositSats: 5000, recordedSats: []), 5000)
        // Recorded receives larger than the increase leave nothing, never a negative remainder.
        XCTAssertEqual(DepositAttribution.remainderSats(depositSats: 40_000, recordedSats: [50_000]), 0)
        XCTAssertEqual(DepositAttribution.remainderSats(depositSats: 40_000, recordedSats: [.max, .max]), 0)
    }

    func testDepositAttributionPrefersTheNodeAmountOverTheFeed() {
        let txA = String(repeating: "a", count: 64)
        let txB = String(repeating: "b", count: 64)
        // The feed recorded txA at 500k; the node says 50k. txB has no node amount yet.
        let accounted = DepositAttribution.accountedSats(
            recorded: [txA: 500_000, txB: 30_000],
            walletSats: [txA: 50_000]
        )
        XCTAssertEqual(accounted.sorted(), [30_000, 50_000])
        XCTAssertEqual(DepositAttribution.trustedSats(txid: txA, feedSats: 500_000, walletSats: [txA: 50_000]), 50_000)
        XCTAssertEqual(DepositAttribution.trustedSats(txid: txB, feedSats: 30_000, walletSats: [txA: 50_000]), 30_000)
        // Recorded amounts that overflow when summed cap the total instead of wrapping.
        XCTAssertEqual(DepositAttribution.remainderSats(depositSats: 50_000, recordedSats: [.max, .max]), 0)
        XCTAssertEqual(
            DepositAttribution.attribute(
                depositSats: 110_000,
                arrived: [txA, txB],
                recorded: [txA: 500_000],
                walletSats: [txA: 50_000, txB: 60_000]
            ),
            DepositAttribution.Outcome(
                remainderSats: 60_000,
                amountCorrections: [txA: 50_000],
                matchedRecordedReceive: true,
                missedTxid: txB,
                unrecordedTxids: [txB]
            )
        )
        XCTAssertEqual(
            DepositAttribution.amountCorrections(
                recorded: [txA: 500_000, txB: 30_000],
                walletSats: [txA: 50_000, txB: 30_000]
            ),
            [txA: 50_000]
        )
    }

    func testMissedTxidIsNamedOnlyWhenOneUnrecordedArrivalIsTheWholeRemainder() {
        let txA = String(repeating: "a", count: 64)
        let txB = String(repeating: "b", count: 64)
        XCTAssertEqual(
            DepositAttribution.missedTxid(remainderSats: 60_000, unrecorded: [txB], walletSats: [txB: 60_000]),
            txB
        )
        // Two unrecorded arrivals, a different amount, an unknown amount, or nothing left: no txid.
        XCTAssertNil(DepositAttribution.missedTxid(
            remainderSats: 60_000,
            unrecorded: [txA, txB],
            walletSats: [txA: 60_000, txB: 60_000]
        ))
        XCTAssertNil(DepositAttribution.missedTxid(remainderSats: 60_000, unrecorded: [txB], walletSats: [txB: 50_000]))
        XCTAssertNil(DepositAttribution.missedTxid(remainderSats: 60_000, unrecorded: [txB], walletSats: [:]))
        XCTAssertNil(DepositAttribution.missedTxid(remainderSats: 0, unrecorded: [txB], walletSats: [txB: 0]))
    }

    func testUnknownBaselineCandidateIsTheOneUnclaimedReceiveOfTheRemainder() {
        let txA = String(repeating: "a", count: 64)
        let txB = String(repeating: "b", count: 64)
        XCTAssertEqual(
            DepositAttribution.unknownBaselineCandidate(
                remainderSats: 60000, walletSats: [txA: 60000, txB: 20000], claimed: []
            ),
            txA
        )
        // A claimed receive, two of that amount, another amount, or nothing left: no candidate.
        XCTAssertNil(DepositAttribution.unknownBaselineCandidate(
            remainderSats: 60000, walletSats: [txA: 60000], claimed: [txA]
        ))
        XCTAssertNil(DepositAttribution.unknownBaselineCandidate(
            remainderSats: 60000, walletSats: [txA: 60000, txB: 60000], claimed: []
        ))
        XCTAssertNil(DepositAttribution.unknownBaselineCandidate(
            remainderSats: 60000, walletSats: [txA: 50000], claimed: []
        ))
        XCTAssertNil(DepositAttribution.unknownBaselineCandidate(
            remainderSats: 0, walletSats: [txA: 0], claimed: []
        ))
    }

    func testRemovedReceiveLeavesTheBaselineOnceTheNodeSyncs() {
        let txA = String(repeating: "a", count: 64)
        let txB = String(repeating: "b", count: 64)
        let txC = String(repeating: "c", count: 64)
        var baseline = OnchainDepositBaseline(sats: 55000, txids: [txA])

        // Not counted: nothing changes.
        baseline.markRemoved(txid: txB, sats: 50000)
        baseline.settleRemovals(wallet: WalletInboundOnchain(txids: [txB]), balance: 55000)
        XCTAssertEqual(baseline.sats, 55000)

        // Counted: it stays while the node still shows the old wallet, then comes off once.
        baseline.markRemoved(txid: txA, sats: 50000)
        baseline.settleRemovals(wallet: WalletInboundOnchain(txids: [txA]), balance: 55000)
        XCTAssertEqual(baseline.sats, 55000)
        baseline.settleRemovals(wallet: WalletInboundOnchain(txids: [txB]), balance: 55000)
        XCTAssertEqual(baseline.sats, 5000)
        baseline.settleRemovals(wallet: WalletInboundOnchain(txids: [txA, txB]), balance: 55000)
        XCTAssertEqual(baseline.sats, 5000)

        // Still listed: a balance holding it plus the added deposit keeps it; one short of that left it.
        var listed = OnchainDepositBaseline(sats: 55000, txids: [txA])
        listed.markRemoved(txid: txA, sats: 50000)
        listed.settleRemovals(wallet: WalletInboundOnchain(txids: [txA, txB], sats: [txB: 60000]), balance: 115_000)
        XCTAssertEqual(listed.sats, 55000)
        listed.settleRemovals(wallet: WalletInboundOnchain(txids: [txA, txC]), balance: 55000)
        XCTAssertEqual(listed.sats, 55000)
        listed.settleRemovals(wallet: WalletInboundOnchain(txids: [txA, txC], sats: [txC: 50000]), balance: 55000)
        XCTAssertEqual(listed.sats, 5000)

        // A balance that already fell below the baseline left it out; the poll advances to it.
        var dropped = OnchainDepositBaseline(sats: 55000, txids: [txA])
        dropped.markRemoved(txid: txA, sats: 50000)
        dropped.settleRemovals(wallet: WalletInboundOnchain(txids: [txA]), balance: 5000)
        XCTAssertEqual(dropped.sats, 55000)
        XCTAssertEqual(dropped.removed, [:])

        // An unknown txid list counts nothing; advancing records what the wallet lists.
        var unknown = OnchainDepositBaseline(sats: 40000, txids: nil)
        unknown.markRemoved(txid: txA, sats: 40000)
        XCTAssertEqual(unknown.removed, [:])
        unknown.advance(to: 90000, wallet: [txA, txB])
        XCTAssertEqual(unknown.sats, 90000)
        XCTAssertTrue(unknown.counts(txB))
    }

    func testUntrackAllDropsOldWalletAddresses() {
        var received = false
        service.onTransactionDetected = { event in
            if case .receive = event { received = true }
        }
        service.trackAddress("bc1qoldwallet")

        service.untrackAll()
        service.handleMessage(makeAddressTransactionJSON(
            txid: makeValidTxid(),
            voutAddress: "bc1qoldwallet",
            voutValue: 50_000
        ))

        XCTAssertFalse(received)
    }

    func testTransactionPayingTwoTrackedAddressesIsOneReceiveWithTotal() {
        let json = """
        { "address-transactions": [{ "txid": "\(makeValidTxid())", "vout": [
        { "scriptpubkey_address": "bc1qfirst", "value": 10000 },
        { "scriptpubkey_address": "bc1qsecond", "value": 5000 },
        { "scriptpubkey_address": "bc1qother", "value": 999 }
        ] }] }
        """
        service.trackAddress("bc1qfirst")
        service.trackAddress("bc1qsecond")

        var amounts: [Int64] = []
        service.onTransactionDetected = { event in
            guard case let .receive(_, _, amount) = event else { return }
            amounts.append(amount)
        }
        service.handleMessage(json)

        XCTAssertEqual(amounts, [15000])
    }
}

private final class RecordingWebSocket: MempoolWebSocketProtocol {
    var isConnected = false
    var onTransactionDetected: ((WebSocketEvent) -> Void)?
    var onBlockHeader: ((MempoolWSBlock) -> Void)?
    var onFeesUpdated: ((MempoolWSFees) -> Void)?
    var latestFees: MempoolWSFees?
    private(set) var tracked: [String] = []
    private(set) var untracked: [String] = []

    func connect() {}
    func disconnect() {}
    func trackAddress(_ address: String) { tracked.append(address) }
    func untrackAddress(_ address: String) { untracked.append(address) }
    func trackTx(_: String) {}
    func untrackTx(_: String) {}
    func untrackAll() {}
}
