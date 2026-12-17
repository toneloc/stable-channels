@testable import StableChannels
import XCTest

@MainActor
final class OnChainConfirmationPolicyTests: XCTestCase {
    override func setUp() {
        super.setUp()
        let ud = UserDefaults(suiteName: Constants.appGroupIdentifier)
        ud?.removeObject(forKey: "pending_outbound_onchain_sats")
        ud?.removeObject(forKey: "pending_outbound_is_send_all")
        ud?.removeObject(forKey: "pending_outbound_baseline_sats")
        ud?.removeObject(forKey: "pending_outbound_timestamp")
        ud?.removeObject(forKey: "pending_outbound_txids")
        ud?.removeObject(forKey: "cached_onchain_sats")
        ud?.removeObject(forKey: "cached_spendable_onchain_sats")
        ud?.removeObject(forKey: "cached_lightning_sats")
    }

    override func tearDown() {
        let ud = UserDefaults(suiteName: Constants.appGroupIdentifier)
        ud?.removeObject(forKey: "pending_outbound_onchain_sats")
        ud?.removeObject(forKey: "pending_outbound_is_send_all")
        ud?.removeObject(forKey: "pending_outbound_baseline_sats")
        ud?.removeObject(forKey: "pending_outbound_timestamp")
        ud?.removeObject(forKey: "pending_outbound_txids")
        ud?.removeObject(forKey: "cached_onchain_sats")
        ud?.removeObject(forKey: "cached_spendable_onchain_sats")
        ud?.removeObject(forKey: "cached_lightning_sats")
        super.tearDown()
    }

    // MARK: - Stale pending onchain policy

    private func onchainRow(
        type: String = "onchain",
        direction: String = "sent",
        status: String = "pending",
        createdAt: Int64,
        address: String? = nil,
        confirmations: UInt32 = 0
    ) -> PaymentRecord {
        PaymentRecord(
            id: 1,
            paymentId: "p",
            paymentType: type,
            direction: direction,
            amountMsat: 1_000,
            amountUSD: nil,
            btcPrice: nil,
            counterparty: nil,
            status: status,
            createdAt: createdAt,
            feeMsat: 0,
            txid: "tx",
            address: address,
            confirmations: confirmations,
            txBlockHeight: nil
        )
    }

    func testStalePendingOnchainWindowIsFourteenDays() {
        XCTAssertEqual(ConfirmationPolicy.stalePendingOnchainSeconds, 14 * 86400)
        XCTAssertEqual(ConfirmationPolicy.staleCutoff(now: 2_000_000), 2_000_000 - 14 * 86400)
    }

    func testShouldFailUnfoundOnlyPastTheWindow() {
        let now: Int64 = 10_000_000
        let cutoff = ConfirmationPolicy.staleCutoff(now: now)
        XCTAssertTrue(ConfirmationPolicy.shouldFailUnfound(onchainRow(createdAt: cutoff - 1), now: now))
        XCTAssertFalse(ConfirmationPolicy.shouldFailUnfound(onchainRow(createdAt: cutoff), now: now))
        XCTAssertFalse(ConfirmationPolicy.shouldFailUnfound(onchainRow(createdAt: now), now: now))
    }

    func testShouldFailUnfoundKeepsConfirmedNonPendingAndOtherTypes() {
        let now: Int64 = 10_000_000
        let old: Int64 = 0
        XCTAssertFalse(ConfirmationPolicy.shouldFailUnfound(onchainRow(createdAt: old, confirmations: 1), now: now))
        XCTAssertFalse(ConfirmationPolicy.shouldFailUnfound(onchainRow(status: "completed", createdAt: old), now: now))
        XCTAssertFalse(ConfirmationPolicy.shouldFailUnfound(onchainRow(status: "failed", createdAt: old), now: now))
        XCTAssertFalse(ConfirmationPolicy.shouldFailUnfound(
            onchainRow(type: "channel_close", createdAt: old),
            now: now
        ))
        XCTAssertTrue(ConfirmationPolicy.shouldFailUnfound(
            onchainRow(direction: "received", createdAt: old),
            now: now
        ))
    }

    func testExpectedReceiveAddressOnlyForReceivedOnchainWithAddress() {
        XCTAssertEqual(
            ConfirmationPolicy.expectedReceiveAddress(
                for: onchainRow(direction: "received", createdAt: 0, address: "  bc1qabc \n")
            ),
            "bc1qabc"
        )
        XCTAssertNil(ConfirmationPolicy.expectedReceiveAddress(
            for: onchainRow(direction: "received", createdAt: 0, address: "   ")
        ))
        XCTAssertNil(ConfirmationPolicy.expectedReceiveAddress(for: onchainRow(direction: "received", createdAt: 0)))
        XCTAssertNil(ConfirmationPolicy.expectedReceiveAddress(
            for: onchainRow(direction: "sent", createdAt: 0, address: "bc1qabc")
        ))
        XCTAssertNil(ConfirmationPolicy.expectedReceiveAddress(
            for: onchainRow(type: "channel_close", direction: "received", createdAt: 0, address: "bc1qabc")
        ))
    }

    func testMismatchedReceiveTxidStaysOnlyWhenTheWalletListsIt() {
        XCTAssertEqual(ConfirmationPolicy.receiveAddressMismatch(txid: "a", walletReceiveTxids: ["a", "b"]), .keepTxid)
        XCTAssertEqual(
            ConfirmationPolicy.receiveAddressMismatch(txid: "c", walletReceiveTxids: ["a", "b"]),
            .detachTxid
        )
        XCTAssertEqual(ConfirmationPolicy.receiveAddressMismatch(txid: "a", walletReceiveTxids: []), .detachTxid)
        XCTAssertEqual(ConfirmationPolicy.receiveAddressMismatch(txid: "a", walletReceiveTxids: nil), .retryLater)
    }

