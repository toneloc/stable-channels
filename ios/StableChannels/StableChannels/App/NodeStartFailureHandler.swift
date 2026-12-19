import Foundation

/// Routes a failed node start by `NodeStartupPolicy` and builds the steps of its automatic retries.
/// Holds no state of its own: retry state lives in `NodeStartupCoordinator`, the rest in the app.
@MainActor
struct NodeStartFailureHandler {
    let startup: NodeStartupCoordinator
    let isNetworkOffline: @MainActor () -> Bool
    let isNodeRunning: @MainActor () -> Bool
    let setPhase: @MainActor (AppState.Phase) -> Void
    let clearPendingOnlineRetry: @MainActor () -> Void
    /// Picks the provider a retry starts against.
    let probe: @MainActor () async -> String
    /// Starts the node against a provider; false when the start was turned away without running.
    let start: @MainActor (String) async -> Bool

    /// Classifies a failed node start for `NodeStartupPolicy`.
    func outcome(for error: Error) -> NodeStartupPolicy.FailureOutcome {
        let offline = isNetworkOffline()
        return NodeStartupPolicy.failureOutcome(
            isStoreHalt: error.isStoreIntegrityHalt,
            isNetworkOffline: offline,
            looksOffline: NetworkReachabilityEvaluator.shouldPresentOfflineNotice(
                error: error,
                isNetworkOffline: offline
            ),
            isRetryable: error.isRetryableNodeStartError
        )
    }

    /// Offline runs `onOffline`, a transient failure retries with backoff, a store halt shows the halt
    /// screen, anything else shows the error screen.
    func handle(_ error: Error, failPrefix: String, onOffline: () async -> Void) async {
        switch outcome(for: error) {
        case .offline:
            await onOffline()
        case .retry:
            retryLater(reason: error.localizedDescription)
        case .fail:
            stopRetrying()
            setPhase(.error("\(failPrefix): \(error.localizedDescription)"))
        case .halt:
            stopRetrying()
            setPhase(.storeHalt)
        }
    }

    /// Syncing while a retry is scheduled; once the budget is spent, the error screen, whose
    /// Try Again starts a fresh launch.
    func showRetrySchedule(_ schedule: NodeStartupCoordinator.RetrySchedule) {
        switch schedule {
        case .scheduled:
            setPhase(.syncing)
        case .exhausted:
            setPhase(.error(String(
                localized: "error_network_unstable_sync",
                defaultValue: "Could not sync your wallet. The network is unstable right now. Please try again."
            )))
        }
    }

    /// The node-start retry steps for `NodeStartupCoordinator`.
    func retryRun() -> NodeStartupCoordinator.RetryRun {
        NodeStartupCoordinator.RetryRun(
            shouldRun: {
                switch NodeStartupPolicy.retryGate(
                    isNodeRunning: isNodeRunning(),
                    isNetworkOffline: isNetworkOffline()
                ) {
                case .run:
                    return true
                case .skip:
                    return false
                case .offline:
                    // Offline recovery belongs to the network monitor, which calls retryConnection when back online.
                    setPhase(.offline)
                    return false
                }
            },
            // Re-probe providers so the retry doesn't start against the one that just stalled.
            probe: probe,
            start: start
        )
    }

    /// Keeps the syncing screen up and retries node start with backoff after a transient
    /// chain-source failure.
    private func retryLater(reason: String) {
        showRetrySchedule(startup.scheduleRetry(
            maxDelay: Constants.nodeStartRetryMaxDelay,
            maxRetries: Constants.nodeStartMaxRetries,
            reason: reason,
            run: retryRun()
        ))
    }

    private func stopRetrying() {
        startup.reset()
        clearPendingOnlineRetry()
    }
}

private extension Error {
    var isStoreIntegrityHalt: Bool {
        guard case .storeIntegrityHalt? = self as? NodeServiceError else { return false }
        return true
    }
}
