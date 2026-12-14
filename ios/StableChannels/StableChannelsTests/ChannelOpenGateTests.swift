import LDKNode
import XCTest
@testable import StableChannels

/// What holds an open, its cancel or an on-chain send back, and what lets each go again.
@MainActor
final class ChannelOpenGateTests: XCTestCase {
    private let peer = "02" + String(repeating: "1", count: 64)
    private let now = Date(timeIntervalSince1970: 3_000_000)
    private let fees = FixedFees(fees: RecommendedFees(fastestFee: 20, halfHourFee: 10, hourFee: 5, minimumFee: 1))

    private func wallet(lightningSats: UInt64) -> ChannelOpenWallet {
        ChannelOpenWallet(
            presence: .none, isChannelClosing: false, isMovePending: false, isOnchainSendInFlight: false,
            totalOnchainSats: 50_000, spendableOnchainSats: 50_000, lightningSats: lightningSats
        )
    }

    private func balances(_ lightning: [LightningBalance], total: UInt64) -> BalanceDetails {
        BalanceDetails(
            totalOnchainBalanceSats: 50_000,
            spendableOnchainBalanceSats: 50_000,
            totalAnchorChannelsReserveSats: 0,
            totalLightningBalanceSats: total,
            lightningBalances: lightning,
            pendingBalancesFromChannelClosures: []
        )
    }

    private func coopCloseOutput(_ sats: UInt64) -> LightningBalance {
        .claimableAwaitingConfirmations(
            channelId: "closed", counterpartyNodeId: peer, amountSatoshis: sats, confirmationHeight: 100,
            source: .coopClose
        )
    }

    private func phantom(_ channelId: String, _ sats: UInt64) -> LightningBalance {
        .claimableOnChannelClose(
            channelId: channelId, counterpartyNodeId: peer, amountSatoshis: sats, transactionFeeSatoshis: 0,
            outboundPaymentHtlcRoundedMsat: 0, outboundForwardedHtlcRoundedMsat: 0,
            inboundClaimingHtlcRoundedMsat: 0, inboundHtlcRoundedMsat: 0
        )
    }

    private func service(_ store: InMemoryChannelOpenStore = InMemoryChannelOpenStore()) async -> ChannelOpenService {
        let service = ChannelOpenService(opener: FakeOpener(), store: store, feeRates: fees, log: { _, _ in })
        await service.refreshFee(balanceSats: 50_000)
        return service
    }

    // MARK: - A closed channel's funds

    /// After a cooperative close LDK counts the close output until it has its confirmations, while the wallet
    /// already holds it: an open meanwhile would count the coins twice, so it waits with a note.
    func testAfterACooperativeCloseTheOpenWaitsUntilLdkDropsTheClaimable() async {
        let service = await service()
        let closing = service.cancelledOpens.lightningSats(balances([coopCloseOutput(49_500)], total: 49_500))

        XCTAssertEqual(service.decide(wallet(lightningSats: closing), now: now), .none(.closedFundsSettling))
        XCTAssertNotNil(ChannelOpenPolicy.blockedNote(.closedFundsSettling, invoiceSecsLeft: 0))

        let settled = service.cancelledOpens.lightningSats(balances([], total: 0))
        guard case .offerOpen = service.decide(wallet(lightningSats: settled), now: now) else {
            return XCTFail("the open should be offered once LDK no longer counts the close output")
        }
    }

    /// LDK keeps counting a cancelled open's channel whose funding never appears; that amount is left out first,
    /// so it cannot hold every later open back.
    func testACancelledOpensPhantomDoesNotHoldTheOpenBack() async {
        let store = InMemoryChannelOpenStore()
        store.cancelledOpens = ["dead": "tx1"]
        let service = await service(store)
        let lightning = service.cancelledOpens.lightningSats(balances([phantom("dead", 50_000)], total: 50_000))

        XCTAssertEqual(lightning, 0)
        guard case .offerOpen = service.decide(wallet(lightningSats: lightning), now: now) else {
            return XCTFail("a cancelled open's phantom amount must not block the open")
        }
    }

