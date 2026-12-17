import LDKNode
import XCTest
@testable import StableChannels

@MainActor
final class ChannelOpenServiceTests: XCTestCase {
    private let lsp = LSPConfig(
        alias: "Test LSP",
        pubkey: "02" + String(repeating: "1", count: 64),
        address: "127.0.0.1:9735",
        token: nil
    )
    private let quote = ChannelOpenQuote(amountSats: 50_000, feeSats: 500)
    private let now = Date(timeIntervalSince1970: 3_000_000)

    private func service(
        _ opener: FakeOpener,
        store: InMemoryChannelOpenStore = InMemoryChannelOpenStore(),
        fees: RecommendedFees = RecommendedFees(fastestFee: 20, halfHourFee: 10, hourFee: 5, minimumFee: 1),
        log: @escaping (String, [String: Any]) -> Void = { _, _ in }
    ) -> ChannelOpenService {
        ChannelOpenService(opener: opener, store: store, feeRates: FixedFees(fees: fees), log: log)
    }

    private func lspChannel(_ id: String = "u1", ready: Bool = false) -> ChannelSnapshot {
        ChannelSnapshot(ChannelDetailsFixture.channel(
            id: id,
            isReady: ready,
            counterparty: lsp.pubkey,
            isOutbound: true
        ))
    }

    /// A node channel event as the app forwards it: a closed channel is no longer listed.
    private func handle(
        _ service: ChannelOpenService,
        _ kind: ChannelOpenEvent.Kind,
        id: String = "u1",
        known: Set<String> = []
    ) -> ChannelOpenStep {
        service.handle(
            kind,
            userChannelId: id,
            counterparty: lsp.pubkey,
            listedChannels: kind == .closed ? [] : [lspChannel(id, ready: kind == .ready)],
            knownChannelIds: known,
            lspPubkey: lsp.pubkey
        )
    }

    func testOfferOpenCallsTheNodeOnceAndStarts() async {
        let opener = FakeOpener()
        let service = service(opener)

        let outcome = await service.open(lsp: lsp, decision: .offerOpen(quote))

        XCTAssertEqual(outcome, .started(userChannelId: "u1"))
        XCTAssertEqual(opener.calls, [FakeOpener.Call(pubkey: lsp.pubkey, address: lsp.address)])
    }

    /// Saved before the node is asked, so a crash during the call still finds it at launch.
    func testTheOpenIsSavedBeforeTheNodeIsAsked() async {
        let opener = FakeOpener()
        let store = InMemoryChannelOpenStore()
        var savedAtCall: PendingChannelOpen?
        opener.duringCall = { savedAtCall = store.pendingOpen }
        let service = service(opener, store: store)

        _ = await service.open(lsp: lsp, decision: .offerOpen(quote), now: now)

        XCTAssertEqual(savedAtCall, PendingChannelOpen(startedAt: now, amountSats: 50_000))
        XCTAssertEqual(store.pendingOpen, PendingChannelOpen(startedAt: now, amountSats: 50_000, userChannelId: "u1"))
        XCTAssertEqual(service.pendingOpen, store.pendingOpen)
    }

    func testASavedOpenIsLoadedAtLaunch() {
        let saved = PendingChannelOpen(startedAt: now, amountSats: 50_000, userChannelId: "u1")
        let service = service(FakeOpener(), store: InMemoryChannelOpenStore(pendingOpen: saved))

        XCTAssertEqual(service.pendingOpen, saved)
    }

    func testASavedOpenRefusesASecondOne() async {
        let opener = FakeOpener()
        let saved = PendingChannelOpen(startedAt: now, amountSats: 50_000)
        let service = service(opener, store: InMemoryChannelOpenStore(pendingOpen: saved))

        let outcome = await service.open(lsp: lsp, decision: .offerOpen(quote))

        XCTAssertEqual(outcome, .notAllowed(.openPending))
        XCTAssertTrue(opener.calls.isEmpty)
    }

    func testConcurrentOpensCallTheNodeOnce() async {
        let opener = FakeOpener()
        opener.suspendOnCall = true
        let service = service(opener)

        let first = Task {
            await service.open(lsp: lsp, decision: .offerOpen(quote))
        }
        await opener.waitUntilEntered()

        let second = await service.open(lsp: lsp, decision: .offerOpen(quote))
        XCTAssertEqual(second, .notAllowed(.openPending))

        opener.release()
        let firstOutcome = await first.value
        XCTAssertEqual(firstOutcome, .started(userChannelId: "u1"))
        XCTAssertEqual(opener.calls.count, 1)
    }

    func testOtherDecisionsNeverCallTheNode() async {
        let opener = FakeOpener()
        let service = service(opener)

        let moveOutcome = await service.open(lsp: lsp, decision: .offerMove)
        let noFundsOutcome = await service.open(lsp: lsp, decision: .none(.noFunds))

        XCTAssertEqual(moveOutcome, .notAllowed(.channelExists))
        XCTAssertEqual(noFundsOutcome, .notAllowed(.noFunds))
        XCTAssertTrue(opener.calls.isEmpty)
        XCTAssertNil(service.pendingOpen)
    }

    func testAFailureBeforeFundingDropsTheSavedOpen() async {
        let opener = FakeOpener()
        opener.result = .failure(ChannelOpenFailure.insufficientFunds)
        let store = InMemoryChannelOpenStore()
        let service = service(opener, store: store)

        let outcome = await service.open(lsp: lsp, decision: .offerOpen(quote))

        XCTAssertEqual(outcome, .failed(.insufficientFunds))
        XCTAssertNil(store.pendingOpen)
        XCTAssertNil(service.pendingOpen)
    }