    // MARK: - Confirmation Policy Tests

    func testConfirmationPolicyThresholds() {
        XCTAssertEqual(ConfirmationPolicy.requiredConfirmations(for: "splice_in"), 1)
        XCTAssertEqual(ConfirmationPolicy.requiredConfirmations(for: "splice_out"), 1)
        XCTAssertEqual(ConfirmationPolicy.requiredConfirmations(for: "onchain"), 6)
        XCTAssertEqual(ConfirmationPolicy.requiredConfirmations(for: "channel_close"), 6)
        XCTAssertEqual(ConfirmationPolicy.requiredConfirmations(for: "unknown"), 6)
        XCTAssertEqual(ConfirmationPolicy.requiredConfirmations, 6)
        XCTAssertEqual(ConfirmationPolicy.spliceRequiredConfirmations, 1)
        XCTAssertEqual(ConfirmationPolicy.defaultRequiredConfirmations, 6)
    }

    func testPendingSpliceWaitsForChannelActivationAfterOneOrManyBlocks() {
        for confirmations: UInt32 in [1, 6, 20] {
            let pending = onchainRow(type: "splice_in", createdAt: 0, confirmations: confirmations)
            XCTAssertFalse(pending.confirmationProgress.isComplete)
            XCTAssertEqual(pending.confirmationProgress.label, "Waiting for channel lock")
        }
        let completed = onchainRow(type: "splice_out", status: "completed", createdAt: 0, confirmations: 1)
        XCTAssertTrue(completed.confirmationProgress.isComplete)
        XCTAssertEqual(completed.confirmationProgress.label, "Confirmed")
    }

    // MARK: - Confirmation Calculator Tests

    func testCalculatorForSplice() {
        let calc = ConfirmationCalculator()
        let required = ConfirmationPolicy.requiredConfirmations(for: "splice_in")
        XCTAssertEqual(required, 1)

        // 0 confirmations (tx block height is in future or unconfirmed)
        let p0 = calc.progress(for: 101, currentBlockHeight: 100, required: required)
        XCTAssertEqual(p0.raw, 0)
        XCTAssertEqual(p0.display, 0)
        XCTAssertFalse(p0.isComplete)
        XCTAssertEqual(p0.label, "0/1 confirmed")

        // 1 confirmation (same block)
        let p1 = calc.progress(for: 100, currentBlockHeight: 100, required: required)
        XCTAssertEqual(p1.raw, 1)
        XCTAssertEqual(p1.display, 1)
        XCTAssertTrue(p1.isComplete)
        XCTAssertEqual(p1.label, "Confirmed")

        // 3 confirmations
        let p3 = calc.progress(for: 100, currentBlockHeight: 102, required: required)
        XCTAssertEqual(p3.raw, 3)
        XCTAssertEqual(p3.display, 1)
        XCTAssertTrue(p3.isComplete)
        XCTAssertEqual(p3.label, "Confirmed")
    }

    func testCalculatorForOnChain() {
        let calc = ConfirmationCalculator()
        let required = ConfirmationPolicy.requiredConfirmations(for: "onchain")
        XCTAssertEqual(required, 6)

        // 0 confirmations
        let p0 = calc.progress(for: 501, currentBlockHeight: 500, required: required)
        XCTAssertEqual(p0.display, 0)
        XCTAssertFalse(p0.isComplete)
        XCTAssertEqual(p0.label, "0/6 confirmed")

        // 1 confirmation
        let p1 = calc.progress(for: 500, currentBlockHeight: 500, required: required)
        XCTAssertEqual(p1.display, 1)
        XCTAssertFalse(p1.isComplete)
        XCTAssertEqual(p1.label, "1/6 confirmed")

        // 5 confirmations
        let p5 = calc.progress(for: 500, currentBlockHeight: 504, required: required)
        XCTAssertEqual(p5.display, 5)
        XCTAssertFalse(p5.isComplete)
        XCTAssertEqual(p5.label, "5/6 confirmed")

        // 6 confirmations
        let p6 = calc.progress(for: 500, currentBlockHeight: 505, required: required)
        XCTAssertEqual(p6.display, 6)
        XCTAssertTrue(p6.isComplete)
        XCTAssertEqual(p6.label, "Confirmed")

        // 10 confirmations
        let p10 = calc.progress(for: 500, currentBlockHeight: 509, required: required)
        XCTAssertEqual(p10.display, 6)
        XCTAssertTrue(p10.isComplete)
        XCTAssertEqual(p10.label, "Confirmed")
    }

    // MARK: - Ghost Balance Fix Tests (Issue #260)

    func testTotalBalanceWithoutReadyChannelExcludesStaleLightningBalance() {
        let appState = AppState(channelOpenStore: InMemoryChannelOpenStore())
        appState.hasReadyChannel = false
        appState.isChannelClosing = false

        // Stale closing channel lightning balance exists from LDK
        appState.lightningBalanceSats = 100_000
        appState.onchainBalanceSats = 50_000
        appState.pendingSweepBalanceSats = 10_000

        // Total should only be onchain + pending sweep
        XCTAssertEqual(appState.totalBalanceSats, 60_000)

        // Issue #260 condition: User performs Send Max after channel close
        // onchain drops to 0. Total must be 0, NEVER falling through to lightningBalanceSats (100_000)
        appState.onchainBalanceSats = 0
        appState.pendingSweepBalanceSats = 0
        XCTAssertEqual(
            appState.totalBalanceSats,
            0,
            "Stale lightning balance must not resurrect when onchain balance reaches 0"
        )
    }

