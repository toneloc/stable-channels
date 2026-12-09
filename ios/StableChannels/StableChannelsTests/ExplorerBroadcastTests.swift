@testable import StableChannels
import XCTest

final class ExplorerBroadcastTests: XCTestCase {
    private func recovery(_ hosts: [String]) -> ToRemoteRecovery {
        ToRemoteRecovery(
            session: ExplorerPostURLProtocol.session,
            chainURLs: hosts.map { "https://\($0)/api" },
            defaults: UserDefaults(suiteName: "ExplorerBroadcastTests-\(UUID().uuidString)")!,
            log: { _, _ in }
        )
    }

    private func elapsed(_ work: () async -> Void) async -> TimeInterval {
        let start = Date()
        await work()
        return Date().timeIntervalSince(start)
    }

    /// Mutation: turn the group in OwnForceClose.broadcast back into a sequential loop; three 1 s answers take 3 s.
    func testOwnForceCloseAsksEveryExplorerAtOnce() async {
        ExplorerPostURLProtocol.set([
            "a.test": .acceptAfter(1, "txa"),
            "b.test": .acceptAfter(1, "txb"),
            "c.test": .reject(status: 400, body: "min relay fee not met")
        ])
        let urls = ["https://a.test/api", "https://b.test/api/", "https://c.test/api"]
        var results: [String: String] = [:]
        let seconds = await elapsed {
            results = await OwnForceClose.broadcast(
                session: ExplorerPostURLProtocol.session,
                chainURLs: urls,
                hex: "00"
            )
        }
        XCTAssertLessThan(seconds, 1.8)
        XCTAssertEqual(results, [
            "https://a.test/api": "txa",
            "https://b.test/api/": "txb",
            "https://c.test/api": "error: 400 min relay fee not met"
        ])
    }

    /// Mutation: drop the error prefix or the per-explorer result for a rejecting explorer in OwnForceClose.broadcast.
    func testOwnForceCloseKeepsEachFailureUnderItsExplorer() async {
        ExplorerPostURLProtocol.set([
            "a.test": .reject(status: 500, body: "down"),
            "b.test": .reject(status: 400, body: "bad")
        ])
        let results = await OwnForceClose.broadcast(
            session: ExplorerPostURLProtocol.session,
            chainURLs: ["https://a.test/api", "https://b.test/api"],
            hex: "00"
        )
        XCTAssertEqual(results, ["https://a.test/api": "error: 500 down", "https://b.test/api": "error: 400 bad"])
    }

    /// Mutation: make ToRemoteRecovery.broadcast sequential again; the silent explorer comes first and holds it for its
    /// 10 s timeout.
    func testToRemoteReturnsAsSoonAsOneExplorerAccepts() async {
        ExplorerPostURLProtocol.set(["slow.test": .stall, "fast.test": .accept("sweeptxid\n")])
        var result = ""
        let seconds = await elapsed { result = await recovery(["slow.test", "fast.test"]).broadcast("00") }
        XCTAssertLessThan(seconds, 2)
        XCTAssertEqual(result, "sweeptxid")
    }

    /// Mutation: stop collecting after the first answer in ToRemoteRecovery.broadcast, so a rejection ends it before
    /// the later accept.
    func testToRemoteSkipsARejectingExplorerForAnAcceptingOne() async {
        ExplorerPostURLProtocol.set([
            "bad.test": .reject(status: 400, body: "no"),
            "good.test": .acceptAfter(0.3, "txid")
        ])
        let result = await recovery(["bad.test", "good.test"]).broadcast("00")
        XCTAssertEqual(result, "txid")
    }

    /// Mutation: return a fixed or empty error instead of the explorer's, in ToRemoteRecovery.broadcast.
    func testToRemoteReportsAnErrorWhenEveryExplorerFails() async {
        ExplorerPostURLProtocol.set([
            "a.test": .reject(status: 400, body: "bad tx"),
            "b.test": .reject(status: 400, body: "bad tx")
        ])
        let result = await recovery(["a.test", "b.test"]).broadcast("00")
        XCTAssertEqual(result, "error: 400 bad tx")
    }
}
