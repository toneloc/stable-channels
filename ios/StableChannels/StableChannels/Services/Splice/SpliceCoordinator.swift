import Foundation

/// Owns the splice lifecycle: splice-out and sweep-to-channel starts, unsettled-surplus guard,
/// negotiation events, broadcast failure checks, and on-chain confirmation monitoring.
@MainActor
final class SpliceCoordinator {
    let node: any SpliceNodePort
    let chain: any SpliceChainPort
    let host: any SpliceStateHost
    let auditLog: (String, [String: String]) -> Void
    let nowSecs: () -> Int64
    let confirmationPollIntervalNs: UInt64

    var spliceConfirmationTask: Task<Void, Never>?
    var monitoredSpliceTxid: String?
    var spliceGeneration: UInt64 = 0
    var isCheckingSpliceFailures = false

    init(
        node: any SpliceNodePort,
        chain: any SpliceChainPort,
        host: any SpliceStateHost,
        auditLog: @escaping (String, [String: String]) -> Void = { AuditService.log($0, data: $1) },
        nowSecs: @escaping () -> Int64 = { Int64(Date().timeIntervalSince1970) },
        confirmationPollIntervalNs: UInt64 = 30_000_000_000
    ) {
        self.node = node
        self.chain = chain
        self.host = host
        self.auditLog = auditLog
        self.nowSecs = nowSecs
        self.confirmationPollIntervalNs = confirmationPollIntervalNs
    }

    var expectsLspSplice: Bool {
        host.expectsLspSplice(moveInFlight: host.pendingSplice != nil || host.spliceTxid != nil || host.isSweeping)
    }

    func stopMonitoring() {
        spliceConfirmationTask?.cancel()
        spliceConfirmationTask = nil
        monitoredSpliceTxid = nil
    }

    func resetState() {
        clearActiveSpliceLock()
        host.clearStoreCache()
    }

    func clearActiveSpliceLock(matchingTxid: String? = nil) {
        host.isSweeping = false
        stopMonitoring()
        host.pendingSplice = nil
        if let matchingTxid {
            if host.spliceTxid == matchingTxid {
                host.spliceTxid = nil
            }
        } else {
            host.spliceTxid = nil
        }
    }

    // MARK: - Unsettled Surplus Guard

    /// Blocks a spend that would consume sats owed to the LSP (#322, #344) until stability
    /// settlement completes, releasing only when remaining outbound capacity is zero.
    func ensureNoUnsettledSurplus(
        amountSats: UInt64,
        price overridePrice: Double? = nil,
        outboundCapacityMsat: UInt64? = nil
    ) throws {
        let price = overridePrice ?? host.accountingBTCPrice
        let evaluation = SpliceEngine.evaluateUnsettledSurplus(
            stableChannel: host.stableChannel,
            price: price,
            amountSats: amountSats,
            overrideCapacityMsat: outboundCapacityMsat,
            channels: node.channels
        )
        guard let evaluation else { return }
        if let totalChannels = evaluation.missingChannelTotal {
            auditLog("UNSETTLED_SURPLUS_NO_MATCHING_CHANNEL", [
                "user_channel_id": host.stableChannel.userChannelId,
                "total_channels": "\(totalChannels)"
            ])
        }
        if let owedUSD = evaluation.owedUSD {
            throw StabilitySpendError.surplusSettling(owedUSD: owedUSD)
        }
    }

    // MARK: - Splice Start (Splice-Out & Sweep Splice-In)

    func beginSpliceOut(amountSats: UInt64, address: String, channel: SpliceChannelIdentity) throws {
        guard !host.isSweeping else {
            throw SpliceOperationError.inProgress
        }
        try ensureNoUnsettledSurplus(amountSats: amountSats)
        guard let store = host.currentStore() else {
            throw SpliceOperationError.databaseUnavailable
        }
        do {
            try lockSplice(
                SpliceStartRequest(
                    paymentType: .spliceOut,
                    amountSats: amountSats,
                    price: host.accountingBTCPrice,
                    address: address,
                    selfSend: store.isOwnReceiveAddress(address, currentReceiveAddress: host.onchainReceiveAddress),
                    channel: channel
                ),
                store: store
            )
        } catch {
            auditLog("SPLICE_OUT_PERSISTENCE_FAILED", [
                "address": address,
                "amount_sats": "\(amountSats)",
                "error": error.localizedDescription
            ])
            throw SpliceOperationError.persistenceFailed(underlyingDescription: error.localizedDescription)
        }
        spliceGeneration &+= 1
        host.statusMessage = "Move pending..."
    }

    func sweepToChannel() {
        guard !host.isSweeping else {
            host.statusMessage = "Sweep already in progress"
            return
        }
        host.isSweeping = true
        host.statusMessage = "Starting move..."

        guard let channel = SpliceEngine.moveTargetChannel(in: node.channels) else {
            return failSweep(
                host.hasReadyChannel
                    ? "Move is available once the channel confirms"
                    : "No ready channel"
            )
        }
        guard let balances = node.spendableAndTotalOnchainSats() else {
            return failSweep("Could not read balances")
        }
        guard balances.spendable > 0 else {
            return failSweep("Insufficient onchain balance")
        }
        let sweepAmount = balances.spendable
        let request = SpliceStartRequest(
            paymentType: .spliceIn,
            amountSats: sweepAmount,
            price: host.spotOrBookedPrice,
            channel: SpliceChannelIdentity(
                userChannelId: channel.userChannelId,
                channelId: channel.channelId,
                previousFundingTxid: channel.fundingTxid
            )
        )
        guard let store = host.currentStore() else {
            return failSweep("Could not save pending move — move not started")
        }
        do {
            try lockSplice(request, store: store)
        } catch {
            auditLog("SWEEP_PERSISTENCE_FAILED", ["error": error.localizedDescription])
            return failSweep("Could not save pending move — move not started")
        }

        do {
            try startLockedSplice {
                try node.spliceInWithAll(
                    userChannelId: channel.userChannelId,
                    counterpartyNodeId: channel.counterpartyNodeId
                )
            }
            spliceGeneration &+= 1
            host.statusMessage = "Moving all onchain funds to channel..."
            auditLog("SWEEP_TO_CHANNEL", [
                "amount_sats": "\(sweepAmount)",
                "mode": "splice_in_with_all"
            ])
        } catch {
            host.statusMessage = "Sweep failed: \(error.localizedDescription)"
            auditLog("SWEEP_FAILED", ["error": error.localizedDescription])
        }
    }

    private func failSweep(_ message: String) {
        host.statusMessage = message
        host.isSweeping = false
    }

    func lockSplice(_ request: SpliceStartRequest, store: any SpliceStorePort) throws {
        let rowId = try store.recordSpliceStart(request)
        host.isSweeping = true
        host.pendingSplice = PendingSplice(
            paymentType: request.paymentType,
            amountSats: request.amountSats,
            address: request.address,
            rowId: rowId
        )
    }

    func startLockedSplice(_ nativeCall: () throws -> Void) throws {
        do {
            try nativeCall()
        } catch {
            cancelPendingSpliceStart()
            throw error
        }
        spliceStartAccepted()
    }

    func spliceStartAccepted() {
        guard let rowId = host.pendingSplice?.rowId, let store = host.currentStore() else { return }
        store.acceptSpliceStart(rowId: rowId)
    }

    func cancelPendingSpliceStart() {
        guard host.spliceTxid == nil else { return }
        host.isSweeping = false
        if let pending = host.pendingSplice, let store = host.currentStore() {
            store.failSpliceStart(rowId: pending.rowId)
        }
        host.pendingSplice = nil
        host.statusMessage = ""
    }
}
