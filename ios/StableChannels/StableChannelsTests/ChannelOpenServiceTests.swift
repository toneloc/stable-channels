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
}
