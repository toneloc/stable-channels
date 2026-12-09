import LDKNode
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
        feeSats: UInt64? = 500,
        newestDepositConfirmations: Int? = nil,
        isNodeRunning: Bool = true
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
            feeSats: feeSats,
            newestDepositConfirmations: newestDepositConfirmations,
            isNodeRunning: isNodeRunning
        )
    }

    private func decide(_ inputs: ChannelOpenPolicy.Inputs) -> ChannelOpenPolicy.Decision {
        ChannelOpenPolicy.decide(inputs)
    }

    /// A deposit only just confirmed can still be undone, and the funding would go with it.
    func testTheNewestDepositNeedsThreeConfirmations() {
        XCTAssertEqual(decide(inputs(newestDepositConfirmations: 2)), .none(.depositSettling))
        XCTAssertEqual(
            decide(inputs(newestDepositConfirmations: 3)),
            .offerOpen(ChannelOpenQuote(amountSats: 50_000, feeSats: 500))
        )
        XCTAssertEqual(
            decide(inputs(newestDepositConfirmations: nil)),
            .offerOpen(ChannelOpenQuote(amountSats: 50_000, feeSats: 500))
        )
    }

    /// A stopped node reads no deposit confirmations, so nothing is offered until it runs.
    func testNothingIsOfferedWhileTheNodeIsStopped() {
        XCTAssertEqual(decide(inputs(isNodeRunning: false)), .none(.nodeStopped))
        XCTAssertEqual(
            decide(inputs(totalOnchainSats: 0, spendableOnchainSats: 0, isNodeRunning: false)),
            .none(.noFunds)
        )
    }

    /// The newest deposit decides; none confirmed gives nil, and a height past the tip counts as none.
    func testNewestDepositConfirmationsFromHeights() {
        let count = ChannelOpenPolicy.newestDepositConfirmations
        XCTAssertNil(count([], 100))
        XCTAssertEqual(count([100], 100), 1)
        XCTAssertEqual(count([90, 98], 100), 3)
        XCTAssertEqual(count([101], 100), 0)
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
        known: Set<String> = [],
        ended: EndedOpen? = nil,
        fundingInWallet: Bool = false
    ) -> ChannelOpenStep {
        ChannelOpenPolicy.step(
            open: open,
            event: event,
            lspPubkey: lsp,
            knownChannelIds: known,
            ended: ended,
            fundingInWallet: fundingInWallet,
            now: now
        )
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
        inFlight: Bool = false,
        synced: Bool = false,
        syncEnded: Date? = nil,
        fundingInWallet: Bool = false
    ) -> ChannelOpenStep {
        ChannelOpenPolicy.reconcile(
            open: open,
            listed: channels,
            isOpenInFlight: inFlight,
            walletSyncedSinceLoad: synced,
            lastSyncEndedAt: syncEnded,
            fundingInWallet: fundingInWallet,
            lspPubkey: lsp,
            now: now
        )
    }

    /// A cancel whose funding the wallet lists came too late: the close carries the funds, so it is a real one.
    func testACancelledOpenWhoseFundingTheWalletListsClosesAsFunded() {
        var cancelled = open(id: "u1", funding: "tx1")
        cancelled.cancelRequested = true
        XCTAssertEqual(step(cancelled, event(.closed, isOutbound: nil)), .cancelled)
        XCTAssertEqual(step(cancelled, event(.closed, isOutbound: nil), fundingInWallet: true), .fundedClose)
        XCTAssertEqual(reconcile(cancelled, []), .cancelled)
        XCTAssertEqual(reconcile(cancelled, [], fundingInWallet: true), .fundedClose)
    }

    /// The total keeps the Lightning-only rule only with evidence of the new channel; before that, Lightning
    /// holds only what closed channels left.
    func testOnchainHoldsTheFundingOnlyWithEvidenceOfTheChannel() {
        let rule = ChannelOpenPolicy.onchainHoldsFunding
        let funded = [listed(funding: "tx1")]
        XCTAssertFalse(rule(nil, false, funded))
        XCTAssertFalse(rule(open(), false, []))
        XCTAssertTrue(rule(open(), false, funded))
        XCTAssertTrue(rule(open(id: "u1", funding: "tx1"), false, []))
        XCTAssertTrue(rule(.unreadable, false, []))
        XCTAssertFalse(rule(open(id: "u1", funding: "tx1"), true, funded))
        // A channel still negotiating has no funding yet: Lightning holds only what closed channels left.
        XCTAssertFalse(rule(open(), false, [listed()]))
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
        // With its id saved, another channel to the LSP is not the open's: its own is gone, so it was refused.
        XCTAssertEqual(reconcile(open(id: "u1"), [listed("u2", funding: "tx2")]), .refused)
    }

    /// Ready ends the open once the wallet lists its funding; before that it is kept, so the on-chain balance
    /// that still holds the spent coins is not added to the channel's.
    func testReconcileEndsTheOpenOnceItsChannelIsReadyAndTheWalletListsItsFunding() {
        let funded = open(id: "u1", funding: "tx1")
        let readyChannel = listed(ready: true, funding: "tx1")
        XCTAssertEqual(reconcile(funded, [readyChannel], fundingInWallet: true), .ready)
        var kept = funded
        kept.readyAt = now
        XCTAssertEqual(reconcile(funded, [readyChannel]), .save(kept))
        XCTAssertEqual(reconcile(kept, [readyChannel]), .unrelated)
        XCTAssertEqual(reconcile(kept, [readyChannel], fundingInWallet: true), .ready)
        XCTAssertEqual(reconcile(nil, [listed(ready: true)]), .unrelated)
    }

    /// A wallet sync that ended after the ready lets the open go though the wallet never listed it, so a
    /// missing row never holds on-chain sends forever; one that ended before does not.
    func testASyncAfterTheReadyEndsAKeptOpen() {
        var kept = open(id: "u1", funding: "tx1")
        kept.readyAt = now
        let readyChannel = listed(ready: true, funding: "tx1")
        XCTAssertEqual(reconcile(kept, [readyChannel], syncEnded: now - 1), .unrelated)
        XCTAssertEqual(reconcile(kept, [readyChannel], syncEnded: now), .unrelated)
        XCTAssertEqual(reconcile(kept, [readyChannel], syncEnded: now + 1), .ready)
        XCTAssertEqual(step(kept, event(.ready)), .unrelated)
    }

    /// Home shows no Opening row once the channel is ready, while the open is kept.
    func testAKeptOpenShowsNoProgress() {
        var kept = open(id: "u1", funding: "tx1")
        XCTAssertNotNil(ChannelOpenProgress.of(kept, channel: nil, canCancel: false))
        kept.readyAt = now
        XCTAssertNil(ChannelOpenProgress.of(kept, channel: nil, canCancel: false))
        XCTAssertNil(ChannelOpenProgress.of(nil, channel: nil, canCancel: false))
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
        var kept = PendingChannelOpen.unreadable
        kept.readyAt = now
        XCTAssertEqual(reconcile(.unreadable, [listed(ready: true)]), .save(kept))
    }

    /// Only a cancel with no channel left clears the saved funding; any other step, or a channel the
    /// funding may still belong to, keeps it.
    func testOnlyACancelWithNoChannelLeftClearsTheSavedFunding() {
        XCTAssertTrue(ChannelOpenStep.cancelled.clearsSavedFunding(channelsLeft: false))
        XCTAssertFalse(ChannelOpenStep.cancelled.clearsSavedFunding(channelsLeft: true))
        for step: ChannelOpenStep in [.unrelated, .ready, .refused, .fundedClose, .released] {
            XCTAssertFalse(step.clearsSavedFunding(channelsLeft: false), "\(step)")
        }
    }

    /// Released only once a wallet sync since launch lists no channel still opening: a funding still
    /// confirming keeps receive, a second open and on-chain sends held.
    func testAnUnreadableOpenIsReleasedOnlyAfterASyncListsNothingOpening() {
        XCTAssertEqual(reconcile(.unreadable, [], synced: false), .unrelated)
        XCTAssertEqual(reconcile(.unreadable, [], synced: true), .released)
        XCTAssertEqual(reconcile(.unreadable, [listed("j1", outbound: false)], synced: true), .unrelated)
        XCTAssertEqual(reconcile(.unreadable, [listed("j1", ready: true, outbound: false)], synced: true), .released)
        XCTAssertNil(ChannelOpenStep.released.endedWithNothingMoved)
        // A funded open with its id is settled by its own channel, never released.
        XCTAssertEqual(reconcile(open(id: "u1", funding: "tx1"), [], synced: true), .fundedClose)
    }

    /// With a saved id only that channel can be the open's, so another channel to the LSP does not hold it.
    func testAnOpenWhoseSavedChannelIsGoneIsRefusedBesideAnotherChannel() {
        XCTAssertEqual(reconcile(open(id: "u1"), [listed("u2")]), .refused)
        XCTAssertEqual(reconcile(open(id: "u1"), [listed("u2")], inFlight: true), .unrelated)
        XCTAssertEqual(reconcile(open(), [listed("u2", outbound: false)]), .refused)
    }

    /// The node's list ended the refused open before its close event arrived: still a refusal, not a close,
    /// and a newer open is left alone.
    func testTheCloseOfAnAlreadyRefusedOpenIsStillARefusal() {
        let refused = EndedOpen(userChannelId: "u1", wasCancelled: false)
        XCTAssertEqual(step(nil, event(.closed, id: "u1", isOutbound: nil), ended: refused), .endedEarlier(refused))
        XCTAssertEqual(step(open(), event(.closed, id: "u1", isOutbound: nil), ended: refused), .endedEarlier(refused))
        XCTAssertEqual(step(nil, event(.closed, id: "u2", isOutbound: nil), ended: refused), .unrelated)
        XCTAssertEqual(step(nil, event(.pending(fundingTxid: "tx1"), id: "u1"), ended: refused), .unrelated)
        XCTAssertEqual(ChannelOpenStep.endedEarlier(refused).endedWithNothingMoved, ChannelOpenStep.refusedMessage)
        let cancelled = EndedOpen(userChannelId: "u1", wasCancelled: true)
        XCTAssertEqual(step(nil, event(.closed, id: "u1", isOutbound: nil), ended: cancelled), .endedEarlier(cancelled))
        XCTAssertEqual(ChannelOpenStep.endedEarlier(cancelled).endedWithNothingMoved, ChannelOpenStep.cancelledMessage)
    }

    /// A commitment on chain shows a cancelled open was funded, though the wallet does not list the funding yet:
    /// a close like any other. The cancel's own close is cooperative, so it stays the cancel.
    func testACommitmentOnChainMakesACancelledOpensCloseAFundedClose() {
        var cancelled = open(id: "u1", funding: "tx1")
        cancelled.cancelRequested = true
        var commitment = event(.closed, isOutbound: nil)
        commitment.closeProvesFunding = true
        commitment.closeConfirmsCommitment = true
        var cooperative = event(.closed, isOutbound: nil)
        cooperative.closeProvesFunding = true
        let ended = EndedOpen(userChannelId: "u1", wasCancelled: true)

        XCTAssertEqual(step(cancelled, commitment), .fundedClose)
        XCTAssertEqual(step(cancelled, cooperative), .cancelled)
        XCTAssertEqual(step(nil, commitment, ended: ended), .unrelated)
        XCTAssertEqual(step(nil, cooperative, ended: ended), .endedEarlier(ended))
        XCTAssertTrue(ChannelOpenEvent.confirmsCommitment(.commitmentTxConfirmed))
        XCTAssertFalse(ChannelOpenEvent.confirmsCommitment(.locallyInitiatedCooperativeClosure))
        XCTAssertFalse(ChannelOpenEvent.confirmsCommitment(nil))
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

    func testReadyEndsTheOpenOnlyOnceTheWalletListsTheFunding() {
        XCTAssertEqual(step(open(id: "u1", funding: "tx1"), event(.ready), fundingInWallet: true), .ready)
        var kept = open(id: "u1", funding: "tx1")
        kept.readyAt = now
        XCTAssertEqual(step(open(id: "u1", funding: "tx1"), event(.ready)), .save(kept))
    }

    /// A close before any funding is a refusal: nothing moved, so it is not a channel close.
    func testACloseBeforeFundingIsARefusal() {
        XCTAssertEqual(step(open(id: "u1"), event(.closed)), .refused)
        // A closed channel is no longer listed, so its direction can be unknown.
        XCTAssertEqual(step(open(), event(.closed, isOutbound: nil)), .refused)
    }

    /// A commitment on chain or a cooperative close shows the channel was funded, though the open never saw
    /// its funding; any other unfunded close stays a refusal.
    func testACloseWithEvidenceOfFundingIsANormalClose() {
        var proven = event(.closed)
        proven.closeProvesFunding = true
        XCTAssertEqual(step(open(id: "u1"), proven), .fundedClose)
        XCTAssertEqual(step(open(id: "u1"), event(.closed)), .refused)
        XCTAssertTrue(ChannelOpenEvent.provesFunding(.commitmentTxConfirmed))
        XCTAssertTrue(ChannelOpenEvent.provesFunding(.counterpartyInitiatedCooperativeClosure))
        XCTAssertFalse(ChannelOpenEvent.provesFunding(.counterpartyCoopClosedUnfundedChannel))
        XCTAssertFalse(ChannelOpenEvent.provesFunding(.fundingTimedOut))
        XCTAssertFalse(ChannelOpenEvent.provesFunding(nil))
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
            "Your account is being opened. On-chain sends are paused until it's ready."
        )
    }

    func testAnySavedOpenHoldsOnchainSends() {
        XCTAssertFalse(PendingChannelOpen.holdsOnchainSends(nil))
        XCTAssertTrue(PendingChannelOpen.holdsOnchainSends(open()))
        XCTAssertTrue(PendingChannelOpen.holdsOnchainSends(open(id: "u1")))
        XCTAssertTrue(PendingChannelOpen.holdsOnchainSends(open(id: "u1", funding: "tx1")))
        XCTAssertTrue(PendingChannelOpen.holdsOnchainSends(.unreadable))
    }

    func testRefusedMessage() {
        XCTAssertEqual(
            ChannelOpenStep.refusedMessage,
            "The provider can't open an account right now. Your bitcoin is still onchain."
        )
    }

    func testTheRecordRoundTripsAsJSON() throws {
        var saved = open(id: "u1", funding: "tx1")
        saved.cancelRequested = true
        saved.cancelChannelId = "c1"
        saved.readyAt = now
        let data = try JSONEncoder().encode(saved)
        XCTAssertEqual(try JSONDecoder().decode(PendingChannelOpen.self, from: data), saved)
    }

    /// A record saved before a cancel could be asked for reads as not cancelled.
    func testARecordWithoutTheCancelFlagIsNotCancelled() throws {
        let json = #"{"startedAt":0,"amountSats":50000,"userChannelId":"u1","fundingTxid":"tx1"}"#
        let decoded = try JSONDecoder().decode(PendingChannelOpen.self, from: Data(json.utf8))
        XCTAssertFalse(decoded.cancelRequested)
        XCTAssertNil(decoded.readyAt)
        XCTAssertNil(decoded.cancelChannelId)
        XCTAssertEqual(decoded.fundingTxid, "tx1")
    }

    /// The close of a cancelled open moved nothing; the funding stays saved until that close arrives.
    func testTheCloseOfACancelledOpenIsACancel() {
        var cancelled = open(id: "u1", funding: "tx1")
        cancelled.cancelRequested = true
        XCTAssertTrue(cancelled.locksOnchainSpend)
        XCTAssertEqual(step(cancelled, event(.closed, isOutbound: nil)), .cancelled)
        XCTAssertEqual(reconcile(cancelled, []), .cancelled)
        XCTAssertEqual(reconcile(cancelled, [listed(funding: "tx1")]), .unrelated)
    }

    func testOnlyOpensThatEndedWithNothingMovedSkipTheClose() {
        XCTAssertEqual(ChannelOpenStep.refused.endedWithNothingMoved, ChannelOpenStep.refusedMessage)
        XCTAssertEqual(
            ChannelOpenStep.cancelled.endedWithNothingMoved,
            "Opening the account was cancelled. Your bitcoin is still onchain."
        )
        for step in [ChannelOpenStep.unrelated, .ready, .fundedClose, .save(open())] {
            XCTAssertNil(step.endedWithNothingMoved, "\(step)")
        }
    }
}

