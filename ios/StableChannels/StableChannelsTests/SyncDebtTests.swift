import XCTest
@testable import StableChannels

/// Plays the LSP: signs a SYNC, hands the bytes to the wallet, and checks what the wallet would pay
/// back. A SYNC may correct the books, but it may never make the user owe more than before it (#130).
final class SyncDebtTests: XCTestCase {
    private static let channelId = String(repeating: "ab", count: 32)
    /// Dollars no `UInt64` can hold in sats.
    private static let huge = 1e300
    private static let lspKey = "lsp-node-key"
    private static let lspSignature = "signed-by-the-lsp"

    private struct Case {
        let name: String
        var target = 100.0
        var backing: UInt64 = 100_000
        var receiver: UInt64 = 200_000
        /// At 100,000 USD per BTC, 1,000 sats are one dollar.
        var price = 100_000.0
        var waitingSend = false
        let newTarget: Double
        let newBacking: UInt64
        let paidSats: UInt64
    }

    // MARK: - SYNCs that used to create a debt

    func testASyncCannotTurnTheStableBalanceIntoADebt() throws {
        try check([
            Case(name: "zero target, old backing", newTarget: 0, newBacking: 100_000, paidSats: 0),
            Case(
                name: "zero target, more backing than the wallet has",
                newTarget: 0,
                newBacking: 5_000_000,
                paidSats: 0
            ),
            Case(name: "a target under one cent counts as zero", newTarget: 0.009, newBacking: 100_000, paidSats: 0),
            Case(name: "part of the backing", newTarget: 0, newBacking: 40_000, paidSats: 0),
            Case(name: "the channel holds less than the backing", receiver: 30_000, newTarget: 0, newBacking: 100_000,
                 paidSats: 0),
            Case(name: "the price fell first", price: 90_000, newTarget: 0, newBacking: 100_000, paidSats: 0),
            Case(name: "lower target while a send waits", waitingSend: true, newTarget: 40, newBacking: 100_000,
                 paidSats: 0),
            Case(name: "a 30 cent balance", target: 0.3, backing: 300, newTarget: 0, newBacking: 300, paidSats: 0)
        ])
    }

    /// At 125,000 USD the 100 dollar target needs 80,000 sats, so 20,000 were owed before the SYNC.
    func testASyncKeepsExactlyWhatWasAlreadyOwed() throws {
        try check([
            Case(name: "old backing", price: 125_000, newTarget: 0, newBacking: 100_000, paidSats: 20_000),
            Case(
                name: "the LSP books the leftover",
                price: 125_000,
                newTarget: 0,
                newBacking: 20_000,
                paidSats: 20_000
            ),
            Case(name: "the LSP books less", price: 125_000, newTarget: 0, newBacking: 5_000, paidSats: 5_000),
            Case(name: "a send waits", price: 125_000, waitingSend: true, newTarget: 50, newBacking: 100_000,
                 paidSats: 20_000)
        ])
    }

    func testOrdinarySyncsPayNothing() throws {
        try check([
            Case(name: "position closed", newTarget: 0, newBacking: 0, paidSats: 0),
            Case(name: "same target", newTarget: 100, newBacking: 100_000, paidSats: 0),
            Case(name: "lower target", newTarget: 40, newBacking: 40_000, paidSats: 0),
            Case(name: "lower target, old backing", newTarget: 40, newBacking: 100_000, paidSats: 0),
            Case(name: "higher target", newTarget: 150, newBacking: 150_000, paidSats: 0)
        ])
    }

    /// Every mix of target, backing, price and channel size, not only the cases someone thought of.
    func testNoSyncRaisesWhatIsOwed() throws {
        var checked = 0
        for target in [0, 0.3, 40, 100.0] {
            for backing: UInt64 in [0, 300, 40_000, 100_000, 130_000] {
                for price in [60_000, 99_999.99, 100_000, 125_000.0] {
                    for receiver: UInt64 in [backing, 200_000] {
                        let before = try owedSats(target: target, backing: backing, price: price)
                        for newTarget in [0, 0.009, 0.3, 39.99, 100.0] {
                            for newBacking in [0, 1, 40_000, 100_000, 5_000_000] {
                                for waitingSend in [false, true] {
                                    let sync = try receive(signedSync(target: newTarget, backing: newBacking))
                                    guard let stored = try TradeProtocol.uncorrelatedSyncBacking(
                                        receiverSats: receiver, currentBackingSats: backing,
                                        currentExpectedUSD: target, sync: XCTUnwrap(sync), price: price,
                                        answersWaitingSend: waitingSend
                                    ) else { continue }
                                    let after = try owedSats(target: newTarget, backing: stored, price: price)
                                    checked += 1
                                    guard after > before else { continue }
                                    return XCTFail("""
                                    owed \(before) sats before, \(after) after: \(target) USD on \(backing) sats at \
                                    \(price), channel \(receiver), SYNC \(newTarget) USD on \(newBacking), \
                                    waiting send \(waitingSend)
                                    """)
                                }
                            }
                        }
                    }
                }
            }
        }
        XCTAssertGreaterThan(checked, 5_000)
    }

    /// Without this the wallet would refuse the LSP's reset forever.
    func testAResetAppliesEvenWhenTheOldTargetHasNoSatsValue() throws {
        try check([
            Case(name: "the LSP books nothing", target: Self.huge, newTarget: 0, newBacking: 0, paidSats: 0),
            Case(name: "a send waits", target: Self.huge, waitingSend: true, newTarget: 0, newBacking: 0, paidSats: 0),
            Case(name: "the wallet holds no backing", target: Self.huge, backing: 0, newTarget: 0,
                 newBacking: 100_000, paidSats: 0),
            Case(name: "the channel is empty", target: Self.huge, receiver: 0, newTarget: 0, newBacking: 100_000,
                 paidSats: 0)
        ])
        // Some backing would stay, and nobody can tell how much of it was already owed.
        let sync = try XCTUnwrap(receive(signedSync(target: 0, backing: 1)))
        XCTAssertNil(TradeProtocol.uncorrelatedSyncBacking(
            receiverSats: 200_000, currentBackingSats: 100_000, currentExpectedUSD: Self.huge,
            sync: sync, price: 100_000
        ))
    }

