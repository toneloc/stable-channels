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
    let databaseService: DatabaseService
    let blockHeightService: BlockHeightService
    let confirmationService: ConfirmationService
    /// Single-attempt lookups for manual refresh, so a user-initiated pull fails fast instead of
    /// sitting through the automatic poller's retry backoff (which can take minutes offline).
    private let manualTipProvider: BlockHeightProvider?
    private let manualConfirmationService: ConfirmationService?
    private let manualRefreshTimeout: Duration
    /// Second opinion before a send is failed: the WebSocket feed alone never fails one.
    let presenceProvider: (any TxPresenceProviding)?
    let logger = Logger(subsystem: "com.stablechannels", category: "confirmation")

    /// True while a poll cycle is in progress, prevents concurrent runs.
    private(set) var isPolling = false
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

    /// Called by BlockHeightService whenever the chain tip changes.
    /// Also safe to call manually for an initial sync on app launch.
    func pollOnce() async {
        guard beginPass() else { return }
        defer { finishPass() }

        var anyUpdated = completeOrFailStalePlaceholders()
        let currentHeight = blockHeightService.currentHeight
        guard currentHeight > 0 else {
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

        let result = await resolvePendingPayments(pending, currentHeight: currentHeight)
        guard !Task.isCancelled else { return }
        if result.anyUpdated { anyUpdated = true }
        await retryRemovalChecks()

        if anyUpdated {
            onUpdate?()
        }
        // With nothing pending no request was made and the tip is only cached, so there is no
        // evidence to report; staying silent keeps an existing "chain tip unavailable" banner.
        guard !pending.isEmpty else { return }
        onRefreshResult?(.completed(failedLookups: result.failedLookups))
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

        let result = await resolvePendingPayments(
            pending,
            currentHeight: currentHeight,
            using: manualConfirmationService ?? confirmationService
        )
        // Rows written before the deadline still notify observers.
        if result.anyUpdated { anyUpdated = true }
        try Task.checkCancellation()
        return .completed(failedLookups: result.failedLookups)
    }

    /// Starts a pass unless one is running; the pass ends with `finishPass`.
    func beginPass() -> Bool {
        guard !isPolling else { return false }
        isPolling = true
        return true
    }

    func finishPass() {
        isPolling = false
        let waiters = idleWaiters
        idleWaiters.removeAll()
        waiters.values.forEach { $0.resume() }
    }

    /// Ages out placeholders (onchain rows without a txid); returns whether any row changed. A placeholder
    /// whose candidate transaction the wallet still lists did arrive, so it completes instead of
    /// failing. Waits for a readable wallet, which tells the two apart.
    func completeOrFailStalePlaceholders() -> Bool {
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
}
