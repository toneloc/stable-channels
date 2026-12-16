import Foundation
@testable import StableChannels

/// The node as the open use case sees it, with each answer set by the test.
@MainActor
final class FakeOpener: ChannelOpening {
    struct Call: Equatable {
        let pubkey: String
        let address: String
    }

    var isRunning = true
    var calls: [Call] = []
    var result: Result<String, Error> = .success("u1")
    var suspendOnCall = false
    /// Runs inside the call, as an event the node delivers before the call returns.
    var duringCall: (() -> Void)?
    /// What the wallet can spend once connected; the tests quote 50,000.
    var spendable: UInt64 = 50_000

    private var gate: CheckedContinuation<Void, Never>?
    private var entered: CheckedContinuation<Void, Never>?

    func waitUntilEntered() async {
        if gate != nil { return }
        await withCheckedContinuation { entered = $0 }
    }

    func release() {
        gate?.resume()
        gate = nil
    }

    func connect(pubkey: String, address: String) async throws {
        calls.append(Call(pubkey: pubkey, address: address))
        duringCall?()
        if suspendOnCall {
            await withCheckedContinuation { (continuation: CheckedContinuation<Void, Never>) in
                gate = continuation
                entered?.resume()
                entered = nil
            }
        }
    }

    var openCalls = 0

    func openChannelWithAll(pubkey _: String, address _: String) async throws -> String {
        openCalls += 1
        return try result.get()
    }

    func spendableOnchainSats() -> UInt64 {
        spendable
    }

    var listedTxids: Set<String> = []
    var syncEndedAt: Date?
    var deposits: [UInt64] = []
    var depositHistoryError: Error?
    var closeCalls: [String] = []
    var closeError: Error?
    var depositConfirmations: Int?
    var depositScans = 0

    var listsOnchainTxCalls = 0
    var listsOnchainTxError: Error?

    func listsOnchainTx(_ txid: String) throws -> Bool {
        listsOnchainTxCalls += 1
        if let listsOnchainTxError { throw listsOnchainTxError }
        return listedTxids.contains(txid)
    }

    func lastOnchainSyncEndedAt() -> Date? {
        syncEndedAt
    }

    func depositSatsNewestFirst() throws -> [UInt64] {
        if let depositHistoryError { throw depositHistoryError }
        return deposits
    }

    func newestDepositConfirmations() -> Int? {
        depositScans += 1
        return depositConfirmations
    }

    func closeChannel(userChannelId: String, counterpartyNodeId _: String) throws {
        closeCalls.append(userChannelId)
        if let closeError { throw closeError }
    }

    /// The channels the node lists after a sync; `duringSync` runs first, as what the sync found.
    var channelsAfterSync: [ChannelSnapshot] = []
    var syncError: Error?
    var syncCalls = 0
    var duringSync: (() -> Void)?

    func syncOnchainAndListChannels() async throws -> [ChannelSnapshot] {
        syncCalls += 1
        duringSync?()
        if let syncError { throw syncError }
        return channelsAfterSync
    }

    /// What the node lists now without a sync: the channels after the last sync, unless a test changed them.
    var liveChannels: [ChannelSnapshot]?

    func listChannels() -> [ChannelSnapshot] {
        liveChannels ?? channelsAfterSync
    }
}

/// The saved open, the first-payment invoice marker and the cancelled opens, kept in memory.
final class InMemoryChannelOpenStore: ChannelOpenStore {
    var pendingOpenData: Data?
    var firstPaymentInvoiceAt: Date?
    var cancelledOpens: [String: String] = [:]
    var endedOpen: EndedOpen?

    /// The saved open as written.
    var pendingOpen: PendingChannelOpen? {
        pendingOpenData.flatMap { try? JSONDecoder().decode(PendingChannelOpen.self, from: $0) }
    }

    init(pendingOpen: PendingChannelOpen? = nil) {
        pendingOpenData = pendingOpen.flatMap { try? JSONEncoder().encode($0) }
    }
}

struct FixedFees: RecommendedFeesProviding {
    let fees: RecommendedFees

    func recommendedFees() async -> RecommendedFees {
        fees
    }
}

/// Every chain server's answer for a txid as one: known, unknown to all, or not all could be asked.
final class FakeChainServers: TxPresenceProviding, @unchecked Sendable {
    var known: Bool?
    private(set) var askedTxids: [String] = []
    /// Runs while the servers are asked, as what a wallet sync meanwhile found.
    var duringLookup: (@MainActor () -> Void)?

    init(known: Bool?) {
        self.known = known
    }

    func isKnown(txid: String) async -> Bool? {
        askedTxids.append(txid)
        await duringLookup?()
        return known
    }
}
