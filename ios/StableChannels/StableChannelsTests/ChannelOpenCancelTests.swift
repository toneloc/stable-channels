import LDKNode
import XCTest
@testable import StableChannels

/// Cancel gives up an open whose funding never reached the network, after a fresh look at the wallet and
/// every chain server; the node's balance then leaves the cancelled channel's amount out.
@MainActor
final class ChannelOpenCancelTests: XCTestCase {
    private let lsp = LSPConfig(
        alias: "Test LSP",
        pubkey: "02" + String(repeating: "1", count: 64),
        address: "127.0.0.1:9735",
        token: nil
    )
    private let now = Date(timeIntervalSince1970: 3_000_000)
    private let urls = ["https://chain.example/api"]
    private var askedURLs: [[String]] = []

    private var syncAfterTheFunding: Date {
        now + ChannelOpenPolicy.fundingSightGraceSecs + TimeInterval(Constants.onchainWalletSyncTimeoutSecs)
    }

    private func fundedStore(cancelRequested: Bool = false) -> InMemoryChannelOpenStore {
        var open = PendingChannelOpen(startedAt: now, amountSats: 50_000, userChannelId: "u1", fundingTxid: "tx1",
                                      fundedAt: now)
        open.cancelRequested = cancelRequested
        return InMemoryChannelOpenStore(pendingOpen: open)
    }

    private func fundingChannel(confirmations: UInt32 = 0) -> ChannelSnapshot {
        ChannelSnapshot(ChannelDetailsFixture.channel(
            id: "u1",
            isReady: false,
            confirmations: confirmations,
            counterparty: lsp.pubkey,
            isOutbound: true,
            fundingTxid: "tx1"
        ))
    }

    /// An open offered Cancel: a sync after the funding did not find it, and the node lists its channel.
    private func cancellable(
        _ opener: FakeOpener? = nil,
        store: InMemoryChannelOpenStore? = nil,
        servers: FakeChainServers = FakeChainServers(known: false)
    ) -> (ChannelOpenService, InMemoryChannelOpenStore) {
        // A default argument cannot build a main-actor fake, so it is built here.
        let opener = opener ?? FakeOpener()
        let store = store ?? fundedStore()
        opener.syncEndedAt = syncAfterTheFunding
        opener.channelsAfterSync = [fundingChannel()]
        let service = ChannelOpenService(
            opener: opener,
            store: store,
            feeRates: FixedFees(fees: RecommendedFees(fastestFee: 20, halfHourFee: 10, hourFee: 5, minimumFee: 1)),
            makeChainServers: { [unowned self] in
                askedURLs.append($0)
                return servers
            },
            log: { _, _ in }
        )
        service.reconcile(listedChannels: [fundingChannel()], lspPubkey: lsp.pubkey)
        return (service, store)
    }

    private func closed(_ service: ChannelOpenService) -> ChannelOpenStep {
        service.handle(
            .closed, userChannelId: "u1", counterparty: lsp.pubkey, listedChannels: [], knownChannelIds: [],
            lspPubkey: lsp.pubkey
        )
    }

    // MARK: - The fresh look

    /// Closed once the wallet synced and every chain server said it has no such transaction; the close ends it.
    func testAnUnseenFundingIsCancelledOnceAfterASyncAndEveryServer() async {
        let opener = FakeOpener()
        let servers = FakeChainServers(known: false)
        let (service, store) = cancellable(opener, servers: servers)
        XCTAssertTrue(service.canCancel)

        let outcome = await service.cancel(chainURLs: urls)

        XCTAssertEqual(outcome, .requested)
        XCTAssertEqual(opener.syncCalls, 1)
        XCTAssertEqual(servers.askedTxids, ["tx1"])
        XCTAssertEqual(askedURLs, [urls])
        XCTAssertEqual(opener.closeCalls, ["u1"])
        XCTAssertEqual(store.pendingOpen?.cancelRequested, true)
        XCTAssertEqual(store.pendingOpen?.cancelChannelId, "u1")
        XCTAssertFalse(service.canCancel)

        let again = await service.cancel(chainURLs: urls)
        XCTAssertEqual(again, .tooLate)
        XCTAssertEqual(opener.closeCalls, ["u1"])

        XCTAssertEqual(closed(service), .cancelled)
        XCTAssertNil(store.pendingOpen)
        XCTAssertEqual(store.cancelledOpens, ["u1": "tx1"])
    }

    /// The wallet's own server can lag: one chain server that knows the funding makes the cancel too late.
    func testAServerThatKnowsTheFundingMakesItTooLate() async {
        let opener = FakeOpener()
        let (service, store) = cancellable(opener, servers: FakeChainServers(known: true))

        let outcome = await service.cancel(chainURLs: urls)

        XCTAssertEqual(outcome, .tooLate)
        XCTAssertEqual(opener.closeCalls, [])
        XCTAssertEqual(store.pendingOpen?.cancelRequested, false)
    }

