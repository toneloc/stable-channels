import Foundation

extension SpliceCoordinator {
    // MARK: - Negotiation Failure & Broadcast Checks

    func handleSpliceNegotiationFailed(
        channelId: String,
        userChannelId: String,
        ackToken: (any SpliceEventAcking)? = nil
    ) {
        do {
            guard let store = host.currentStore() else {
                throw DatabaseError.executeFailed("Database unavailable for splice recovery")
            }
            let capturedTxid = try host.spliceTxid ?? store.getPendingSpliceTxid()
            let pendingRowId = host.pendingSplice?.rowId
            let expectsLsp = expectsLspSplice
            let lspHolds = (capturedTxid == nil || capturedTxid?.isEmpty == true) && !expectsLsp
                ? try store.lspSpliceHoldsFailableSplice(rowId: pendingRowId)
                : false

            let action = SpliceEngine.negotiationFailureAction(
                capturedTxid: capturedTxid,
                expectsLspSplice: expectsLsp,
                lspHoldsMove: lspHolds
            )
            switch action {
            case .deferNetworkCheck(let txid):
                try store.deferFailureCheck(txid: txid, channelId: channelId, userChannelId: userChannelId)
                Task { [weak self] in await self?.retryPendingSpliceFailureChecks() }
            case .logLspSpliceFailed:
                auditLog("LSP_SPLICE_FAILED", [
                    "channel_id": channelId,
                    "user_channel_id": userChannelId
                ])
            case .failPendingMove:
                guard store.failPendingSplice(rowId: pendingRowId) else {
                    throw DatabaseError.executeFailed("Could not persist splice failure")
                }
                teardownSpliceState(channelId: channelId, capturedTxid: nil, userChannelId: userChannelId)
            }
        } catch {
            ackToken?.deferAcknowledgement()
            auditLog("SPLICE_FAILURE_QUEUE_FAILED", ["error": error.localizedDescription])
        }
    }

    /// A splice cannot complete once its channel has closed; queues the check that fails it
    /// if its tx never reached the network so it stops blocking Move and on-chain sends (#467).
    func checkSpliceOfClosedChannel(txid: String, channelId: String, userChannelId: String) {
        do {
            try host.currentStore()?.deferFailureCheck(
                txid: txid, channelId: channelId, userChannelId: userChannelId
            )
        } catch {
            auditLog("SPLICE_FAILURE_QUEUE_FAILED", ["error": error.localizedDescription])
            return
        }
        Task { [weak self] in await self?.retryPendingSpliceFailureChecks() }
    }

    func retryPendingSpliceFailureChecks() async {
        guard !isCheckingSpliceFailures, let store = host.currentStore() else { return }
        isCheckingSpliceFailures = true
        defer { isCheckingSpliceFailures = false }
        do {
            let checks = try store.pendingFailureChecks()
            let urls = chain.chainLookupURLs
            let results = await checks.boundedConcurrentMap { [self] check in
                await (spliceGeneration, chain.checkBroadcastStatus(txid: check.txid, endpointURLs: urls))
            }
            for (check, (capturedGeneration, status)) in zip(checks, results) {
                guard !Task.isCancelled, host.currentStore() === store,
                      spliceGeneration == capturedGeneration else { continue }
                try applyBroadcastFailureResult(status, check: check, store: store)
            }
        } catch {
            auditLog("SPLICE_FAILURE_REPLAY_FAILED", ["error": error.localizedDescription])
        }
    }

    private func applyBroadcastFailureResult(
        _ status: TxBroadcastStatus,
        check: PendingSpliceFailureCheck,
        store: any SpliceStorePort
    ) throws {
        switch status {
        case .exists:
            try store.clearFailureCheck(txid: check.txid)
            auditLog("SPLICE_FAILED_IGNORED_STALE", ["splice_txid": check.txid])
        case .inconclusive:
            auditLog("SPLICE_FAILED_CHECK_INCONCLUSIVE", ["splice_txid": check.txid])
        case .notFound:
            let failed = try store.failUnbroadcastSplice(txid: check.txid)
            if failed && host.spliceTxid == check.txid {
                teardownSpliceState(
                    channelId: check.channelId,
                    capturedTxid: check.txid,
                    userChannelId: check.userChannelId,
                    reason: "txid_never_broadcast"
                )
            }
        }
    }

    func teardownSpliceState(
        channelId: String,
        capturedTxid: String?,
        userChannelId: String? = nil,
        reason: String? = nil
    ) {
        host.isSweeping = false
        stopMonitoring()
        host.pendingSplice = nil
        if let capturedTxid {
            if host.spliceTxid == capturedTxid {
                host.spliceTxid = nil
            }
        } else {
            host.spliceTxid = nil
        }
        host.sweepOnchainStart = 0
        var logData = ["channel_id": channelId]
        if let capturedTxid { logData["splice_txid"] = capturedTxid }
        if let userChannelId { logData["user_channel_id"] = userChannelId }
        if let reason { logData["reason"] = reason }
        auditLog("SPLICE_FAILED", logData)
        host.statusMessage = "Splice failed"
    }
}
