import Foundation

extension ConfirmationPollingService {
    /// Fails a pending on-chain payment the WebSocket feed reported removed, but only once the block
    /// explorer also no longer knows its transaction. A feed report alone could fail a payment that
    /// still confirms; a send left pending after it really dropped blocks books repair. The check is
    /// queued, so `pollOnce` retries it until the explorer answers or the payment settles.
    func failIfDropped(txid: String) async {
        guard presenceProvider != nil,
              (try? databaseService.paymentRepo.hasPendingOnchainTx(txid: txid)) == true else { return }
        do {
            try databaseService.paymentRepo.deferRemovalCheck(txid: txid)
        } catch {
            AuditService.log("WEBSOCKET_REMOVAL_QUEUE_FAILED", data: ["error": "\(error)", "txid": txid])
        }
        await checkRemoval(txid: txid)
    }

    /// Retries the removal checks the explorer has not answered yet, one at a time: each answer is
    /// applied before the next lookup starts, so an absence never outlives a transaction that came
    /// back meanwhile.
    func retryRemovalChecks() async {
        let txids: [String]
        do {
            txids = try databaseService.paymentRepo.pendingRemovalChecks()
        } catch {
            AuditService.log("REMOVAL_CHECKS_READ_FAILED", data: ["error": "\(error)"])
            return
        }
        for txid in txids {
            guard !Task.isCancelled else { return }
            await checkRemoval(txid: txid)
        }
    }

    private func checkRemoval(txid: String) async {
        guard let presenceProvider else { return }
        let repo = databaseService.paymentRepo
        do {
            // Confirmed or failed since it was queued: nothing left to check.
            guard try repo.hasPendingOnchainTx(txid: txid) else {
                try repo.clearRemovalCheck(txid: txid)
                return
            }
            let known = await presenceProvider.isKnown(txid: txid)
            guard known == false else {
                AuditService.log("WEBSOCKET_REMOVAL_NOT_CONFIRMED", data: [
                    "txid": txid,
                    "explorer": known == true ? "known" : "unreachable"
                ])
                return
            }
            let dropped = try failDropped(txid: txid)
            try repo.clearRemovalCheck(txid: txid)
            AuditService.log("WEBSOCKET_DROPPED_TX_FAILED", data: [
                "txid": txid,
                "sends": "\(dropped.failedSends)",
                "receive_sats": dropped.failedReceiveSats.map { "\($0)" } ?? "none"
            ])
            onUpdate?()
        } catch {
            AuditService.log("WEBSOCKET_DROPPED_TX_FAIL_FAILED", data: ["error": "\(error)", "txid": txid])
        }
    }

    /// Fails the rows of a transaction the explorers no longer know and reports a failed receive's
    /// sats: the one place a dropped transaction is failed.
    func failDropped(txid: String) throws -> PaymentRepository.DroppedOnchainTx {
        let dropped = try databaseService.paymentRepo.failDroppedOnchainTx(txid: txid)
        if let sats = dropped.failedReceiveSats { onReceiveDropped?(txid, sats) }
        return dropped
    }
}
