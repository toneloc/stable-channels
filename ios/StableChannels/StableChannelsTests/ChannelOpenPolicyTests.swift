import XCTest
@testable import StableChannels

final class ChannelOpenPolicyTests: XCTestCase {
    private func inputs(
        presence: ChannelPresence = .none,
        isChannelClosing: Bool = false,
        isMovePending: Bool = false,
        hasPendingOpen: Bool = false,
        isOnchainSendInFlight: Bool = false,
        totalOnchainSats: UInt64 = 50_000,
        spendableOnchainSats: UInt64 = 50_000,
        invoiceSecsLeft: UInt64 = 0,
        feeSats: UInt64? = 500
    ) -> ChannelOpenPolicy.Inputs {
        ChannelOpenPolicy.Inputs(
            presence: presence,
            isChannelClosing: isChannelClosing,
            isMovePending: isMovePending,
            hasPendingOpen: hasPendingOpen,
            isOnchainSendInFlight: isOnchainSendInFlight,
            totalOnchainSats: totalOnchainSats,
            spendableOnchainSats: spendableOnchainSats,
            invoiceSecsLeft: invoiceSecsLeft,
            feeSats: feeSats
        )
    }

    private func decide(_ inputs: ChannelOpenPolicy.Inputs) -> ChannelOpenPolicy.Decision {
        ChannelOpenPolicy.decide(inputs)
    }

    func testChannelStatesDecideOpenOrMove() {
        let rows: [(ChannelOpenPolicy.Inputs, ChannelOpenPolicy.Decision)] = [
            (inputs(totalOnchainSats: 0, spendableOnchainSats: 0), .none(.noFunds)),
            (inputs(), .offerOpen(ChannelOpenQuote(amountSats: 50_000, feeSats: 500))),
            (inputs(presence: .opening), .none(.opening)),
            (inputs(presence: .closing), .none(.closing)),
            (inputs(presence: .readyUnconfirmed), .none(.waitingForConfirmation)),
            (inputs(presence: .readyConfirmed), .offerMove),
            (inputs(presence: .readyConfirmed, spendableOnchainSats: 1), .offerMove),
            (inputs(presence: .readyConfirmed, spendableOnchainSats: 0), .none(.noFunds)),
            (inputs(presence: .readyConfirmed, isMovePending: true), .none(.moveInFlight)),
            (inputs(isChannelClosing: true), .none(.closing)),
            (inputs(presence: .readyConfirmed, isChannelClosing: true), .none(.closing))
        ]

        for (index, row) in rows.enumerated() {
            XCTAssertEqual(decide(row.0), row.1, "Row \(index) failed")
        }
    }

    func testOpeningNeverOffersOpenOrMove() {
        for spendable in [UInt64(0), 1, 1_000_000] {
            for isMovePending in [false, true] {
                let decision = decide(inputs(
                    presence: .opening,
                    isMovePending: isMovePending,
                    totalOnchainSats: spendable,
                    spendableOnchainSats: spendable
                ))
                switch decision {
                case .offerOpen, .offerMove:
                    XCTFail("Expected .opening never to offer open or move, got \(decision)")
                case .none:
                    break
                }
            }
        }
    }

    func testASavedOpenBlocksEverythingElse() {
        XCTAssertEqual(decide(inputs(hasPendingOpen: true)), .none(.openPending))
        XCTAssertEqual(decide(inputs(presence: .readyConfirmed, hasPendingOpen: true)), .none(.openPending))
    }

    func testAnOnchainSendInFlightBlocksTheOpen() {
        XCTAssertEqual(decide(inputs(isOnchainSendInFlight: true)), .none(.onchainSendInFlight))
    }

    func testAnUnconfirmedDepositBlocksTheOpen() {
        XCTAssertEqual(decide(inputs(totalOnchainSats: 60_000)), .none(.depositConfirming))
        XCTAssertEqual(decide(inputs(spendableOnchainSats: 0)), .none(.depositConfirming))
    }