final class ChannelOpenFundingSightTests: XCTestCase {
    private let fundedAt = Date(timeIntervalSince1970: 1_000_000)
    /// A sync that ended at this time is known to have started after the funding's grace.
    private var firstUnseenSyncEnd: Date {
        fundedAt + ChannelOpenPolicy.fundingSightGraceSecs + TimeInterval(Constants.onchainWalletSyncTimeoutSecs)
    }

    private func sight(
        listed: Bool = false,
        confirmations: UInt32 = 0,
        fundedAt: Date? = nil,
        syncEnded: Date?
    ) -> FundingSight {
        ChannelOpenPolicy.fundingSight(
            walletListsFunding: listed,
            confirmations: confirmations,
            fundedAt: fundedAt ?? self.fundedAt,
            lastSyncEndedAt: syncEnded
        )
    }

    func testAListedOrConfirmedFundingIsSeen() {
        XCTAssertEqual(sight(listed: true, syncEnded: nil), .seen)
        XCTAssertEqual(sight(confirmations: 1, syncEnded: nil), .seen)
        XCTAssertEqual(sight(listed: true, syncEnded: firstUnseenSyncEnd), .seen)
    }

    /// Only a sync that started after the funding can say it is missing: one that merely ended after it
    /// may have read the chain before the funding was sent.
    func testUnseenNeedsASyncThatStartedAfterTheFunding() {
        XCTAssertEqual(sight(syncEnded: nil), .wait)
        XCTAssertEqual(sight(syncEnded: firstUnseenSyncEnd), .unseen)
        XCTAssertEqual(sight(syncEnded: firstUnseenSyncEnd + 600), .unseen)
        XCTAssertEqual(sight(syncEnded: firstUnseenSyncEnd - 1), .wait)
        XCTAssertEqual(sight(syncEnded: fundedAt + ChannelOpenPolicy.fundingSightGraceSecs + 1), .wait)
        XCTAssertEqual(sight(syncEnded: fundedAt - 1), .wait)
    }

