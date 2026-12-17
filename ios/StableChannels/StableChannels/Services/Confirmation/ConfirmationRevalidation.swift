import Foundation

extension ConfirmationPollingService {
    /// Resolves pending payments concurrently (bounded) and applies each outcome in payment order as
    /// soon as it and every earlier one finished, so a deadline keeps what completed before it. After
    /// a cancellation nothing is written: a cancelled lookup returns `.error`. A "not found" may be
    /// stale by then, so those rows are looked up again one at a time, each applied before the next.
    func resolvePendingPayments(
        _ pending: [PaymentRecord],
        currentHeight: UInt32,
        using service: ConfirmationService? = nil
    ) async -> (anyUpdated: Bool, failedLookups: Int) {
        let activeService = service ?? confirmationService
        var anyUpdated = false
        var failedLookups = 0
        func lookUp(_ payment: PaymentRecord) async -> ConfirmationOutcome {
            await activeService.resolve(payment: payment, currentBlockHeight: currentHeight, checksReceiveAddress: true)
        }
        func apply(_ outcome: ConfirmationOutcome, _ payment: PaymentRecord) async {
            // applyResolvedOutcome writes nothing once the pass is cancelled.
            switch await applyResolvedOutcome(outcome, payment: payment, currentHeight: currentHeight, using: service) {
            case .updated: anyUpdated = true
            case .failed: failedLookups += 1
            case .unchanged: break
            }
        }
        var absent: [PaymentRecord] = []
        _ = await pending.boundedConcurrentMap { await lookUp($0) } inOrder: { payment, outcome in
            if case .notFound = outcome { absent.append(payment) } else { await apply(outcome, payment) }
        }
        for payment in absent {
            await apply(lookUp(payment), payment)
        }
        return (anyUpdated, failedLookups)
    }

    /// Revalidates both pending payments and recently completed payments (last ~12 blocks)
    /// against Esplora. Triggered during an offline gap or reorg event.
    func revalidateRecentPayments(windowDepth: UInt32 = 12) async {
        guard beginPass() else { return }
        defer { finishPass() }

        var anyUpdated = completeOrFailStalePlaceholders()
        // Refresh authoritative chain tip from Esplora first.
        guard let currentHeight = await blockHeightService.refresh(), currentHeight > 0 else {
            if anyUpdated { onUpdate?() }
            onRefreshResult?(.chainTipUnavailable)
            return
        }

        var failedLookups = 0

        // 1. Process pending payments
        do {
            let pending = try databaseService.paymentRepo.paymentsNeedingConfirmation()
            let pendingResult = await resolvePendingPayments(pending, currentHeight: currentHeight)
            if pendingResult.anyUpdated { anyUpdated = true }
            failedLookups += pendingResult.failedLookups
            guard !Task.isCancelled else { return }
        } catch {
            failedLookups += 1
            logger.error("Failed to load pending confirmations: \(error.localizedDescription)")
        }

        // 2. Revalidate recently confirmed payments (last ~12 blocks)
        do {
            let windowStart = currentHeight >= windowDepth ? currentHeight - windowDepth : 0
            let recentConfirmed = try databaseService.paymentRepo
                .recentConfirmedPayments(confirmedAfterHeight: windowStart)
            // Lookups run a few at a time; outcomes are applied one by one in payment order.
            let outcomes = await recentConfirmed.boundedConcurrentMap { [confirmationService] payment in
                await confirmationService.resolve(
                    payment: payment,
                    currentBlockHeight: currentHeight,
                    forceRecheck: true
                )
            }
            // Commit all revalidation updates in a single transaction instead of per-row autocommits.
            try databaseService.inTransaction {
                for (payment, outcome) in zip(recentConfirmed, outcomes) {
                    if Task.isCancelled { return }
                    let stepResult = applyRevalidatedOutcome(outcome, payment: payment, currentHeight: currentHeight)
                    if stepResult.updated { anyUpdated = true }
                    if stepResult.failed { failedLookups += 1 }
                }
            }
            guard !Task.isCancelled else { return }
        } catch {
            failedLookups += 1
            logger.error("Failed to load recently confirmed payments: \(error.localizedDescription)")
        }

        guard !Task.isCancelled else { return }
        if anyUpdated {
            onUpdate?()
        }
        onRefreshResult?(.completed(failedLookups: failedLookups))
    }

    private func applyRevalidatedOutcome(
        _ outcome: ConfirmationOutcome,
        payment: PaymentRecord,
        currentHeight: UInt32
    ) -> (updated: Bool, failed: Bool) {
        switch outcome {
        case .pending, .notFound:
            // Esplora reports transaction is no longer confirmed — downgrade to pending
            do {
                try databaseService.paymentRepo.downgradePaymentToPending(paymentId: payment.id)
                logger.warning(
                    "[Confirmation] Payment #\(payment.id) orphaned in reorg/gap — downgraded to pending."
                )
                AuditService.log("PAYMENT_REORG_DOWNGRADED", data: [
                    "payment_id": "\(payment.id)",
                    "txid": payment.txid ?? ""
                ])
                return (true, false)
            } catch {
                logger.error("Failed to downgrade payment: \(error.localizedDescription)")
                return (false, true)
            }
        case .confirmed(let progress, let blockHeight):
            guard blockHeight != payment.txBlockHeight || progress.display != payment.confirmations else {
                return (false, false)
            }
            do {
                try databaseService.paymentRepo.updateConfirmations(
                    paymentId: payment.id,
                    paymentType: payment.paymentType,
                    txBlockHeight: blockHeight,
                    currentBlockHeight: currentHeight,
                    expectedTxid: payment.txid
                )
                return (true, false)
            } catch {
                logger.error("Failed to update confirmations: \(error.localizedDescription)")
                return (false, true)
            }
        case .error:
            return (false, true)
        case .noTxid, .addressMismatch:
            // A completed row is only revalidated for reorgs, never re-attributed.
            return (false, false)
        }
    }
}
