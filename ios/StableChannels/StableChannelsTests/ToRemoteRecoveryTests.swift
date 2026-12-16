@testable import StableChannels
import XCTest

private final class ToRemoteMockURLProtocol: URLProtocol {
    static var routes: [String: String] = [:]
    /// Paths the explorer says it doesn't have. Any other unknown path is an explorer error.
    static var missing: Set<String> = []
    static var posted: [String] = []
    /// Paths asked for; requests arrive on URLSession threads, hence the lock.
    static var requested: [String] = []
    static var postStatus = 200
    static let lock = NSLock()

    override class func canInit(with _: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        let url = request.url!
        var status = 200
        var body: String
        Self.lock.lock()
        defer { Self.lock.unlock() }
        Self.requested.append(url.path)
        if request.httpMethod == "POST" {
            let data = request.httpBody ?? request.httpBodyStream.map(Self.read) ?? Data()
            Self.posted.append(String(decoding: data, as: UTF8.self))
            status = Self.postStatus
            body = "sweep"
        } else if let route = Self.routes[url.path] {
            body = route
        } else {
            status = Self.missing.contains(url.path) ? 404 : 503
            body = ""
        }
        let response = HTTPURLResponse(url: url, statusCode: status, httpVersion: nil, headerFields: nil)!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: Data(body.utf8))
        client?.urlProtocolDidFinishLoading(self)
    }

    override func stopLoading() {}

    private static func read(_ stream: InputStream) -> Data {
        stream.open()
        defer { stream.close() }
        var data = Data()
        var buffer = [UInt8](repeating: 0, count: 1024)
        while stream.hasBytesAvailable {
            let count = stream.read(&buffer, maxLength: buffer.count)
            if count <= 0 { break }
            data.append(buffer, count: count)
        }
        return data
    }
}

/// Vectors come from LDK 0.2.7 `KeysManager::possible_v2_counterparty_closed_balance_spks` for this
/// mnemonic, with the seed path of ldk-node's builder, and from rust-bitcoin signing the same sweep
/// the way the force close recovery script does. Android checks the same vectors.
final class ToRemoteRecoveryTests: XCTestCase {
    private static let seed = ToRemoteKeys.bip39Seed(
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about"
    )
    private static let keys = try! ToRemoteKeys(seed: seed)

    private let funding = String(repeating: "aa", count: 32)
    private let close = "7b0abcb56f5196eaa8ec0db3ddad1e1a7980ca8c428530b95c39eb9380c89243"
    private let ours = "0020976a6b80c817104437bd4024cfd4b44fe495a0b8061bb61998e690b695546811"
    /// A channel funding output: P2WSH.
    private let p2wsh = "0020" + String(repeating: "33", count: 32)
    /// The 2-of-2 witness script a channel close spends the funding output with.
    private let multisig = "5221" + "02" + String(repeating: "1", count: 64) + "21" + "03"
        + String(repeating: "2", count: 64) + "52ae"
    private var fundingInput: String {
        "\"vin\":[{\"txid\":\"\(funding)\",\"vout\":0,\"witness\":[\"\",\"30\",\"30\",\"\(multisig)\"]}]"
    }

    private let lspOutput = "{\"scriptpubkey\":\"0014\(String(repeating: "11", count: 20))\",\"value\":5000}"
    private let address = "bc1qmf6gnapjkfg4pg675v7y2l94vtv7s4evevr40l"
    private var defaults: UserDefaults!
    private var clock: TimeInterval = 1_000_000

    override func setUp() {
        super.setUp()
        ToRemoteMockURLProtocol.routes = [:]
        ToRemoteMockURLProtocol.missing = []
        ToRemoteMockURLProtocol.posted = []
        ToRemoteMockURLProtocol.requested = []
        ToRemoteMockURLProtocol.postStatus = 200
        addressRequests = AddressCounter()
        defaults = UserDefaults(suiteName: "ToRemoteRecoveryTests-\(UUID().uuidString)")
    }

    private func recovery(usePrecomputedKeys: Bool = true) -> ToRemoteRecovery {
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [ToRemoteMockURLProtocol.self]
        let clock = clock
        return ToRemoteRecovery(
            session: URLSession(configuration: config),
            chainURLs: ["https://esplora.test/api"],
            defaults: defaults,
            now: { clock },
            log: { _, _ in },
            precomputedKeys: usePrecomputedKeys ? (Self.seed, Self.keys) : nil
        )
    }

    private final class AddressCounter: @unchecked Sendable {
        var count = 0
    }

    private var addressRequests = AddressCounter()

    private final class SweptLog: @unchecked Sendable {
        var entries: [String] = []
    }

    private var swept = SweptLog()

    private func runNow(_ recovery: ToRemoteRecovery, feeRate: UInt64? = 2) async {
        let address = address
        let counter = addressRequests
        let swept = swept
        await recovery.run(
            seed: Self.seed,
            destination: {
                counter.count += 1
                return address
            },
            feeRateSatVb: { feeRate },
            onSwept: { txid, sats, to in swept.entries.append("\(txid) \(sats) \(to)") }
        )
    }

