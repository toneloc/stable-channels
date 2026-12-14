import Foundation

/// Owns the foreground stability settlement cycle: check, claim, recheck, keysend, book repair,
/// pending-send reconciliation, and incoming/outgoing settlement event handling.
@MainActor
final class StabilityCoordinator {
    let node: any StabilityNodePort
    let bookHost: any StabilityBookHost
    let priceSnapshot: @MainActor () -> StabilityPriceSnapshot
    let sharedMarkers: StabilitySharedMarkers
    let auditLog: (String, [String: String]) -> Void
    let nowTimeInterval: () -> TimeInterval

    var nowSecs: Int64 { Int64(nowTimeInterval()) }

    init(
        node: any StabilityNodePort,
        bookHost: any StabilityBookHost,
        priceSnapshot: @escaping @MainActor () -> StabilityPriceSnapshot,
        sharedMarkers: StabilitySharedMarkers,
        auditLog: @escaping (String, [String: String]) -> Void = { AuditService.log($0, data: $1) },
        nowTimeInterval: @escaping () -> TimeInterval = { Date().timeIntervalSince1970 }
    ) {
        self.node = node
        self.bookHost = bookHost
        self.priceSnapshot = priceSnapshot
        self.sharedMarkers = sharedMarkers
        self.auditLog = auditLog
        self.nowTimeInterval = nowTimeInterval
    }

    // MARK: - Foreground Check Cycle