    /// The coins left the wallet once the funding was sent, whatever failed after that.
    func testAFailureAfterFundingKeepsTheSavedOpen() async {
        let opener = FakeOpener()
        opener.result = .failure(ChannelOpenFailure.lspUnreachable)
        let store = InMemoryChannelOpenStore()
        let service = service(opener, store: store)
        opener.duringCall = { _ = self.handle(service, .pending(fundingTxid: "tx1")) }

        let outcome = await service.open(lsp: lsp, decision: .offerOpen(quote))

        // Not "nothing was spent": the coins are in the opening channel.
        XCTAssertEqual(outcome, .failed(.refused(ChannelOpenFailure.fundedMessage)))
        XCTAssertEqual(
            ChannelOpenFailure.fundedMessage,
            "Your bitcoin is being used to open the account. Check Home for progress."
        )
        XCTAssertEqual(store.pendingOpen?.fundingTxid, "tx1")
        XCTAssertEqual(service.pendingOpen?.fundingTxid, "tx1")
    }

    /// A refusal that ends the open during the call is not brought back by the call's result.
    func testARefusalDuringTheCallIsNotUndone() async {
        let opener = FakeOpener()
        let store = InMemoryChannelOpenStore()
        let service = service(opener, store: store)
        opener.duringCall = { _ = self.handle(service, .closed) }

        let outcome = await service.open(lsp: lsp, decision: .offerOpen(quote))

        XCTAssertNil(store.pendingOpen)
        XCTAssertEqual(outcome, .failed(.refused(ChannelOpenStep.refusedMessage)))
    }

    func testUntypedErrorsUseTheWalletCopy() async {
        let opener = FakeOpener()
        let error = NodeError.ChannelCreationFailed(message: "")
        opener.result = .failure(error)
        let service = service(opener)

        let outcome = await service.open(lsp: lsp, decision: .offerOpen(quote))

        let expected = WalletErrorMessages.operation(error, fallback: ChannelOpenFailure.fallbackMessage)
        XCTAssertEqual(outcome, .failed(.refused(expected)))
    }

    func testEachOutcomeIsAudited() async {
        var events: [String] = []
        let opener = FakeOpener()
        let service = service(opener, log: { event, _ in events.append(event) })

        _ = await service.open(lsp: lsp, decision: .none(.noFunds))
        opener.result = .failure(ChannelOpenFailure.lspUnreachable)
        _ = await service.open(lsp: lsp, decision: .offerOpen(quote))
        opener.result = .success("u1")
        _ = await service.open(lsp: lsp, decision: .offerOpen(quote))

        XCTAssertEqual(events, ["CHANNEL_OPEN_REFUSED", "CHANNEL_OPEN_FAILED", "CHANNEL_OPEN_STARTED"])
    }

    func testEventsMoveTheSavedOpenThroughItsLife() {
        let store = InMemoryChannelOpenStore(pendingOpen: PendingChannelOpen(startedAt: now, amountSats: 50_000))
        let opener = FakeOpener()
        let service = service(opener, store: store)

        XCTAssertEqual(handle(service, .ready, id: "other"), .unrelated)
        guard case .save = handle(service, .pending(fundingTxid: "tx1")) else {
            return XCTFail("Expected the pending event to fund the open")
        }
        XCTAssertEqual(store.pendingOpen?.userChannelId, "u1")
        XCTAssertEqual(store.pendingOpen?.fundingTxid, "tx1")

        opener.listedTxids = ["tx1"]
        XCTAssertEqual(handle(service, .ready), .ready)
        XCTAssertNil(store.pendingOpen)
        XCTAssertNil(service.pendingOpen)
    }

    func testARefusalAndAFundedCloseBothEndTheSavedOpen() {
        let unfunded = InMemoryChannelOpenStore(
            pendingOpen: PendingChannelOpen(startedAt: now, amountSats: 50_000, userChannelId: "u1")
        )
        XCTAssertEqual(handle(service(FakeOpener(), store: unfunded), .closed), .refused)
        XCTAssertNil(unfunded.pendingOpen)

        let funded = InMemoryChannelOpenStore(
            pendingOpen: PendingChannelOpen(
                startedAt: now, amountSats: 50_000, userChannelId: "u1", fundingTxid: "tx1", fundedAt: now
            )
        )
        XCTAssertEqual(handle(service(FakeOpener(), store: funded), .closed), .fundedClose)
        XCTAssertNil(funded.pendingOpen)
    }

    /// The close of a channel the wallet already had keeps the open and stays a close of that channel.
    func testACloseOfAKnownChannelLeavesTheOpen() {
        let store = InMemoryChannelOpenStore(pendingOpen: PendingChannelOpen(startedAt: now, amountSats: 50_000))
        let service = service(FakeOpener(), store: store)

        XCTAssertEqual(handle(service, .closed, id: "old", known: ["old"]), .unrelated)
        XCTAssertNotNil(store.pendingOpen)
        XCTAssertEqual(handle(service, .closed, id: "u2", known: ["old"]), .refused)
        XCTAssertNil(store.pendingOpen)
    }

    /// The node's list adopts and ends an open whose events the app never saw.
    func testReconcileAdoptsAndEndsTheOpenFromTheNodesList() {
        let store = InMemoryChannelOpenStore(pendingOpen: PendingChannelOpen(startedAt: now, amountSats: 50_000))
        let opener = FakeOpener()
        let service = service(opener, store: store)

        service.reconcile(listedChannels: [lspChannel()], lspPubkey: lsp.pubkey)
        XCTAssertEqual(store.pendingOpen?.userChannelId, "u1")
        XCTAssertEqual(service.pendingOpen, store.pendingOpen)

        service.reconcile(listedChannels: [lspChannel(ready: true)], lspPubkey: lsp.pubkey, now: now)
        XCTAssertEqual(store.pendingOpen?.readyAt, now)

        opener.syncEndedAt = now + 1
        service.reconcile(listedChannels: [lspChannel(ready: true)], lspPubkey: lsp.pubkey)
        XCTAssertNil(store.pendingOpen)
        XCTAssertNil(service.pendingOpen)
    }