    func testAnOpenWithNoFundingTimeWaits() {
        XCTAssertEqual(
            ChannelOpenPolicy.fundingSight(
                walletListsFunding: false,
                confirmations: 0,
                fundedAt: nil,
                lastSyncEndedAt: firstUnseenSyncEnd
            ),
            .wait
        )
    }

    /// The wallet's server can lag: every chain server must answer no, and one that could not be asked is no answer.
    func testTheCancelCheckNeedsEveryServerToSayNo() {
        let check = ChannelOpenPolicy.cancelCheck
        XCTAssertEqual(check(.unseen, true, false), .allowed)
        XCTAssertEqual(check(.unseen, true, true), .tooLate)
        XCTAssertEqual(check(.unseen, true, nil), .unanswered)
        XCTAssertEqual(check(.seen, true, false), .tooLate)
        XCTAssertEqual(check(.seen, true, nil), .tooLate)
        XCTAssertEqual(check(.wait, true, false), .tooLate)
        XCTAssertEqual(check(.unseen, false, false), .tooLate)
        XCTAssertEqual(check(.unseen, false, nil), .tooLate)
    }

    /// Cancel is offered for a funding that never reached the network, and never again once asked for.
    func testCancelIsOfferedOnlyForAnUnseenFundingNotYetCancelled() {
        let funded = PendingChannelOpen(
            startedAt: fundedAt,
            amountSats: 50_000,
            userChannelId: "u1",
            fundingTxid: "tx1",
            fundedAt: fundedAt
        )
        var cancelled = funded
        cancelled.cancelRequested = true
        let unfunded = PendingChannelOpen(startedAt: fundedAt, amountSats: 50_000)

        XCTAssertTrue(ChannelOpenPolicy.canCancel(funded, sight: .unseen, cancelInFlight: false))
        XCTAssertFalse(ChannelOpenPolicy.canCancel(funded, sight: .wait, cancelInFlight: false))
        XCTAssertFalse(ChannelOpenPolicy.canCancel(funded, sight: .seen, cancelInFlight: false))
        XCTAssertFalse(ChannelOpenPolicy.canCancel(funded, sight: nil, cancelInFlight: false))
        XCTAssertFalse(ChannelOpenPolicy.canCancel(funded, sight: .unseen, cancelInFlight: true))
        // A cancel saved before a relaunch may never have reached the node: it can be asked again.
        XCTAssertTrue(ChannelOpenPolicy.canCancel(cancelled, sight: .unseen, cancelInFlight: false))
        XCTAssertFalse(ChannelOpenPolicy.canCancel(unfunded, sight: .unseen, cancelInFlight: false))
        XCTAssertFalse(ChannelOpenPolicy.canCancel(.unreadable, sight: .unseen, cancelInFlight: false))
        XCTAssertFalse(ChannelOpenPolicy.canCancel(nil, sight: .unseen, cancelInFlight: false))
    }
}