    /// A server that could not be asked says nothing, so the cancel fails and can be tried again.
    func testAServerThatCannotBeAskedFailsTheCancel() async {
        let opener = FakeOpener()
        let (service, store) = cancellable(opener, servers: FakeChainServers(known: nil))

        let outcome = await service.cancel(chainURLs: urls)

        XCTAssertEqual(outcome, .failed)
        XCTAssertEqual(opener.closeCalls, [])
        XCTAssertEqual(store.pendingOpen?.cancelRequested, false)
        XCTAssertTrue(service.canCancel)
    }

    func testASyncThatFailsFailsTheCancelBeforeAnyServerIsAsked() async {
        let opener = FakeOpener()
        let servers = FakeChainServers(known: false)
        let (service, _) = cancellable(opener, servers: servers)
        opener.syncError = NodeServiceError.notRunning

        let outcome = await service.cancel(chainURLs: urls)

        XCTAssertEqual(outcome, .failed)
        XCTAssertEqual(servers.askedTxids, [])
        XCTAssertEqual(opener.closeCalls, [])
    }

    /// The funding can reach the wallet after Cancel was offered: the sync finds it and the cancel refuses.
    func testWhatTheSyncFindsMakesItTooLate() async {
        let opener = FakeOpener()
        let (service, store) = cancellable(opener)
        opener.duringSync = { opener.listedTxids = ["tx1"] }
        let listed = await service.cancel(chainURLs: urls)

        opener.duringSync = nil
        opener.listedTxids = []
        opener.channelsAfterSync = [fundingChannel(confirmations: 1)]
        let confirmed = await service.cancel(chainURLs: urls)

        opener.channelsAfterSync = []
        let gone = await service.cancel(chainURLs: urls)

        XCTAssertEqual([listed, confirmed, gone], [.tooLate, .tooLate, .channelGone])
        XCTAssertEqual(opener.closeCalls, [])
        XCTAssertEqual(store.pendingOpen?.cancelRequested, false)
    }

    /// The wallet can list the funding while the servers are asked: it reached the network, so no close.
    func testWhatTheWalletListsDuringTheLookupMakesItTooLate() async {
        let opener = FakeOpener()
        let servers = FakeChainServers(known: false)
        servers.duringLookup = { opener.listedTxids = ["tx1"] }
        let (service, store) = cancellable(opener, servers: servers)

        let outcome = await service.cancel(chainURLs: urls)

        XCTAssertEqual(outcome, .tooLate)
        XCTAssertEqual(opener.closeCalls, [])
        XCTAssertEqual(store.pendingOpen?.cancelRequested, false)
    }

    /// The node can see the first confirmation while the servers are asked, before the wallet lists the
    /// funding: it reached the network, so no close, and no cancel is saved.
    func testAConfirmationSeenDuringTheLookupMakesItTooLate() async {
        let opener = FakeOpener()
        let servers = FakeChainServers(known: false)
        servers.duringLookup = { opener.liveChannels = [self.fundingChannel(confirmations: 1)] }
        let (service, store) = cancellable(opener, servers: servers)

        let outcome = await service.cancel(chainURLs: urls)

        XCTAssertEqual(outcome, .tooLate)
        XCTAssertEqual(opener.closeCalls, [])
        XCTAssertEqual(store.pendingOpen?.cancelRequested, false)
    }

    /// The channel can go while the servers are asked; nothing is left to close.
    func testAChannelGoneDuringTheLookupIsNotClosed() async {
        let opener = FakeOpener()
        let servers = FakeChainServers(known: false)
        servers.duringLookup = { opener.liveChannels = [] }
        let (service, store) = cancellable(opener, servers: servers)

        let outcome = await service.cancel(chainURLs: urls)

        XCTAssertEqual(outcome, .channelGone)
        XCTAssertEqual(opener.closeCalls, [])
        XCTAssertEqual(store.pendingOpen?.cancelRequested, false)
    }

    /// The open moved on while the checks ran, so the channel they read is not closed.
    func testAnOpenThatEndedDuringTheChecksIsNotClosed() async {
        let opener = FakeOpener()
        let (service, _) = cancellable(opener)
        opener.duringSync = { _ = self.closed(service) }

        let outcome = await service.cancel(chainURLs: urls)

        XCTAssertEqual(outcome, .failed)
        XCTAssertEqual(opener.closeCalls, [])
    }

    func testAFundingNotYetCheckedIsNotCancelled() async {
        let opener = FakeOpener()
        let (service, _) = cancellable(opener)
        opener.syncEndedAt = nil
        service.reconcile(listedChannels: [fundingChannel()], lspPubkey: lsp.pubkey)
        XCTAssertFalse(service.canCancel)

        let outcome = await service.cancel(chainURLs: urls)

        XCTAssertEqual(outcome, .tooLate)
        XCTAssertEqual(opener.syncCalls, 0)
    }