    // MARK: - Who can send one

    func testOnlyTheLspCanSendASync() throws {
        XCTAssertNotNil(try receive(signedSync(target: 0, backing: 100_000)))
        XCTAssertNil(try receive(signedSync(target: 0, backing: 100_000, signature: "someone-else")))
        XCTAssertNil(try receive(signedSync(target: 0, backing: -1)))
        XCTAssertNil(try receive(signedSync(target: -1, backing: 100_000)))
    }

    // MARK: - Through the app's own database

    func testTheAppPaysNothingAfterTheSyncIsStoredEvenWhenItIsSentAgain() throws {
        let dataDir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let database = try DatabaseService(dataDir: dataDir)
        // The repository does not keep the database open; its owner has to outlive the test body.
        defer { withExtendedLifetime(database) { try? FileManager.default.removeItem(at: dataDir) } }
        let books = database.channelRepo
        try books.saveChannel(
            channelId: Self.channelId, userChannelId: "7", expectedUSD: 100, backingSats: 100_000,
            note: nil, receiverSats: 200_000, latestPrice: 100_000
        )

        for version in [1, 1, 2] {
            let sync = try XCTUnwrap(receive(signedSync(target: 0, backing: 100_000, version: version)))
            _ = books.applyUncorrelatedSyncIfNewer(sync, trustedPrice: 100_000)

            let row = try XCTUnwrap(books.loadChannel(userChannelId: "7"))
            var channel = StableChannel.default
            channel.isStableReceiver = true
            channel.expectedUSD = USD(amount: row.expectedUSD)
            channel.backingSats = row.backingSats
            XCTAssertEqual(row.expectedUSD, 0)
            XCTAssertEqual(StabilityService.checkStabilityAction(channel, price: 100_000).action, .stable)
        }
    }

    func testTheAppStoresAResetOfATargetWithNoSatsValue() throws {
        let dataDir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let database = try DatabaseService(dataDir: dataDir)
        defer { withExtendedLifetime(database) { try? FileManager.default.removeItem(at: dataDir) } }
        let books = database.channelRepo
        try books.saveChannel(
            channelId: Self.channelId, userChannelId: "7", expectedUSD: Self.huge, backingSats: 100_000,
            note: nil, receiverSats: 200_000, latestPrice: 100_000
        )

        let sync = try XCTUnwrap(receive(signedSync(target: 0, backing: 0)))
        XCTAssertEqual(books.applyUncorrelatedSyncIfNewer(sync, trustedPrice: 100_000).status, .applied)

        let row = try XCTUnwrap(books.loadChannel(userChannelId: "7"))
        XCTAssertEqual(row.expectedUSD, 0)
        XCTAssertEqual(row.backingSats, 0)
    }

    // MARK: - Helpers

    private func check(_ cases: [Case], file: StaticString = #filePath, line: UInt = #line) throws {
        for test in cases {
            let sync = try XCTUnwrap(receive(signedSync(target: test.newTarget, backing: Int(test.newBacking))))
            let backing = try XCTUnwrap(TradeProtocol.uncorrelatedSyncBacking(
                receiverSats: test.receiver, currentBackingSats: test.backing, currentExpectedUSD: test.target,
                sync: sync, price: test.price, answersWaitingSend: test.waitingSend
            ), test.name, file: file, line: line)
            let paid = paidSats(target: sync.expectedUSD, backing: backing, price: test.price)
            XCTAssertEqual(paid, test.paidSats, test.name, file: file, line: line)
        }
    }

    /// The bytes the LSP would send.
    private func signedSync(
        target: Double,
        backing: Int,
        version: Int = 1,
        signature: String = lspSignature
    ) throws -> Data {
        let payload = try JSONSerialization.data(withJSONObject: [
            "type": "SYNC_V1", "channel_id": Self.channelId, "user_channel_id": "7",
            "expected_usd": target, "backing_sats": backing, "sync_version": version
        ])
        return try JSONSerialization.data(withJSONObject: [
            "payload": String(decoding: payload, as: UTF8.self), "signature": signature
        ])
    }

    /// The wallet's side: nil when it refuses the message.
    private func receive(_ data: Data) throws -> TradeControlMessage.Sync? {
        let message = TradeProtocol.parseSignedControl(data: data, expectedCounterparty: Self.lspKey) {
            $1 == Self.lspSignature && $2 == Self.lspKey
        }
        guard case let .sync(sync)? = message else { return nil }
        return sync
    }

    /// What the next stability check sends to the LSP.
    private func paidSats(target: Double, backing: UInt64, price: Double) -> UInt64 {
        let drift = BitcoinUnits.usd(sats: backing, price: price) - target
        guard drift > 0, StabilizationPolicy.driftNeedsSettlement(dollarsFromPar: drift, targetUSD: target)
        else { return 0 }
        return StabilizationPolicy.settlementAmountMsat(dollarsFromPar: drift, price: price) / 1_000
    }

    private func owedSats(target: Double, backing: UInt64, price: Double) throws -> UInt64 {
        let needed = try XCTUnwrap(BitcoinUnits.floorTargetSats(
            usd: TradeProtocol.normalizeExpectedUSD(target), price: price
        ))
        return backing > needed ? backing - needed : 0
    }
}