    /// After the ready the open is kept, with no Opening row, until the wallet lists its funding: until then the
    /// on-chain balance still holds the coins the funding spent, so the total and on-chain sends leave them out.
    func testAReadyChannelKeepsTheOpenUntilTheWalletListsTheFunding() {
        let opener = FakeOpener()
        let store = fundedStore()
        let service = service(opener, store: store)
        let ready = ChannelSnapshot(ChannelDetailsFixture.channel(
            id: "u1", isReady: true, counterparty: lsp.pubkey, isOutbound: true, fundingTxid: "tx1"
        ))

        guard case let .save(kept) = handle(service, .ready) else { return XCTFail("the open should be kept") }
        XCTAssertNotNil(kept.readyAt)
        XCTAssertEqual(store.pendingOpen, kept)
        XCTAssertEqual(store.pendingOpen?.locksOnchainSpend, true)
        XCTAssertNil(service.progress)
        service.reconcile(listedChannels: [ready], lspPubkey: lsp.pubkey)
        XCTAssertTrue(service.onchainHoldsFunding(listedChannels: [ready]))
        XCTAssertNotNil(store.pendingOpen)

        opener.listedTxids = ["tx1"]
        service.reconcile(listedChannels: [ready], lspPubkey: lsp.pubkey)
        XCTAssertNil(store.pendingOpen)
        XCTAssertFalse(service.onchainHoldsFunding(listedChannels: [ready]))
    }

    /// A stopped node lists no channels: that must not end a funded open as closed.
    func testAStoppedNodeNeverSettlesTheOpen() {
        let opener = FakeOpener()
        opener.isRunning = false
        let store = fundedStore()
        let service = service(opener, store: store)

        service.reconcile(listedChannels: [], lspPubkey: lsp.pubkey)

        XCTAssertEqual(store.pendingOpen?.fundingTxid, "tx1")
    }

    /// A close whose reason shows the channel was funded is a close, though the open never saw its funding.
    func testACloseWithEvidenceOfFundingIsAClose() {
        func close(_ reason: ClosureReason?) -> ChannelOpenStep {
            let store = InMemoryChannelOpenStore(
                pendingOpen: PendingChannelOpen(startedAt: now, amountSats: 50_000, userChannelId: "u1")
            )
            return service(FakeOpener(), store: store).handle(
                .closed, userChannelId: "u1", counterparty: lsp.pubkey, listedChannels: [], knownChannelIds: [],
                lspPubkey: lsp.pubkey, closeReason: reason
            )
        }
        XCTAssertEqual(close(.commitmentTxConfirmed), .fundedClose)
        XCTAssertEqual(close(.locallyInitiatedCooperativeClosure), .fundedClose)
        XCTAssertEqual(close(.counterpartyCoopClosedUnfundedChannel), .refused)
        XCTAssertEqual(close(.fundingTimedOut), .refused)
        XCTAssertEqual(close(nil), .refused)
    }

    /// The open is made with all that is spendable: coins that arrived while connecting were never reviewed.
    func testCoinsThatArriveWhileConnectingAreNotOpened() async {
        let opener = FakeOpener()
        opener.spendable = 60_000
        let store = InMemoryChannelOpenStore()
        let service = service(opener, store: store)

        let outcome = await service.open(lsp: lsp, decision: .offerOpen(quote))

        XCTAssertEqual(outcome, .failed(.insufficientFunds))
        XCTAssertEqual(opener.calls.count, 1)
        XCTAssertEqual(opener.openCalls, 0)
        XCTAssertNil(store.pendingOpen)
    }

    /// The deposit scan reads every payment, so it runs only when the open rule can use it.
    func testTheDepositScanRunsOnlyWithNoChannelAndNoOpen() {
        let opener = FakeOpener()
        let service = service(opener)

        service.reconcile(listedChannels: [lspChannel(ready: true)], lspPubkey: lsp.pubkey)
        XCTAssertEqual(opener.depositScans, 0)

        service.reconcile(listedChannels: [], lspPubkey: lsp.pubkey)
        XCTAssertEqual(opener.depositScans, 1)
    }

    /// The end of a refused or cancelled open is saved, so its close replayed after a relaunch is still known.
    func testTheEndedOpenOutlivesARelaunch() {
        let store = InMemoryChannelOpenStore(pendingOpen: PendingChannelOpen(
            startedAt: now, amountSats: 50_000, userChannelId: "u1"
        ))
        service(FakeOpener(), store: store).reconcile(listedChannels: [], lspPubkey: lsp.pubkey)
        XCTAssertNil(store.pendingOpen)

        let relaunched = service(FakeOpener(), store: store)

        XCTAssertEqual(
            handle(relaunched, .closed, id: "u1"),
            .endedEarlier(EndedOpen(userChannelId: "u1", wasCancelled: false))
        )
    }

    /// A stale unfunded open is dropped, but never while its call may still fund it.
    func testReconcileDropsAStaleOpenButNotOneInFlight() async {
        let opener = FakeOpener()
        let store = InMemoryChannelOpenStore()
        let service = service(opener, store: store)
        var keptDuringCall: PendingChannelOpen?
        opener.duringCall = { [lsp] in
            service.reconcile(listedChannels: [], lspPubkey: lsp.pubkey)
            keptDuringCall = store.pendingOpen
        }

        let outcome = await service.open(lsp: lsp, decision: .offerOpen(quote), now: now)

        XCTAssertEqual(outcome, .started(userChannelId: "u1"))
        XCTAssertEqual(keptDuringCall, PendingChannelOpen(startedAt: now, amountSats: 50_000))
        service.reconcile(listedChannels: [], lspPubkey: lsp.pubkey)
        XCTAssertNil(store.pendingOpen)
        XCTAssertNil(service.pendingOpen)
    }