    /// The node did not close the channel, so the open goes on and can be cancelled again.
    func testAFailedCloseLeavesTheOpenCancellable() async {
        let opener = FakeOpener()
        opener.closeError = NodeServiceError.notRunning
        let (service, store) = cancellable(opener)

        let outcome = await service.cancel(chainURLs: urls)

        XCTAssertEqual(outcome, .failed)
        XCTAssertEqual(store.pendingOpen?.cancelRequested, false)
        XCTAssertTrue(service.canCancel)
    }

    /// A cancel saved before a relaunch can be asked again; a failed retry keeps it saved.
    func testACancelFromBeforeARelaunchCanBeAskedAgain() async {
        let opener = FakeOpener()
        let (service, store) = cancellable(opener, store: fundedStore(cancelRequested: true))
        XCTAssertTrue(service.canCancel)

        opener.closeError = NodeServiceError.notRunning
        let failed = await service.cancel(chainURLs: urls)
        XCTAssertEqual(failed, .failed)
        XCTAssertEqual(store.pendingOpen?.cancelRequested, true)

        opener.closeError = nil
        let requested = await service.cancel(chainURLs: urls)
        XCTAssertEqual(requested, .requested)
        XCTAssertFalse(service.canCancel)
    }

    /// A cancel the node's list settled first: its close event is still the cancel, not a channel close.
    func testACloseAfterTheListEndedACancelledOpenIsTheCancel() async {
        let (service, store) = cancellable()
        let outcome = await service.cancel(chainURLs: urls)
        XCTAssertEqual(outcome, .requested)

        XCTAssertEqual(service.reconcile(listedChannels: [], lspPubkey: lsp.pubkey), .cancelled)
        XCTAssertNil(store.pendingOpen)
        XCTAssertEqual(store.cancelledOpens, ["u1": "tx1"])

        let step = closed(service)
        XCTAssertEqual(step, .endedEarlier(EndedOpen(userChannelId: "u1", wasCancelled: true)))
        XCTAssertEqual(step.endedWithNothingMoved, ChannelOpenStep.cancelledMessage)
    }

    // MARK: - The cancelled channel's amount

    private func onClose(_ channelId: String, _ sats: UInt64) -> LightningBalance {
        .claimableOnChannelClose(
            channelId: channelId,
            counterpartyNodeId: lsp.pubkey,
            amountSatoshis: sats,
            transactionFeeSatoshis: 0,
            outboundPaymentHtlcRoundedMsat: 0,
            outboundForwardedHtlcRoundedMsat: 0,
            inboundClaimingHtlcRoundedMsat: 0,
            inboundHtlcRoundedMsat: 0
        )
    }

    private func balances(_ lightning: [LightningBalance], total: UInt64) -> BalanceDetails {
        BalanceDetails(
            totalOnchainBalanceSats: 0,
            spendableOnchainBalanceSats: 0,
            totalAnchorChannelsReserveSats: 0,
            totalLightningBalanceSats: total,
            lightningBalances: lightning,
            pendingBalancesFromChannelClosures: []
        )
    }

    /// The node goes on counting a cancelled open's channel amount; it is left out until the wallet lists the
    /// funding, which then did reach the network, so the amount is real again.
    func testACancelledOpensAmountIsLeftOutUntilTheWalletListsItsFunding() {
        let opener = FakeOpener()
        let store = InMemoryChannelOpenStore()
        store.cancelledOpens = ["dead": "tx1"]
        let service = ChannelOpenService(opener: opener, store: store, feeRates: FixedFees(fees: RecommendedFees(
            fastestFee: 20, halfHourFee: 10, hourFee: 5, minimumFee: 1
        )))
        let details = balances([onClose("dead", 100_000), onClose("live", 50_000)], total: 150_000)

        XCTAssertEqual(service.cancelledOpens.lightningSats(details), 50_000)
        XCTAssertEqual(service.cancelledOpens.channelIds, ["dead"])
        XCTAssertEqual(service.cancelledOpens.lightningSats(balances([onClose("dead", 100_000)], total: 0)), 0)

        opener.listedTxids = ["tx1"]
        service.reconcile(listedChannels: [], lspPubkey: lsp.pubkey)

        XCTAssertEqual(store.cancelledOpens, [:])
        XCTAssertEqual(service.cancelledOpens.lightningSats(details), 150_000)
    }

    /// Booked only for a cancel the node was asked for, with the channel it closed.
    func testOnlyACancelWithItsChannelIsBooked() {
        let store = InMemoryChannelOpenStore()
        let ledger = CancelledChannelOpens(store: store, opener: FakeOpener(), log: { _, _ in })
        var open = PendingChannelOpen(startedAt: now, amountSats: 50_000, userChannelId: "u1", fundingTxid: "tx1")

        ledger.book(open)
        XCTAssertEqual(store.cancelledOpens, [:])

        open.cancelChannelId = "c1"
        ledger.book(open)
        XCTAssertEqual(store.cancelledOpens, ["c1": "tx1"])
    }
}