    func testALiveFirstPaymentInvoiceBlocksTheOpen() {
        XCTAssertEqual(decide(inputs(invoiceSecsLeft: 1)), .none(.invoiceLive))
    }

    func testNoFeeEstimateBlocksTheOpen() {
        XCTAssertEqual(decide(inputs(feeSats: nil)), .none(.noFeeEstimate))
    }

    /// The minimum is what lands in the channel: the amount after the network fee.
    func testTheMinimumIsCheckedAfterTheFee() {
        XCTAssertEqual(
            decide(inputs(totalOnchainSats: 10_500, spendableOnchainSats: 10_500, feeSats: 500)),
            .offerOpen(ChannelOpenQuote(amountSats: 10_500, feeSats: 500))
        )
        XCTAssertEqual(
            decide(inputs(totalOnchainSats: 10_499, spendableOnchainSats: 10_499, feeSats: 500)),
            .none(.belowMinimum)
        )
        XCTAssertEqual(
            decide(inputs(totalOnchainSats: 400, spendableOnchainSats: 400, feeSats: 500)),
            .none(.belowMinimum)
        )
    }

    /// A high fee is a warning on the quote, never a block.
    func testAHighFeeStillOffersTheOpen() {
        let decision = decide(inputs(totalOnchainSats: 20_000, spendableOnchainSats: 20_000, feeSats: 2_000))
        XCTAssertEqual(decision, .offerOpen(ChannelOpenQuote(amountSats: 20_000, feeSats: 2_000)))
        guard case let .offerOpen(quote) = decision else { return }
        XCTAssertTrue(quote.isHigh)
        XCTAssertEqual(quote.amountAfterFee, 18_000)
    }

    func testInvoiceSecsLeft() {
        let created = Date(timeIntervalSince1970: 1_000_000)
        let expiry = TimeInterval(Constants.invoiceExpirySecs)
        XCTAssertEqual(ChannelOpenPolicy.invoiceSecsLeft(createdAt: nil, now: created), 0)
        XCTAssertEqual(ChannelOpenPolicy.invoiceSecsLeft(createdAt: created, now: created), UInt64(expiry))
        XCTAssertEqual(
            ChannelOpenPolicy.invoiceSecsLeft(createdAt: created, now: created.addingTimeInterval(expiry - 0.5)),
            1
        )
        XCTAssertEqual(
            ChannelOpenPolicy.invoiceSecsLeft(createdAt: created, now: created.addingTimeInterval(expiry)),
            0
        )
        XCTAssertEqual(
            ChannelOpenPolicy.invoiceSecsLeft(createdAt: created, now: created.addingTimeInterval(expiry + 60)),
            0
        )
        // A clock set back keeps the invoice live rather than letting a second channel open.
        XCTAssertEqual(
            ChannelOpenPolicy.invoiceSecsLeft(createdAt: created, now: created.addingTimeInterval(-60)),
            UInt64(expiry)
        )
    }
}

final class ChannelOpenFeeTests: XCTestCase {
    func testFundingVbytesCountAtLeastOneInput() {
        XCTAssertEqual(ChannelOpenFee.fundingVbytes(inputs: 0), 122)
        XCTAssertEqual(ChannelOpenFee.fundingVbytes(inputs: 1), 122)
        XCTAssertEqual(ChannelOpenFee.fundingVbytes(inputs: 3), 258)
    }

    func testEstimateRoundsUpAndNeverUsesARateUnderOne() {
        XCTAssertEqual(ChannelOpenFee.estimateSats(rateSatVb: 2.5, inputs: 1), 305)
        XCTAssertEqual(ChannelOpenFee.estimateSats(rateSatVb: 1.01, inputs: 1), 124)
        XCTAssertEqual(ChannelOpenFee.estimateSats(rateSatVb: 0, inputs: 1), 122)
        XCTAssertEqual(ChannelOpenFee.estimateSats(rateSatVb: 0.2, inputs: 2), 190)
        XCTAssertEqual(ChannelOpenFee.estimateSats(rateSatVb: .nan, inputs: 1), 122)
    }