    /// Fails closed: an unreadable open still holds a second open and on-chain sends, and is audited.
    func testAnUnreadableSavedOpenIsHeldAndAudited() async {
        var events: [String] = []
        let store = InMemoryChannelOpenStore()
        store.pendingOpenData = Data("{\"amountSats\":".utf8)
        let service = service(FakeOpener(), store: store, log: { event, _ in events.append(event) })

        XCTAssertEqual(service.pendingOpen, .unreadable)
        XCTAssertEqual(service.pendingOpen?.locksOnchainSpend, true)
        let outcome = await service.open(lsp: lsp, decision: .offerOpen(quote))
        XCTAssertEqual(outcome, .notAllowed(.openPending))
        XCTAssertEqual(events, ["CHANNEL_OPEN_UNREADABLE", "CHANNEL_OPEN_REFUSED"])
    }

    /// A reconcile ended the refused open before its close event was handled: the event is still a refusal.
    func testACloseAfterTheListEndedARefusedOpenIsARefusal() {
        let store = InMemoryChannelOpenStore(pendingOpen: PendingChannelOpen(
            startedAt: now,
            amountSats: 50_000,
            userChannelId: "u1"
        ))
        let service = service(FakeOpener(), store: store)

        service.reconcile(listedChannels: [], lspPubkey: lsp.pubkey)
        XCTAssertNil(store.pendingOpen)

        XCTAssertEqual(
            handle(service, .closed, id: "u1"),
            .endedEarlier(EndedOpen(userChannelId: "u1", wasCancelled: false))
        )
        XCTAssertEqual(handle(service, .closed, id: "u2"), .unrelated)
    }

    /// An unreadable open goes once a wallet sync after launch lists no channel still opening.
    func testAnUnreadableOpenIsReleasedAfterASyncSinceLaunch() {
        let opener = FakeOpener()
        let store = InMemoryChannelOpenStore()
        store.pendingOpenData = Data("{\"amountSats\":".utf8)
        let service = service(opener, store: store)

        opener.syncEndedAt = Date().addingTimeInterval(-60)
        service.reconcile(listedChannels: [], lspPubkey: lsp.pubkey)
        XCTAssertEqual(service.pendingOpen, .unreadable)

        opener.syncEndedAt = Date().addingTimeInterval(60)
        service.reconcile(listedChannels: [], lspPubkey: lsp.pubkey)
        XCTAssertNil(service.pendingOpen)
        XCTAssertNil(store.pendingOpenData)
    }

    /// A second invoice made before the first was paid can still open a channel after the first one closes,
    /// so the hold lasts until the invoice expires, whatever the node lists.
    func testTheInvoiceHoldLastsUntilItExpires() {
        let store = InMemoryChannelOpenStore()
        store.firstPaymentInvoiceAt = now
        let service = service(FakeOpener(), store: store)

        service.reconcile(listedChannels: [lspChannel(ready: true)], lspPubkey: lsp.pubkey)

        XCTAssertEqual(store.firstPaymentInvoiceAt, now)
        XCTAssertEqual(service.invoiceSecsLeft(now: now), UInt64(Constants.invoiceExpirySecs))
    }

    func testTheFirstPaymentInvoiceIsRemembered() {
        let store = InMemoryChannelOpenStore()
        let service = service(FakeOpener(), store: store)

        service.noteFirstPaymentInvoice(now: now)

        XCTAssertEqual(store.firstPaymentInvoiceAt, now)
        XCTAssertEqual(service.invoiceSecsLeft(now: now), UInt64(Constants.invoiceExpirySecs))
    }

    func testResetForgetsTheOpenAndTheInvoice() {
        let store = InMemoryChannelOpenStore(pendingOpen: PendingChannelOpen(startedAt: now, amountSats: 1))
        store.firstPaymentInvoiceAt = now
        let service = service(FakeOpener(), store: store)

        store.cancelledOpens = ["c1": "tx1"]
        store.endedOpen = EndedOpen(userChannelId: "u0", wasCancelled: true)

        service.reset()

        XCTAssertEqual(store.cancelledOpens, [:])
        XCTAssertNil(store.endedOpen)
        XCTAssertNil(store.pendingOpen)
        XCTAssertNil(store.firstPaymentInvoiceAt)
        XCTAssertNil(service.pendingOpen)
    }

    /// The fee is quoted at the six-block rate for the coins the balance is made of.
    func testTheFeeIsQuotedFromTheSixBlockRate() async {
        let service = service(FakeOpener())

        let fee = await service.feeSats(balanceSats: 50_000, depositsNewestFirst: [30_000, 30_000])

        XCTAssertEqual(fee, 5 * 190)
    }

    func testTheUserDefaultsStoreRoundTrips() throws {
        let suite = "ChannelOpenServiceTests-\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let store = UserDefaultsChannelOpenStore(defaults: defaults)
        let saved = PendingChannelOpen(startedAt: now, amountSats: 50_000, userChannelId: "u1", fundingTxid: "tx1")

        let data = try JSONEncoder().encode(saved)

        store.pendingOpenData = data
        store.firstPaymentInvoiceAt = now

        let reloaded = UserDefaultsChannelOpenStore(defaults: defaults)
        XCTAssertEqual(reloaded.pendingOpenData, data)
        XCTAssertEqual(reloaded.firstPaymentInvoiceAt, now)

        reloaded.pendingOpenData = nil
        reloaded.firstPaymentInvoiceAt = nil
        XCTAssertNil(UserDefaultsChannelOpenStore(defaults: defaults).pendingOpenData)
        XCTAssertNil(UserDefaultsChannelOpenStore(defaults: defaults).firstPaymentInvoiceAt)

        let ended = EndedOpen(userChannelId: "u1", wasCancelled: true)
        reloaded.cancelledOpens = ["c1": "tx1"]
        reloaded.endedOpen = ended
        XCTAssertEqual(UserDefaultsChannelOpenStore(defaults: defaults).cancelledOpens, ["c1": "tx1"])
        XCTAssertEqual(UserDefaultsChannelOpenStore(defaults: defaults).endedOpen, ended)
        reloaded.endedOpen = nil
        XCTAssertNil(UserDefaultsChannelOpenStore(defaults: defaults).endedOpen)
    }