    /// Home explains the wait, and AppState hands the rule the Lightning figure after the cancelled opens.
    func testHomeExplainsTheWaitAndAppStateWiresTheLightningFigure() {
        let card = HomeOnchainRows.card(.init(
            onchainBalanceSats: 50_000,
            spendableOnchainSats: 50_000,
            openDecision: .none(.closedFundsSettling)
        ))
        XCTAssertEqual(card?.openNote, ChannelOpenPolicy.blockedNote(.closedFundsSettling, invoiceSecsLeft: 0))
        XCTAssertEqual(card?.offersOpen, false)

        let appState = AppState(channelOpenStore: InMemoryChannelOpenStore())
        appState.lightningBalanceSats = 49_500
        XCTAssertEqual(ChannelOpenWallet(appState).lightningSats, 49_500)
    }

    // MARK: - On-chain sends

    private func assertHeldByAnUnfundedOpen(_ send: (AppState) async throws -> SendPaymentResult) async {
        let unfunded = PendingChannelOpen(startedAt: now, amountSats: 50_000)
        let appState = AppState(channelOpenStore: InMemoryChannelOpenStore(pendingOpen: unfunded))
        do {
            _ = try await send(appState)
            XCTFail("Expected the send to be refused")
        } catch {
            XCTAssertEqual(error.localizedDescription, PendingChannelOpen.spendLockedMessage)
        }
    }

    /// A saved open with no funding yet may still spend the coins, so the send is refused before it starts.
    func testAnUnfundedSavedOpenRefusesAnOnchainSend() async {
        await assertHeldByAnUnfundedOpen {
            try await SendPaymentExecutor.sendOnchain(
                address: "bc1q", effectiveSats: 1_000, price: 1, feeRateSatVb: nil, appState: $0
            )
        }
    }

    func testAnUnfundedSavedOpenRefusesSendAll() async {
        await assertHeldByAnUnfundedOpen {
            try await SendPaymentExecutor.sendAllOnchain(address: "bc1q", price: 1, feeRateSatVb: nil, appState: $0)
        }
    }

    // MARK: - Cancel

    /// The node took the cancel but its close never came: Cancel is offered again after a while, not only
    /// after a relaunch.
    func testACancelWhoseCloseNeverCameCanBeAskedAgain() async {
        let opener = FakeOpener()
        var open = PendingChannelOpen(startedAt: now, amountSats: 50_000, userChannelId: "u1", fundingTxid: "tx1")
        open.fundedAt = now
        let channel = ChannelSnapshot(ChannelDetailsFixture.channel(
            id: "u1", isReady: false, confirmations: 0, counterparty: peer, isOutbound: true, fundingTxid: "tx1"
        ))
        opener.syncEndedAt = now + ChannelOpenPolicy.fundingSightGraceSecs
            + TimeInterval(Constants.onchainWalletSyncTimeoutSecs)
        opener.channelsAfterSync = [channel]
        let service = ChannelOpenService(
            opener: opener, store: InMemoryChannelOpenStore(pendingOpen: open), feeRates: fees,
            makeChainServers: { _ in FakeChainServers(known: false) }, log: { _, _ in }
        )
        service.reconcile(listedChannels: [channel], lspPubkey: peer, now: now)

        let outcome = await service.cancel(chainURLs: ["https://chain.example/api"], now: now)
        XCTAssertEqual(outcome, .requested)
        XCTAssertFalse(service.canCancel)

        service.reconcile(listedChannels: [channel], lspPubkey: peer, now: now + ChannelOpenPolicy.cancelRetrySecs - 1)
        XCTAssertFalse(service.canCancel)
        service.reconcile(listedChannels: [channel], lspPubkey: peer, now: now + ChannelOpenPolicy.cancelRetrySecs)
        XCTAssertTrue(service.canCancel)
    }

