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
            let capturedTxid = try store.getPendingSpliceTxid(userChannelId: userChannelId, channelId: channelId)
            let expectsLsp = expectsLspSplice
            var pendingRowId: Int64?
            if capturedTxid?.isEmpty != false, !expectsLsp {
                pendingRowId = try store.unnegotiatedRowId(
                    userChannelId: userChannelId, channelId: channelId, matching: host.pendingSplice?.rowId
                )
            }
            let lspHolds = try pendingRowId.map { try store.lspSpliceHoldsFailableSplice(rowId: $0) } ?? false
            let action = SpliceEngine.negotiationFailureAction(
                capturedTxid: capturedTxid,
                expectsLspSplice: expectsLsp,
                lspHoldsMove: lspHolds
            )
            switch action {
            case .keepNegotiatedSplice(let txid):
                auditLog("SPLICE_FEE_BUMP_FAILED", ["splice_txid": txid])
            case .logLspSpliceFailed:
                auditLog("LSP_SPLICE_FAILED", [
                    "channel_id": channelId,
                    "user_channel_id": userChannelId
                ])
            case .failPendingMove:
                guard let pendingRowId else { return }
                guard store.failPendingSplice(rowId: pendingRowId) else {
                    throw DatabaseError.executeFailed("Could not persist splice failure")
                }
                if host.spliceTxid == nil {
                    teardownSpliceState(channelId: channelId, capturedTxid: nil, userChannelId: userChannelId)
                }
            }
        } catch {
            ackToken?.deferAcknowledgement()
            auditLog("SPLICE_FAILURE_QUEUE_FAILED", ["error": error.localizedDescription])
        }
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
            // A pre-upgrade failure check may refer to a rejected fee bump.
            guard try store.channelExplicitlyClosed(forSplice: check.txid) else {
                try store.clearFailureCheck(txid: check.txid)
                return
            }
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
        clearActiveSpliceLock(matchingTxid: capturedTxid)
        var logData = ["channel_id": channelId]
        if let capturedTxid { logData["splice_txid"] = capturedTxid }
        if let userChannelId { logData["user_channel_id"] = userChannelId }
        if let reason { logData["reason"] = reason }
        auditLog("SPLICE_FAILED", logData)
        host.statusMessage = "Splice failed"
    }
}