    func testTotalBalanceWithReadyChannelIncludesBothBalances() {
        let appState = AppState(channelOpenStore: InMemoryChannelOpenStore())
        appState.hasReadyChannel = true
        appState.isChannelClosing = false

        appState.lightningBalanceSats = 80_000
        appState.onchainBalanceSats = 40_000

        XCTAssertEqual(appState.totalBalanceSats, 120_000)
    }

    func testOnchainSendBroadcastedImmediateDeduction() {
        let appState = AppState()
        appState.onchainBalanceSats = 100_000
        appState.spendableOnchainSats = 95_000

        // Partial send of 30,000 sats
        appState.onchainSendBroadcasted(amountSats: 30_000, isSendAll: false)
        XCTAssertEqual(appState.onchainBalanceSats, 70_000)
        XCTAssertEqual(appState.spendableOnchainSats, 65_000)

        // Send All zeroes both
        appState.onchainSendBroadcasted(amountSats: 70_000, isSendAll: true)
        XCTAssertEqual(appState.onchainBalanceSats, 0)
        XCTAssertEqual(appState.spendableOnchainSats, 0)
    }

    func testTotalBalanceOpeningChannelIncludesLightningOrOnchain() {
        // Funded, so the new channel exists and the wallet may still hold the coins the funding spent.
        let saved = PendingChannelOpen(
            startedAt: Date(), amountSats: 60_000, userChannelId: "u1", fundingTxid: "tx1", fundedAt: Date()
        )
        let appState = AppState(channelOpenStore: InMemoryChannelOpenStore(pendingOpen: saved))
        appState.hasReadyChannel = false
        appState.isChannelClosing = false

        appState.lightningBalanceSats = 50_000
        appState.onchainBalanceSats = 0
        XCTAssertEqual(appState.totalBalanceSats, 50_000)

        appState.lightningBalanceSats = 0
        appState.onchainBalanceSats = 60_000
        XCTAssertEqual(appState.totalBalanceSats, 60_000)
    }

    // MARK: - Pure BalanceCalculator Tests

    func testPureBalanceCalculationStaticEntryPoints() {
        // Ready channel
        let ready = AppState.calculateTotalBalance(
            lightning: 100_000,
            onchain: 50_000,
            hasReadyChannel: true
        )
        XCTAssertEqual(ready, 150_000)

        // Channel closing
        let closing = AppState.calculateTotalBalance(
            lightning: 100_000,
            onchain: 50_000,
            hasReadyChannel: false,
            isChannelClosing: true
        )
        XCTAssertEqual(closing, 50_000)

        // Sweeping
        let sweeping = AppState.calculateTotalBalance(
            lightning: 100_000,
            onchain: 50_000,
            hasReadyChannel: true,
            isSweeping: true
        )
        XCTAssertEqual(sweeping, 100_000)

        // Ghost balance: no ready channel & no channels exist
        let ghost = AppState.calculateTotalBalance(
            lightning: 100_000,
            onchain: 0,
            hasReadyChannel: false,
            hasAnyChannel: false,
            pendingSweep: 0
        )
        XCTAssertEqual(ghost, 0)

        // Pending channel (channel exists, but not ready yet)
        let pending = AppState.calculateTotalBalance(
            lightning: 80_000,
            onchain: 20_000,
            hasReadyChannel: false,
            hasAnyChannel: true
        )
        XCTAssertEqual(pending, 100_000)
    }

    func testBalanceCalculatorDirectly() {
        let state = BalanceCalculator.ChannelState(
            hasReadyChannel: false,
            hasAnyChannel: false,
            isChannelClosing: false,
            isOpeningChannel: false,
            isSweeping: false
        )
        let total = BalanceCalculator.calculateTotalBalance(
            lightning: 90_000,
            onchain: 30_000,
            pendingSweep: 5_000,
            channelState: state
        )
        XCTAssertEqual(total, 35_000)
    }

    // MARK: - Interleaving & Pending Outbound Send Tests

    func testEffectiveBalancesDeductsPendingOutbound() {
        // Normal send: raw onchain 100k, spendable 95k, pending send 30k
        let pendingPartial = BalanceCalculator.PendingOutboundSend(
            amountSats: 30_000,
            isSendAll: false,
            baselineOnchainSats: 100_000
        )
        let effPartial = BalanceCalculator.calculateEffectiveBalances(
            rawOnchain: 100_000,
            rawSpendable: 95_000,
            pending: pendingPartial
        )
        XCTAssertEqual(effPartial.onchain, 70_000)
        XCTAssertEqual(effPartial.spendable, 65_000)

        // Send All: zeroes both balances
        let pendingAll = BalanceCalculator.PendingOutboundSend(
            amountSats: 100_000,
            isSendAll: true,
            baselineOnchainSats: 100_000
        )
        let effAll = BalanceCalculator.calculateEffectiveBalances(
            rawOnchain: 100_000,
            rawSpendable: 95_000,
            pending: pendingAll
        )
        XCTAssertEqual(effAll.onchain, 0)
        XCTAssertEqual(effAll.spendable, 0)

        // Empty pending: passes through raw balances
        let pendingNone = BalanceCalculator.PendingOutboundSend()
        let effNone = BalanceCalculator.calculateEffectiveBalances(
            rawOnchain: 100_000,
            rawSpendable: 95_000,
            pending: pendingNone
        )
        XCTAssertEqual(effNone.onchain, 100_000)
        XCTAssertEqual(effNone.spendable, 95_000)
    }