    /// The channel went while the cancel looked: nothing was funded, so it says the provider ended the open
    /// rather than that the transaction reached the network.
    func testAChannelGoneDuringTheCancelIsTheProvidersRefusal() {
        XCTAssertEqual(ChannelOpenCancelOutcome(notCancelled: .channelGone), .channelGone)
        XCTAssertEqual(ChannelOpenCancelOutcome(notCancelled: .tooLate), .tooLate)
        XCTAssertEqual(ChannelOpenCancelOutcome(notCancelled: .unanswered), .failed)
        XCTAssertEqual(ChannelOpenCancelOutcome(notCancelled: .allowed), .failed)
        XCTAssertEqual(ChannelOpenCancelOutcome.channelGone.message, ChannelOpenStep.refusedMessage)
    }

    // MARK: - A cancelled open's funding

    /// Only a cancel with no channel left clears the saved funding; a cancelled open's funding the wallet has
    /// since listed comes back whenever nothing else is saved.
    func testTheSavedFundingAfterAStep() {
        let cancelled = ChannelOpenStep.cancelled
        XCTAssertNil(cancelled.savedFunding("tx1", channelsLeft: false, cancelledFundingSeen: nil))
        XCTAssertEqual(cancelled.savedFunding("tx1", channelsLeft: true, cancelledFundingSeen: nil), "tx1")
        XCTAssertEqual(cancelled.savedFunding("tx1", channelsLeft: false, cancelledFundingSeen: "tx1"), "tx1")
        for step: ChannelOpenStep in [.unrelated, .ready, .refused, .fundedClose, .released] {
            XCTAssertEqual(step.savedFunding("tx1", channelsLeft: false, cancelledFundingSeen: "tx9"), "tx1", "\(step)")
            XCTAssertEqual(step.savedFunding(nil, channelsLeft: false, cancelledFundingSeen: "tx9"), "tx9", "\(step)")
            XCTAssertNil(step.savedFunding(nil, channelsLeft: false, cancelledFundingSeen: nil), "\(step)")
        }
    }

    /// A commitment close of a cancelled open's channel finds the funding the ledger kept for it.
    func testTheLedgerKeepsACancelledOpensFunding() {
        let store = InMemoryChannelOpenStore()
        store.cancelledOpens = ["c1": "tx1"]
        let ledger = CancelledChannelOpens(store: store, opener: FakeOpener(), log: { _, _ in })

        XCTAssertEqual(ledger.fundingTxid(channelId: "c1"), "tx1")
        XCTAssertNil(ledger.fundingTxid(channelId: "c2"))
    }

    /// The wallet listing a cancelled open's funding means it reached the network: the ledger hands it back.
    func testAFundingSeenAfterTheCancelIsHandedBack() {
        let opener = FakeOpener()
        let store = InMemoryChannelOpenStore()
        store.cancelledOpens = ["c1": "tx1", "c2": "tx2"]
        let ledger = CancelledChannelOpens(store: store, opener: opener, log: { _, _ in })
        opener.listedTxids = ["tx1"]

        XCTAssertEqual(ledger.dropFundingsSeen(), ["tx1"])
        XCTAssertEqual(store.cancelledOpens, ["c2": "tx2"])
    }

    /// A reconcile hands AppState the funding of a cancelled open the wallet now lists.
    func testAReconcileHandsBackACancelledOpensFundingTheWalletLists() {
        let opener = FakeOpener()
        let store = InMemoryChannelOpenStore()
        store.cancelledOpens = ["c1": "tx1"]
        let service = ChannelOpenService(opener: opener, store: store, feeRates: fees, log: { _, _ in })

        service.reconcile(listedChannels: [], lspPubkey: peer, now: now)
        XCTAssertNil(service.cancelledFundingSeen)

        opener.listedTxids = ["tx1"]
        service.reconcile(listedChannels: [], lspPubkey: peer, now: now)
        XCTAssertEqual(service.cancelledFundingSeen, "tx1")
    }
}
