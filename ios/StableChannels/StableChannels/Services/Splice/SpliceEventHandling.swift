import Foundation

extension SpliceCoordinator {
    // MARK: - Inbound Splice & Channel Ready Events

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
        let fallbackKey = fallbackEventKey(
            "negotiated", userChannelId: userChannelId, channelId: channelId, txid: outpoint.txid
        )
        guard persistSpliceEvent(
            fallbackEventKey: fallbackKey,
            channelId: channelId,
            userChannelId: userChannelId,
            ackToken: ackToken
        ) { store in
            try store.recordNegotiatedEvent(
                channelId: channelId, userChannelId: userChannelId, outpoint: outpoint, lspSplice: expectsLspSplice
            )
        }, let store = host.currentStore() else {
            return
        }

        // A replay for a finished or unknown operation must not hijack in-memory splice state.
        let isPendingUserMove: Bool
        let isLspSplice: Bool
        do {
            isPendingUserMove = try store.isPendingSplice(txid: outpoint.txid)
            // Short-circuit so a failing isLspSplice lookup never aborts an already-matched Move.
            isLspSplice = isPendingUserMove ? false : try store.isLspSplice(txid: outpoint.txid)
        } catch {
            auditLog("SPLICE_OWNERSHIP_LOOKUP_FAILED", [
                "txid": outpoint.txid,
                "error": error.localizedDescription
            ])
            return
        }
        let ownership = SpliceEngine.classifyPendingSplice(
            isPendingUserMove: isPendingUserMove,
            isLspSplice: isLspSplice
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
        let resolvedTxid = outpoint?.txid ?? SpliceEngine.liveFunding(
            in: node.channels,
            userChannelId: userChannelId,
            channelId: channelId
        )?.txid
        let fallbackKey = fallbackEventKey(
            "ready", userChannelId: userChannelId, channelId: channelId, txid: resolvedTxid
        )
        return persistSpliceEvent(
            fallbackEventKey: fallbackKey,
            channelId: channelId,
            userChannelId: userChannelId,
            ackToken: ackToken
        ) { store in
            try store.recordReadyEvent(
                channelId: channelId, userChannelId: userChannelId, outpoint: outpoint, lspSplice: expectsLspSplice
            )
        }
    }

    @discardableResult
    func handleChannelClosed(channelId: String, userChannelId: String,
                             ackToken: (any SpliceEventAcking)? = nil) -> Bool {
        do {
            guard let store = host.currentStore() else {
                throw DatabaseError.executeFailed("Database unavailable for splice recovery")
            }
            try store.recordChannelClosed(userChannelId: userChannelId, channelId: channelId)
            if let txid = try store.getPendingSpliceTxid(userChannelId: userChannelId, channelId: channelId) {
                try store.deferFailureCheck(txid: txid, channelId: channelId, userChannelId: userChannelId)
                Task { [weak self] in await self?.retryPendingSpliceFailureChecks() }
            }
            return true
        } catch {
            ackToken?.deferAcknowledgement()
            auditLog("SPLICE_FAILURE_QUEUE_FAILED", ["error": error.localizedDescription])
            return false
        }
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

    private func fallbackEventKey(
        _ kind: String,
        userChannelId: String,
        channelId: String,
        txid: String?
    ) -> String {
        "\(kind):\(userChannelId):\(channelId):\(txid ?? "unknown")"
    }

    private func persistSpliceEvent(
        fallbackEventKey: String,
        channelId: String,
        userChannelId: String,
        ackToken: (any SpliceEventAcking)?,
        _ record: (any SpliceStorePort) throws -> SpliceEventPersistenceResult
    ) -> Bool {
        guard let store = host.currentStore() else {
            ackToken?.deferAcknowledgement()
            auditLog("SPLICE_EVENT_PERSIST_FAILED", [
                "event_key": fallbackEventKey,
                "error": "Database unavailable for splice history"
            ])
            return false
        }
        do {
            let result = try record(store)
            if let change = result.change {
                logLspSpliceChange(
                    change,
                    channelId: channelId,
                    userChannelId: userChannelId,
                    txid: result.resolvedTxid
                )
            }
            return true
        } catch {
            ackToken?.deferAcknowledgement()
            let failure = error as? SpliceEventPersistFailure
            auditLog("SPLICE_EVENT_PERSIST_FAILED", [
                "event_key": failure?.eventKey ?? fallbackEventKey,
                "error": (failure?.underlying ?? error).localizedDescription
            ])
            return false
        }
    }
}