    func testTheFundingRateIsTheSixBlockTier() {
        let fees = RecommendedFees(fastestFee: 20, halfHourFee: 10, hourFee: 6, economyFee: 3, minimumFee: 1)
        XCTAssertEqual(ChannelOpenFee.fundingRate(fees), 6)
    }

    func testInputsCountTheNewestDepositsThatCoverTheBalance() {
        XCTAssertEqual(ChannelOpenFee.estimateInputs(balanceSats: 50_000, depositsNewestFirst: []), 1)
        XCTAssertEqual(ChannelOpenFee.estimateInputs(balanceSats: 50_000, depositsNewestFirst: [60_000, 10_000]), 1)
        XCTAssertEqual(
            ChannelOpenFee.estimateInputs(balanceSats: 50_000, depositsNewestFirst: [30_000, 0, 20_000, 5_000]),
            2
        )
        XCTAssertEqual(ChannelOpenFee.estimateInputs(balanceSats: 50_000, depositsNewestFirst: [10_000, 10_000]), 2)
    }

    /// Multiplied out: exactly 2% is not high, one sat more is.
    func testHighFeeIsAboveTwoPercentOfTheAmount() {
        XCTAssertFalse(ChannelOpenFee.isHigh(feeSats: 200, amountSats: 10_000))
        XCTAssertTrue(ChannelOpenFee.isHigh(feeSats: 201, amountSats: 10_000))
        XCTAssertFalse(ChannelOpenFee.isHigh(feeSats: 200, amountSats: 10_049))
        XCTAssertTrue(ChannelOpenFee.isHigh(feeSats: 0, amountSats: 0))
    }

    func testQuoteAmountAfterFeeNeverUnderflows() {
        XCTAssertEqual(ChannelOpenQuote(amountSats: 50_000, feeSats: 500).amountAfterFee, 49_500)
        XCTAssertEqual(ChannelOpenQuote(amountSats: 400, feeSats: 500).amountAfterFee, 0)
        XCTAssertFalse(ChannelOpenQuote(amountSats: 50_000, feeSats: 500).isHigh)
    }
}

final class ChannelOpenLifecycleTests: XCTestCase {
    private let lsp = "02" + String(repeating: "a", count: 64)
    private let now = Date(timeIntervalSince1970: 2_000_000)
    private let started = Date(timeIntervalSince1970: 1_999_000)

    private func open(id: String? = nil, funding: String? = nil) -> PendingChannelOpen {
        PendingChannelOpen(
            startedAt: started,
            amountSats: 50_000,
            userChannelId: id,
            fundingTxid: funding,
            fundedAt: funding == nil ? nil : started
        )
    }

    private func event(
        _ kind: ChannelOpenEvent.Kind,
        id: String = "u1",
        counterparty: String? = nil,
        isOutbound: Bool? = true
    ) -> ChannelOpenEvent {
        ChannelOpenEvent(kind: kind, userChannelId: id, counterpartyNodeId: counterparty ?? lsp, isOutbound: isOutbound)
    }

    private func step(
        _ open: PendingChannelOpen?,
        _ event: ChannelOpenEvent,
        known: Set<String> = []
    ) -> ChannelOpenStep {
        ChannelOpenPolicy.step(open: open, event: event, lspPubkey: lsp, knownChannelIds: known, now: now)
    }

    private func listed(
        _ id: String = "u1",
        ready: Bool = false,
        outbound: Bool = true,
        funding: String? = nil,
        counterparty: String? = nil
    ) -> ChannelSnapshot {
        ChannelSnapshot(ChannelDetailsFixture.channel(
            id: id,
            isReady: ready,
            counterparty: counterparty ?? lsp,
            isOutbound: outbound,
            fundingTxid: funding
        ))
    }