    func testResolvePendingOutboundSendIncorporation() {
        let pending = BalanceCalculator.PendingOutboundSend(
            amountSats: 30_000,
            isSendAll: false,
            baselineOnchainSats: 100_000
        )

        // Before wallet sync incorporates the spend: raw balance is still 100k
        let stillPending = BalanceCalculator.resolvePendingOutboundSend(
            rawOnchain: 100_000,
            pending: pending
        )
        XCTAssertEqual(stillPending.amountSats, 30_000, "Pending send must not clear before balance drops")
        XCTAssertFalse(stillPending.isSendAll)

        // After wallet sync incorporates the spend: raw balance dropped to 70k or less (with fees)
        let incorporated = BalanceCalculator.resolvePendingOutboundSend(
            rawOnchain: 69_850,
            pending: pending
        )
        XCTAssertEqual(incorporated.amountSats, 0, "Pending send must clear once spend is incorporated")

        // Send All incorporation
        let pendingAll = BalanceCalculator.PendingOutboundSend(
            amountSats: 100_000,
            isSendAll: true,
            baselineOnchainSats: 100_000
        )
        let allStillPending = BalanceCalculator.resolvePendingOutboundSend(
            rawOnchain: 100_000,
            pending: pendingAll
        )
        XCTAssertTrue(allStillPending.isSendAll)

        let allIncorporated = BalanceCalculator.resolvePendingOutboundSend(
            rawOnchain: 0,
            pending: pendingAll
        )
        XCTAssertFalse(allIncorporated.isSendAll)
        XCTAssertEqual(allIncorporated.amountSats, 0)
    }

    func testOnchainSendBroadcastedUpdatesPendingOutboundState() {
        let appState = AppState()
        appState.onchainBalanceSats = 100_000
        appState.spendableOnchainSats = 95_000

        // Broadcast 30,000 sats send
        appState.onchainSendBroadcasted(amountSats: 30_000, isSendAll: false)
        XCTAssertEqual(appState.onchainBalanceSats, 70_000)
        XCTAssertEqual(appState.spendableOnchainSats, 65_000)
        XCTAssertEqual(appState.pendingOutboundSend.amountSats, 30_000)
        XCTAssertEqual(appState.pendingOutboundSend.baselineOnchainSats, 100_000)
        XCTAssertFalse(appState.pendingOutboundSend.isSendAll)
    }

    func testRefreshBalancesBeforeSyncCompletesPreservesOptimisticDeduction() {
        // Simulates: broadcast send of 30,000 sats when raw balance is 100,000 sats.
        // Intervening refresh receives old 100,000 balance from LDK before sync incorporates the spend.
        // Invariant: effective balance MUST remain 70,000 and never resurrect the pre-send 100,000.
        let rawPreSend: UInt64 = 100_000
        let rawSpendablePreSend: UInt64 = 95_000
        let sendAmount: UInt64 = 30_000

        var pending = BalanceCalculator.PendingOutboundSend(
            amountSats: sendAmount,
            isSendAll: false,
            baselineOnchainSats: rawPreSend
        )

        // Intervening refresh: LDK still reports old 100k balance
        let rawDuringSync = rawPreSend
        let rawSpendableDuringSync = rawSpendablePreSend

        pending = BalanceCalculator.resolvePendingOutboundSend(rawOnchain: rawDuringSync, pending: pending)
        XCTAssertEqual(
            pending.amountSats,
            30_000,
            "Pending send deduction must not be dropped while raw balance is old"
        )

        let effectiveDuringSync = BalanceCalculator.calculateEffectiveBalances(
            rawOnchain: rawDuringSync,
            rawSpendable: rawSpendableDuringSync,
            pending: pending
        )
        XCTAssertEqual(
            effectiveDuringSync.onchain,
            70_000,
            "Balance must not resurrect to 100,000 during intervening refresh"
        )
        XCTAssertEqual(effectiveDuringSync.spendable, 65_000)

        // Once sync completes and LDK reports the incorporated balance (e.g. 69,850 with fee):
        let rawPostSync: UInt64 = 69_850
        let rawSpendablePostSync: UInt64 = 64_850

        pending = BalanceCalculator.resolvePendingOutboundSend(rawOnchain: rawPostSync, pending: pending)
        XCTAssertEqual(pending.amountSats, 0, "Pending send must clear once raw balance reflects the spend")

        let effectivePostSync = BalanceCalculator.calculateEffectiveBalances(
            rawOnchain: rawPostSync,
            rawSpendable: rawSpendablePostSync,
            pending: pending
        )
        XCTAssertEqual(effectivePostSync.onchain, 69_850)
        XCTAssertEqual(effectivePostSync.spendable, 64_850)
    }

    // MARK: - Progress, Broadcast, and Invariant Tests

