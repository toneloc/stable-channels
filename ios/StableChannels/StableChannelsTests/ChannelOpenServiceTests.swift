import LDKNode
import XCTest
@testable import StableChannels

@MainActor
private final class FakeOpener: ChannelOpening {
    struct Call: Equatable {
        let pubkey: String
        let address: String
    }

    var calls: [Call] = []
    var result: Result<String, Error> = .success("u1")
    var suspendOnCall = false
    /// Runs inside the call, as an event the node delivers before the call returns.
    var duringCall: (() -> Void)?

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

    func connectAndOpenChannelWithAll(pubkey: String, address: String) async throws -> String {
        calls.append(Call(pubkey: pubkey, address: address))
        duringCall?()
        if suspendOnCall {
            await withCheckedContinuation { (continuation: CheckedContinuation<Void, Never>) in
                gate = continuation
                entered?.resume()
                entered = nil
            }
        }
        return try result.get()
    }

    var listedTxids: Set<String> = []
    var syncEndedAt: Date?
    var deposits: [UInt64] = []
    var closeCalls: [String] = []
    var closeError: Error?

    func listsOnchainTx(_ txid: String) -> Bool {
        listedTxids.contains(txid)
    }

    func lastOnchainSyncEndedAt() -> Date? {
        syncEndedAt
    }

    func depositSatsNewestFirst() -> [UInt64] {
        deposits
    }

    var depositConfirmations: Int?

    func newestDepositConfirmations() -> Int? {
        depositConfirmations
    }

    func closeChannel(userChannelId: String, counterpartyNodeId _: String) throws {
        closeCalls.append(userChannelId)
        if let closeError { throw closeError }
    }
}

/// The saved open and the first-payment invoice marker, kept in memory.
final class InMemoryChannelOpenStore: ChannelOpenStore {
    var pendingOpenData: Data?
    var firstPaymentInvoiceAt: Date?

    /// The saved open as written.
    var pendingOpen: PendingChannelOpen? {
        pendingOpenData.flatMap { try? JSONDecoder().decode(PendingChannelOpen.self, from: $0) }
    }

    init(pendingOpen: PendingChannelOpen? = nil) {
        pendingOpenData = pendingOpen.flatMap { try? JSONEncoder().encode($0) }
    }
}

private struct FixedFees: RecommendedFeesProviding {
    let fees: RecommendedFees