    private func closeConfirmed() {
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)/outspend/3"] = "{\"spent\":false}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)/status"] = "{\"confirmed\":true}"
    }

    /// A new instance reads the saved state, as after an app restart, and sees the moved clock.
    private func later(by seconds: TimeInterval) -> ToRemoteRecovery {
        clock += seconds
        return recovery()
    }

    private func closePaysUs(confirmed: Bool = true) {
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)"] = "{\"vout\":[{\"scriptpubkey\":\"\(p2wsh)\",\"value\":200000}]}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] =
            "[{\"spent\":true,\"txid\":\"\(close)\",\"vin\":0,\"status\":{\"confirmed\":\(confirmed)}}]"
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)"] =
            "{\(fundingInput),\"vout\":[\(lspOutput),\(lspOutput),\(lspOutput),{\"scriptpubkey\":\"\(ours)\",\"value\":94467}]}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)/outspends"] =
            "[{\"spent\":false},{\"spent\":false},{\"spent\":false},{\"spent\":false}]"
    }

    func testAnchorScriptsMatchLdk() throws {
        let vectors = [
            0: "002089af21e96a1c0e6d5fe67b50345a9a2eabf53ae11ca44892be0cbf3f9035761c",
            1: "0020ebc7c7f178b97ab61b89d7e483287ea3393bea45b8770067dfb9c26f33631634",
            45: ours,
            999: "0020da1b41af0cf998322b743b0a1cf29e9a2326bef3cf32b8bb34cf5fc9e989f9a2"
        ]
        for (index, script) in vectors {
            XCTAssertEqual(Self.keys.match(try XCTUnwrap(Data(hex: script)))?.index, index)
        }
        XCTAssertEqual(Self.keys.keys.count, ToRemoteKeys.count)
        // LDK's P2WPKH kind for key 45, used only by channels without anchors.
        XCTAssertNil(Self.keys.match(try XCTUnwrap(Data(hex: "00144b332e0a32443b65d64b77ccd431acd354591e36"))))
    }

    func testSweepMatchesReference() throws {
        let key = try XCTUnwrap(Self.keys.match(try XCTUnwrap(Data(hex: ours))))
        let destination = try XCTUnwrap(Bech32.segwitScriptPubKey(address, expectedHrp: "bc"))
        XCTAssertEqual(destination, Data(hex: "0014da7489f432b25150a35ea33c457cb562d9e8572c"))
        let tx = try ToRemoteSweep.withFee(
            key: key,
            txid: close,
            vout: 3,
            valueSats: 94467,
            destinationScript: destination,
            feeSats: 400
        )
        XCTAssertEqual(
            tx.hex,
            "020000000001014392c88093eb395cb93085428cca80791a1eadddb30deca8ea96516fb5bc0a7b030000"
                + "00000100000001736f010000000000160014da7489f432b25150a35ea33c457cb562d9e8572c024730"
                + "4402203351178dc8fcb9b020100272739b6d587272c21440e2e8108c272e4945f2348e022019af35ed"
                + "69c1e357be72c7f623de90996f270c1067dc8f82e5c4a20097837e3701252103aa09948dbf86e2915c"
                + "3fa9265709d8ce05cdcc967b82b24179af2981998657cead51b200000000"
        )
        XCTAssertEqual(tx.vsize, 111)
        XCTAssertEqual(tx.txid, "aa1eb195d898f73cff841f257000b4dcdf496d340c7c53d8e7e357b40873e269")
        XCTAssertEqual(tx.amountSats, 94067)
    }

    func testFeeRateSweepPaysAtLeastTheRateAndSkipsDust() throws {
        let key = try XCTUnwrap(Self.keys.match(try XCTUnwrap(Data(hex: ours))))
        let destination = try XCTUnwrap(Data(hex: "0014da7489f432b25150a35ea33c457cb562d9e8572c"))
        let tx = try XCTUnwrap(ToRemoteSweep.build(
            key: key, txid: close, vout: 3, valueSats: 94467, destinationScript: destination, feeRateSatVb: 5
        ))
        XCTAssertTrue(tx.hex.contains("0100000001"))
        XCTAssertNil(try ToRemoteSweep.build(
            key: key, txid: close, vout: 3, valueSats: 800, destinationScript: destination, feeRateSatVb: 5
        ))
    }

    /// A hostile explorer value above the 21M BTC supply is ignored, so summing outputs cannot overflow.
    func testAnExplorerValueAboveTheSupplyIsIgnored() async {
        let huge = "{\"scriptpubkey\":\"\(ours)\",\"value\":\(UInt64.max)}"
        // Each one possible on its own, but together above the supply.
        let supply = "{\"scriptpubkey\":\"\(ours)\",\"value\":\(OnchainAmount.maxSats)}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] =
            "[{\"spent\":true,\"txid\":\"\(close)\",\"vin\":0,\"status\":{\"confirmed\":true}}]"
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)"] = "{\(fundingInput),\"vout\":[\(huge),\(huge),\(supply),\(supply)]}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)/outspends"] = "[{\"spent\":false},{\"spent\":false},{\"spent\":false},{\"spent\":false}]"
        let recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)
        let found = await recovery.state.found
        let pending = await recovery.pendingSats
        XCTAssertEqual(found, [])
        XCTAssertEqual(pending, 0)
    }

    /// A bad value saved by an older build is dropped on load instead of crashing every launch.
    func testASavedValueAboveTheSupplyIsDroppedOnLoad() async throws {
        var saved = ToRemoteRecovery.State()
        let bad = ToRemoteRecovery.Output(txid: close, vout: 3, valueSats: UInt64.max, keyIndex: 45)
        let good = ToRemoteRecovery.Output(txid: close, vout: 4, valueSats: 94467, keyIndex: 45)
        saved.found = [bad, bad, good]
        defaults.set(try JSONEncoder().encode(saved), forKey: "to_remote_recovery")
        let recovery = recovery()
        let found = await recovery.state.found
        let pending = await recovery.pendingSats
        XCTAssertEqual(found, [good])
        XCTAssertEqual(pending, 94467)
    }

    /// The close was handled, so the app has no funding txid; the last one checked is looked up again.
    func testSavedOutputsThatTogetherPassTheSupplyAreDroppedOnLoad() async throws {
        var saved = ToRemoteRecovery.State()
        let full = UInt64(OnchainAmount.maxSats)
        saved.found = [3, 4].map { ToRemoteRecovery.Output(txid: close, vout: $0, valueSats: full, keyIndex: 45) }
        saved.checkedFundingTxid = funding
        saved.attempts = 7
        saved.nextAt = clock + 1000
        defaults.set(try JSONEncoder().encode(saved), forKey: "to_remote_recovery")
        let recovery = recovery()
        let state = await recovery.state
        XCTAssertEqual(state.found, [])
        XCTAssertEqual(state.fundingTxid, funding)
        XCTAssertNil(state.checkedFundingTxid)
        XCTAssertEqual(state.attempts, 0)
        XCTAssertEqual(state.nextAt, 0)
    }

    /// As in the app: no funding txid is passed on refresh, and the real output is found again.
    func testTheSearchRestartsAfterLoadDropsEveryFoundOutput() async throws {
        var saved = ToRemoteRecovery.State()
        let full = UInt64(OnchainAmount.maxSats)
        saved.found = [3, 4].map { ToRemoteRecovery.Output(txid: close, vout: $0, valueSats: full, keyIndex: 45) }
        saved.checkedFundingTxid = funding
        defaults.set(try JSONEncoder().encode(saved), forKey: "to_remote_recovery")
        closePaysUs()
        let recovery = recovery()
        let active = await recovery.onRefresh(savedFundingTxid: nil, ldkHasChannels: false, ldkHandlesClose: false)
        XCTAssertTrue(active)
        await runNow(recovery)
        let found = await recovery.state.found
        XCTAssertEqual(
            found,
            [ToRemoteRecovery.Output(
                txid: close,
                vout: 3,
                valueSats: 94467,
                keyIndex: 45,
                fundingTxid: funding,
                fundingVout: 0,
                closeConfirmed: true
            )]
        )
    }

    /// A matching output with an impossible value is not an answer: the real one is added, the lookup is not finished.
    func testAReplyThatDroppedAMatchingOutputIsNotFinished() async {
        closePaysUs()
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)"] =
            "{\(fundingInput),\"vout\":[{\"scriptpubkey\":\"\(ours)\",\"value\":-1},\(lspOutput),\(lspOutput),{\"scriptpubkey\":\"\(ours)\",\"value\":94467}]}"
        let recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)
        let state = await recovery.state
        XCTAssertEqual(
            state.found,
            [ToRemoteRecovery.Output(
                txid: close,
                vout: 3,
                valueSats: 94467,
                keyIndex: 45,
                fundingTxid: funding,
                fundingVout: 0,
                closeConfirmed: true
            )]
        )
        XCTAssertEqual(state.fundingTxid, funding)
        XCTAssertNil(state.checkedFundingTxid)
    }

    func testJsonBooleansAreNotOutputValues() throws {
        let json = try XCTUnwrap(try JSONSerialization.jsonObject(with: Data("[true,false,1]".utf8)) as? [Any])
        XCTAssertNil(OnchainAmount.outputSats(json: json[0]))
        XCTAssertNil(OnchainAmount.outputSats(json: json[1]))
        XCTAssertEqual(OnchainAmount.outputSats(json: json[2]), 1)
    }

    /// The real output next to impossible ones is still found.
    func testARealOutputNextToAnImpossibleOneIsFound() async {
        let aboveSupply = UInt64(OnchainAmount.maxSats) + 1
        closePaysUs()
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)"] =
            "{\(fundingInput),\"vout\":[{\"scriptpubkey\":\"\(ours)\",\"value\":\(UInt64.max)},{\"scriptpubkey\":\"\(ours)\",\"value\":\(aboveSupply)},\(lspOutput),{\"scriptpubkey\":\"\(ours)\",\"value\":94467}]}"
        let recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)
        let found = await recovery.state.found
        XCTAssertEqual(
            found,
            [ToRemoteRecovery.Output(
                txid: close,
                vout: 3,
                valueSats: 94467,
                keyIndex: 45,
                fundingTxid: funding,
                fundingVout: 0,
                closeConfirmed: true
            )]
        )
    }

    /// Explorer numbers that are not a whole count of sats within the supply are dropped, not read as small values.
    func testExplorerValuesThatAreNotWholeSatsAreDropped() async {
        for bad in ["18446744073709552616", "1000.5", "-1000"] {
            defaults = UserDefaults(suiteName: "ToRemoteRecoveryTests-\(UUID().uuidString)")
            closePaysUs()
            ToRemoteMockURLProtocol.routes["/api/tx/\(close)"] =
                "{\(fundingInput),\"vout\":[{\"scriptpubkey\":\"\(ours)\",\"value\":\(bad)},\(lspOutput),\(lspOutput),{\"scriptpubkey\":\"\(ours)\",\"value\":94467}]}"
            let recovery = recovery()
            await recovery.start(fundingTxid: funding, fundingVout: nil)
            await runNow(recovery)
            let found = await recovery.state.found
            XCTAssertEqual(
                found,
                [ToRemoteRecovery.Output(
                    txid: close,
                    vout: 3,
                    valueSats: 94467,
                    keyIndex: 45,
                    fundingTxid: funding,
                    fundingVout: 0,
                    closeConfirmed: true
                )],
                "value \(bad)"
            )
        }
    }

    /// Outputs that together pass the supply are not added, and the search goes on so a corrected reply is found.
    /// A reply that drops an impossible value drops no found output, so the supply check covers those too.
    func testAReplyThatDroppedAValueChecksTheSupplyOfWhatItKeeps() async {
        closePaysUs(confirmed: false)
        let supply = "{\"scriptpubkey\":\"\(ours)\",\"value\":\(OnchainAmount.maxSats)}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)"] = "{\"vout\":[\(lspOutput),\(lspOutput),\(lspOutput),\(supply)]}"
        var recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: 0)
        await runNow(recovery)
        let first = await recovery.state.found
        XCTAssertEqual(first.map(\.valueSats), [UInt64(OnchainAmount.maxSats)])

        // Another commitment replaces the close, and the reply also carries an impossible value.
        let replacement = String(repeating: "bb", count: 32)
        ToRemoteMockURLProtocol.missing.insert("/api/tx/\(close)/status")
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] =
            "[{\"spent\":true,\"txid\":\"\(replacement)\",\"vin\":0,\"status\":{\"confirmed\":true}}]"
        ToRemoteMockURLProtocol.routes["/api/tx/\(replacement)"] =
            "{\"vout\":[\(supply),{\"scriptpubkey\":\"\(ours)\",\"value\":-1}]}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(replacement)/outspends"] = "[{\"spent\":false},{\"spent\":false}]"
        recovery = later(by: ToRemoteRecovery.backoffSeconds(1))
        await runNow(recovery)
        let found = await recovery.state.found
        XCTAssertEqual(found, first)
        XCTAssertNotNil(OnchainAmount.total(ofOutputSats: found.map(\.valueSats)))
    }

    func testAReplyAboveTheSupplyKeepsSearching() async {
        let supply = "{\"scriptpubkey\":\"\(ours)\",\"value\":\(OnchainAmount.maxSats)}"
        closePaysUs()
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)"] =
            "{\(fundingInput),\"vout\":[\(supply),\(supply),\(lspOutput),{\"scriptpubkey\":\"\(ours)\",\"value\":94467}]}"
        var recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)
        let state = await recovery.state
        XCTAssertEqual(state.found, [])
        XCTAssertEqual(state.fundingTxid, funding)
        XCTAssertNil(state.checkedFundingTxid)

        closePaysUs()
        recovery = later(by: ToRemoteRecovery.backoffSeconds(1))
        await runNow(recovery)
        let found = await recovery.state.found
        XCTAssertEqual(
            found,
            [ToRemoteRecovery.Output(
                txid: close,
                vout: 3,
                valueSats: 94467,
                keyIndex: 45,
                fundingTxid: funding,
                fundingVout: 0,
                closeConfirmed: true
            )]
        )
    }

    func testFindsTheCloseFromTheFundingTxidAndSweepsItOnceConfirmed() async {
        closePaysUs()
        var recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)
        let found = await recovery.state.found
        XCTAssertEqual(
            found,
            [ToRemoteRecovery.Output(
                txid: close,
                vout: 3,
                valueSats: 94467,
                keyIndex: 45,
                fundingTxid: funding,
                fundingVout: 0,
                closeConfirmed: true
            )]
        )
        let pending = await recovery.pendingSats
        XCTAssertEqual(pending, 94467)

        // Not swept while the close is unconfirmed.
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)/outspend/3"] = "{\"spent\":false}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)/status"] = "{\"confirmed\":false}"
        await runNow(recovery)
        XCTAssertTrue(ToRemoteMockURLProtocol.posted.isEmpty)

        ToRemoteMockURLProtocol.routes["/api/tx/\(close)/status"] = "{\"confirmed\":true}"
        clock += ToRemoteRecovery.settleIntervalSeconds
        recovery = self.recovery()
        await runNow(recovery)
        XCTAssertEqual(ToRemoteMockURLProtocol.posted.count, 1)
        let sweep = ToRemoteMockURLProtocol.posted.first ?? ""
        XCTAssertTrue(sweep
            .hasPrefix("02000000000101" + "4392c88093eb395cb93085428cca80791a1eadddb30deca8ea96516fb5bc0a7b03000000"))
        XCTAssertTrue(sweep.contains("160014da7489f432b25150a35ea33c457cb562d9e8572c"))

        // Left out once the sweep is broadcast, as the wallet counts it, and kept until the sweep
        // confirms, then done.
        let afterBroadcast = await recovery.pendingSats
        XCTAssertEqual(afterBroadcast, 0)
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)/outspend/3"] =
            "{\"spent\":true,\"txid\":\"sweep\",\"status\":{\"confirmed\":false}}"
        clock += ToRemoteRecovery.settleIntervalSeconds
        recovery = self.recovery()
        await runNow(recovery)
        let unconfirmed = await recovery.pendingSats
        let tracked = await recovery.state.active
        XCTAssertEqual(unconfirmed, 0)
        XCTAssertTrue(tracked)

        ToRemoteMockURLProtocol.routes["/api/tx/\(close)/outspend/3"] =
            "{\"spent\":true,\"txid\":\"sweep\",\"status\":{\"confirmed\":true}}"
        clock += ToRemoteRecovery.settleIntervalSeconds
        recovery = self.recovery()
        await runNow(recovery)
        let left = await recovery.pendingSats
        let active = await recovery.state.active
        let needsCheck = await recovery.needsCheck(funding)
        XCTAssertEqual(left, 0)
        XCTAssertFalse(active)
        XCTAssertFalse(needsCheck)
        XCTAssertEqual(ToRemoteMockURLProtocol.posted.count, 1)
    }

    /// A sweep the explorer shows unconfirmed is left out, and broadcast again if it drops out.
    func testAnUnconfirmedSweepIsLeftOutAndBroadcastAgainIfItDropsOut() async {
        closePaysUs()
        var recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)
        var pending = await recovery.pendingSats
        XCTAssertEqual(pending, 94467)

        // Swept before, as by this wallet before a restore.
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)/outspend/3"] =
            "{\"spent\":true,\"txid\":\"sweep\",\"status\":{\"confirmed\":false}}"
        await runNow(recovery)
        pending = await recovery.pendingSats
        var active = await recovery.state.active
        XCTAssertEqual(pending, 0)
        XCTAssertTrue(active)

        // Dropped out of the mempool.
        closeConfirmed()
        recovery = later(by: ToRemoteRecovery.settleIntervalSeconds)
        await runNow(recovery)
        active = await recovery.state.active
        XCTAssertEqual(ToRemoteMockURLProtocol.posted.count, 1)
        XCTAssertTrue(active)
    }

    func testACloseThatDoesNotPayUsEndsTheCheck() async {
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)"] = "{\"vout\":[{\"scriptpubkey\":\"\(p2wsh)\",\"value\":200000}]}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] =
            "[{\"spent\":true,\"txid\":\"\(close)\",\"vin\":0,\"status\":{\"confirmed\":true}}]"
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)"] = "{\(fundingInput),\"vout\":[\(lspOutput)]}"
        let recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)
        let state = await recovery.state
        XCTAssertFalse(state.active)
        XCTAssertEqual(state.checkedFundingTxid, funding)
    }

    func testUnspentFundingIsRetriedLater() async {
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] = "[{\"spent\":false}]"
        let recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)
        let state = await recovery.state
        XCTAssertTrue(state.active)
        XCTAssertEqual(state.nextAt, clock + ToRemoteRecovery.backoffSeconds(1))
    }

    func testBackoffStartsAtAMinuteThenDoublesUpToADay() {
        XCTAssertEqual(ToRemoteRecovery.backoffSeconds(1), 60)
        XCTAssertEqual(ToRemoteRecovery.backoffSeconds(2), 10 * 60)
        XCTAssertEqual(ToRemoteRecovery.backoffSeconds(3), 20 * 60)
        XCTAssertEqual(ToRemoteRecovery.backoffSeconds(20), 24 * 60 * 60)
    }

    // MARK: - Case B scenarios

    /// Without a restore: LDK lost the channel but the funding txid is still saved.
    func testLostChannelDataIsCheckedOnRefresh() async {
        let recovery = recovery()
        var runs = await recovery.onRefresh(savedFundingTxid: funding, ldkHasChannels: true, ldkHandlesClose: false)
        XCTAssertFalse(runs)
        runs = await recovery.onRefresh(savedFundingTxid: funding, ldkHasChannels: false, ldkHandlesClose: true)
        XCTAssertFalse(runs)
        let active = await recovery.state.active
        XCTAssertFalse(active)

        runs = await recovery.onRefresh(savedFundingTxid: funding, ldkHasChannels: false, ldkHandlesClose: false)
        XCTAssertTrue(runs)
        let armed = await recovery.state.fundingTxid
        XCTAssertEqual(armed, funding)
        closePaysUs()
        await runNow(recovery)
        let pending = await recovery.pendingSats
        XCTAssertEqual(pending, 94467)

        // Never runs while LDK handles a close itself.
        runs = await recovery.onRefresh(savedFundingTxid: nil, ldkHasChannels: false, ldkHandlesClose: true)
        XCTAssertFalse(runs)
        runs = await recovery.onRefresh(savedFundingTxid: nil, ldkHasChannels: false, ldkHandlesClose: false)
        XCTAssertTrue(runs)
    }

    /// iOS saves no funding vout, so every spent output of the funding tx is checked.
    func testWithoutAVoutEverySpentOutputIsChecked() async {
        closePaysUs()
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] =
            "[{\"spent\":true,\"txid\":\"other\"},{\"spent\":true,\"txid\":\"\(close)\"}]"
        ToRemoteMockURLProtocol.routes["/api/tx/other"] = "{\"vout\":[\(lspOutput)]}"
        let recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)
        let pending = await recovery.pendingSats
        XCTAssertEqual(pending, 94467)
    }

    func testACheckedFundingTxidIsNotLookedUpAgain() async {
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)"] = "{\"vout\":[{\"scriptpubkey\":\"\(p2wsh)\",\"value\":200000}]}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] =
            "[{\"spent\":true,\"txid\":\"\(close)\",\"vin\":0,\"status\":{\"confirmed\":true}}]"
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)"] = "{\(fundingInput),\"vout\":[\(lspOutput)]}"
        let recovery = recovery()
        var runs = await recovery.onRefresh(savedFundingTxid: funding, ldkHasChannels: false, ldkHandlesClose: false)
        XCTAssertTrue(runs)
        await runNow(recovery)
        let requests = ToRemoteMockURLProtocol.requested.count
        runs = await recovery.onRefresh(savedFundingTxid: funding, ldkHasChannels: false, ldkHandlesClose: false)
        XCTAssertFalse(runs)
        await runNow(recovery)
        XCTAssertEqual(ToRemoteMockURLProtocol.requested.count, requests)
    }

    func testExplorerDownKeepsTheSearchGoing() async {
        let recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)
        let state = await recovery.state
        XCTAssertEqual(state.fundingTxid, funding)
        XCTAssertEqual(state.attempts, 1)
        XCTAssertEqual(state.nextAt, clock + ToRemoteRecovery.backoffSeconds(1))
    }

    func testARepeatingSearchGoesOnOnceADayAfterTwoWeeks() async {
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] = "[{\"spent\":false}]"
        var recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)
        let active = await recovery.state.active
        XCTAssertTrue(active)
        recovery = later(by: ToRemoteRecovery.searchSeconds)
        await runNow(recovery)
        let state = await recovery.state
        XCTAssertEqual(state.fundingTxid, funding)
        XCTAssertNil(state.checkedFundingTxid)
        XCTAssertEqual(state.nextAt, clock + ToRemoteRecovery.maxBackoffSeconds)

        // The LSP closes later still.
        closePaysUs()
        recovery = later(by: ToRemoteRecovery.maxBackoffSeconds)
        await runNow(recovery)
        let pending = await recovery.pendingSats
        XCTAssertEqual(pending, 94467)
    }

    func testFailedBroadcastIsRetriedWithTheSameAddress() async {
        closePaysUs()
        var recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)
        closeConfirmed()
        ToRemoteMockURLProtocol.postStatus = 400
        await runNow(recovery)
        XCTAssertEqual(ToRemoteMockURLProtocol.posted.count, 1)
        let pending = await recovery.pendingSats
        XCTAssertEqual(pending, 94467)

        ToRemoteMockURLProtocol.postStatus = 200
        recovery = later(by: ToRemoteRecovery.settleIntervalSeconds)
        await runNow(recovery)
        XCTAssertEqual(ToRemoteMockURLProtocol.posted.count, 2)
        XCTAssertEqual(ToRemoteMockURLProtocol.posted.first, ToRemoteMockURLProtocol.posted.last)
        XCTAssertEqual(addressRequests.count, 1)
    }

    /// History gets the close from the sweep, as LDK never reports it (#364).
    func testOnlyABroadcastSweepIsReported() async throws {
        closePaysUs()
        var recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)
        closeConfirmed()
        ToRemoteMockURLProtocol.postStatus = 400
        await runNow(recovery)
        XCTAssertTrue(swept.entries.isEmpty)

        ToRemoteMockURLProtocol.postStatus = 200
        recovery = later(by: ToRemoteRecovery.settleIntervalSeconds)
        await runNow(recovery)
        let key = try XCTUnwrap(Self.keys.match(try XCTUnwrap(Data(hex: ours))))
        let destination = try XCTUnwrap(Bech32.segwitScriptPubKey(address, expectedHrp: "bc"))
        let sweep = try XCTUnwrap(ToRemoteSweep.build(
            key: key,
            txid: close,
            vout: 3,
            valueSats: 94467,
            destinationScript: destination,
            feeRateSatVb: 2
        ))
        XCTAssertEqual(ToRemoteMockURLProtocol.posted.last, sweep.hex)
        XCTAssertEqual(swept.entries, ["\(sweep.txid) \(sweep.amountSats) \(address)"])
    }

    func testNoFeeRateMeansNoBroadcastYet() async {
        closePaysUs()
        var recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)
        closeConfirmed()
        await runNow(recovery, feeRate: nil)
        XCTAssertTrue(ToRemoteMockURLProtocol.posted.isEmpty)
        recovery = later(by: ToRemoteRecovery.settleIntervalSeconds)
        await runNow(recovery)
        XCTAssertEqual(ToRemoteMockURLProtocol.posted.count, 1)
    }

    func testDustIsDroppedWithoutABroadcast() async {
        closePaysUs()
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)"] =
            "{\(fundingInput),\"vout\":[\(lspOutput),\(lspOutput),\(lspOutput),{\"scriptpubkey\":\"\(ours)\",\"value\":400}]}"
        let recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)
        let pending = await recovery.pendingSats
        XCTAssertEqual(pending, 400)
        closeConfirmed()
        await runNow(recovery, feeRate: 5)
        let active = await recovery.state.active
        XCTAssertTrue(ToRemoteMockURLProtocol.posted.isEmpty)
        XCTAssertFalse(active)
    }

    // MARK: - Review fixes

    func testAFeeOverATenthOfTheOutputWaits() async {
        closePaysUs()
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)"] =
            "{\(fundingInput),\"vout\":[\(lspOutput),\(lspOutput),\(lspOutput),{\"scriptpubkey\":\"\(ours)\",\"value\":3000}]}"
        var recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)
        closeConfirmed()
        // About 550 sats at 5 sat/vB.
        await runNow(recovery, feeRate: 5)
        XCTAssertTrue(ToRemoteMockURLProtocol.posted.isEmpty)
        let pending = await recovery.pendingSats
        XCTAssertEqual(pending, 3000)

        recovery = later(by: ToRemoteRecovery.settleIntervalSeconds)
        await runNow(recovery, feeRate: 2)
        XCTAssertEqual(ToRemoteMockURLProtocol.posted.count, 1)
    }

    /// Even 1 sat/vB costs over a tenth of 800 sats, so waiting for lower fees would never end.
    func testAnOutputThatCannotWaitSweepsAt1SatVb() async throws {
        closePaysUs()
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)"] =
            "{\(fundingInput),\"vout\":[\(lspOutput),\(lspOutput),\(lspOutput),{\"scriptpubkey\":\"\(ours)\",\"value\":800}]}"
        let recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)
        closeConfirmed()
        await runNow(recovery, feeRate: 5)
        let key = try XCTUnwrap(Self.keys.match(try XCTUnwrap(Data(hex: ours))))
        let destination = try XCTUnwrap(Data(hex: "0014da7489f432b25150a35ea33c457cb562d9e8572c"))
        let atFloor = try XCTUnwrap(ToRemoteSweep.build(
            key: key, txid: close, vout: 3, valueSats: 800, destinationScript: destination, feeRateSatVb: 1
        ))
        XCTAssertEqual(ToRemoteMockURLProtocol.posted, [atFloor.hex])
    }

    func testWithoutAVoutTheChannelOutputIsTheP2WSHOne() async {
        // Output 0 is the LSP's change, still unspent; output 1 is the channel, closed by coop.
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)"] =
            "{\"vout\":[\(lspOutput),{\"scriptpubkey\":\"\(p2wsh)\",\"value\":200000}]}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] =
            "[{\"spent\":false},{\"spent\":true,\"txid\":\"\(close)\",\"vin\":0,\"status\":{\"confirmed\":true}}]"
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)"] = "{\"vout\":[\(lspOutput)]}"
        let recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)
        let state = await recovery.state
        XCTAssertFalse(state.active)
        XCTAssertEqual(state.checkedFundingTxid, funding)
    }

    func testWithoutAVoutASpendOfAnOutputThatIsNotAChannelDoesNotEndTheCheck() async {
        // Output 0 is our channel, still open; output 1 is the opener's change.
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)"] =
            "{\"vout\":[{\"scriptpubkey\":\"\(p2wsh)\",\"value\":200000},\(lspOutput)]}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] =
            "[{\"spent\":false},{\"spent\":true,\"txid\":\"\(close)\",\"vin\":0,\"status\":{\"confirmed\":true}}]"
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)"] = "{\"vout\":[\(lspOutput)]}"
        let recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)
        let armed = await recovery.state.fundingTxid
        XCTAssertEqual(armed, funding)
    }

    func testWithoutAVoutAMultisigSpendIsNotOursWhenTheFundingTxHasAnotherOne() async {
        // With two 2-of-2 outputs the spent one may be someone else's: only a close paying one of
        // our keys would show it is our channel's.
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)"] =
            "{\"vout\":[{\"scriptpubkey\":\"\(p2wsh)\",\"value\":200000},{\"scriptpubkey\":\"\(p2wsh)\",\"value\":50000}]}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] =
            "[{\"spent\":false},{\"spent\":true,\"txid\":\"\(close)\",\"vin\":0,\"status\":{\"confirmed\":true}}]"
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)"] =
            "{\"vin\":[{\"txid\":\"\(funding)\",\"vout\":1,\"witness\":[\"\",\"30\",\"30\",\"\(multisig)\"]}],\"vout\":[\(lspOutput)]}"
        var recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)
        var state = await recovery.state
        XCTAssertEqual(state.fundingTxid, funding)
        XCTAssertNil(state.checkedFundingTxid)

        // Paying one of our keys doesn't make it ours either: the opener knows that script, so a dust output to it
        // could end the search. What it pays us is still found and swept.
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)"] =
            "{\"vin\":[{\"txid\":\"\(funding)\",\"vout\":1,\"witness\":[\"\",\"30\",\"30\",\"\(multisig)\"]}],\"vout\":[\(lspOutput),{\"scriptpubkey\":\"\(ours)\",\"value\":94467}]}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)/outspends"] = "[{\"spent\":false},{\"spent\":false}]"
        recovery = later(by: ToRemoteRecovery.backoffSeconds(1))
        await runNow(recovery)
        state = await recovery.state
        XCTAssertEqual(state.fundingTxid, funding)
        XCTAssertEqual(
            state.found,
            [ToRemoteRecovery.Output(
                txid: close,
                vout: 1,
                valueSats: 94467,
                keyIndex: 45,
                fundingTxid: funding,
                fundingVout: 1,
                closeConfirmed: true
            )]
        )

        // Once our channel's output closes too, it ends.
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] =
            "[{\"spent\":true,\"txid\":\"\(close)\",\"vin\":1,\"status\":{\"confirmed\":true}},{\"spent\":true,\"txid\":\"\(close)\",\"vin\":0,\"status\":{\"confirmed\":true}}]"
        recovery = later(by: ToRemoteRecovery.backoffSeconds(2))
        await runNow(recovery)
        state = await recovery.state
        XCTAssertNil(state.fundingTxid)
        XCTAssertEqual(state.checkedFundingTxid, funding)
    }

    func testWithoutAVoutOnlyP2WSHOutputsCountAsChannels() async {
        // A P2TR output is the same length as a P2WSH one but is not a channel.
        let p2tr = "5120" + String(repeating: "44", count: 32)
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)"] =
            "{\"vout\":[{\"scriptpubkey\":\"\(p2tr)\",\"value\":50000},{\"scriptpubkey\":\"\(p2wsh)\",\"value\":200000}]}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] =
            "[{\"spent\":false},{\"spent\":true,\"txid\":\"\(close)\",\"vin\":0,\"status\":{\"confirmed\":true}}]"
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)"] = "{\"vout\":[\(lspOutput)]}"
        let recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)
        let active = await recovery.state.active
        XCTAssertFalse(active)
    }

    func testAOneTimeCheckWaitsForAPendingCloseToConfirm() async {
        closePaysUs(confirmed: false)
        var recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil, repeats: false)
        await runNow(recovery)
        var state = await recovery.state
        XCTAssertEqual(state.fundingTxid, funding)

        closePaysUs(confirmed: true)
        recovery = later(by: ToRemoteRecovery.backoffSeconds(1))
        await runNow(recovery)
        state = await recovery.state
        XCTAssertNil(state.fundingTxid)
        XCTAssertEqual(state.checkedFundingTxid, funding)
    }

    func testAOneTimeCheckEndsWhenOnlyAnotherChannelOutputIsSpent() async {
        // Our output is unspent, so nothing of ours waits to confirm.
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)"] =
            "{\"vout\":[{\"scriptpubkey\":\"\(p2wsh)\",\"value\":200000},{\"scriptpubkey\":\"\(p2wsh)\",\"value\":50000}]}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] =
            "[{\"spent\":false},{\"spent\":true,\"txid\":\"\(close)\",\"vin\":0,\"status\":{\"confirmed\":false}}]"
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)"] = "{\"vout\":[\(lspOutput)]}"
        let recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil, repeats: false)
        await runNow(recovery)
        let active = await recovery.state.active
        XCTAssertFalse(active)
    }

    func testAReplyThatHasNotSeenTheCloseKeepsWhatWasFound() async {
        closePaysUs(confirmed: false)
        var recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)
        var pending = await recovery.pendingSats
        XCTAssertEqual(pending, 94467)

        // An explorer that hasn't seen the close, then one that can't be reached.
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] = "[{\"spent\":false}]"
        recovery = later(by: ToRemoteRecovery.backoffSeconds(1))
        await runNow(recovery)
        pending = await recovery.pendingSats
        XCTAssertEqual(pending, 94467)
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] = nil
        recovery = later(by: ToRemoteRecovery.backoffSeconds(2))
        await runNow(recovery)
        pending = await recovery.pendingSats
        XCTAssertEqual(pending, 94467)
    }

    func testWithoutAVoutAReplyThatHasNotSeenOurCloseKeepsWhatWasFound() async {
        // The funding tx's other output (the opener's change) is spent, so the reply names a spender, but not of our
        // channel's output.
        let changeSpend = String(repeating: "cc", count: 32)
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)"] =
            "{\"vout\":[{\"scriptpubkey\":\"\(p2wsh)\",\"value\":200000},\(lspOutput)]}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(changeSpend)"] = "{\"vout\":[\(lspOutput)]}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] =
            "[{\"spent\":true,\"txid\":\"\(close)\",\"vin\":0,\"status\":{\"confirmed\":false}},{\"spent\":true,\"txid\":\"\(changeSpend)\",\"vin\":0,\"status\":{\"confirmed\":true}}]"
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)"] =
            "{\"vout\":[\(lspOutput),{\"scriptpubkey\":\"\(ours)\",\"value\":94467}]}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)/outspends"] = "[{\"spent\":false},{\"spent\":false}]"
        var recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)
        var pending = await recovery.pendingSats
        XCTAssertEqual(pending, 94467)

        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] =
            "[{\"spent\":false},{\"spent\":true,\"txid\":\"\(changeSpend)\",\"vin\":0,\"status\":{\"confirmed\":true}}]"
        recovery = later(by: ToRemoteRecovery.backoffSeconds(1))
        await runNow(recovery)
        pending = await recovery.pendingSats
        XCTAssertEqual(pending, 94467)
    }

    func testAOneTimeCheckIsNotEndedByAReplyThatHasNotSeenItsClose() async {
        let replacement = String(repeating: "bb", count: 32)
        closePaysUs(confirmed: false)
        var recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: 0, repeats: false)
        await runNow(recovery)
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] = "[{\"spent\":false}]"
        recovery = later(by: ToRemoteRecovery.backoffSeconds(1))
        await runNow(recovery)
        var fundingTxid = await recovery.state.fundingTxid
        XCTAssertEqual(fundingTxid, funding)

        // Another commitment confirms instead: it is found, and the replaced output dropped.
        ToRemoteMockURLProtocol.missing.insert("/api/tx/\(close)/outspend/3")
        ToRemoteMockURLProtocol.missing.insert("/api/tx/\(close)/status")
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] =
            "[{\"spent\":true,\"txid\":\"\(replacement)\",\"vin\":0,\"status\":{\"confirmed\":true}}]"
        ToRemoteMockURLProtocol.routes["/api/tx/\(replacement)"] =
            "{\"vout\":[{\"scriptpubkey\":\"\(ours)\",\"value\":94000}]}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(replacement)/outspends"] = "[{\"spent\":false}]"
        recovery = later(by: ToRemoteRecovery.backoffSeconds(2))
        await runNow(recovery)
        let pending = await recovery.pendingSats
        fundingTxid = await recovery.state.fundingTxid
        XCTAssertEqual(pending, 94000)
        XCTAssertNil(fundingTxid)
    }

    func testAOneTimeCheckWithoutAVoutWaitsWhileItsFoundOutputIsUnconfirmed() async {
        // Our close pays us but is unconfirmed: whether another 2-of-2 output is unspent, or the funding tx can't be
        // looked up, the check goes on.
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)"] =
            "{\"vout\":[{\"scriptpubkey\":\"\(p2wsh)\",\"value\":200000},{\"scriptpubkey\":\"\(p2wsh)\",\"value\":50000}]}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] =
            "[{\"spent\":true,\"txid\":\"\(close)\",\"vin\":0,\"status\":{\"confirmed\":false}},{\"spent\":false}]"
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)"] =
            "{\"vout\":[\(lspOutput),{\"scriptpubkey\":\"\(ours)\",\"value\":94467}]}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)/outspends"] = "[{\"spent\":false},{\"spent\":false}]"
        var recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil, repeats: false)
        await runNow(recovery)
        var fundingTxid = await recovery.state.fundingTxid
        XCTAssertEqual(fundingTxid, funding)

        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)"] = nil
        ToRemoteMockURLProtocol.missing.insert("/api/tx/\(funding)")
        recovery = later(by: ToRemoteRecovery.backoffSeconds(1))
        await runNow(recovery)
        fundingTxid = await recovery.state.fundingTxid
        XCTAssertEqual(fundingTxid, funding)
    }

    func testADustOutputFoundAgainEachSearchKeepsOneSweepAddress() async {
        // Our channel's output is unspent; another 2-of-2 output's spend pays our key dust.
        let decoy = String(repeating: "bb", count: 32)
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)"] =
            "{\"vout\":[{\"scriptpubkey\":\"\(p2wsh)\",\"value\":200000},{\"scriptpubkey\":\"\(p2wsh)\",\"value\":1000}]}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] =
            "[{\"spent\":false},{\"spent\":true,\"txid\":\"\(decoy)\",\"vin\":0,\"status\":{\"confirmed\":true}}]"
        ToRemoteMockURLProtocol.routes["/api/tx/\(decoy)"] = "{\"vout\":[{\"scriptpubkey\":\"\(ours)\",\"value\":330}]}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(decoy)/outspends"] = "[{\"spent\":false}]"
        ToRemoteMockURLProtocol.routes["/api/tx/\(decoy)/outspend/0"] = "{\"spent\":false}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(decoy)/status"] = "{\"confirmed\":true}"
        var recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        for _ in 0 ..< 4 {
            await runNow(recovery)
            recovery = later(by: ToRemoteRecovery.maxBackoffSeconds)
        }
        let fundingTxid = await recovery.state.fundingTxid
        XCTAssertEqual(fundingTxid, funding)
        XCTAssertTrue(ToRemoteMockURLProtocol.posted.isEmpty)
        XCTAssertEqual(addressRequests.count, 1)
        // Dropped as dust, it is not found again.
        let pending = await recovery.pendingSats
        XCTAssertEqual(pending, 0)
    }

    private let otherClose = String(repeating: "cc", count: 32)
    /// The other channel's close confirmed; an explorer that hasn't seen ours.
    private var onlyTheOtherChannelSpent: String {
        "[{\"spent\":false},{\"spent\":true,\"txid\":\"\(otherClose)\",\"vin\":0,\"status\":{\"confirmed\":true}}]"
    }

    /// A funding tx with two channel outputs: ours at 0 and another channel's at 1.
    private func twoChannelsOursUnconfirmed() {
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)"] =
            "{\"vout\":[{\"scriptpubkey\":\"\(p2wsh)\",\"value\":200000},{\"scriptpubkey\":\"\(p2wsh)\",\"value\":50000}]}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] =
            "[{\"spent\":true,\"txid\":\"\(close)\",\"vin\":0,\"status\":{\"confirmed\":false}},{\"spent\":false}]"
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)"] =
            "{\"vout\":[\(lspOutput),{\"scriptpubkey\":\"\(ours)\",\"value\":94467}]}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)/outspends"] = "[{\"spent\":false},{\"spent\":false}]"
        ToRemoteMockURLProtocol.routes["/api/tx/\(otherClose)"] = "{\"vout\":[\(lspOutput)]}"
    }

    func testWithoutAVoutAnotherChannelsCloseDoesNotDropWhatWasFound() async {
        twoChannelsOursUnconfirmed()
        var recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)
        var pending = await recovery.pendingSats
        XCTAssertEqual(pending, 94467)

        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] = onlyTheOtherChannelSpent
        recovery = later(by: ToRemoteRecovery.backoffSeconds(1))
        await runNow(recovery)
        pending = await recovery.pendingSats
        XCTAssertEqual(pending, 94467)

        // Another commitment replaces our close while the other channel's output is unspent. Until it confirms, both
        // are tracked.
        let replacement = String(repeating: "bb", count: 32)
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] =
            "[{\"spent\":true,\"txid\":\"\(replacement)\",\"vin\":0,\"status\":{\"confirmed\":false}},{\"spent\":false}]"
        ToRemoteMockURLProtocol.routes["/api/tx/\(replacement)"] = "{\"vout\":[{\"scriptpubkey\":\"\(ours)\",\"value\":94000}]}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(replacement)/outspends"] = "[{\"spent\":false}]"
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)/status"] = "{\"confirmed\":false}"
        recovery = later(by: ToRemoteRecovery.backoffSeconds(2))
        await runNow(recovery)
        pending = await recovery.pendingSats
        XCTAssertEqual(pending, 188_467)

        // Once it confirms and our close is gone, what the replaced close paid is dropped.
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)/status"] = nil
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] =
            "[{\"spent\":true,\"txid\":\"\(replacement)\",\"vin\":0,\"status\":{\"confirmed\":true}},{\"spent\":false}]"
        ToRemoteMockURLProtocol.missing.insert("/api/tx/\(close)/status")
        recovery = later(by: ToRemoteRecovery.backoffSeconds(3))
        await runNow(recovery)
        pending = await recovery.pendingSats
        XCTAssertEqual(pending, 94000)
    }

    /// Our close found unconfirmed, then a confirmed replacement paying us 94,000.
    private func replacedByAConfirmedClose() async -> ToRemoteRecovery {
        twoChannelsOursUnconfirmed()
        let recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)
        let replacement = String(repeating: "bb", count: 32)
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] =
            "[{\"spent\":true,\"txid\":\"\(replacement)\",\"vin\":0,\"status\":{\"confirmed\":true}},{\"spent\":false}]"
        ToRemoteMockURLProtocol.routes["/api/tx/\(replacement)"] = "{\"vout\":[{\"scriptpubkey\":\"\(ours)\",\"value\":94000}]}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(replacement)/outspends"] = "[{\"spent\":false}]"
        return recovery
    }

    func testACloseSeenConfirmedIsNotDroppedByAReplyNamingAnotherSpender() async {
        twoChannelsOursUnconfirmed()
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] =
            "[{\"spent\":true,\"txid\":\"\(close)\",\"vin\":0,\"status\":{\"confirmed\":true}},{\"spent\":false}]"
        var recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)
        let found = await recovery.state.found
        XCTAssertEqual(found.map(\.closeConfirmed), [true])

        // A reorg, or an explorer that disagrees, names another confirmed spender.
        let other = String(repeating: "bb", count: 32)
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] =
            "[{\"spent\":true,\"txid\":\"\(other)\",\"vin\":0,\"status\":{\"confirmed\":true}},{\"spent\":false}]"
        ToRemoteMockURLProtocol.routes["/api/tx/\(other)"] = "{\"vout\":[\(lspOutput)]}"
        ToRemoteMockURLProtocol.missing.insert("/api/tx/\(close)/status")
        recovery = later(by: ToRemoteRecovery.backoffSeconds(1))
        await runNow(recovery)
        let pending = await recovery.pendingSats
        XCTAssertEqual(pending, 94467)
    }

    func testACloseAnExplorerStillHasConfirmedIsNotDropped() async {
        _ = await replacedByAConfirmedClose()
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)/status"] = "{\"confirmed\":true}"
        let recovery = later(by: ToRemoteRecovery.backoffSeconds(1))
        await runNow(recovery)
        let pending = await recovery.pendingSats
        XCTAssertEqual(pending, 188_467)
    }

    func testASweptOutputIsNotDroppedByAReplacement() async throws {
        var saved = await replacedByAConfirmedClose().state
        for index in saved.found.indices {
            saved.found[index].swept = true
        }
        defaults.set(try JSONEncoder().encode(saved), forKey: "to_remote_recovery")
        ToRemoteMockURLProtocol.missing.insert("/api/tx/\(close)/status")
        let recovery = later(by: ToRemoteRecovery.backoffSeconds(1))
        await runNow(recovery)
        let found = await recovery.state.found
        XCTAssertTrue(found.contains { $0.txid == close })
    }

    func testTheSavedFundingVoutIsReadOnlyForItsOwnTxid() {
        XCTAssertEqual(ToRemoteRecovery.fundingVout(saved: "\(funding):1", for: funding), 1)
        XCTAssertNil(ToRemoteRecovery.fundingVout(saved: "\(close):1", for: funding))
        XCTAssertNil(ToRemoteRecovery.fundingVout(saved: nil, for: funding))
        XCTAssertNil(ToRemoteRecovery.fundingVout(saved: "\(funding):", for: funding))
    }

    func testASavedFundingVoutChecksOnlyThatOutput() async {
        // Output 1 is ours and still open; output 0, another channel's, is spent.
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] =
            "[{\"spent\":true,\"txid\":\"\(close)\",\"vin\":0,\"status\":{\"confirmed\":true}},{\"spent\":false}]"
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)"] = "{\"vout\":[\(lspOutput)]}"
        let recovery = recovery()
        let runs = await recovery.onRefresh(
            savedFundingTxid: funding,
            savedFundingVout: 1,
            ldkHasChannels: false,
            ldkHandlesClose: false
        )
        XCTAssertTrue(runs)
        await runNow(recovery)
        var state = await recovery.state
        XCTAssertEqual(state.fundingVout, 1)
        XCTAssertFalse(ToRemoteMockURLProtocol.requested.contains("/api/tx/\(close)"))

        await recovery.startAfterRestore(fundingTxid: funding, fundingVout: 1, repeats: false)
        state = await recovery.state
        XCTAssertEqual(state.fundingVout, 1)
    }

    func testAOneTimeCheckWithoutAVoutIsNotEndedByAnotherChannelsClose() async {
        twoChannelsOursUnconfirmed()
        var recovery = recovery()
        await recovery.startAfterRestore(fundingTxid: funding, repeats: false)
        await runNow(recovery)

        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] = onlyTheOtherChannelSpent
        recovery = later(by: ToRemoteRecovery.backoffSeconds(1))
        await runNow(recovery)
        var fundingTxid = await recovery.state.fundingTxid
        var pending = await recovery.pendingSats
        XCTAssertEqual(fundingTxid, funding)
        XCTAssertEqual(pending, 94467)

        // Both closes confirm: it ends, and our output is still to sweep.
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] =
            "[{\"spent\":true,\"txid\":\"\(close)\",\"vin\":0,\"status\":{\"confirmed\":true}},{\"spent\":true,\"txid\":\"\(otherClose)\",\"vin\":0,\"status\":{\"confirmed\":true}}]"
        recovery = later(by: ToRemoteRecovery.backoffSeconds(2))
        await runNow(recovery)
        fundingTxid = await recovery.state.fundingTxid
        pending = await recovery.pendingSats
        XCTAssertNil(fundingTxid)
        XCTAssertEqual(pending, 94467)
    }

    func testACheckThatEndsAfterItsSweepConfirmedForgetsTheSweepAddress() async {
        // Our close is confirmed, but the other channel's output is unspent, so the check goes on while our output is
        // tracked.
        twoChannelsOursUnconfirmed()
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] =
            "[{\"spent\":true,\"txid\":\"\(close)\",\"vin\":0,\"status\":{\"confirmed\":true}},{\"spent\":false}]"
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)/outspend/1"] = "{\"spent\":false}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)/status"] = "{\"confirmed\":true}"
        var recovery = recovery()
        await recovery.startAfterRestore(fundingTxid: funding, repeats: false)
        await runNow(recovery)
        recovery = later(by: ToRemoteRecovery.settleIntervalSeconds)
        await runNow(recovery)
        var destination = await recovery.state.destination
        XCTAssertEqual(ToRemoteMockURLProtocol.posted.count, 1)
        XCTAssertEqual(destination, address)

        let sweep =
            "{\"spent\":true,\"txid\":\"\(String(repeating: "ee", count: 32))\",\"vin\":0,\"status\":{\"confirmed\":true}}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)/outspend/1"] = sweep
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)/outspends"] = "[{\"spent\":false},\(sweep)]"
        recovery = later(by: ToRemoteRecovery.backoffSeconds(2))
        await runNow(recovery)
        let active = await recovery.state.active
        destination = await recovery.state.destination
        XCTAssertFalse(active)
        XCTAssertNil(destination)
    }

    func testANewChannelsRecoveryGetsAFreshSweepAddress() async {
        // Our sweep confirms while the search goes on, as the other channel's output is unspent.
        twoChannelsOursUnconfirmed()
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] =
            "[{\"spent\":true,\"txid\":\"\(close)\",\"vin\":0,\"status\":{\"confirmed\":true}},{\"spent\":false}]"
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)/outspend/1"] = "{\"spent\":false}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)/status"] = "{\"confirmed\":true}"
        var recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)
        recovery = later(by: ToRemoteRecovery.settleIntervalSeconds)
        await runNow(recovery)
        let sweep =
            "{\"spent\":true,\"txid\":\"\(String(repeating: "ee", count: 32))\",\"vin\":0,\"status\":{\"confirmed\":true}}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)/outspend/1"] = sweep
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)/outspends"] = "[{\"spent\":false},\(sweep)]"
        recovery = later(by: ToRemoteRecovery.backoffSeconds(2))
        await runNow(recovery)
        var state = await recovery.state
        XCTAssertEqual(state.fundingTxid, funding)
        XCTAssertEqual(state.found, [])
        XCTAssertEqual(state.destination, address)

        await recovery.start(fundingTxid: String(repeating: "dd", count: 32), fundingVout: 0)
        state = await recovery.state
        XCTAssertNil(state.destination)
    }

    func testAnotherChannelsCloseKeepsAnEarlierChannelsOutput() async {
        closePaysUs(confirmed: false)
        let recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)

        // A later channel closes, and its funding is looked up, while the first close waits to confirm.
        let other = String(repeating: "cc", count: 32)
        let otherClose = String(repeating: "dd", count: 32)
        ToRemoteMockURLProtocol.routes["/api/tx/\(other)"] = "{\"vout\":[{\"scriptpubkey\":\"\(p2wsh)\",\"value\":200000}]}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(other)/outspends"] =
            "[{\"spent\":true,\"txid\":\"\(otherClose)\",\"vin\":0,\"status\":{\"confirmed\":true}}]"
        ToRemoteMockURLProtocol.routes["/api/tx/\(otherClose)"] = "{\"vout\":[\(lspOutput)]}"
        await recovery.start(fundingTxid: other, fundingVout: nil)
        await runNow(recovery)
        let pending = await recovery.pendingSats
        XCTAssertEqual(pending, 94467)
    }

    func testAnUnrelatedConfirmedMultisigSpendCannotFinishRecovery() async {
        let auxiliarySpend = String(repeating: "bb", count: 32)
        // Output 0 is our still-open channel; output 1 is another 2-of-2 output, under other keys.
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] =
            "[{\"spent\":false},{\"spent\":true,\"txid\":\"\(auxiliarySpend)\",\"vin\":0,\"status\":{\"confirmed\":true}}]"
        ToRemoteMockURLProtocol.routes["/api/tx/\(auxiliarySpend)"] =
            "{\"vin\":[{\"txid\":\"\(funding)\",\"vout\":1,\"witness\":[\"\",\"30\",\"30\",\"\(multisig)\"]}],\"vout\":[\(lspOutput)]}"
        let recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)
        let state = await recovery.state
        XCTAssertTrue(state.active)
        XCTAssertNil(state.checkedFundingTxid)
    }

    func testAnUnconfirmedCloseIsFoundAndTheSearchEndsOnceItConfirms() async {
        closePaysUs(confirmed: false)
        var recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)
        var state = await recovery.state
        XCTAssertEqual(
            state.found,
            [ToRemoteRecovery.Output(
                txid: close,
                vout: 3,
                valueSats: 94467,
                keyIndex: 45,
                fundingTxid: funding,
                fundingVout: 0,
                closeConfirmed: false
            )]
        )
        // It could still be replaced by another commitment, so the funding output is watched.
        XCTAssertEqual(state.fundingTxid, funding)
        XCTAssertNil(state.checkedFundingTxid)

        closePaysUs(confirmed: true)
        recovery = later(by: ToRemoteRecovery.backoffSeconds(1))
        await runNow(recovery)
        state = await recovery.state
        XCTAssertNil(state.fundingTxid)
        XCTAssertEqual(state.checkedFundingTxid, funding)
        XCTAssertEqual(
            state.found,
            [ToRemoteRecovery.Output(
                txid: close,
                vout: 3,
                valueSats: 94467,
                keyIndex: 45,
                fundingTxid: funding,
                fundingVout: 0,
                closeConfirmed: true
            )]
        )
    }

    func testAReplacedUnconfirmedCloseIsDroppedAndTheConfirmedOneSwept() async {
        let replacement = String(repeating: "bb", count: 32)
        closePaysUs(confirmed: false)
        var recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: 0)
        await runNow(recovery)

        // Another commitment wins the funding output, and the explorer forgets the first close.
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)"] = nil
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)/outspends"] = nil
        ToRemoteMockURLProtocol.missing.insert("/api/tx/\(close)/outspend/3")
        ToRemoteMockURLProtocol.missing.insert("/api/tx/\(close)/status")
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] =
            "[{\"spent\":true,\"txid\":\"\(replacement)\",\"vin\":0,\"status\":{\"confirmed\":true}}]"
        ToRemoteMockURLProtocol.routes["/api/tx/\(replacement)"] =
            "{\"vin\":[{\"txid\":\"\(funding)\",\"vout\":0}],\"vout\":[{\"scriptpubkey\":\"\(ours)\",\"value\":94000}]}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(replacement)/outspends"] = "[{\"spent\":false}]"
        ToRemoteMockURLProtocol.routes["/api/tx/\(replacement)/outspend/0"] = "{\"spent\":false}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(replacement)/status"] = "{\"confirmed\":true}"

        recovery = later(by: ToRemoteRecovery.maxBackoffSeconds)
        let runs = await recovery.onRefresh(savedFundingTxid: funding, ldkHasChannels: false, ldkHandlesClose: false)
        XCTAssertTrue(runs)
        await runNow(recovery)
        let found = await recovery.state.found
        let pending = await recovery.pendingSats
        XCTAssertEqual(
            found,
            [ToRemoteRecovery.Output(
                txid: replacement,
                vout: 0,
                valueSats: 94000,
                keyIndex: 45,
                fundingTxid: funding,
                fundingVout: 0,
                closeConfirmed: true
            )]
        )
        XCTAssertEqual(pending, 94000)

        recovery = later(by: ToRemoteRecovery.settleIntervalSeconds)
        await runNow(recovery)
        XCTAssertEqual(ToRemoteMockURLProtocol.posted.count, 1)
    }

    func testAZeroFeeEstimateSweepsAtTheFloor() async {
        closePaysUs()
        let recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)
        closeConfirmed()
        await runNow(recovery, feeRate: 0)
        XCTAssertEqual(ToRemoteMockURLProtocol.posted.count, 1)
    }

    /// After a restore the saved funding txid is checked until the LSP's close shows up.
    func testARestoreWaitsForTheLspCloseThenSweeps() async {
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] = "[{\"spent\":false}]"
        var recovery = recovery()
        await recovery.startAfterRestore(fundingTxid: funding, repeats: true)
        await runNow(recovery)
        var active = await recovery.state.active
        XCTAssertTrue(active)

        // The LSP closes after the restored node reconnects.
        closePaysUs()
        recovery = later(by: ToRemoteRecovery.backoffSeconds(1))
        await runNow(recovery)
        let pending = await recovery.pendingSats
        XCTAssertEqual(pending, 94467)

        closeConfirmed()
        recovery = later(by: ToRemoteRecovery.settleIntervalSeconds)
        await runNow(recovery)
        XCTAssertEqual(ToRemoteMockURLProtocol.posted.count, 1)

        ToRemoteMockURLProtocol.routes["/api/tx/\(close)/outspend/3"] =
            "{\"spent\":true,\"txid\":\"sweep\",\"status\":{\"confirmed\":true}}"
        recovery = later(by: ToRemoteRecovery.settleIntervalSeconds)
        await runNow(recovery)
        active = await recovery.state.active
        XCTAssertFalse(active)
    }

    func testAOneTimeRestoreCheckStopsWhenNothingIsFound() async {
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] = "[{\"spent\":false}]"
        let recovery = recovery()
        await recovery.startAfterRestore(fundingTxid: funding, repeats: false)
        await runNow(recovery)
        let active = await recovery.state.active
        XCTAssertFalse(active)
    }

    func testAOneTimeRestoreCheckIsRetriedWhileTheExplorerIsDown() async {
        var recovery = recovery()
        await recovery.startAfterRestore(fundingTxid: funding, repeats: false)
        await runNow(recovery)
        let waiting = await recovery.state.fundingTxid
        XCTAssertEqual(waiting, funding)

        closePaysUs()
        recovery = later(by: ToRemoteRecovery.backoffSeconds(1))
        await runNow(recovery)
        let pending = await recovery.pendingSats
        XCTAssertEqual(pending, 94467)
    }

    func testAFundingTxNoExplorerKnowsIsNotSpent() async {
        ToRemoteMockURLProtocol.missing = ["/api/tx/\(funding)/outspends"]
        let recovery = recovery()
        await recovery.startAfterRestore(fundingTxid: funding, repeats: false)
        await runNow(recovery)
        let state = await recovery.state
        XCTAssertFalse(state.active)
        XCTAssertEqual(state.checkedFundingTxid, funding)
    }

    func testARestoreLooksAgainForTheCloseOfAChannelTheAppForgot() async {
        closePaysUs()
        let recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)
        var pending = await recovery.pendingSats
        XCTAssertEqual(pending, 94467)

        // The app forgets the funding txid when the channel closes, so the restore passes none.
        await recovery.startAfterRestore(fundingTxid: nil, repeats: false)
        let state = await recovery.state
        XCTAssertTrue(state.found.isEmpty)
        XCTAssertEqual(state.fundingTxid, funding)
        await runNow(recovery)
        pending = await recovery.pendingSats
        XCTAssertEqual(pending, 94467)
    }

    func testARestoreDuringASweepStopsIt() async {
        closePaysUs()
        let recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)
        closeConfirmed()
        let address = address
        // The restore lands while the sweep asks the node for an address.
        await recovery.run(
            seed: Self.seed,
            destination: {
                await recovery.startAfterRestore(fundingTxid: nil, repeats: false)
                return address
            },
            feeRateSatVb: { 2 }
        )
        let state = await recovery.state
        XCTAssertNil(state.destination)
        XCTAssertTrue(ToRemoteMockURLProtocol.posted.isEmpty)
        // The restore looks for the close again, but not with the replaced wallet's keys.
        XCTAssertTrue(state.found.isEmpty)
        XCTAssertEqual(state.fundingTxid, funding)
    }

    func testARestoreDuringTheFeeLookupStopsTheSweep() async {
        closePaysUs()
        let recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)
        closeConfirmed()
        let address = address
        // The address is saved before the restore lands.
        await recovery.run(
            seed: Self.seed,
            destination: { address },
            feeRateSatVb: {
                await recovery.startAfterRestore(fundingTxid: nil, repeats: false)
                return 2
            }
        )
        XCTAssertTrue(ToRemoteMockURLProtocol.posted.isEmpty)
    }

    func testARestoreWithoutAFundingTxidLooksForNothing() async {
        let recovery = recovery()
        await recovery.startAfterRestore(fundingTxid: nil, repeats: true)
        await runNow(recovery)
        let active = await recovery.state.active
        XCTAssertFalse(active)
        XCTAssertTrue(ToRemoteMockURLProtocol.requested.isEmpty)
    }

    func testARestoreStartsOver() async {
        closePaysUs()
        let recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: nil)
        await runNow(recovery)
        closeConfirmed()
        await runNow(recovery)
        var state = await recovery.state
        XCTAssertEqual(state.destination, address)

        let other = String(repeating: "dd", count: 32)
        await recovery.startAfterRestore(fundingTxid: other, repeats: true)
        state = await recovery.state
        XCTAssertTrue(state.found.isEmpty)
        XCTAssertNil(state.destination)
        XCTAssertNil(state.checkedFundingTxid)
        XCTAssertEqual(state.fundingTxid, other)
    }

    func testDerivesKeysFromSeedWithoutPrecomputedCache() async {
        closePaysUs()
        let recovery = recovery(usePrecomputedKeys: false)
        await recovery.start(fundingTxid: funding, fundingVout: 0)
        await runNow(recovery)
        let found = await recovery.state.found
        XCTAssertEqual(found.count, 1)
        XCTAssertEqual(found.first?.keyIndex, 45)
    }

    func testSettleDeduplicatesSharedCloseStatusAndSweepsBothOutputs() async {
        // One close tx pays our key in two outputs; /status is fetched once for the shared close txid.
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)"] =
            "{\"vout\":[{\"scriptpubkey\":\"\(p2wsh)\",\"value\":200000}]}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(funding)/outspends"] =
            "[{\"spent\":true,\"txid\":\"\(close)\",\"vin\":0,\"status\":{\"confirmed\":true}}]"
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)"] =
            "{\"vout\":[{\"scriptpubkey\":\"\(ours)\",\"value\":50000},{\"scriptpubkey\":\"\(ours)\",\"value\":60000}]}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)/outspends"] = "[{\"spent\":false},{\"spent\":false}]"
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)/outspend/0"] = "{\"spent\":false}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)/outspend/1"] = "{\"spent\":false}"
        ToRemoteMockURLProtocol.routes["/api/tx/\(close)/status"] = "{\"confirmed\":true}"

        var recovery = recovery()
        await recovery.start(fundingTxid: funding, fundingVout: 0)
        await runNow(recovery)
        var found = await recovery.state.found
        XCTAssertEqual(found.count, 2)

        ToRemoteMockURLProtocol.lock.withLock { ToRemoteMockURLProtocol.requested.removeAll() }
        recovery = later(by: ToRemoteRecovery.settleIntervalSeconds)
        await runNow(recovery)

        let requested = ToRemoteMockURLProtocol.lock.withLock { ToRemoteMockURLProtocol.requested }
        XCTAssertEqual(requested.filter { $0 == "/api/tx/\(close)/status" }.count, 1)
        XCTAssertEqual(ToRemoteMockURLProtocol.posted.count, 2)
        found = await recovery.state.found
        XCTAssertTrue(found.allSatisfy { $0.swept == true })
    }
}