    func testPaymentRecordConfirmationProgress() {
        let splicePayment = PaymentRecord(
            id: 1,
            paymentId: "p1",
            paymentType: "splice_in",
            direction: "sent",
            amountMsat: 50_000_000,
            amountUSD: 50.0,
            btcPrice: 100_000,
            counterparty: nil,
            status: "pending",
            createdAt: 1_700_000_000,
            feeMsat: 1000,
            txid: "dummy_txid",
            address: "bc1qtest",
            confirmations: 0,
            txBlockHeight: 100
        )
        XCTAssertTrue(splicePayment.shouldShowConfirmationProgress)
        XCTAssertEqual(splicePayment.confirmationProgress.required, 1)
        XCTAssertEqual(splicePayment.confirmationProgress.display, 0)
        XCTAssertFalse(splicePayment.confirmationProgress.isComplete)
        XCTAssertEqual(splicePayment.confirmationProgress.label, "0/1 confirmed")

        let confirmedSplice = PaymentRecord(
            id: 2,
            paymentId: "p2",
            paymentType: "splice_out",
            direction: "sent",
            amountMsat: 50_000_000,
            amountUSD: 50.0,
            btcPrice: 100_000,
            counterparty: nil,
            status: "completed",
            createdAt: 1_700_000_000,
            feeMsat: 1000,
            txid: "dummy_txid",
            address: "bc1qtest",
            confirmations: 1,
            txBlockHeight: 100
        )
        XCTAssertEqual(confirmedSplice.confirmationProgress.required, 1)
        XCTAssertEqual(confirmedSplice.confirmationProgress.display, 1)
        XCTAssertTrue(confirmedSplice.confirmationProgress.isComplete)
        XCTAssertEqual(confirmedSplice.confirmationProgress.label, "Confirmed")

        let onchainPayment = PaymentRecord(
            id: 3,
            paymentId: "p3",
            paymentType: "onchain",
            direction: "sent",
            amountMsat: 50_000_000,
            amountUSD: 50.0,
            btcPrice: 100_000,
            counterparty: nil,
            status: "pending",
            createdAt: 1_700_000_000,
            feeMsat: 1000,
            txid: "dummy_txid",
            address: "bc1qtest",
            confirmations: 3,
            txBlockHeight: 100
        )
        XCTAssertEqual(onchainPayment.confirmationProgress.required, 6)
        XCTAssertEqual(onchainPayment.confirmationProgress.display, 3)
        XCTAssertFalse(onchainPayment.confirmationProgress.isComplete)
        XCTAssertEqual(onchainPayment.confirmationProgress.label, "3/6 confirmed")
    }

    func testRecordBroadcastPureLogic() {
        let initial = BalanceCalculator.PendingOutboundSend()

        // 1. Partial send of 20,000 sats from 100,000 baseline
        let partial1 = BalanceCalculator.recordBroadcast(
            currentPending: initial,
            amountSats: 20_000,
            isSendAll: false,
            currentOnchain: 100_000
        )
        XCTAssertEqual(partial1.amountSats, 20_000)
        XCTAssertFalse(partial1.isSendAll)
        XCTAssertEqual(partial1.baselineOnchainSats, 100_000)

        // 2. Second partial send of 15,000 sats preserves original baseline
        let partial2 = BalanceCalculator.recordBroadcast(
            currentPending: partial1,
            amountSats: 15_000,
            isSendAll: false,
            currentOnchain: 80_000
        )
        XCTAssertEqual(partial2.amountSats, 35_000)
        XCTAssertFalse(partial2.isSendAll)
        XCTAssertEqual(partial2.baselineOnchainSats, 100_000)

        // Effective balance against raw baseline is 65k (not 45k)
        let effPartial2 = BalanceCalculator.calculateEffectiveBalances(
            rawOnchain: 100_000,
            rawSpendable: 95_000,
            pending: partial2
        )
        XCTAssertEqual(effPartial2.onchain, 65_000)
        XCTAssertEqual(effPartial2.spendable, 60_000)

        // 3. Send All directly from initial state
        let sendAll = BalanceCalculator.recordBroadcast(
            currentPending: initial,
            amountSats: 100_000,
            isSendAll: true,
            currentOnchain: 100_000
        )
        XCTAssertEqual(sendAll.amountSats, 100_000)
        XCTAssertTrue(sendAll.isSendAll)
        XCTAssertEqual(sendAll.baselineOnchainSats, 100_000)

        // 4. Send All following an earlier partial send preserves the original baseline
        let sendAllAfterPartial = BalanceCalculator.recordBroadcast(
            currentPending: partial1,
            amountSats: 80_000,
            isSendAll: true,
            currentOnchain: 80_000
        )
        XCTAssertEqual(sendAllAfterPartial.amountSats, 100_000)
        XCTAssertTrue(sendAllAfterPartial.isSendAll)
        XCTAssertEqual(sendAllAfterPartial.baselineOnchainSats, 100_000)

        let effSendAll = BalanceCalculator.calculateEffectiveBalances(
            rawOnchain: 100_000,
            rawSpendable: 95_000,
            pending: sendAllAfterPartial
        )
        XCTAssertEqual(effSendAll.onchain, 0)
        XCTAssertEqual(effSendAll.spendable, 0)

        // Wallet refresh incorporating only partial send 1 (raw drops to 80k) does not prematurely clear send-all
        let stillPendingSendAll = BalanceCalculator.resolvePendingOutboundSend(
            rawOnchain: 80_000,
            pending: sendAllAfterPartial
        )
        XCTAssertTrue(stillPendingSendAll.isSendAll)

        // Once send-all is incorporated (raw drops to 0), pending clears
        let clearedSendAll = BalanceCalculator.resolvePendingOutboundSend(
            rawOnchain: 0,
            pending: sendAllAfterPartial
        )
        XCTAssertFalse(clearedSendAll.isSendAll)
        XCTAssertEqual(clearedSendAll.amountSats, 0)
    }

    func testConfirmationCalculatingProtocolPolymorphism() {
        struct MockCalculator: ConfirmationCalculating {
            func progress(for _: UInt32, currentBlockHeight _: UInt32, required: Int) -> ConfirmationProgress {
                ConfirmationProgress(raw: 99, display: required, required: required)
            }
        }

        let mock: ConfirmationCalculating = MockCalculator()
        let result = mock.progress(for: 100, currentBlockHeight: 105, required: 6)
        XCTAssertTrue(result.isComplete)
        XCTAssertEqual(result.display, 6)
        XCTAssertEqual(result.label, "Confirmed")
    }