    private func reconcile(
        _ open: PendingChannelOpen?,
        _ channels: [ChannelSnapshot],
        inFlight: Bool = false
    ) -> ChannelOpenStep {
        ChannelOpenPolicy.reconcile(open: open, listed: channels, isOpenInFlight: inFlight, lspPubkey: lsp, now: now)
    }

    /// The node's list settles an open whose events the app never saw.
    func testReconcileAdoptsTheOpensChannelFromTheList() {
        var adopted = open(id: "u1", funding: "tx1")
        adopted.fundedAt = now
        XCTAssertEqual(reconcile(open(), [listed(funding: "tx1")]), .save(adopted))
        XCTAssertEqual(reconcile(open(id: "u1"), [listed(funding: "tx1")]), .save(adopted))
        XCTAssertEqual(reconcile(open(), [listed()]), .save(open(id: "u1")))
        XCTAssertEqual(reconcile(open(id: "u1"), [listed()]), .unrelated)
        XCTAssertEqual(reconcile(open(id: "u1", funding: "tx1"), [listed(funding: "tx1")]), .unrelated)
        // A channel the LSP opened, or one to another node, is never the open's.
        XCTAssertEqual(reconcile(open(), [listed(outbound: false), listed("u2", counterparty: "03ff")]), .refused)
        XCTAssertEqual(reconcile(open(id: "u1"), [listed("u2", funding: "tx2")]), .unrelated)
    }

    func testReconcileEndsTheOpenOnceItsChannelIsReady() {
        XCTAssertEqual(reconcile(open(id: "u1", funding: "tx1"), [listed(ready: true, funding: "tx1")]), .ready)
        XCTAssertEqual(reconcile(open(), [listed(ready: true, funding: "tx1")]), .ready)
        XCTAssertEqual(reconcile(nil, [listed(ready: true)]), .unrelated)
    }

    /// Dropped only when nothing is in flight and no channel to the LSP could be its own: a second open
    /// of the same coins is never let through.
    func testReconcileDropsAnUnfundedOpenOnlyWhenNothingCanBeItsChannel() {
        XCTAssertEqual(reconcile(open(), []), .refused)
        XCTAssertEqual(reconcile(open(id: "u1"), []), .refused)
        XCTAssertEqual(reconcile(open(), [], inFlight: true), .unrelated)
        XCTAssertEqual(reconcile(open(id: "u1"), [], inFlight: true), .unrelated)
    }

    /// A funded open's channel is persisted by the node: once it is no longer listed it closed.
    func testReconcileEndsAFundedOpenWhoseChannelIsGone() {
        XCTAssertEqual(reconcile(open(id: "u1", funding: "tx1"), []), .fundedClose)
        XCTAssertEqual(reconcile(open(id: "u1", funding: "tx1"), [], inFlight: true), .fundedClose)
    }

    /// An unreadable open is held as funded until the list names its channel.
    func testReconcileKeepsAnUnreadableOpenUntilItsChannelIsListed() {
        XCTAssertTrue(PendingChannelOpen.unreadable.locksOnchainSpend)
        XCTAssertEqual(reconcile(.unreadable, []), .unrelated)
        var adopted = PendingChannelOpen.unreadable
        adopted.userChannelId = "u1"
        adopted.fundingTxid = "tx1"
        adopted.fundedAt = now
        XCTAssertEqual(reconcile(.unreadable, [listed(funding: "tx1")]), .save(adopted))
        XCTAssertEqual(reconcile(.unreadable, [listed(ready: true)]), .ready)
    }

    /// A close of a channel the wallet already had is that channel's, not this open's refusal.
    func testACloseOfAKnownChannelIsNotTheOpens() {
        XCTAssertEqual(step(open(), event(.closed, id: "old", isOutbound: nil), known: ["old"]), .unrelated)
        XCTAssertEqual(step(open(), event(.closed, id: "u1", isOutbound: nil), known: ["old"]), .refused)
        // The open's own channel may already be the stable one when its pending event arrives.
        XCTAssertEqual(
            step(open(), event(.pending(fundingTxid: "tx1")), known: ["u1"]),
            step(open(), event(.pending(fundingTxid: "tx1")))
        )
    }