    /// Until the funded open's channel is ready, the wallet may still list the coins it spent.
    func testAFundedOpenRefusesOnchainSends() async {
        let funded = PendingChannelOpen(startedAt: now, amountSats: 50_000, userChannelId: "u1", fundingTxid: "tx1")
        let appState = AppState(channelOpenStore: InMemoryChannelOpenStore(pendingOpen: funded))

        for send in [
            { try await SendPaymentExecutor.sendAllOnchain(
                address: "bc1q",
                price: 1,
                feeRateSatVb: nil,
                appState: appState
            ) },
            {
                try await SendPaymentExecutor.sendOnchain(
                    address: "bc1q", effectiveSats: 1_000, price: 1, feeRateSatVb: nil, appState: appState
                )
            }
        ] {
            do {
                _ = try await send()
                XCTFail("Expected the send to be refused")
            } catch {
                XCTAssertEqual(error.localizedDescription, PendingChannelOpen.spendLockedMessage)
            }
        }
    }

    /// Receive sees a saved open as an opening account, so it never hands out a JIT invoice.
    func testASavedOpenMakesTheAccountOpening() {
        let saved = PendingChannelOpen(startedAt: now, amountSats: 50_000)
        let appState = AppState(channelOpenStore: InMemoryChannelOpenStore(pendingOpen: saved))

        XCTAssertTrue(appState.isOpeningChannel)
        XCTAssertEqual(appState.channelPresence, .opening)
    }

    /// The node adapter turns the LDK errors the use case acts on into `ChannelOpenFailure`.
    func testTheAdapterTypesTheLdkErrorsItCanActOn() {
        XCTAssertEqual(ChannelOpenFailure(NodeError.InsufficientFunds(message: "")), .insufficientFunds)
        XCTAssertEqual(ChannelOpenFailure(NodeError.ConnectionFailed(message: "")), .lspUnreachable)
        XCTAssertNil(ChannelOpenFailure(NodeError.ChannelCreationFailed(message: "")))
    }

    // MARK: - Home and the confirm sheet

    private func wallet(
        presence: ChannelPresence = .none,
        isOnchainSendInFlight: Bool = false,
        total: UInt64 = 50_000,
        spendable: UInt64 = 50_000
    ) -> ChannelOpenWallet {
        ChannelOpenWallet(
            presence: presence,
            isChannelClosing: false,
            isMovePending: false,
            isOnchainSendInFlight: isOnchainSendInFlight,
            totalOnchainSats: total,
            spendableOnchainSats: spendable
        )
    }

    /// The wallet's state comes from the caller; the saved open, the invoice and the fee from the service.
    func testTheRuleReadsTheOpensOwnState() async {
        let opener = FakeOpener()
        opener.deposits = [50_000]
        let store = InMemoryChannelOpenStore()
        let service = service(opener, store: store)

        XCTAssertEqual(service.decide(wallet(), now: now), .none(.noFeeEstimate))
        await service.refreshFee(balanceSats: 50_000)
        // One input at the six-block rate of 5 sat/vB: (54 + 68) * 5.
        XCTAssertEqual(
            service.decide(wallet(), now: now),
            .offerOpen(ChannelOpenQuote(amountSats: 50_000, feeSats: 610))
        )
        XCTAssertEqual(service.decide(wallet(isOnchainSendInFlight: true), now: now), .none(.onchainSendInFlight))
        XCTAssertEqual(service.decide(wallet(spendable: 40_000), now: now), .none(.depositConfirming))

        service.noteFirstPaymentInvoice(now: now)
        XCTAssertEqual(service.decide(wallet(), now: now), .none(.invoiceLive))

        store.firstPaymentInvoiceAt = nil
        let opened = await service.open(lsp: lsp, decision: service.decide(wallet(), now: now), now: now)
        XCTAssertEqual(opened, .started(userChannelId: "u1"))
        XCTAssertEqual(service.decide(wallet(), now: now), .none(.openPending))
    }

    /// The fee counts the coins the balance is made of, read from the node.
    func testTheFeeCountsTheDepositsAsInputs() async {
        let opener = FakeOpener()
        opener.deposits = [20_000, 20_000, 20_000, 20_000]
        let service = service(opener)

        await service.refreshFee(balanceSats: 50_000)

        XCTAssertEqual(service.quotedFeeSats, ChannelOpenFee.estimateSats(rateSatVb: 5, inputs: 3))
    }

    func testAnUnreadableDepositHistoryClearsThePreviousFeeQuote() async {
        let opener = FakeOpener()
        opener.deposits = [50_000]
        let service = service(opener)
        await service.refreshFee(balanceSats: 50_000)
        XCTAssertNotNil(service.quotedFeeSats)

        opener.depositHistoryError = LdkPaymentHistory.ReadError.pageLimitExceeded
        await service.refreshFee(balanceSats: 50_000)

        XCTAssertNil(service.quotedFeeSats)
        XCTAssertEqual(service.decide(wallet(), now: now), .none(.noFeeEstimate))
    }

