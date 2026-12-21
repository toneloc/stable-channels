import Foundation

extension ConfirmationPollingService {
    enum ResolveResult {
        case updated
        case unchanged
        case failed
    }

    private func resolve(
        payment: PaymentRecord,
        currentHeight: UInt32,
        using service: ConfirmationService? = nil,
        checksReceiveAddress: Bool = true
    ) async -> ResolveResult {
        let outcome = await (service ?? confirmationService).resolve(
            payment: payment,
            currentBlockHeight: currentHeight,
            checksReceiveAddress: checksReceiveAddress
        )
        return await applyResolvedOutcome(outcome, payment: payment, currentHeight: currentHeight, using: service)
    }

    func applyResolvedOutcome(
        _ outcome: ConfirmationOutcome,
        payment: PaymentRecord,
        currentHeight: UInt32,
        using service: ConfirmationService? = nil
    ) async -> ResolveResult {
        guard !Task.isCancelled else { return .unchanged }
        switch outcome {
        case .confirmed(let progress, let blockHeight):
            return applyConfirmedOutcome(
                payment: payment,
                progress: progress,
                blockHeight: blockHeight,
                currentHeight: currentHeight
            )
        case .notFound:
            return applyNotFoundOutcome(payment: payment)
        case .addressMismatch:
            return await applyAddressMismatchOutcome(
                payment: payment,
                currentHeight: currentHeight,
                using: service
            )
        case .error(let message):
            AuditService.log("CONFIRMATION_RESOLVE_FAILED", data: [
                "payment_id": "\(payment.id)",
                "error": message
            ])
            return .failed
        case .pending, .noTxid:
            return .unchanged
        }
    }

    private func applyConfirmedOutcome(
        payment: PaymentRecord,
        progress: ConfirmationProgress,
        blockHeight: UInt32,
        currentHeight: UInt32
    ) -> ResolveResult {
        // Skip redundant writes — only update if confirmations actually changed OR if block height changed (reorg)
        guard progress.display != payment.confirmations || blockHeight != payment.txBlockHeight else {
            return .unchanged
        }
        do {
            try databaseService.paymentRepo.updateConfirmations(
                paymentId: payment.id,
                paymentType: payment.paymentType,
                txBlockHeight: blockHeight,
                currentBlockHeight: currentHeight,
                expectedTxid: payment.txid
            )
            AuditService.log("CONFIRMATION_UPDATE", data: [
                "payment_id": "\(payment.id)",
                "confirmations": "\(progress.display)",
                "block_height": "\(blockHeight)"
            ])
            return .updated
        } catch {
            logger.error("Failed to update confirmations: \(error.localizedDescription)")
            return .failed
        }
    }

    private func applyNotFoundOutcome(payment: PaymentRecord) -> ResolveResult {
        // Only an authoritative "not found" may retire an old row; an outage must leave it
        // pollable so a later recovery can still confirm it.
        let now = Int64(Date().timeIntervalSince1970)
        // A fresh row the explorers have not indexed yet is still pending, not a failed lookup.
        guard ConfirmationPolicy.shouldFailUnfound(payment, now: now), let txid = payment.txid else {
            return .unchanged
        }
        do {
            guard try failDropped(txid: txid).failedAny else { return .unchanged }
            AuditService.log("STALE_PENDING_ONCHAIN_FAILED", data: [
                "payment_id": "\(payment.id)",
                "txid": payment.txid ?? ""
            ])
            return .updated
        } catch {
            logger.error("Failed to fail stale onchain row: \(error.localizedDescription)")
            return .failed
        }
    }

    private func applyAddressMismatchOutcome(
        payment: PaymentRecord,
        currentHeight: UInt32,
        using service: ConfirmationService?
    ) async -> ResolveResult {
        let txid = payment.txid ?? ""
        switch ConfirmationPolicy.receiveAddressMismatch(txid: txid, walletReceiveTxids: walletReceiveTxids()) {
        case .keepTxid:
            return await resolve(
                payment: payment,
                currentHeight: currentHeight,
                using: service,
                checksReceiveAddress: false
            )
        case .detachTxid:
            return clearMismatchedReceiveTxid(payment)
        case .retryLater:
            return .unchanged
        }
    }

    private func clearMismatchedReceiveTxid(_ payment: PaymentRecord) -> ResolveResult {
        let txid = payment.txid ?? ""
        let cleared: Bool
        do {
            cleared = try databaseService.paymentRepo.clearPaymentTxid(id: payment.id)
        } catch {
            logger.error("Failed to clear mismatched receive txid: \(error.localizedDescription)")
            return .failed
        }
        onReceiveTxidMismatch?(txid)
        AuditService.log("ONCHAIN_TXID_ADDRESS_MISMATCH", data: [
            "payment_id": "\(payment.id)",
            "txid": txid,
            "address": payment.address ?? ""
        ])
        return cleared ? .updated : .unchanged
    }
}
