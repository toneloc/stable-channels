import Foundation

extension SpliceCoordinator {
    // MARK: - Negotiation Events & Broadcast Failure Checks

    func handleSplicePending(
        channelId: String,
        userChannelId: String,
        outpoint: SpliceOutpoint,
        ackToken: (any SpliceEventAcking)? = nil
    ) {
        auditLog("SPLICE_PENDING", [
            "channel_id": channelId,
            "user_channel_id": userChannelId,
            "funding_txo": "\(outpoint.txid):\(outpoint.vout)"
        ])

        node.refreshChannels()
        let eventKey = "negotiated:\(userChannelId):\(channelId):\(outpoint.txid)"
        guard persistSpliceEvent(
            eventKey: eventKey,
            channelId: channelId,
            userChannelId: userChannelId,
            txid: outpoint.txid,
            ackToken: ackToken
        ) { store in
            try store.recordNegotiatedEvent(
                channelId: channelId, userChannelId: userChannelId, outpoint: outpoint, lspSplice: expectsLspSplice
            )
        }, let store = host.currentStore() else {
            return
        }

        let ownership = SpliceEngine.classifyPendingSplice(
            isPendingUserMove: (try? store.isPendingSplice(txid: outpoint.txid)) == true,
            isLspSplice: (try? store.isLspSplice(txid: outpoint.txid)) == true
        )
        switch ownership {
        case .userMove:
            host.saveFunding(outpoint)
            host.isSweeping = true
            host.spliceTxid = outpoint.txid
            host.pendingSplice = nil
            host.refreshBalancesAndPosition()
            host.statusMessage = "Splice pending"
            startSpliceConfirmationMonitor(txid: outpoint.txid)
        case .lspSplice:
            host.saveFunding(outpoint)
            host.refreshBalancesAndPosition()
        case .unmatched:
            auditLog("SPLICE_TXID_UNMATCHED", [
                "channel_id": channelId,
                "user_channel_id": userChannelId,
                "txid": outpoint.txid
            ])
        }
    }

    @discardableResult
    func handleChannelReady(
        channelId: String,
        userChannelId: String,
        outpoint: SpliceOutpoint?,
        ackToken: (any SpliceEventAcking)? = nil
    ) -> Bool {
        node.refreshChannels()
        let eventKey = "ready:\(userChannelId):\(channelId):\(outpoint?.txid ?? "unknown")"
        return persistSpliceEvent(
            eventKey: eventKey,
            channelId: channelId,
            userChannelId: userChannelId,
            txid: outpoint?.txid ?? "",
            ackToken: ackToken
        ) { store in
            try store.recordReadyEvent(
                channelId: channelId, userChannelId: userChannelId, outpoint: outpoint, lspSplice: expectsLspSplice
            )
        }
    }

    func handleChannelClosed(channelId: String, userChannelId: String) {
        guard let txid = try? host.currentStore()?.getPendingSpliceTxid(
            userChannelId: userChannelId,
            channelId: channelId
        ) else {
            return
        }
        checkSpliceOfClosedChannel(txid: txid, channelId: channelId, userChannelId: userChannelId)
    }

    func logLspSpliceChange(_ change: LspSpliceChange, channelId: String, userChannelId: String, txid: String) {
        let name = switch change {
        case .negotiated: "LSP_SPLICE_NEGOTIATED"
        case .locked: "LSP_SPLICE_LOCKED"
        case .wasSpliceOut: "LSP_SPLICE_WAS_SPLICE_OUT"
        }
        auditLog(name, [
            "channel_id": channelId,
            "user_channel_id": userChannelId,
            "txid": txid
        ])
    }

    private func persistSpliceEvent(
        eventKey: String,
        channelId: String,
        userChannelId: String,
        txid: String,
        ackToken: (any SpliceEventAcking)?,
        _ record: (any SpliceStorePort) throws -> LspSpliceChange?
    ) -> Bool {
        guard let store = host.currentStore() else {
            ackToken?.deferAcknowledgement()
            auditLog("SPLICE_EVENT_PERSIST_FAILED", [
                "event_key": eventKey,
                "error": "Database unavailable for splice history"
            ])
            return false
        }
        do {
            if let change = try record(store) {
                logLspSpliceChange(change, channelId: channelId, userChannelId: userChannelId, txid: txid)
            }
            return true
        } catch {
            ackToken?.deferAcknowledgement()
            auditLog("SPLICE_EVENT_PERSIST_FAILED", [
                "event_key": eventKey,
                "error": error.localizedDescription
            ])
            return false
        }
    }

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
            let lspHolds = (capturedTxid == nil || capturedTxid?.isEmpty == true) && !expectsLspSplice
                ? try store.lspSpliceHoldsFailableSplice(rowId: pendingRowId)
                : false

            let action = SpliceEngine.negotiationFailureAction(
                capturedTxid: capturedTxid,
                expectsLspSplice: expectsLspSplice,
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
