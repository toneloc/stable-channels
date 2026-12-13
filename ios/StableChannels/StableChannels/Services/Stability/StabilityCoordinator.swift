import Foundation

/// Owns the foreground stability settlement cycle: check, claim, recheck, keysend, book repair,
/// pending-send reconciliation, and incoming/outgoing settlement event handling.
@MainActor
final class StabilityCoordinator {
    let lightningSender: any StabilityLightningSending
    let signatureVerifier: any StabilitySignatureVerifying
    let nodeState: any StabilityNodeStateProviding
    let repositoryProvider: any StabilityRepositoryProviding
    let priceProvider: any StabilityPriceProviding
    let bookSync: any StabilityBookSyncing
    let auditLogger: any StabilityAuditLogging
    let clock: any StabilityClock
    let sharedState: any StabilitySharedStateStoring

    init(
        lightningSender: any StabilityLightningSending,
        signatureVerifier: any StabilitySignatureVerifying,
        nodeState: any StabilityNodeStateProviding,
        repositoryProvider: any StabilityRepositoryProviding,
        priceProvider: any StabilityPriceProviding,
        bookSync: any StabilityBookSyncing,
        auditLogger: any StabilityAuditLogging,
        clock: any StabilityClock,
        sharedState: any StabilitySharedStateStoring
    ) {
        self.lightningSender = lightningSender
        self.signatureVerifier = signatureVerifier
        self.nodeState = nodeState
        self.repositoryProvider = repositoryProvider
        self.priceProvider = priceProvider
        self.bookSync = bookSync
        self.auditLogger = auditLogger
        self.clock = clock
        self.sharedState = sharedState
    }

    // MARK: - Foreground Check Cycle

    func runStabilityCheck() {
        let repos = repositoryProvider.currentRepositories()
        let pendingSendCleared = reconcilePendingOutgoingStabilityPayment(repos: repos)
        let priceSnap = priceProvider.priceSnapshot()
        let price = priceSnap.accountingPrice
        if pendingSendCleared, price > 0 {
            bookSync.refreshBalancesAndPosition()
            let current = bookSync.currentStableChannel()
            if current.backingSats > current.stableReceiverBTC.sats {
                repairBooksAboveLiveBalance(repos: repos, price: price)
            }
        }

        let now = clock.nowSecs()
        let readyToEvaluate = pendingSendCleared && price > 0 && repos != nil
        let sc = bookSync.currentStableChannel()
        let channels = readyToEvaluate ? nodeState.currentChannels() : []
        let snapshot = StabilitySnapshot(
            hasDatabase: repos != nil,
            hasPendingSendInFlight: !pendingSendCleared,
            price: price > 0 ? price : priceSnap.displayPrice,
            isPriceTrusted: price > 0 ? true : priceSnap.isTrustedForAccounting,
            isPriceQuarantined: priceSnap.isQuarantined,
            isPriceStale: price > 0 ? false : priceSnap.isPriceStale,
            stableChannel: sc,
            channels: channels,
            lightningSyncAgeSecs: readyToEvaluate ? nodeState.lightningSyncAgeSecs() : nil,
            nowSecs: now
        )

        let decision: SettlementDecision
        switch StabilityEngine.decide(snapshot) {
        case .noAction:
            return
        case .skip(let reason):
            logSkippedIntent(reason, userChannelId: sc.userChannelId, totalChannels: channels.count)
            return
        case .pay(let settled):
            decision = settled
        }

        logStabilityPaymentCapped(decision.cap)
        guard let repos else { return }
        executeSettlement(decision, channels: channels, repos: repos, now: now)
    }