    private func fundedStore() -> InMemoryChannelOpenStore {
        InMemoryChannelOpenStore(pendingOpen: PendingChannelOpen(
            startedAt: now,
            amountSats: 50_000,
            userChannelId: "u1",
            fundingTxid: "tx1",
            fundedAt: now
        ))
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

    /// One reconcile reads the wallet for the open's funding once: each read scans every payment.
    func testAReconcileReadsTheWalletForTheFundingOnce() {
        let opener = FakeOpener()
        let service = service(opener, store: fundedStore())

        service.reconcile(listedChannels: [fundingChannel(confirmations: 1)], lspPubkey: lsp.pubkey)

        XCTAssertEqual(opener.listsOnchainTxCalls, 1)
    }

    func testAnUnreadableFundingHistoryKeepsTheOpenAndDisablesCancel() {
        let opener = FakeOpener()
        let store = fundedStore()
        let service = service(opener, store: store)
        let saved = store.pendingOpen
        opener.listsOnchainTxError = LdkPaymentHistory.ReadError.pageLimitExceeded

        service.reconcile(listedChannels: [], lspPubkey: lsp.pubkey)

        XCTAssertEqual(store.pendingOpen, saved)
        XCTAssertFalse(service.canCancel)
        XCTAssertTrue(opener.closeCalls.isEmpty)
    }

    func testAnUnreadableHistoryDoesNotRestoreCancelledFundingToTheBalance() {
        let opener = FakeOpener()
        let store = InMemoryChannelOpenStore()
        store.cancelledOpens = ["channel": "funding"]
        opener.listsOnchainTxError = LdkPaymentHistory.ReadError.repeatedPageToken
        let cancelled = CancelledChannelOpens(store: store, opener: opener, log: { _, _ in })

        XCTAssertEqual(cancelled.dropFundingsSeen(), [])
        XCTAssertEqual(store.cancelledOpens, ["channel": "funding"])
    }

    /// Home shows the open with its funding's confirmations, and offers no cancel while it may be out there.
    func testProgressShowsTheFundingConfirmations() {
        let opener = FakeOpener()
        let service = service(opener, store: fundedStore())

        service.reconcile(listedChannels: [fundingChannel(confirmations: 1)], lspPubkey: lsp.pubkey)

        XCTAssertEqual(service.progress, ChannelOpenProgress(
            amountSats: 50_000,
            fundingTxid: "tx1",
            confirmations: 1,
            requiredConfirmations: 1,
            canCancel: false
        ))
    }

    func testNoProgressWithoutASavedOpen() {
        let service = service(FakeOpener())
        service.reconcile(listedChannels: [fundingChannel()], lspPubkey: lsp.pubkey)
        XCTAssertNil(service.progress)
    }

    /// The total adds the on-chain balance back only once the wallet lists the funding: before that it
    /// still holds the coins the funding spent.
    func testOnchainHoldsTheFundingUntilTheWalletListsIt() {
        let opener = FakeOpener()
        let service = service(opener, store: fundedStore())
        XCTAssertTrue(service.onchainHoldsFunding(listedChannels: [fundingChannel()]))

        service.reconcile(listedChannels: [fundingChannel(confirmations: 1)], lspPubkey: lsp.pubkey)
        XCTAssertTrue(service.onchainHoldsFunding(listedChannels: [fundingChannel()]))

        opener.listedTxids = ["tx1"]
        service.reconcile(listedChannels: [fundingChannel(confirmations: 1)], lspPubkey: lsp.pubkey)
        XCTAssertFalse(service.onchainHoldsFunding(listedChannels: [fundingChannel()]))

        let unreadable = InMemoryChannelOpenStore()
        unreadable.pendingOpenData = Data("{".utf8)
        let held = self.service(opener, store: unreadable)
        held.reconcile(listedChannels: [], lspPubkey: lsp.pubkey)
        XCTAssertTrue(held.onchainHoldsFunding(listedChannels: []))
        XCTAssertFalse(self.service(opener).onchainHoldsFunding(listedChannels: [fundingChannel()]))
    }

    /// A deposit while the open's funding is still in the wallet stays out of the total, and counts beside
    /// the channel once the node lists it.
    func testTheTotalHoldsADepositBackUntilTheOpensChannelIsListed() {
        let lightning: UInt64 = 49_000
        let deposit: UInt64 = 20_000
        let held = BalanceCalculator.ChannelState(hasReadyChannel: false, hasAnyChannel: true, isOpeningChannel: true)
        let listed = BalanceCalculator.ChannelState(
            hasReadyChannel: false,
            hasAnyChannel: true,
            isOpeningChannel: false
        )

        XCTAssertEqual(
            BalanceCalculator.calculateTotalBalance(lightning: lightning, onchain: deposit, channelState: held),
            49_000
        )
        XCTAssertEqual(
            BalanceCalculator.calculateTotalBalance(lightning: lightning, onchain: deposit, channelState: listed),
            69_000
        )
    }

    /// The sheet estimates the fee again when it opens.
    func testOpeningTheSheetRefreshesTheQuote() async {
        var refreshed = 0
        let model = ChannelOpenSheetModel(actions: .init(
            decision: { .none(.noFeeEstimate) },
            refreshQuote: { refreshed += 1 },
            requiresAuth: { false },
            authenticate: { _ in true },
            authError: { nil },
            open: { _ in .started(userChannelId: "u1") }
        ))
        await model.load()
        XCTAssertEqual(refreshed, 1)
    }

    func testCancelOutcomesExplainThemselves() {
        XCTAssertNil(ChannelOpenCancelOutcome.requested.message)
        XCTAssertEqual(
            ChannelOpenCancelOutcome.tooLate.message,
            "We can’t cancel opening right now. Check Home for the latest status."
        )
        XCTAssertEqual(
            ChannelOpenCancelOutcome.failed.message,
            "Opening could not be cancelled right now. Try again later."
        )
    }

    /// A stopped node skips reconcile, so no confirmations are read; nothing is offered until it runs.
    func testNothingIsOfferedWhileTheNodeIsStopped() async {
        let opener = FakeOpener()
        opener.isRunning = false
        let service = service(opener)
        await service.refreshFee(balanceSats: 50_000)
        let wallet = ChannelOpenWallet(
            presence: .none, isChannelClosing: false, isMovePending: false, isOnchainSendInFlight: false,
            totalOnchainSats: 50_000, spendableOnchainSats: 50_000
        )

        service.reconcile(listedChannels: [], lspPubkey: lsp.pubkey)

        XCTAssertEqual(service.decide(wallet, now: now), .none(.nodeStopped))
    }

    /// Each reconcile reads the newest deposit's confirmations from the node for the open rule.
    func testTheOpenWaitsForThreeDepositConfirmations() async {
        let opener = FakeOpener()
        opener.depositConfirmations = 2
        let service = service(opener)
        await service.refreshFee(balanceSats: 50_000)
        let wallet = ChannelOpenWallet(
            presence: .none, isChannelClosing: false, isMovePending: false, isOnchainSendInFlight: false,
            totalOnchainSats: 50_000, spendableOnchainSats: 50_000
        )

        service.reconcile(listedChannels: [], lspPubkey: lsp.pubkey)
        XCTAssertEqual(service.decide(wallet, now: now), .none(.depositSettling))

        opener.depositConfirmations = 3
        service.reconcile(listedChannels: [], lspPubkey: lsp.pubkey)
        guard case .offerOpen = service.decide(wallet, now: now) else {
            return XCTFail("three confirmations should offer the open")
        }
    }

    /// AppState hands the rule the on-chain send it is still waiting on.
    func testAppStateWiresTheSendInFlight() {
        let appState = AppState(channelOpenStore: InMemoryChannelOpenStore())
        appState.onchainBalanceSats = 50_000
        appState.spendableOnchainSats = 50_000
        appState.pendingOutboundSend = BalanceCalculator.PendingOutboundSend(amountSats: 1_000, txids: ["s1"])

        XCTAssertEqual(appState.channelOpenService.decide(ChannelOpenWallet(appState)), .none(.onchainSendInFlight))
    }
}

/// The node's channel events as AppState forwards them to the saved open.
@MainActor
final class ChannelOpenEventRoutingTests: XCTestCase {
    private let lsp = LSPService().activeLSP.pubkey

