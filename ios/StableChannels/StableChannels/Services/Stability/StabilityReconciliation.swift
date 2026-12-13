import Foundation

extension StabilityCoordinator {
    // MARK: - Pending Outgoing Reconciliation

    @discardableResult
    func reconcilePendingOutgoingStabilityPayment(status: String = "pending") -> Bool {
        reconcilePendingOutgoingStabilityPayment(
            repos: repositoryProvider.currentRepositories(),
            status: status
        )
    }

    func reconcilePendingOutgoingStabilityPayment(
        repos: StabilityRepositories?,
        status: String = "pending"
    ) -> Bool {
        guard let repos else { return false }
        // Always reload: the extension may have cleared or replaced the marker since it was last read.
        guard var pending = repos.stabilityRepo.loadPendingSend() else { return true }

        if pending.paymentId.isEmpty {
            switch resolveEmptyPaymentIdPendingSend(pending, repos: repos) {
            case .adopted(let resolved):
                pending = resolved
            case .cleared:
                return true
            case .blocked:
                return false
            }
        }

        let channel = bookSync.currentStableChannel()
        guard !channel.userChannelId.isEmpty else {
            return false
        }

        do {
            let amountUSD = pending.price > 0
                ? BitcoinUnits.usd(msats: pending.amountMsat, price: pending.price)
                : nil
            let persistence = try repos.paymentRepo.recordPaymentAndMaybeUpdateBacking(
                paymentId: pending.paymentId,
                paymentType: "stability",
                direction: "sent",
                amountMsat: pending.amountMsat,
                amountUSD: amountUSD,
                btcPrice: OnchainAmount.storedPrice(pending.price),
                status: status,
                userChannelId: channel.userChannelId,
                backingDeltaSats: -Int64(pending.amountMsat / 1000)
            )
            guard let backing = persistence.backingSats else {
                auditLogger.log("STABILITY_PAYMENT_RECONCILE_NO_BACKING", data: [
                    "payment_id": pending.paymentId,
                    "amount_msat": "\(pending.amountMsat)"
                ])
                return false
            }
            var updated = channel
            updated.backingSats = backing
            bookSync.applyStableChannel(updated)
            // Same rule as runStabilityCheck(): reload books from the DB row rather than
            // overwriting DB state with an in-memory snapshot.
            bookSync.loadChannelFromDB()
            repos.stabilityRepo.clearPendingSend()
            return true
        } catch {
            sharedState.setPendingPushPayment(true)
            auditLogger.log("STABILITY_PAYMENT_RECONCILE_FAILED", data: [
                "error": error.localizedDescription
            ])
            return false
        }
    }

    private enum EmptyPaymentIdResolution {
        case adopted(PendingStabilitySend)
        case cleared
        case blocked
    }

    private func resolveEmptyPaymentIdPendingSend(
        _ pending: PendingStabilitySend,
        repos: StabilityRepositories
    ) -> EmptyPaymentIdResolution {
        // Process died mid-keysend. Resolve the marker against LDK's payment
        // store instead of blocking sends forever.
        guard let candidates = nodeState.spontaneousOutboundPayments(
            amountMsat: pending.amountMsat,
            minTimestampSecs: pending.createdAt - 10
        ) else {
            sharedState.setPendingPushPayment(true)
            auditLogger.log("STABILITY_PAYMENT_RECONCILE_BLOCKED", data: [
                "error": "unresolved_send_marker"
            ])
            return .blocked
        }

        var firstSucceededId: String?
        var hasPending = false
        var firstFailedId: String?
        for candidate in candidates {
            switch candidate.status {
            case .succeeded:
                firstSucceededId = candidate.paymentId
            case .pending:
                hasPending = true
            case .failed:
                if firstFailedId == nil {
                    firstFailedId = candidate.paymentId
                }
            }
            if firstSucceededId != nil { break }
        }

        if let adoptedId = firstSucceededId {
            // Sats left the channel — adopt the id and replay the debit below
            // (recordPaymentAndMaybeUpdateBacking dedups on payment_id).
            repos.stabilityRepo.setPendingSendPaymentId(adoptedId)
            let updated = PendingStabilitySend(
                paymentId: adoptedId,
                amountMsat: pending.amountMsat,
                price: pending.price,
                createdAt: pending.createdAt
            )
            auditLogger.log("STABILITY_PAYMENT_MARKER_ADOPTED", data: [
                "payment_id": adoptedId,
                "amount_msat": "\(updated.amountMsat)"
            ])
            return .adopted(updated)
        } else if hasPending {
            // Still in flight — wait for a terminal state.
            return .blocked
        } else if let failedId = firstFailedId {
            // Send failed — no sats moved, no debit to record.
            repos.stabilityRepo.clearPendingSend()
            auditLogger.log("STABILITY_PAYMENT_SEND_MARKER_CLEARED", data: [
                "payment_id": failedId,
                "reason": "payment_failed"
            ])
            return .cleared
        } else if clock.nowSecs() - pending.createdAt > 120 {
            // No matching payment ever appeared — the send never left.
            repos.stabilityRepo.clearPendingSend()
            auditLogger.log("STABILITY_PAYMENT_SEND_MARKER_CLEARED", data: [
                "reason": "send_never_left",
                "amount_msat": "\(pending.amountMsat)"
            ])
            return .cleared
        } else {
            // Too young to declare dead — the payment store may not have caught up.
            return .blocked
        }
    }
}
