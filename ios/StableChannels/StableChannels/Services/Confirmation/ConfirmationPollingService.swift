import Foundation
import os.log

/// Outcome of a manual confirmation refresh (History pull-to-refresh).
enum ConfirmationRefreshResult: Equatable {
    case completed(failedLookups: Int)
    case chainTipUnavailable
    case databaseUnavailable
    case timedOut

    /// User-facing error, or nil when every lookup succeeded.
    var errorMessage: String? {
        switch self {
        case .completed(let failedLookups):
            switch failedLookups {
            case 0:
                return nil
            case 1:
                return String(
                    localized: "history_refresh_failed_one",
                    defaultValue: "Couldn't check 1 transaction. Pull to try again."
                )
            default:
                return String(
                    localized: "history_refresh_failed_many",
                    defaultValue: "Couldn't check \(failedLookups) transactions. Pull to try again."
                )
            }
        case .chainTipUnavailable:
            return String(
                localized: "history_refresh_chain_unavailable",
                defaultValue: "Couldn't reach the block explorer. Pull to try again."
            )
        case .databaseUnavailable:
            return String(
                localized: "history_refresh_db_unavailable",
                defaultValue: "Payment history is unavailable right now."
            )
        case .timedOut:
            return String(
                localized: "history_refresh_timed_out",
                defaultValue: "Checking confirmations took too long. Pull to try again."
            )
        }
    }
}

@MainActor
final class ConfirmationPollingService {
    private let databaseService: DatabaseService
    private let blockHeightService: BlockHeightService
    private let confirmationService: ConfirmationService
    /// Single-attempt lookups for manual refresh, so a user-initiated pull fails fast instead of
    /// sitting through the automatic poller's retry backoff (which can take minutes offline).
    private let manualTipProvider: BlockHeightProvider?
    private let manualConfirmationService: ConfirmationService?
    private let manualRefreshTimeout: Duration
    /// Second opinion before a send is failed: the WebSocket feed alone never fails one.
    private let presenceProvider: (any TxPresenceProviding)?
    private let logger = Logger(subsystem: "com.stablechannels", category: "confirmation")

    /// True while a poll cycle is in progress, prevents concurrent runs.
    private var isPolling = false
    /// Manual refreshes waiting for the in-flight cycle to finish.
    private var idleWaiters: [UUID: CheckedContinuation<Void, Error>] = [:]

    /// Fires after each poll cycle. Observers should re-load their
    /// payment list to reflect updated confirmation state.
    var onUpdate: (@MainActor () -> Void)?
    var onRefreshResult: (@MainActor (ConfirmationRefreshResult) -> Void)?
    /// A receive the explorer confirmed gone, with the sats it failed.
    var onReceiveDropped: (@MainActor (_ txid: String, _ sats: Int64) -> Void)?
    /// Fires with a received row's txid after it was detached for not paying the row's address.
    var onReceiveTxidMismatch: (@MainActor (String) -> Void)?
    /// The txids the node's wallet lists as received, or nil when the wallet cannot be read.
    var walletReceiveTxids: @MainActor () -> Set<String>? = { nil }

    init(
        databaseService: DatabaseService,
        blockHeightService: BlockHeightService,
        confirmationService: ConfirmationService,
        manualTipProvider: BlockHeightProvider? = nil,
        manualConfirmationService: ConfirmationService? = nil,
        manualRefreshTimeout: Duration = .seconds(20),
        presenceProvider: (any TxPresenceProviding)? = nil
    ) {
        self.databaseService = databaseService
        self.blockHeightService = blockHeightService
        self.confirmationService = confirmationService
        self.manualTipProvider = manualTipProvider
        self.manualConfirmationService = manualConfirmationService
        self.manualRefreshTimeout = manualRefreshTimeout
        self.presenceProvider = presenceProvider
    }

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

    /// Retries the removal checks the explorer has not answered yet.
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
    private func failDropped(txid: String) throws -> PaymentRepository.DroppedOnchainTx {
        let dropped = try databaseService.paymentRepo.failDroppedOnchainTx(txid: txid)
        if let sats = dropped.failedReceiveSats { onReceiveDropped?(txid, sats) }
        return dropped
    }

    /// Called by BlockHeightService whenever the chain tip changes.
    /// Also safe to call manually for an initial sync on app launch.
    func pollOnce() async {
        guard !isPolling else { return }
        isPolling = true
        defer { finishPass() }

        var anyUpdated = completeOrFailStalePlaceholders()
        let currentHeight = blockHeightService.currentHeight
        guard currentHeight > 0 else {
            if await refreshOnchainSendAmounts() { anyUpdated = true }
            if anyUpdated { onUpdate?() }
            return
        }

        let pending: [PaymentRecord]
        do {
            pending = try databaseService.paymentRepo.paymentsNeedingConfirmation()
        } catch {
            logger.error("Failed to load pending confirmations: \(error.localizedDescription)")
            if anyUpdated { onUpdate?() }
            onRefreshResult?(.databaseUnavailable)
            return
        }

        var failedLookups = 0
        for payment in pending {
            guard !Task.isCancelled else { return }
            switch await resolve(payment: payment, currentHeight: currentHeight) {
            case .updated:
                anyUpdated = true
            case .failed:
                failedLookups += 1
            case .unchanged:
                break
            }
        }
        await retryRemovalChecks()
        if await refreshOnchainSendAmounts() { anyUpdated = true }

        if anyUpdated {
            onUpdate?()
        }
        // With nothing pending no request was made and the tip is only cached, so there is no
        // evidence to report; staying silent keeps an existing "chain tip unavailable" banner.
        guard !pending.isEmpty else { return }
        onRefreshResult?(.completed(failedLookups: failedLookups))
    }