    func testNoSavedOpenIsUnrelated() {
        XCTAssertEqual(step(nil, event(.closed)), .unrelated)
    }

    func testPendingFundsTheSavedOpenAndAdoptsItsId() {
        var funded = open()
        funded.userChannelId = "u1"
        funded.fundingTxid = "tx1"
        funded.fundedAt = now
        XCTAssertEqual(step(open(), event(.pending(fundingTxid: "tx1"))), .save(funded))
        XCTAssertEqual(step(open(id: "u1"), event(.pending(fundingTxid: "tx1"))), .save(funded))
    }

    /// Without a saved id, only an outbound channel to the LSP that is not ready yet can be the open's.
    func testAnIdIsAdoptedOnlyFromAnOutboundChannelToTheLsp() {
        XCTAssertEqual(step(open(), event(.pending(fundingTxid: "tx1"), isOutbound: false)), .unrelated)
        XCTAssertEqual(step(open(), event(.pending(fundingTxid: "tx1"), isOutbound: nil)), .unrelated)
        XCTAssertEqual(step(open(), event(.pending(fundingTxid: "tx1"), counterparty: "03ff")), .unrelated)
        XCTAssertEqual(step(open(), event(.ready)), .unrelated)
        XCTAssertEqual(step(open(), event(.closed, isOutbound: false)), .unrelated)
        XCTAssertEqual(step(open(), event(.closed, counterparty: "03ff")), .unrelated)
        XCTAssertEqual(step(open(), event(.pending(fundingTxid: "tx1"), counterparty: lsp.uppercased())),
                       step(open(), event(.pending(fundingTxid: "tx1"))))
    }

    func testASavedIdMatchesOnlyItsChannel() {
        XCTAssertEqual(step(open(id: "u1"), event(.ready, id: "u2")), .unrelated)
        XCTAssertEqual(step(open(id: "u1"), event(.closed, id: "u2")), .unrelated)
        XCTAssertEqual(step(open(id: "u1"), event(.pending(fundingTxid: "tx2"), id: "u2")), .unrelated)
    }

    func testAFundedOpenIsNotFundedAgain() {
        XCTAssertEqual(step(open(id: "u1", funding: "tx1"), event(.pending(fundingTxid: "tx1"))), .unrelated)
    }

    func testReadyEndsTheOpen() {
        XCTAssertEqual(step(open(id: "u1", funding: "tx1"), event(.ready)), .ready)
    }

    /// A close before any funding is a refusal: nothing moved, so it is not a channel close.
    func testACloseBeforeFundingIsARefusal() {
        XCTAssertEqual(step(open(id: "u1"), event(.closed)), .refused)
        // A closed channel is no longer listed, so its direction can be unknown.
        XCTAssertEqual(step(open(), event(.closed, isOutbound: nil)), .refused)
    }

    func testACloseAfterFundingIsANormalClose() {
        XCTAssertEqual(step(open(id: "u1", funding: "tx1"), event(.closed)), .fundedClose)
    }

    func testOnlyAFundedOpenLocksOnchainSpends() {
        XCTAssertFalse(open().locksOnchainSpend)
        XCTAssertFalse(open(id: "u1").locksOnchainSpend)
        XCTAssertTrue(open(id: "u1", funding: "tx1").locksOnchainSpend)
        XCTAssertEqual(
            PendingChannelOpen.spendLockedMessage,
            "Your account is being opened. Try again in a few minutes."
        )
    }

    func testRefusedMessage() {
        XCTAssertEqual(
            ChannelOpenStep.refusedMessage,
            "The provider can't open an account right now. Your bitcoin is still on-chain."
        )
    }

    func testTheRecordRoundTripsAsJSON() throws {
        let saved = open(id: "u1", funding: "tx1")
        let data = try JSONEncoder().encode(saved)
        XCTAssertEqual(try JSONDecoder().decode(PendingChannelOpen.self, from: data), saved)
    }
}