    func runStabilityCheck() {
        let repos = bookHost.currentRepositories()
        let pendingSendCleared = reconcilePendingOutgoingStabilityPayment(repos: repos)
        let priceSnap = priceSnapshot()
        let price = priceSnap.accountingPrice
        if pendingSendCleared, price.isFinite, price > 0 {
            bookHost.refreshBalancesAndPosition()
            let current = bookHost.currentStableChannel()
            if current.backingSats > current.stableReceiverBTC.sats {
                // Re-read the clock-dependent accounting price after refreshing balances in case it expired.
                repairBooksAboveLiveBalance(repos: repos, price: priceSnapshot().accountingPrice)
            }
        }

        let now = nowSecs
        let sc = bookHost.currentStableChannel()
        let preflightOutcome = StabilityEngine.preflight(
            StabilityPreflightInputs(
                hasDatabase: repos != nil,
                hasPendingSendInFlight: !pendingSendCleared,
                accountingPrice: price,
                isPriceQuarantined: priceSnap.isQuarantined,
                stableChannel: sc,
                nowSecs: now
            ),
            hasAnyChannel: { [node] in node.hasChannels },
            readAwaitsLspBooks: { [bookHost] in bookHost.awaitsLspBooks() }
        )

        let dollarsFromPar: Double
        let percentFromPar: Double
        switch preflightOutcome {
        case .noAction:
            return
        case .skip(let reason):
            logSkippedIntent(reason, userChannelId: sc.userChannelId, totalChannels: 0)
            return
        case let .needsChannelSizing(dollars, percent):
            dollarsFromPar = dollars
            percentFromPar = percent
        }

        // Only pay-eligible ticks read full channel capacities, and sync age is read only when amountMsat > 0.
        let channels = node.currentChannels()
        let intent = StabilityEngine.finalizeDecision(
            dollarsFromPar: dollarsFromPar,
            percentFromPar: percentFromPar,
            price: price,
            channels: channels,
            userChannelId: sc.userChannelId,
            readSyncAge: { [node] in node.lightningSyncAgeSecs() }
        )

        let decision: SettlementDecision
        switch intent {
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
        guard let reloadedChannel = claimAndRecheck(decision, channels: channels, repos: repos) else { return }
        guard let paymentId = sendSignedSettlement(decision, channel: reloadedChannel, repos: repos) else { return }
        persistSentSettlement(paymentId, decision: decision, reloadedChannel: reloadedChannel, repos: repos, now: now)
    }

    private func claimAndRecheck(
        _ decision: SettlementDecision,
        channels: [StabilityChannelState],
        repos: StabilityRepositories
    ) -> StableChannel? {
        let amountMsat = decision.amountMsat
        // Claim the durable send slot (cross-process atomic via BEGIN IMMEDIATE).
        // If the NSE — or a previous run — already holds it, abort this run.
        guard repos.stabilityRepo.claimPendingSend(amountMsat: amountMsat, price: decision.price) else {
            auditLog("STABILITY_PAYMENT_SKIPPED", [
                "reason": "pending_send_already_claimed"
            ])
            return nil
        }

        // Re-validate books from DB now that the send is claimed.
        // An ordinary-send reconcile or incoming settlement may have committed since tick top.
        bookHost.loadChannelFromDB()
        let reloadedChannel = bookHost.currentStableChannel()
        let recheck = StabilityEngine.recheckSettlement(
            channel: reloadedChannel,
            price: decision.price,
            in: channels
        )
        if recheck.missingReadyChannel {
            logNoMatchingChannel(userChannelId: reloadedChannel.userChannelId, totalChannels: channels.count)
        }
        guard recheck.amountMsat == amountMsat else {
            repos.stabilityRepo.clearPendingSend()
            auditLog("STABILITY_SKIP", [
                "reason": "books_changed_after_decision",
                "claimed_amount_msat": "\(amountMsat)",
                "rechecked_amount_msat": "\(recheck.amountMsat)"
            ])
            return nil
        }
        return reloadedChannel
    }

    private func sendSignedSettlement(
        _ decision: SettlementDecision,
        channel: StableChannel,
        repos: StabilityRepositories
    ) -> String? {
        let amountMsat = decision.amountMsat
        do {
            // Signed-only (issue #270): attach only the signed STABILITY_PAYMENT_V1
            // envelope on 13377333 — the legacy [1] marker is gone. If the envelope
            // cannot be built, skip the payment entirely; the next tick retries.
            guard let envelope = TradeProtocol.buildSignedStabilitySettlement(
                channelId: channel.channelId,
                amountMsat: amountMsat,
                direction: TradeProtocol.stabilityDirectionUserToLsp,
                expectedUSD: channel.expectedUSD.amount,
                sign: { message in try node.signMessage(message) }
            ) else {
                repos.stabilityRepo.clearPendingSend()
                auditLog("STABILITY_PAYMENT_SKIPPED", [
                    "reason": "settlement_envelope_failed",
                    "channel_id": channel.channelId,
                    "amount_msat": "\(amountMsat)"
                ])
                return nil
            }
            return try node.sendStabilityPayment(
                amountMsat: amountMsat,
                to: channel.counterparty,
                tlvs: [StabilityTLVRecord(typeNum: Constants.signedStabilityTLVType, value: envelope)]
            )
        } catch NodeServiceError.staleLightningSync {
            // The wrapper's send-boundary gate fired (sync went stale after the precheck
            // above). Send never happened — release the claim and retry next tick.
            repos.stabilityRepo.clearPendingSend()
            auditLog("STABILITY_PAYMENT_SKIPPED", [
                "reason": "stale_lightning_sync"
            ])
            return nil
        } catch {
            repos.stabilityRepo.clearPendingSend()
            auditLog("STABILITY_PAYMENT_FAILED", [
                "error": error.localizedDescription
            ])
            return nil
        }
    }

    private func persistSentSettlement(
        _ paymentId: String,
        decision: SettlementDecision,
        reloadedChannel: StableChannel,
        repos: StabilityRepositories,
        now: Int64
    ) {
        let amountMsat = decision.amountMsat
        let guardSaved = repos.stabilityRepo.setPendingSendPaymentId(paymentId)
        sharedMarkers.recordLastStabilitySent(nowTimeInterval())
        guard guardSaved else {
            sharedMarkers.setPendingPushPayment(true)
            auditLog("STABILITY_PAYMENT_PERSISTENCE_FAILED", [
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
                paymentId: paymentId,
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
            bookHost.loadChannelFromDB()
            markStabilityPaymentAttempted(at: now)
            repos.stabilityRepo.clearPendingSend()

            auditLog("STABILITY_PAYMENT_SENT", [
                "amount_msat": "\(amountMsat)",
                "dollars_from_par": "\(decision.dollarsFromPar)",
                "percent_from_par": "\(decision.percentFromPar)",
                "btc_price": "\(decision.price)"
            ])
        } catch {
            // The send already succeeded. Keep the durable marker and block all later sends
            // until the payment row and backing delta can be committed together.
            markStabilityPaymentAttempted(at: now)
            sharedMarkers.setPendingPushPayment(true)
            auditLog("STABILITY_PAYMENT_PERSISTENCE_FAILED", [
                "error": error.localizedDescription
            ])
        }
    }

    private func markStabilityPaymentAttempted(at now: Int64) {
        var updated = bookHost.currentStableChannel()
        updated.lastStabilityPayment = now
        updated.paymentMade = true
        bookHost.applyStableChannel(updated)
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
        auditLog("STABILITY_PAYMENT_SKIPPED", data)
    }

    func logNoMatchingChannel(userChannelId: String, totalChannels: Int) {
        auditLog("STABILITY_SETTLEMENT_NO_MATCHING_CHANNEL", [
            "user_channel_id": userChannelId,
            "total_channels": "\(totalChannels)"
        ])
    }

    private func logStabilityPaymentCapped(_ cap: SettlementCap?) {
        guard let cap else { return }
        auditLog("STABILITY_PAYMENT_CAPPED", [
            "uncapped_msat": "\(cap.uncappedMsat)",
            "capped_msat": "\(cap.cappedMsat)",
            "residue_msat": "\(cap.residueMsat)"
        ])
    }
}