    /// Manual refresh: waits for any in-flight cycle (instead of skipping), fetches a fresh
    /// chain tip and re-resolves pending payments. Reports a failed tip fetch or failed
    /// transaction lookups rather than treating them as success.
    func refresh() async throws -> ConfirmationRefreshResult {
        let deadline = ContinuousClock.now + manualRefreshTimeout
        let result = try await withThrowingTaskGroup(of: ConfirmationRefreshResult.self) { group in
            defer { group.cancelAll() }
            group.addTask { @MainActor in
                try await self.refreshPass()
            }
            group.addTask {
                try await ContinuousClock().sleep(until: deadline)
                return .timedOut
            }
            let result = try await group.next()!
            try Task.checkCancellation()
            return result
        }
        try Task.checkCancellation()
        onRefreshResult?(result)
        return result
    }

    private func waitUntilIdle() async throws {
        let id = UUID()
        try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
                if Task.isCancelled {
                    continuation.resume(throwing: CancellationError())
                } else {
                    idleWaiters[id] = continuation
                }
            }
        } onCancel: {
            Task { @MainActor [weak self] in
                self?.idleWaiters.removeValue(forKey: id)?.resume(throwing: CancellationError())
            }
        }
    }

    private func refreshPass() async throws -> ConfirmationRefreshResult {
        try Task.checkCancellation()
        while isPolling {
            try await waitUntilIdle()
        }
        try Task.checkCancellation()
        isPolling = true
        defer { finishPass() }

        var anyUpdated = completeOrFailStalePlaceholders()
        defer {
            if anyUpdated { onUpdate?() }
        }
        let currentHeight: UInt32
        do {
            let height: UInt32
            if let manualTipProvider {
                height = try await manualTipProvider.currentHeight()
            } else {
                height = try await blockHeightService.fetchHeight()
            }
            try Task.checkCancellation()
            guard height > 0, height >= blockHeightService.currentHeight else {
                return .chainTipUnavailable
            }
            // Reject stale responses before either the tip or payment records can change.
            blockHeightService.setHeightSilently(height)
            currentHeight = height
        } catch {
            try Task.checkCancellation()
            return .chainTipUnavailable
        }

        let pending: [PaymentRecord]
        do {
            pending = try databaseService.paymentRepo.paymentsNeedingConfirmation()
        } catch {
            logger.error("Failed to load pending confirmations: \(error.localizedDescription)")
            return .databaseUnavailable
        }

        var failedLookups = 0
        for payment in pending {
            try Task.checkCancellation()
            switch await resolve(
                payment: payment,
                currentHeight: currentHeight,
                using: manualConfirmationService ?? confirmationService
            ) {
            case .updated: anyUpdated = true
            case .failed: failedLookups += 1
            case .unchanged: break
            }
        }

        if await refreshOnchainSendAmounts() { anyUpdated = true }
        try Task.checkCancellation()
        return .completed(failedLookups: failedLookups)
    }

    /// Start the receipt lookup without blocking the send or running unrelated confirmation checks.
    func refreshSendAllReceipt(txid: String) async {
        guard let payment = databaseService.paymentRepo.payment(paymentId: txid) else { return }
        do {
            if try await refreshOnchainSendAmounts(for: payment) { onUpdate?() }
        } catch {
            logger.error("Failed to update onchain send amounts: \(error.localizedDescription)")
        }
    }

    private func refreshOnchainSendAmounts() async -> Bool {
        var updated = false
        do {
            for payment in try databaseService.paymentRepo.onchainSendsMissingAmounts() {
                guard !Task.isCancelled else { break }
                if try await refreshOnchainSendAmounts(for: payment) { updated = true }
            }
        } catch {
            logger.error("Failed to update onchain send amounts: \(error.localizedDescription)")
        }
        return updated
    }

    private func refreshOnchainSendAmounts(for payment: PaymentRecord) async throws -> Bool {
        guard payment.isAwaitingOnchainAmounts, !payment.isFailed,
              let txid = payment.txid, let address = payment.address,
              let amounts = await confirmationService.sendAmounts(for: txid, paysTo: address),
              !Task.isCancelled else { return false }
        return try databaseService.paymentRepo.applyOnchainSendAmounts(amounts, to: payment)
    }

    private func finishPass() {
        isPolling = false
        let waiters = idleWaiters
        idleWaiters.removeAll()
        waiters.values.forEach { $0.resume() }
    }

    /// Revalidates both pending payments and recently completed payments (last ~12 blocks)
    /// against Esplora. Triggered during an offline gap or reorg event.
    func revalidateRecentPayments(windowDepth: UInt32 = 12) async {
        guard !isPolling else { return }
        isPolling = true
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
            for payment in pending {
                guard !Task.isCancelled else { return }
                switch await resolve(payment: payment, currentHeight: currentHeight) {
                case .updated:
                    anyUpdated = true
                case .failed:
                    failedLookups += 1
                case .unchanged:
                    break
                }
            }
        } catch {
            failedLookups += 1
            logger.error("Failed to load pending confirmations: \(error.localizedDescription)")
        }

        // 2. Revalidate recently confirmed payments (last ~12 blocks)
        do {
            let windowStart = currentHeight >= windowDepth ? currentHeight - windowDepth : 0
            let recentConfirmed = try databaseService.paymentRepo
                .recentConfirmedPayments(confirmedAfterHeight: windowStart)
            for payment in recentConfirmed {
                guard !Task.isCancelled else { return }
                let outcome = await confirmationService.resolve(
                    payment: payment,
                    currentBlockHeight: currentHeight,
                    forceRecheck: true
                )
                switch outcome {
                case .pending, .notFound:
                    // Esplora reports transaction is no longer confirmed — downgrade to pending
                    do {
                        try databaseService.paymentRepo.downgradePaymentToPending(paymentId: payment.id)
                        anyUpdated = true
                        logger
                            .warning(
                                "[Confirmation] Payment #\(payment.id) orphaned in reorg/gap — downgraded to pending."
                            )
                        AuditService.log("PAYMENT_REORG_DOWNGRADED", data: [
                            "payment_id": "\(payment.id)",
                            "txid": payment.txid ?? ""
                        ])
                    } catch {
                        failedLookups += 1
                        logger.error("Failed to downgrade payment: \(error.localizedDescription)")
                    }
                case .confirmed(let progress, let blockHeight):
                    if blockHeight != payment.txBlockHeight || progress.display != payment.confirmations {
                        do {
                            try databaseService.paymentRepo.updateConfirmations(
                                paymentId: payment.id,
                                paymentType: payment.paymentType,
                                txBlockHeight: blockHeight,
                                currentBlockHeight: currentHeight
                            )
                            anyUpdated = true
                        } catch {
                            failedLookups += 1
                            logger.error("Failed to update confirmations: \(error.localizedDescription)")
                        }
                    }
                case .error:
                    failedLookups += 1
                case .noTxid, .addressMismatch:
                    // A completed row is only revalidated for reorgs, never re-attributed.
                    break
                }
            }
        } catch {
            failedLookups += 1
            logger.error("Failed to load recently confirmed payments: \(error.localizedDescription)")
        }

        if await refreshOnchainSendAmounts() { anyUpdated = true }
        guard !Task.isCancelled else { return }
        if anyUpdated {
            onUpdate?()
        }
        onRefreshResult?(.completed(failedLookups: failedLookups))
    }

    private enum ResolveResult {
        case updated
        case unchanged
        case failed
    }

    /// Ages out placeholders (onchain rows without a txid); returns whether any row changed. A placeholder
    /// whose candidate transaction the wallet still lists did arrive, so it completes instead of
    /// failing. Waits for a readable wallet, which tells the two apart.
    private func completeOrFailStalePlaceholders() -> Bool {
        let cutoff = ConfirmationPolicy.staleCutoff(now: Int64(Date().timeIntervalSince1970))
        guard let walletTxids = walletReceiveTxids() else { return false }
        do {
            let completed = try databaseService.onchainRepo.completeStalePlaceholders(
                createdBefore: cutoff,
                walletTxids: walletTxids
            )
            if completed > 0 {
                AuditService.log("STALE_TXIDLESS_RECEIVE_COMPLETED", data: ["txidless_rows": "\(completed)"])
            }
            let failed = try databaseService.onchainRepo.failStalePlaceholders(createdBefore: cutoff)
            if failed > 0 {
                AuditService.log("STALE_PENDING_ONCHAIN_FAILED", data: ["txidless_rows": "\(failed)"])
            }
            return completed + failed > 0
        } catch {
            logger.error("Failed to age out placeholders: \(error.localizedDescription)")
            return false
        }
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
        guard !Task.isCancelled else { return .unchanged }
        switch outcome {
        case .confirmed(let progress, let blockHeight):
            // Skip redundant writes — only update if confirmations actually changed OR if block height changed (reorg)
            guard progress.display != payment.confirmations || blockHeight != payment.txBlockHeight
            else { return .unchanged }
            do {
                try databaseService.paymentRepo.updateConfirmations(
                    paymentId: payment.id,
                    paymentType: payment.paymentType,
                    txBlockHeight: blockHeight,
                    currentBlockHeight: currentHeight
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
        case .notFound:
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
        case .addressMismatch:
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
