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

    func testStoreHalt_isNotRetryableByEitherClassifier() {
        XCTAssertFalse(halt.isRetryableNodeStartError)
        XCTAssertFalse(halt.isRetryableEsploraStartupError)
        XCTAssertEqual(makeHandler().outcome(for: halt), .halt)
    }
}

/// Restore from the store-halt screen: its sheet lives on that screen, so the channel guard must answer while
/// the phase is still `.storeHalt`, or the "this closes your channel" prompt has no screen to show on.
@MainActor
final class StoreHaltRestoreTests: XCTestCase {
    private static let words = Array(repeating: "abandon", count: 11).joined(separator: " ") + " about"

    override func setUp() async throws {
        URLProtocol.registerClass(ChannelExistsURLProtocol.self)
    }

    override func tearDown() async throws {
        URLProtocol.unregisterClass(ChannelExistsURLProtocol.self)
        ChannelExistsURLProtocol.answer = nil
        ChannelExistsURLProtocol.onRequest = nil
    }

    func testRestoreWithALiveChannel_keepsTheHaltScreenWhileTheGuardAsks() async throws {
        try await assertGuardKeepsHaltScreen(answer: #"{"exists":true}"#, expected: .activeChannelDetected)
    }

    func testRestoreWithTheGuardUnavailable_keepsTheHaltScreenWhileTheGuardAsks() async throws {
        try await assertGuardKeepsHaltScreen(answer: nil, expected: .channelCheckUnavailable)
    }

    private func assertGuardKeepsHaltScreen(
        answer: String?,
        expected: AppState.WalletRestoreError
    ) async throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("halt-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        addTeardownBlock { try? FileManager.default.removeItem(at: dir) }
        let appState = AppState(
            nodeService: NodeService(dataDir: dir),
            networkMonitor: MockNetworkMonitor(initialStatus: .online)
        )
        appState.phase = .storeHalt
        var phaseWhileAsking: AppState.Phase?
        ChannelExistsURLProtocol.answer = answer
        ChannelExistsURLProtocol.onRequest = {
            DispatchQueue.main.sync { phaseWhileAsking = MainActor.assumeIsolated { appState.phase } }
        }

        do {
            try await appState.restoreWalletFromMnemonic(Self.words)
            XCTFail("The guard must stop the restore")
        } catch let error as AppState.WalletRestoreError {
            XCTAssertEqual(error, expected)
        }

        XCTAssertEqual(phaseWhileAsking, .storeHalt, "The halt screen and its restore sheet must stay up")
        XCTAssertEqual(appState.phase, .storeHalt)
        XCTAssertFalse(appState.isSyncing)
    }
}

/// Answers the LSP channel-exists check; a nil answer is a 503, the guard's "could not tell".
private final class ChannelExistsURLProtocol: URLProtocol {
    nonisolated(unsafe) static var answer: String?
    nonisolated(unsafe) static var onRequest: (() -> Void)?

    override class func canInit(with request: URLRequest) -> Bool {
        request.url?.absoluteString == Constants.lspChannelExistsURL
    }

    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        Self.onRequest?()
        let url = request.url!
        let status = Self.answer == nil ? 503 : 200
        let response = HTTPURLResponse(url: url, statusCode: status, httpVersion: nil, headerFields: nil)!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: Data((Self.answer ?? "").utf8))
        client?.urlProtocolDidFinishLoading(self)
    }

    override func stopLoading() {}
}