    func testResetOnLogoutClearsPendingOutboundSend() {
        let appState = AppState()
        appState.onchainBalanceSats = 50_000
        appState.spendableOnchainSats = 50_000
        appState.onchainSendBroadcasted(amountSats: 20_000, isSendAll: false)

        XCTAssertEqual(appState.pendingOutboundSend.amountSats, 20_000)

        appState.resetInMemoryWalletState()

        XCTAssertEqual(appState.pendingOutboundSend.amountSats, 0)
        XCTAssertFalse(appState.pendingOutboundSend.isSendAll)
        XCTAssertEqual(appState.pendingOutboundSend.baselineOnchainSats, 0)

        let ud = UserDefaults(suiteName: Constants.appGroupIdentifier)
        XCTAssertNil(ud?.object(forKey: "pending_outbound_onchain_sats"))
        XCTAssertNil(ud?.object(forKey: "pending_outbound_is_send_all"))
        XCTAssertNil(ud?.object(forKey: "pending_outbound_baseline_sats"))
    }

    func testOverlappingConsecutiveSendsDoesNotDoubleDeduct() {
        let appState = AppState()
        appState.onchainBalanceSats = 100_000
        appState.spendableOnchainSats = 95_000

        // 1. First send of 30,000 sats
        appState.onchainSendBroadcasted(amountSats: 30_000, isSendAll: false)
        XCTAssertEqual(appState.onchainBalanceSats, 70_000)
        XCTAssertEqual(appState.spendableOnchainSats, 65_000)
        XCTAssertEqual(appState.pendingOutboundSend.amountSats, 30_000)

        // 2. Second overlapping send of 20,000 sats before sync finishes
        // Must display 50,000 sats (100k - 30k - 20k), NOT double-deducted 20,000 sats
        appState.onchainSendBroadcasted(amountSats: 20_000, isSendAll: false)
        XCTAssertEqual(
            appState.onchainBalanceSats,
            50_000,
            "Consecutive overlapping send must not double-deduct earlier pending sends"
        )
        XCTAssertEqual(appState.spendableOnchainSats, 45_000)
        XCTAssertEqual(appState.pendingOutboundSend.amountSats, 50_000)

        // 3. Intervening refresh (LDK still reports raw 100k)
        let effective = BalanceCalculator.calculateEffectiveBalances(
            rawOnchain: 100_000,
            rawSpendable: 95_000,
            pending: appState.pendingOutboundSend
        )
        XCTAssertEqual(effective.onchain, 50_000)
        XCTAssertEqual(effective.spendable, 45_000)
    }

    func testPendingOutboundSendTtlExpiration() {
        let baseTime: Int64 = 1_000_000
        let pending = BalanceCalculator.PendingOutboundSend(
            amountSats: 30_000,
            isSendAll: false,
            baselineOnchainSats: 100_000,
            timestampSecs: baseTime,
            txids: ["tx1"]
        )

        // Within TTL (300 seconds elapsed) -> retains pending send
        let unexpired = BalanceCalculator.resolvePendingOutboundSend(
            rawOnchain: 100_000,
            pending: pending,
            currentTimeSecs: baseTime + 300,
            expirySecs: 600
        )
        XCTAssertEqual(unexpired.amountSats, 30_000)

        // Beyond TTL (601 seconds elapsed) -> fails closed and retains deduction during indexer/node outage
        let pastTtl = BalanceCalculator.resolvePendingOutboundSend(
            rawOnchain: 100_000,
            pending: pending,
            currentTimeSecs: baseTime + 601,
            expirySecs: 600
        )
        XCTAssertEqual(pastTtl.amountSats, 30_000)
    }

    func testIncomingDepositWithAuthoritativeTxConfirmationClearsPending() {
        let baseTime: Int64 = 1_000_000
        let pending = BalanceCalculator.PendingOutboundSend(
            amountSats: 30_000,
            isSendAll: false,
            baselineOnchainSats: 100_000,
            timestampSecs: baseTime,
            txids: ["tx1"]
        )

        // A large incoming deposit of 50k arrives, raising raw balance to 120k
        let rawWithDeposit: UInt64 = 120_000

        // Prior to confirmation, balance predicate alone does not clear because 120k > 70k (fails closed)
        let unconfirmed = BalanceCalculator.resolvePendingOutboundSend(
            rawOnchain: rawWithDeposit,
            pending: pending,
            currentTimeSecs: baseTime + 100,
            expirySecs: 600,
            isTxConfirmed: { _ in false }
        )
        XCTAssertEqual(unconfirmed.amountSats, 30_000)

        // Even past TTL, if unconfirmed it fails closed
        let pastTtlUnconfirmed = BalanceCalculator.resolvePendingOutboundSend(
            rawOnchain: rawWithDeposit,
            pending: pending,
            currentTimeSecs: baseTime + 650,
            expirySecs: 600,
            isTxConfirmed: { _ in false }
        )
        XCTAssertEqual(pastTtlUnconfirmed.amountSats, 30_000)

        // Once authoritative confirmation verifies tx1 is incorporated, pending clears
        let confirmed = BalanceCalculator.resolvePendingOutboundSend(
            rawOnchain: rawWithDeposit,
            pending: pending,
            currentTimeSecs: baseTime + 100,
            expirySecs: 600,
            isTxConfirmed: { $0 == "tx1" }
        )
        XCTAssertEqual(confirmed.amountSats, 0)
        let effective = BalanceCalculator.calculateEffectiveBalances(
            rawOnchain: rawWithDeposit,
            rawSpendable: rawWithDeposit,
            pending: confirmed
        )
        XCTAssertEqual(effective.onchain, 120_000)
    }

    func testOutOfOrderSyncCompletionCannotClearNewerBroadcastGeneration() {
        // Generation 1 (older broadcast) finishes after Generation 2 was broadcast
        let shouldClearOlder = BalanceCalculator.shouldClearPendingOnSyncCompletion(
            expectedGeneration: 1,
            currentGeneration: 2,
            syncSuccess: true
        )
        XCTAssertFalse(shouldClearOlder)

        // Generation 2 (current broadcast) finishes and clears
        let shouldClearCurrent = BalanceCalculator.shouldClearPendingOnSyncCompletion(
            expectedGeneration: 2,
            currentGeneration: 2,
            syncSuccess: true
        )
        XCTAssertTrue(shouldClearCurrent)
    }