final class ChannelOpenCopyTests: XCTestCase {
    /// Home redraws the open note each half minute only while an invoice counts down.
    func testTheNoteRedrawsOftenOnlyWhileAnInvoiceIsLive() {
        XCTAssertEqual(ChannelOpenPolicy.noteRedrawSecs(invoiceSecsLeft: 1), 30)
        XCTAssertEqual(ChannelOpenPolicy.noteRedrawSecs(invoiceSecsLeft: 0), 3_600)
    }

    func testHomeExplainsOnlyTheBlocksTheUserCanWaitOut() {
        XCTAssertEqual(
            ChannelOpenPolicy.blockedNote(.belowMinimum, invoiceSecsLeft: 0),
            "Opening an account from onchain funds needs at least \(UInt64(10_000).satsFormatted) after the network fee."
        )
        let others: [ChannelOpenPolicy.Reason] = [
            .noFunds, .opening, .waitingForConfirmation, .closing, .moveInFlight, .channelExists,
            .depositConfirming, .onchainSendInFlight, .openPending, .noFeeEstimate, .nodeStopped
        ]
        for reason in others {
            XCTAssertNil(ChannelOpenPolicy.blockedNote(reason, invoiceSecsLeft: 600), "\(reason)")
        }
        XCTAssertEqual(
            ChannelOpenPolicy.blockedNote(.depositSettling, invoiceSecsLeft: 0),
            "Opening an account from onchain funds is available once your latest deposit has 3 confirmations."
        )
    }

