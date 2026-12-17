import Foundation

extension SpliceCoordinator {
    // MARK: - Confirmation Monitoring & Completion

    func startSpliceConfirmationMonitor(txid: String) {
        let normalizedTxid = txid.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !normalizedTxid.isEmpty else { return }
        if monitoredSpliceTxid == normalizedTxid, spliceConfirmationTask != nil {
            return
        }

        spliceConfirmationTask?.cancel()
        monitoredSpliceTxid = normalizedTxid
        let monitorGeneration = spliceGeneration
        spliceConfirmationTask = Task { [weak self] in
            var walletSyncedForThisTxid = false
            while !Task.isCancelled {
                guard let self else { return }
                let endpointURLs = self.chain.chainLookupURLs
                if await self.chain.isTxConfirmed(normalizedTxid, endpointURLs: endpointURLs) {
                    if !walletSyncedForThisTxid {
                        let node = self.node
                        walletSyncedForThisTxid = await Task.detached(priority: .utility) {
                            (try? node.syncWallets()) != nil
                        }.value
                    }
                    if walletSyncedForThisTxid,
                       self.completeConfirmedSplice(
                           txid: normalizedTxid,
                           expectedGeneration: monitorGeneration
                       ) {
                        return
                    }
                }
                try? await Task.sleep(nanoseconds: self.confirmationPollIntervalNs)
            }
        }
    }

    func releaseStaleSpliceLock() {
        let hasPendingRow: Bool?
        if host.isSweeping, let store = host.currentStore() {
            do {
                hasPendingRow = try store.hasPendingSplice()
            } catch {
                auditLog("SPLICE_LOCK_CHECK_FAILED", ["error": error.localizedDescription])
                hasPendingRow = nil
            }
        } else {
            hasPendingRow = nil
        }
        let shouldRelease = SpliceCompletionPolicy.shouldReleaseStaleLock(
            isSweeping: host.isSweeping,
            hasSpliceTxid: host.spliceTxid != nil,
            isMonitoringConfirmation: spliceConfirmationTask != nil,
            hasPendingSpliceRow: hasPendingRow
        )
        guard shouldRelease else { return }
        host.isSweeping = false
        host.pendingSplice = nil
        auditLog("SPLICE_STALE_LOCK_RELEASED", [:])
    }

    func resumePendingSpliceConfirmation() {
        Task { [weak self] in await self?.retryPendingSpliceFailureChecks() }
        guard let store = host.currentStore() else { return }
        do {
            // Index live channel fundings once in O(C) rather than rescanning per recovery row.
            let fundingByKey = SpliceEngine.liveFundingIndex(in: node.channels)
            let lookup: (String, String) -> SpliceOutpoint? = { userChannelId, channelId in
                fundingByKey[SpliceChannelLookupKey(userChannelId: userChannelId, channelId: channelId)]
            }
            try store.recoverReadyEvents(liveFunding: lookup)
            try store.recoverUnboundNegotiations(liveFunding: lookup)
            try store.recoverClosedSpliceFailureChecks()
        } catch {
            auditLog("SPLICE_READY_RECOVERY_FAILED", ["error": error.localizedDescription])
        }
        let hasSplice: Bool
        let pendingTxid: String?
        do {
            hasSplice = try store.hasPendingSplice()
            guard hasSplice else {
                releaseStaleSpliceLock()
                return
            }
            host.isSweeping = true
            pendingTxid = try store.getPendingSpliceTxid()
        } catch {
            auditLog("SPLICE_RESUME_LOOKUP_FAILED", ["error": error.localizedDescription])
            return
        }
        guard let txid = pendingTxid else { return }
        let alreadyMonitoring = SpliceEngine.shouldSkipGenerationBumpOnResume(
            monitorActive: spliceConfirmationTask != nil,
            monitoredTxid: monitoredSpliceTxid,
            resumedTxid: txid
        )
        if !alreadyMonitoring {
            spliceGeneration &+= 1
        }
        host.spliceTxid = txid
        startSpliceConfirmationMonitor(txid: txid)
    }

    @discardableResult
    func completeConfirmedSplice(
        txid: String,
        expectedGeneration: UInt64
    ) -> Bool {
        guard let store = host.currentStore() else { return false }
        store.recoverCompletionAssignments()
        guard (try? store.canCompleteConfirmedSplice(txid: txid)) == true else {
            auditLog("SPLICE_COMPLETE_DEFERRED", ["txid": txid, "reason": "funding_not_locked"])
            return false
        }
        guard let channelClosed = try? store.channelExplicitlyClosed(forSplice: txid) else { return false }
        let price = host.accountingBTCPrice
        guard channelClosed || price > 0.0 else {
            auditLog("SPLICE_RECONCILE_DEFERRED", ["txid": txid, "reason": "no_trusted_price"])
            return false
        }

        host.refreshBalancesAndPosition()
        guard channelClosed || reconcileAndPersistBooks(txid: txid, price: price, store: store) else {
            return false
        }

        if spliceGeneration == expectedGeneration, let baseline = store.selfSendBaseline(
            txid: txid,
            baseline: host.depositBaseline,
            onchainSats: host.onchainBalanceSats,
            currentReceiveAddress: host.onchainReceiveAddress
        ) {
            host.absorbSelfSendBaseline(txid: txid, sats: baseline)
        }

        let completed = store.completeSpliceRow(txid: txid)
        guard completed else {
            auditLog("SPLICE_COMPLETE_DEFERRED", ["txid": txid, "reason": "db_not_completed"])
            return false
        }
        finalizeConfirmedSplice(txid: txid, expectedGeneration: expectedGeneration, completed: completed)
        return true
    }

    private func reconcileAndPersistBooks(txid: String, price: Double, store: any SpliceStorePort) -> Bool {
        var channel = host.stableChannel
        let repair: StabilityService.RepairResult?
        do {
            repair = try store.reconcileBooks(&channel, price: price)
        } catch {
            if case DatabaseError.missingChannelRow = error {
                // Recreate the row from in-memory state so the next poll can reconcile and complete.
                host.saveChannelToDB(preserveBacking: false)
            }
            auditLog("SPLICE_RECONCILE_DEFERRED", [
                "txid": txid,
                "reason": "persistence_failed",
                "error": error.localizedDescription
            ])
            return false
        }
        if let repair {
            channel.lastStabilityPayment = nowSecs()
            auditLog("SPLICE_OUT_STABLE_DEDUCTED", [
                "usd_deducted": "\(repair.usdDeducted)",
                "new_expected_usd": "\(channel.expectedUSD.amount)",
                "btc_price": "\(price)"
            ])
        }
        host.stableChannel = channel
        host.saveChannelToDB(preserveBacking: true)
        return true
    }

    private func finalizeConfirmedSplice(txid: String, expectedGeneration: UInt64, completed: Bool) {
        host.notifyPaymentsChanged()
        host.refreshBalancesAndPosition()

        if spliceGeneration == expectedGeneration {
            clearActiveSpliceLock(matchingTxid: txid)
            host.statusMessage = "Move confirmed"
            host.scheduleClearConfirmedStatus()
        } else {
            auditLog("SPLICE_CONFIRM_STALE_GENERATION", ["txid": txid])
        }
        auditLog("SPLICE_CONFIRMED", ["txid": txid, "completed_row": "\(completed)"])
    }
}