    private class RoutingNodeService: NodeService {
        var historyUnavailable = false

        override func listsOnchainTx(_: String) throws -> Bool {
            if historyUnavailable { throw LdkPaymentHistory.ReadError.repeatedPageToken }
            return false
        }
    }

    private var dataDir: URL!
    private var database: DatabaseService!

    override func setUpWithError() throws {
        dataDir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        database = try DatabaseService(dataDir: dataDir)
    }

    override func tearDownWithError() throws {
        database = nil
        try? FileManager.default.removeItem(at: dataDir)
    }

    private func state(store: InMemoryChannelOpenStore) -> AppState {
        let state = AppState(nodeService: RoutingNodeService(), channelOpenStore: store)
        state.databaseService = database
        return state
    }

    private func appState(_ open: PendingChannelOpen) -> (AppState, InMemoryChannelOpenStore) {
        let store = InMemoryChannelOpenStore(pendingOpen: open)
        return (state(store: store), store)
    }

    func testConfirmedCloseWithUnreadableHistorySettlesOnlyTheSavedChannel() {
        let node = RoutingNodeService()
        node.historyUnavailable = true
        let open = PendingChannelOpen(
            startedAt: Date(), amountSats: 50_000, userChannelId: "u1", fundingTxid: "tx1",
            cancelRequested: true, cancelChannelId: "c1"
        )
        let store = InMemoryChannelOpenStore(pendingOpen: open)
        let state = AppState(nodeService: node, channelOpenStore: store)
        state.databaseService = database

        func close(_ id: String, _ uid: String, _ reason: ClosureReason) -> Bool {
            let token = EventAckToken()
            state.handleEvent(
                .channelClosed(channelId: id, userChannelId: uid, counterpartyNodeId: lsp, reason: reason),
                ackToken: token
            )
            return token.shouldAck
        }
        XCTAssertTrue(close("other", "u2", .commitmentTxConfirmed))
        XCTAssertEqual(store.pendingOpen, open)
        XCTAssertTrue(close("c1", "u1", .commitmentTxConfirmed))
        XCTAssertNil(store.pendingOpen)
        XCTAssertTrue(store.cancelledOpens.isEmpty)
    }

    func testCancelledOpenRetriesCooperativeCloseWhenHistoryReturns() {
        let node = RoutingNodeService()
        node.historyUnavailable = true
        let open = PendingChannelOpen(
            startedAt: Date(), amountSats: 50_000, userChannelId: "u1", fundingTxid: "tx1",
            cancelRequested: true, cancelChannelId: "c1"
        )
        let store = InMemoryChannelOpenStore(pendingOpen: open)
        let state = AppState(nodeService: node, channelOpenStore: store)
        state.databaseService = database
        let event = Event.channelClosed(
            channelId: "c1", userChannelId: "u1", counterpartyNodeId: lsp, reason: .locallyInitiatedCooperativeClosure
        )

        let first = EventAckToken()
        state.handleEvent(event, ackToken: first)
        XCTAssertFalse(first.shouldAck)
        XCTAssertEqual(store.pendingOpen, open)
        XCTAssertTrue(store.cancelledOpens.isEmpty)

        node.historyUnavailable = false
        let retry = EventAckToken()
        state.handleEvent(event, ackToken: retry)
        XCTAssertTrue(retry.shouldAck)
        XCTAssertNil(store.pendingOpen)
        XCTAssertEqual(store.cancelledOpens["c1"], "tx1")
    }

