import LDKNode
import XCTest
@testable import StableChannels

@MainActor
final class NodeStartFailureHandlerTests: XCTestCase {
    private var phases: [AppState.Phase] = []
    private var pendingRetryClears = 0
    private var isOffline = false
    private var isRunning = false
    private var startup: NodeStartupCoordinator!

    private let transient = NodeError.FeerateEstimationUpdateFailed(message: "HTTP 503")
    private let halt = NodeServiceError.storeIntegrityHalt(.managerMissing)

    override func setUp() async throws {
        phases = []
        pendingRetryClears = 0
        isOffline = false
        isRunning = false
        // The backoff never ends on its own, so no real retry runs.
        startup = NodeStartupCoordinator(
            sleep: { _ in try await Task.sleep(for: .seconds(600)) },
            log: { _, _ in },
            chainURLStore: UserDefaultsChainURLStore(defaults: makeIsolatedDefaults())
        )
    }

    override func tearDown() async throws {
        startup.reset()
    }

    private func makeHandler() -> NodeStartFailureHandler {
        NodeStartFailureHandler(
            startup: startup,
            isNetworkOffline: { self.isOffline },
            isNodeRunning: { self.isRunning },
            setPhase: { self.phases.append($0) },
            clearPendingOnlineRetry: { self.pendingRetryClears += 1 },
            probe: { "https://probe.example/api" },
            start: { _ in true }
        )
    }

    private func handle(_ error: Error) async -> Bool {
        var ranOffline = false
        await makeHandler().handle(error, failPrefix: "Node start failed") { ranOffline = true }
        return ranOffline
    }

    // MARK: - Existing outcomes

    func testOffline_runsTheOfflineStep() async {
        isOffline = true

        let ranOffline = await handle(transient)

        XCTAssertTrue(ranOffline)
        XCTAssertEqual(phases, [])
        XCTAssertFalse(startup.isRetrying)
    }

    func testTransientOnline_schedulesARetryOnTheSyncingScreen() async {
        let ranOffline = await handle(transient)

        XCTAssertFalse(ranOffline)
        XCTAssertEqual(phases, [.syncing])
        XCTAssertTrue(startup.isRetrying)
    }

    func testOtherFailure_stopsRetriesAndShowsTheError() async {
        _ = await handle(transient)

        _ = await handle(NodeServiceError.invalidSeedPhrase)

        XCTAssertEqual(
            phases.last,
            .error("Node start failed: \(NodeServiceError.invalidSeedPhrase.localizedDescription)")
        )
        XCTAssertEqual(pendingRetryClears, 1)
        XCTAssertFalse(startup.isRetrying)
    }

    func testExhaustedRetries_showTheNetworkError() {
        makeHandler().showRetrySchedule(.exhausted)

        XCTAssertEqual(phases, [.error(String(
            localized: "error_network_unstable_sync",
            defaultValue: "Could not sync your wallet. The network is unstable right now. Please try again."
        ))])
    }

    func testRetryGate_offlineShowsTheOfflinePage_runningSkips_otherwiseRuns() async {
        let run = makeHandler().retryRun()

        XCTAssertTrue(run.shouldRun())
        isRunning = true
        XCTAssertFalse(run.shouldRun())
        isRunning = false
        isOffline = true
        XCTAssertFalse(run.shouldRun())
        XCTAssertEqual(phases, [.offline])
        let probed = await run.probe()
        XCTAssertEqual(probed, "https://probe.example/api")
    }

    // MARK: - Store halt

    func testStoreHalt_showsTheHaltScreenEvenOffline() async {
        _ = await handle(transient)
        isOffline = true

        let ranOffline = await handle(halt)

        XCTAssertFalse(ranOffline, "The offline page's recovery would start the node again")
        XCTAssertEqual(phases.last, .storeHalt)
        XCTAssertEqual(pendingRetryClears, 1)
        XCTAssertFalse(startup.isRetrying)
    }

    func testHaltIfStoreHalt_showsTheHaltScreenAndStopsRetries() async {
        _ = await handle(transient)

        XCTAssertTrue(makeHandler().haltIfStoreHalt(halt))

        XCTAssertEqual(phases.last, .storeHalt)
        XCTAssertEqual(pendingRetryClears, 1)
        XCTAssertFalse(startup.isRetrying)
    }

    func testHaltIfStoreHalt_leavesOtherFailuresToTheCaller() {
        XCTAssertFalse(makeHandler().haltIfStoreHalt(transient))
        XCTAssertFalse(makeHandler().haltIfStoreHalt(NodeServiceError.invalidSeedPhrase))
        XCTAssertEqual(phases, [])
        XCTAssertEqual(pendingRetryClears, 0)
    }

    func testStoreHalt_isNotRetryableByEitherClassifier() {
        XCTAssertFalse(halt.isRetryableNodeStartError)
        XCTAssertFalse(halt.isRetryableEsploraStartupError)
        XCTAssertEqual(makeHandler().outcome(for: halt), .halt)
    }
}