    func testAllSyncAttemptsFailPreservesPendingDeduction() {
        let shouldClearFailedSync = BalanceCalculator.shouldClearPendingOnSyncCompletion(
            expectedGeneration: 1,
            currentGeneration: 1,
            syncSuccess: false
        )
        XCTAssertFalse(shouldClearFailedSync)
    }

    func testAuthoritativeTxFailureClearsPendingAndRestoresSpendable() {
        let pending = BalanceCalculator.PendingOutboundSend(
            amountSats: 30_000,
            isSendAll: false,
            baselineOnchainSats: 100_000,
            txids: ["tx_failed"]
        )

        let resolved = BalanceCalculator.resolvePendingOutboundSend(
            rawOnchain: 100_000,
            pending: pending,
            isTxFailed: { $0 == "tx_failed" }
        )
        XCTAssertEqual(resolved.amountSats, 0)
        let effective = BalanceCalculator.calculateEffectiveBalances(
            rawOnchain: 100_000,
            rawSpendable: 95_000,
            pending: resolved
        )
        XCTAssertEqual(effective.onchain, 100_000)
        XCTAssertEqual(effective.spendable, 95_000)
    }

    func testPartialIncorporationOfMultipleSendsDoesNotDoubleDeduct() {
        // Baseline 100k, spendable 95k. User performs two sends: 30k, then 20k (total pending = 50k).
        let pending = BalanceCalculator.PendingOutboundSend(
            amountSats: 50_000,
            isSendAll: false,
            baselineOnchainSats: 100_000,
            timestampSecs: 1_000_000
        )

        // Stage 1: No sends incorporated into raw yet (rawOnchain = 100k)
        let stage1 = BalanceCalculator.calculateEffectiveBalances(
            rawOnchain: 100_000,
            rawSpendable: 95_000,
            pending: pending
        )
        XCTAssertEqual(stage1.onchain, 50_000)
        XCTAssertEqual(stage1.spendable, 45_000)

        // Stage 2: Intermediate state - send 1 (30k) has landed in raw balance (rawOnchain = 70k),
        // but send 2 (20k) is still unincorporated.
        // Effective balance must remain 50k, NOT drop to 20k from double-deduction.
        let stage2 = BalanceCalculator.calculateEffectiveBalances(
            rawOnchain: 70_000,
            rawSpendable: 65_000,
            pending: pending
        )
        XCTAssertEqual(stage2.onchain, 50_000)
        XCTAssertEqual(stage2.spendable, 45_000)

        // Stage 3: Both sends incorporated into raw balance (rawOnchain = 50k)
        let stage3 = BalanceCalculator.calculateEffectiveBalances(
            rawOnchain: 50_000,
            rawSpendable: 45_000,
            pending: pending
        )
        XCTAssertEqual(stage3.onchain, 50_000)
        XCTAssertEqual(stage3.spendable, 45_000)

        let resolved = BalanceCalculator.resolvePendingOutboundSend(
            rawOnchain: 50_000,
            pending: pending,
            currentTimeSecs: 1_000_100,
            expirySecs: 600
        )
        XCTAssertEqual(resolved.amountSats, 0)
    }

    // MARK: - Review Fix Tests (Issue #267)

    func testMixedSucceededFailedBatchPartialRelease() {
        // Two sends aggregated: tx_fail (30k) and tx_success (20k). Total = 50k.
        let pending = BalanceCalculator.PendingOutboundSend(
            isSendAll: false,
            baselineOnchainSats: 100_000,
            timestampSecs: 1_000_000,
            entries: [
                BalanceCalculator.TxEntry(txid: "tx_fail", amountSats: 30_000),
                BalanceCalculator.TxEntry(txid: "tx_success", amountSats: 20_000)
            ]
        )
        XCTAssertEqual(pending.amountSats, 50_000)
        XCTAssertEqual(pending.txids, ["tx_fail", "tx_success"])

        // Case 1: tx_fail fails; tx_success is not yet incorporated.
        // The failed 30k must be released, retaining only 20k for tx_success.
        let partialFail = BalanceCalculator.resolvePendingOutboundSend(
            rawOnchain: 100_000,
            pending: pending,
            isTxIncorporated: { _ in false },
            isTxFailed: { $0 == "tx_fail" }
        )
        XCTAssertEqual(partialFail.amountSats, 20_000)
        XCTAssertEqual(partialFail.entries.count, 1)
        XCTAssertEqual(partialFail.entries.first?.txid, "tx_success")

        let effPartialFail = BalanceCalculator.calculateEffectiveBalances(
            rawOnchain: 100_000,
            rawSpendable: 95_000,
            pending: partialFail
        )
        XCTAssertEqual(effPartialFail.onchain, 80_000)
        XCTAssertEqual(effPartialFail.spendable, 75_000)

        // Case 2: tx_success is incorporated; tx_fail is still pending.
        // The incorporated 20k is removed, retaining only 30k for tx_fail.
        let partialSuccess = BalanceCalculator.resolvePendingOutboundSend(
            rawOnchain: 100_000,
            pending: pending,
            isTxIncorporated: { $0 == "tx_success" },
            isTxFailed: { _ in false }
        )
        XCTAssertEqual(partialSuccess.amountSats, 30_000)
        XCTAssertEqual(partialSuccess.entries.count, 1)
        XCTAssertEqual(partialSuccess.entries.first?.txid, "tx_fail")

        // Case 3: Both resolve (one failed, one incorporated). Entire record clears.
        let bothResolved = BalanceCalculator.resolvePendingOutboundSend(
            rawOnchain: 100_000,
            pending: pending,
            isTxIncorporated: { $0 == "tx_success" },
            isTxFailed: { $0 == "tx_fail" }
        )
        XCTAssertEqual(bothResolved.amountSats, 0)
        XCTAssertTrue(bothResolved.entries.isEmpty)
    }