    /// Minutes round up, so the last seconds still read as one minute.
    func testTheInvoiceNoteCountsWholeMinutes() {
        let rows: [(UInt64, String)] = [(1, "1"), (60, "1"), (61, "2"), (3600, "60")]
        for (secs, minutes) in rows {
            XCTAssertEqual(
                ChannelOpenPolicy.blockedNote(.invoiceLive, invoiceSecsLeft: secs),
                "Opening an account from onchain funds is available in about \(minutes) min, "
                    + "once your open Lightning invoice has expired.",
                "\(secs)s"
            )
        }
    }

    func testFailuresSayWhatHappenedToTheBitcoin() {
        XCTAssertEqual(ChannelOpenFailure.lspUnreachable.message, "Couldn't reach the provider. Nothing was moved.")
        XCTAssertEqual(
            ChannelOpenFailure.insufficientFunds.message,
            "Your onchain balance changed. Check the amount and try again."
        )
        XCTAssertEqual(ChannelOpenFailure.refused("why").message, "why")
    }

    func testOutcomesShowAMessageOnlyWhenNothingStarted() {
        XCTAssertNil(ChannelOpenOutcome.started(userChannelId: "u1").message)
        XCTAssertEqual(ChannelOpenOutcome.notAllowed(.openPending).message, "An account is already being opened.")
        XCTAssertEqual(
            ChannelOpenOutcome.notAllowed(.closing).message,
            "Opening an account is not available right now."
        )
        XCTAssertEqual(
            ChannelOpenOutcome.notAllowed(.belowMinimum).message,
            ChannelOpenPolicy.blockedNote(.belowMinimum, invoiceSecsLeft: 0)
        )
        XCTAssertEqual(
            ChannelOpenOutcome.notAllowed(.noFeeEstimate).message,
            "The network fee could not be estimated. Try again later."
        )
        XCTAssertEqual(
            ChannelOpenOutcome.failed(.lspUnreachable).message,
            ChannelOpenFailure.lspUnreachable.message
        )
    }

    func testTheHighFeeWarningCopy() {
        XCTAssertEqual(
            ChannelOpenFee.highFeeWarning,
            "Network fees are currently high relative to your balance. You may want to wait for lower fees."
        )
    }
}