    private func executeSettlement(
        _ decision: SettlementDecision,
        channels: [StabilityChannelState],
        repos: StabilityRepositories,
        now: Int64
    ) {
        let amountMsat = decision.amountMsat

        // Claim the durable send slot (cross-process atomic via BEGIN IMMEDIATE).
        // If the NSE — or a previous run — already holds it, abort this run.
        guard repos.stabilityRepo.claimPendingSend(amountMsat: amountMsat, price: decision.price) else {
            auditLogger.log("STABILITY_PAYMENT_SKIPPED", data: [
                "reason": "pending_send_already_claimed"
            ])
            return
        }

        // Re-validate books from DB now that the send is claimed.
        // The decision above was made on the tick-top snapshot; an ordinary-send reconcile or
        // incoming settlement may have committed since, leaving the books already on par.
        bookSync.loadChannelFromDB()
        let reloadedChannel = bookSync.currentStableChannel()
        let recheck = StabilityEngine.recheckSettlement(
            channel: reloadedChannel,
            price: decision.price,
            in: channels
        )
        if recheck.missingReadyChannel {
            logNoMatchingChannel(userChannelId: reloadedChannel.userChannelId, totalChannels: channels.count)
        }
        let recheckedAmountMsat = recheck.amountMsat
        if recheckedAmountMsat != amountMsat {
            repos.stabilityRepo.clearPendingSend()
            auditLogger.log("STABILITY_SKIP", data: [
                "reason": "books_changed_after_decision",
                "claimed_amount_msat": "\(amountMsat)",
                "rechecked_amount_msat": "\(recheckedAmountMsat)"
            ])
            return
        }

        // Send stability payment
        let paymentId: String
        do {
            // Signed-only (issue #270): attach only the signed STABILITY_PAYMENT_V1
            // envelope on 13377333 — the legacy [1] marker is gone. If the envelope
            // cannot be built, skip the payment entirely; the next tick retries.
            guard let envelope = TradeProtocol.buildSignedStabilitySettlement(
                channelId: reloadedChannel.channelId,
                amountMsat: amountMsat,
                direction: TradeProtocol.stabilityDirectionUserToLsp,
                expectedUSD: reloadedChannel.expectedUSD.amount,
                sign: { message in try lightningSender.signMessage(message) }
            ) else {
                repos.stabilityRepo.clearPendingSend()
                auditLogger.log("STABILITY_PAYMENT_SKIPPED", data: [
                    "reason": "settlement_envelope_failed",
                    "channel_id": reloadedChannel.channelId,
                    "amount_msat": "\(amountMsat)"
                ])
                return
            }
            paymentId = try lightningSender.sendStabilityPayment(
                amountMsat: amountMsat,
                to: reloadedChannel.counterparty,
                tlvs: [StabilityTLVRecord(typeNum: Constants.signedStabilityTLVType, value: envelope)]
            )
        } catch NodeServiceError.staleLightningSync {
            // The wrapper's send-boundary gate fired (sync went stale after the precheck
            // above). Send never happened — release the claim and retry next tick.
            repos.stabilityRepo.clearPendingSend()
            auditLogger.log("STABILITY_PAYMENT_SKIPPED", data: [
                "reason": "stale_lightning_sync"
            ])
            return
        } catch {
            repos.stabilityRepo.clearPendingSend()
            auditLogger.log("STABILITY_PAYMENT_FAILED", data: [
                "error": error.localizedDescription
            ])
            return
        }

        let paymentIdString = "\(paymentId)"
        let guardSaved = repos.stabilityRepo.setPendingSendPaymentId(paymentIdString)
        sharedState.recordLastStabilitySent(at: clock.nowTimeInterval())
        guard guardSaved else {
            sharedState.setPendingPushPayment(true)
            auditLogger.log("STABILITY_PAYMENT_PERSISTENCE_FAILED", data: [
                "error": "payment_sent_but_id_guard_update_failed"
            ])
            return
        }

        do {
            let paidUSD = StabilityService.settlementPaidUSD(
                dollarsFromPar: decision.dollarsFromPar,
                amountMsat: amountMsat,
                price: decision.price
            )
            _ = try repos.paymentRepo.recordPaymentAndMaybeUpdateBacking(
                paymentId: paymentIdString,
                paymentType: "stability",
                direction: "sent",
                amountMsat: amountMsat,
                amountUSD: paidUSD,
                btcPrice: decision.price,
                status: "pending",
                userChannelId: reloadedChannel.userChannelId,
                backingDeltaSats: -Int64(amountMsat / 1000)
            )
            // Reload books directly from the row: recordPaymentAndMaybeUpdateBacking
            // atomically decremented backing_sats in SQLite. Re-reading from DB ensures we
            // do not overwrite any concurrent ordinary-send reconcile with stale in-memory state.
            bookSync.loadChannelFromDB()
            markStabilityPaymentAttempted(at: now)
            repos.stabilityRepo.clearPendingSend()

            auditLogger.log("STABILITY_PAYMENT_SENT", data: [
                "amount_msat": "\(amountMsat)",
                "dollars_from_par": "\(decision.dollarsFromPar)",
                "percent_from_par": "\(decision.percentFromPar)",
                "btc_price": "\(decision.price)"
            ])
        } catch {
            // The send already succeeded. Keep the durable marker and block all later sends
            // until the payment row and backing delta can be committed together.
            markStabilityPaymentAttempted(at: now)
            sharedState.setPendingPushPayment(true)
            auditLogger.log("STABILITY_PAYMENT_PERSISTENCE_FAILED", data: [
                "error": error.localizedDescription
            ])
        }
    }

    private func markStabilityPaymentAttempted(at now: Int64) {
        var updated = bookSync.currentStableChannel()
        updated.lastStabilityPayment = now
        updated.paymentMade = true
        bookSync.applyStableChannel(updated)
    }

    private func logSkippedIntent(_ reason: StabilitySkipReason, userChannelId: String, totalChannels: Int) {
        guard let auditReason = reason.auditReason else { return }
        var data: [String: String] = ["reason": auditReason]
        if case .zeroSettlementAmount(let dollarsFromPar, let missingReadyChannel) = reason {
            if missingReadyChannel {
                logNoMatchingChannel(userChannelId: userChannelId, totalChannels: totalChannels)
            }
            data["dollars_from_par"] = "\(dollarsFromPar)"
        } else if case .staleLightningSync(let syncAgeSecs, let cap) = reason {
            logStabilityPaymentCapped(cap)
            data["sync_age_secs"] = syncAgeSecs.map { "\($0)" } ?? "never"
        }
        auditLogger.log("STABILITY_PAYMENT_SKIPPED", data: data)
    }

    func logNoMatchingChannel(userChannelId: String, totalChannels: Int) {
        auditLogger.log("STABILITY_SETTLEMENT_NO_MATCHING_CHANNEL", data: [
            "user_channel_id": userChannelId,
            "total_channels": "\(totalChannels)"
        ])
    }

    private func logStabilityPaymentCapped(_ cap: SettlementCap?) {
        guard let cap else { return }
        auditLogger.log("STABILITY_PAYMENT_CAPPED", data: [
            "uncapped_msat": "\(cap.uncappedMsat)",
            "capped_msat": "\(cap.cappedMsat)",
            "residue_msat": "\(cap.residueMsat)"
        ])
    }
}