    func testRelaunchWithConcurrentDepositClearsOnIncorporation() {
        // gpt-6-astra P1 scenario:
        // App was killed before sync, restored on relaunch from cache.
        // During relaunch, an incoming deposit raised raw onchain to 120_000 (baseline was 100_000).
        // Since rawOnchain > baseline, rawDrop is 0.
        // The broadcast tx ("tx_mempool") is tracked in LDK with .pending status (not .succeeded).
        let pending = BalanceCalculator.PendingOutboundSend(
            isSendAll: false,
            baselineOnchainSats: 100_000,
            timestampSecs: 1_000_000,
            entries: [
                BalanceCalculator.TxEntry(txid: "tx_mempool", amountSats: 50_000)
            ]
        )

        // Under new policy, isTxIncorporated returns true for .pending status.
        let resolved = BalanceCalculator.resolvePendingOutboundSend(
            rawOnchain: 120_000,
            pending: pending,
            isTxIncorporated: { $0 == "tx_mempool" },
            isTxFailed: { _ in false }
        )
        XCTAssertEqual(resolved.amountSats, 0)

        // Effective balance immediately displays full deposit without stuck deduction.
        let effective = BalanceCalculator.calculateEffectiveBalances(
            rawOnchain: 120_000,
            rawSpendable: 115_000,
            pending: resolved
        )
        XCTAssertEqual(effective.onchain, 120_000)
        XCTAssertEqual(effective.spendable, 115_000)
    }

    func testPerTxidEntryRecordBroadcastAccumulation() {
        var pending = BalanceCalculator.PendingOutboundSend()

        // First broadcast: 30,000 sats with txid "tx_alpha"
        pending = BalanceCalculator.recordBroadcast(
            currentPending: pending,
            amountSats: 30_000,
            isSendAll: false,
            currentOnchain: 100_000,
            txid: "tx_alpha"
        )
        XCTAssertEqual(pending.entries.count, 1)
        XCTAssertEqual(pending.entries[0], BalanceCalculator.TxEntry(txid: "tx_alpha", amountSats: 30_000))
        XCTAssertEqual(pending.amountSats, 30_000)
        XCTAssertEqual(pending.txids, ["tx_alpha"])

        // Second broadcast: 20,000 sats with txid "tx_beta"
        pending = BalanceCalculator.recordBroadcast(
            currentPending: pending,
            amountSats: 20_000,
            isSendAll: false,
            currentOnchain: 70_000,
            txid: "tx_beta"
        )
        XCTAssertEqual(pending.entries.count, 2)
        XCTAssertEqual(pending.entries[0], BalanceCalculator.TxEntry(txid: "tx_alpha", amountSats: 30_000))
        XCTAssertEqual(pending.entries[1], BalanceCalculator.TxEntry(txid: "tx_beta", amountSats: 20_000))
        XCTAssertEqual(pending.amountSats, 50_000)
        XCTAssertEqual(pending.txids, ["tx_alpha", "tx_beta"])
    }

    func testBackwardCompatibilityCachedPendingDeserialization() {
        let ud = UserDefaults(suiteName: Constants.appGroupIdentifier)

        // 1. Test legacy format (flat txids without amount colons)
        ud?.set(Int64(50_000), forKey: "pending_outbound_onchain_sats")
        ud?.set(false, forKey: "pending_outbound_is_send_all")
        ud?.set(Int64(100_000), forKey: "pending_outbound_baseline_sats")
        ud?.set(Int64(1_000_000), forKey: "pending_outbound_timestamp")
        ud?.set("legacy_tx1,legacy_tx2", forKey: "pending_outbound_txids")

        let legacyLoaded = AppState.loadCachedPendingOutboundSend(from: ud)
        XCTAssertEqual(legacyLoaded.amountSats, 50_000)
        XCTAssertEqual(legacyLoaded.entries.count, 2)
        XCTAssertEqual(legacyLoaded.entries[0].txid, "legacy_tx1")
        XCTAssertEqual(legacyLoaded.entries[0].amountSats, 25_000)
        XCTAssertEqual(legacyLoaded.entries[1].txid, "legacy_tx2")
        XCTAssertEqual(legacyLoaded.entries[1].amountSats, 25_000)

        // 2. Test new format (txid:amount pairs)
        ud?.set(Int64(50_000), forKey: "pending_outbound_onchain_sats")
        ud?.set("new_tx1:30000,new_tx2:20000", forKey: "pending_outbound_txids")
        let newLoaded = AppState.loadCachedPendingOutboundSend(from: ud)
        XCTAssertEqual(newLoaded.amountSats, 50_000)
        XCTAssertEqual(newLoaded.entries.count, 2)
        XCTAssertEqual(newLoaded.entries[0].txid, "new_tx1")
        XCTAssertEqual(newLoaded.entries[0].amountSats, 30_000)
        XCTAssertEqual(newLoaded.entries[1].txid, "new_tx2")
        XCTAssertEqual(newLoaded.entries[1].amountSats, 20_000)

        // Clean up test values
        ud?.removeObject(forKey: "pending_outbound_onchain_sats")
        ud?.removeObject(forKey: "pending_outbound_is_send_all")
        ud?.removeObject(forKey: "pending_outbound_baseline_sats")
        ud?.removeObject(forKey: "pending_outbound_timestamp")
        ud?.removeObject(forKey: "pending_outbound_txids")
    }
}