    func recommendedFees() async -> RecommendedFees {
        fees
    }
}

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
            "Your account is being opened. Your bitcoin is in the opening channel."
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
        let service = service(FakeOpener(), store: store)

        XCTAssertEqual(handle(service, .ready, id: "other"), .unrelated)
        guard case .save = handle(service, .pending(fundingTxid: "tx1")) else {
            return XCTFail("Expected the pending event to fund the open")
        }
        XCTAssertEqual(store.pendingOpen?.userChannelId, "u1")
        XCTAssertEqual(store.pendingOpen?.fundingTxid, "tx1")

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
        let service = service(FakeOpener(), store: store)

        service.reconcile(listedChannels: [lspChannel()], lspPubkey: lsp.pubkey)
        XCTAssertEqual(store.pendingOpen?.userChannelId, "u1")
        XCTAssertEqual(service.pendingOpen, store.pendingOpen)

        service.reconcile(listedChannels: [lspChannel(ready: true)], lspPubkey: lsp.pubkey)
        XCTAssertNil(store.pendingOpen)
        XCTAssertNil(service.pendingOpen)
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

        service.reset()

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

    private func fundedStore() -> InMemoryChannelOpenStore {
        InMemoryChannelOpenStore(pendingOpen: PendingChannelOpen(
            startedAt: now,
            amountSats: 50_000,
            userChannelId: "u1",
            fundingTxid: "tx1",
            fundedAt: now
        ))
    }

    private var syncAfterTheFunding: Date {
        now + ChannelOpenPolicy.fundingSightGraceSecs + TimeInterval(Constants.onchainWalletSyncTimeoutSecs)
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

    /// A funding a later sync did not find is cancelled by closing its channel, once; the close ends it.
    func testAnUnseenFundingCanBeCancelledOnce() {
        let opener = FakeOpener()
        opener.syncEndedAt = syncAfterTheFunding
        let store = fundedStore()
        let service = service(opener, store: store)

        service.reconcile(listedChannels: [fundingChannel()], lspPubkey: lsp.pubkey)
        XCTAssertTrue(service.canCancel)
        XCTAssertEqual(service.progress?.canCancel, true)

        XCTAssertEqual(service.cancel(), .requested)
        XCTAssertEqual(opener.closeCalls, ["u1"])
        XCTAssertEqual(store.pendingOpen?.cancelRequested, true)
        XCTAssertEqual(store.pendingOpen?.fundingTxid, "tx1")
        XCTAssertFalse(service.canCancel)

        XCTAssertEqual(service.cancel(), .tooLate)
        XCTAssertEqual(opener.closeCalls, ["u1"])

        XCTAssertEqual(handle(service, .closed), .cancelled)
        XCTAssertNil(store.pendingOpen)
    }

    /// A sight read for one open never offers Cancel for the next before the node is read again.
    func testANewOpenIsNotCancellableOnTheLastOnesSight() async {
        let opener = FakeOpener()
        opener.syncEndedAt = syncAfterTheFunding
        let service = service(opener, store: fundedStore())
        service.reconcile(listedChannels: [fundingChannel()], lspPubkey: lsp.pubkey)
        XCTAssertEqual(service.cancel(), .requested)
        XCTAssertEqual(handle(service, .closed), .cancelled)

        opener.result = .success("u2")
        _ = await service.open(lsp: lsp, decision: .offerOpen(quote), now: now)
        _ = handle(service, .pending(fundingTxid: "tx2"), id: "u2")

        XCTAssertEqual(service.pendingOpen?.fundingTxid, "tx2")
        XCTAssertFalse(service.canCancel)
    }

    func testAFundingOnTheNetworkOrNotYetCheckedIsNotCancelled() {
        let opener = FakeOpener()
        let service = service(opener, store: fundedStore())

        service.reconcile(listedChannels: [fundingChannel()], lspPubkey: lsp.pubkey)
        XCTAssertFalse(service.canCancel)
        XCTAssertEqual(service.cancel(), .tooLate)

        opener.syncEndedAt = syncAfterTheFunding
        opener.listedTxids = ["tx1"]
        service.reconcile(listedChannels: [fundingChannel()], lspPubkey: lsp.pubkey)
        XCTAssertFalse(service.canCancel)
        XCTAssertEqual(service.cancel(), .tooLate)
        XCTAssertEqual(opener.closeCalls, [])
    }

    /// The node did not close the channel, so the open goes on and can be cancelled again.
    func testAFailedCloseLeavesTheOpenCancellable() {
        let opener = FakeOpener()
        opener.syncEndedAt = syncAfterTheFunding
        opener.closeError = NodeServiceError.notRunning
        let store = fundedStore()
        let service = service(opener, store: store)
        service.reconcile(listedChannels: [fundingChannel()], lspPubkey: lsp.pubkey)

        XCTAssertEqual(service.cancel(), .failed)

        XCTAssertEqual(store.pendingOpen?.cancelRequested, false)
        XCTAssertTrue(service.canCancel)
    }

    /// The funding can reach the wallet after Cancel was offered: the cancel reads it again and refuses.
    func testCancelReadsTheFundingAgainBeforeClosing() {
        let opener = FakeOpener()
        opener.syncEndedAt = syncAfterTheFunding
        let store = fundedStore()
        let service = service(opener, store: store)
        service.reconcile(listedChannels: [fundingChannel()], lspPubkey: lsp.pubkey)
        XCTAssertTrue(service.canCancel)

        opener.listedTxids = ["tx1"]

        XCTAssertEqual(service.cancel(), .tooLate)
        XCTAssertEqual(opener.closeCalls, [])
        XCTAssertEqual(store.pendingOpen?.cancelRequested, false)
    }

    /// A cancel saved before a relaunch can be asked again; a failed retry keeps it saved.
    func testACancelFromBeforeARelaunchCanBeAskedAgain() {
        let opener = FakeOpener()
        opener.syncEndedAt = syncAfterTheFunding
        var open = PendingChannelOpen(
            startedAt: now,
            amountSats: 50_000,
            userChannelId: "u1",
            fundingTxid: "tx1",
            fundedAt: now
        )
        open.cancelRequested = true
        let store = InMemoryChannelOpenStore(pendingOpen: open)
        let service = service(opener, store: store)
        service.reconcile(listedChannels: [fundingChannel()], lspPubkey: lsp.pubkey)
        XCTAssertTrue(service.canCancel)

        opener.closeError = NodeServiceError.notRunning
        XCTAssertEqual(service.cancel(), .failed)
        XCTAssertEqual(store.pendingOpen?.cancelRequested, true)

        opener.closeError = nil
        XCTAssertEqual(service.cancel(), .requested)
        XCTAssertFalse(service.canCancel)
    }

    /// A cancel the node's list settled first: its close event is still the cancel, not a channel close.
    func testACloseAfterTheListEndedACancelledOpenIsTheCancel() {
        let opener = FakeOpener()
        opener.syncEndedAt = syncAfterTheFunding
        let store = fundedStore()
        let service = service(opener, store: store)
        service.reconcile(listedChannels: [fundingChannel()], lspPubkey: lsp.pubkey)
        XCTAssertEqual(service.cancel(), .requested)

        service.reconcile(listedChannels: [], lspPubkey: lsp.pubkey)
        XCTAssertNil(store.pendingOpen)

        let step = handle(service, .closed)
        XCTAssertEqual(step, .endedEarlier(EndedOpen(userChannelId: "u1", wasCancelled: true)))
        XCTAssertEqual(step.endedWithNothingMoved, ChannelOpenStep.cancelledMessage)
    }

    /// The total adds the on-chain balance back only once the wallet lists the funding: before that it
    /// still holds the coins the funding spent.
    func testOnchainHoldsTheFundingUntilTheWalletListsIt() {
        let opener = FakeOpener()
        let service = service(opener, store: fundedStore())
        XCTAssertTrue(service.onchainHoldsFunding(nodeListsChannel: true))

        service.reconcile(listedChannels: [fundingChannel(confirmations: 1)], lspPubkey: lsp.pubkey)
        XCTAssertTrue(service.onchainHoldsFunding(nodeListsChannel: true))

        opener.listedTxids = ["tx1"]
        service.reconcile(listedChannels: [fundingChannel(confirmations: 1)], lspPubkey: lsp.pubkey)
        XCTAssertFalse(service.onchainHoldsFunding(nodeListsChannel: true))

        let unreadable = InMemoryChannelOpenStore()
        unreadable.pendingOpenData = Data("{".utf8)
        let held = self.service(opener, store: unreadable)
        held.reconcile(listedChannels: [], lspPubkey: lsp.pubkey)
        XCTAssertTrue(held.onchainHoldsFunding(nodeListsChannel: false))
        XCTAssertFalse(self.service(opener).onchainHoldsFunding(nodeListsChannel: true))
    }

    /// A deposit while the open's funding is in the wallet shows in the total beside the channel.
    func testTheTotalCountsADepositDuringAFundedOpen() {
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
            "The transaction has reached the network, so the account is still being opened."
        )
        XCTAssertEqual(
            ChannelOpenCancelOutcome.failed.message,
            "Opening could not be cancelled right now. Try again later."
        )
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
        XCTAssertEqual(service.decide(wallet, now: now), .none(.depositConfirming))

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

    private func appState(_ open: PendingChannelOpen) -> (AppState, InMemoryChannelOpenStore) {
        let store = InMemoryChannelOpenStore(pendingOpen: open)
        return (AppState(channelOpenStore: store), store)
    }

    func testPendingFundsTheSavedOpenAndReadyEndsIt() {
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
        XCTAssertNil(store.pendingOpen)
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