    /// The ready comes before the wallet lists the funding, which it still counts: the open is kept, its row
    /// goes, and the total does not add those coins to the channel's.
    func testPendingFundsTheSavedOpenAndReadyKeepsItUntilTheWalletListsTheFunding() {
        let (appState, store) = appState(PendingChannelOpen(startedAt: Date(), amountSats: 50_000, userChannelId: "u1"))
        defer { appState.fundingTxid = nil }

        appState.handleEvent(.channelPending(
            channelId: "c1",
            userChannelId: "u1",
            formerTemporaryChannelId: "t1",
            counterpartyNodeId: lsp,
            fundingTxo: OutPoint(txid: "tx1", vout: 0)
        ))
        XCTAssertEqual(store.pendingOpen?.fundingTxid, "tx1")

        appState.handleEvent(.channelReady(
            channelId: "c1",
            userChannelId: "u1",
            counterpartyNodeId: lsp,
            fundingTxo: nil
        ))
        XCTAssertNotNil(store.pendingOpen?.readyAt)
        XCTAssertNil(appState.channelOpenService.progress)
        appState.hasReadyChannel = true
        appState.lightningBalanceSats = 49_500
        appState.onchainBalanceSats = 50_000
        XCTAssertEqual(appState.totalBalanceSats, 49_500)
    }

    /// A close whose reason shows a funded channel goes through the close path, not the refusal's message.
    func testACloseWithEvidenceOfFundingIsNotARefusal() {
        let (appState, store) = appState(PendingChannelOpen(startedAt: Date(), amountSats: 50_000, userChannelId: "u1"))

        appState.handleEvent(.channelClosed(
            channelId: "c1",
            userChannelId: "u1",
            counterpartyNodeId: lsp,
            reason: .commitmentTxConfirmed
        ))

        XCTAssertNil(store.pendingOpen)
        XCTAssertNotEqual(appState.statusMessage, ChannelOpenStep.refusedMessage)
    }

    /// A commitment on chain closes a cancelled open whose funding the wallet does not list yet: a close, not
    /// the cancel's message.
    func testACommitmentOnChainIsNotACancel() {
        var open = PendingChannelOpen(startedAt: Date(), amountSats: 50_000, userChannelId: "u1", fundingTxid: "tx1")
        open.cancelRequested = true
        let (appState, store) = appState(open)

        appState.handleEvent(.channelClosed(
            channelId: "c1",
            userChannelId: "u1",
            counterpartyNodeId: lsp,
            reason: .commitmentTxConfirmed
        ))

        XCTAssertNil(store.pendingOpen)
        XCTAssertNotEqual(appState.statusMessage, ChannelOpenStep.cancelledMessage)
    }

    /// The node's list ended the cancel and reset the stable channel first: its close still clears the funding.
    func testTheCloseOfACancelTheListEndedClearsTheFunding() {
        let store = InMemoryChannelOpenStore()
        store.endedOpen = EndedOpen(userChannelId: "u1", wasCancelled: true)
        let appState = state(store: store)
        appState.fundingTxid = "tx1"
        defer { appState.fundingTxid = nil }

        appState.handleEvent(.channelClosed(channelId: "c1", userChannelId: "u1", counterpartyNodeId: lsp, reason: nil))

        XCTAssertEqual(appState.statusMessage, ChannelOpenStep.cancelledMessage)
        XCTAssertNil(appState.fundingTxid)
    }

    func testARefusalEndsTheOpenWithoutAClose() {
        let (appState, store) = appState(PendingChannelOpen(startedAt: Date(), amountSats: 50_000, userChannelId: "u1"))

        appState.handleEvent(.channelClosed(channelId: "c1", userChannelId: "u1", counterpartyNodeId: lsp, reason: nil))

        XCTAssertNil(store.pendingOpen)
        XCTAssertEqual(appState.statusMessage, ChannelOpenStep.refusedMessage)
    }

    /// A channel with a row or a close record is recorded; a read that fails counts as recorded, so a real
    /// close is never taken for an open's refusal.
    func testRecordedIdsCountAReadErrorAsRecorded() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let db = try DatabaseService(dataDir: dir)
        try db.channelRepo.saveChannel(channelId: "c0", userChannelId: "old", expectedUSD: 0, backingSats: 0, note: nil)

        XCTAssertEqual(db.channelRepo.recordedIds("old"), ["old"])
        XCTAssertEqual(db.channelRepo.recordedIds("new"), [])

        try db.rawSQL.execute("DROP TABLE channels", params: [])
        XCTAssertEqual(db.channelRepo.recordedIds("new"), ["new"])
    }

    /// Starting an open saves it before any channel exists: the total must not switch to Lightning, which then
    /// holds only what closed channels left.
    func testTheTotalKeepsTheNoChannelRuleBeforeTheNewChannelExists() {
        let appState = AppState(channelOpenStore: InMemoryChannelOpenStore(
            pendingOpen: PendingChannelOpen(startedAt: Date(), amountSats: 50_000)
        ))
        appState.hasReadyChannel = false
        appState.isChannelClosing = false
        appState.onchainBalanceSats = 50_000
        appState.lightningBalanceSats = 8_000

        XCTAssertEqual(appState.totalBalanceSats, 50_000)
    }

    /// The close of a channel the wallet has a row for is that channel's, even with the open's id unknown.
    func testACloseOfARecordedChannelIsNotTheOpensRefusal() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let (appState, store) = appState(PendingChannelOpen(startedAt: Date(), amountSats: 50_000))
        appState.databaseService = try DatabaseService(dataDir: dir)
        try appState.databaseService?.channelRepo.saveChannel(
            channelId: "c0",
            userChannelId: "old",
            expectedUSD: 0,
            backingSats: 0,
            note: nil
        )

        appState.handleEvent(.channelClosed(
            channelId: "c0",
            userChannelId: "old",
            counterpartyNodeId: lsp,
            reason: nil
        ))

        XCTAssertNotNil(store.pendingOpen)
        XCTAssertNotEqual(appState.statusMessage, ChannelOpenStep.refusedMessage)
    }
}
