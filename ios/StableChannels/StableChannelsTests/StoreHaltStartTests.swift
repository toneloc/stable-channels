import LDKNode
import XCTest
@testable import StableChannels

/// Every app path that starts the node lands on the halt screen when the store has monitors but no manager.
@MainActor
final class StoreHaltStartTests: XCTestCase {
    private func makeHaltedAppState(phase: AppState.Phase) throws -> AppState {
        let dir = try makeTemporaryDirectory()
        try LdkStoreFixture.make(in: dir, LdkStoreFixture.monitor)
        let appState = AppState(
            nodeService: NodeService(dataDir: dir),
            networkMonitor: MockNetworkMonitor(initialStatus: .online)
        )
        appState.phase = phase
        return appState
    }

    func testNodeServiceStart_throwsTheHaltBeforeBuildingTheNode() async throws {
        let dir = try makeTemporaryDirectory()
        try LdkStoreFixture.make(in: dir, LdkStoreFixture.monitor)
        let service = NodeService(dataDir: dir)

        do {
            try await service.start(network: .bitcoin, esploraURL: Constants.primaryChainURL, mnemonic: "")
            XCTFail("A store with monitors and no manager must not start")
        } catch let NodeServiceError.storeIntegrityHalt(reason) {
            XCTAssertEqual(reason, .managerMissing)
        }
        XCTAssertFalse(service.isRunning)
    }

    func testRetryFromTheWalletScreen_showsTheHaltScreen() async throws {
        let appState = try makeHaltedAppState(phase: .wallet)

        await appState.retryConnection()

        XCTAssertEqual(appState.phase, .storeHalt)
        XCTAssertFalse(appState.isRetryingNodeStart)
    }

    func testForegroundRestart_showsTheHaltScreen() async throws {
        let appState = try makeHaltedAppState(phase: .wallet)

        await appState.restartNodeFromForeground()

        XCTAssertEqual(appState.phase, .storeHalt)
        XCTAssertFalse(appState.isRetryingNodeStart)
    }

    func testReconnectWhileHalted_isTurnedAway() async throws {
        let appState = try makeHaltedAppState(phase: .storeHalt)

        let ran = await appState.retryConnection()

        XCTAssertFalse(ran, "The halt is final until a restore; a reconnect must not start the node again")
        XCTAssertEqual(appState.phase, .storeHalt)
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

    /// From Settings the node can be stopped, so a reconnect during the check would start a node the restore wipes.
    func testRestoreFromSettings_holdsTheNodeFlowWhileTheGuardAsks() async throws {
        try await assertGuardKeepsHaltScreen(
            answer: #"{"exists":true}"#,
            expected: .activeChannelDetected,
            from: .wallet
        )
    }

    /// Coming back to the app during the check must not start the old node either; the start waits for the flow to end.
    func testForegroundDuringTheRestoreCheck_startsNoNode() async throws {
        let node = try CountingNodeService(dataDir: makeTemporaryDirectory())
        let appState = AppState(nodeService: node, networkMonitor: MockNetworkMonitor(initialStatus: .online))
        appState.phase = .wallet
        ChannelExistsURLProtocol.answer = #"{"exists":true}"#
        ChannelExistsURLProtocol.onRequest = {
            let foregrounded = DispatchSemaphore(value: 0)
            Task { @MainActor in
                await appState.restartNodeFromForeground()
                node.startsWhileAsking = node.startCount
                foregrounded.signal()
            }
            _ = foregrounded.wait(timeout: .now() + 10)
        }

        do {
            try await appState.restoreWalletFromMnemonic(Self.words)
            XCTFail("The guard must stop the restore")
        } catch let error as AppState.WalletRestoreError {
            XCTAssertEqual(error, .activeChannelDetected)
        }

        XCTAssertEqual(node.startsWhileAsking, 0, "The restore would wipe the wallet this start opens")
        // The restore was stopped, so the deferred start brings the old wallet's node back.
        let deadline = Date().addingTimeInterval(10)
        while node.startCount == 0, Date() < deadline {
            try await Task.sleep(for: .milliseconds(20))
        }
        XCTAssertEqual(node.startCount, 1)
        appState.nodeStartup.reset()
        NodeDirLock.shared.release()
    }

    private func assertGuardKeepsHaltScreen(
        answer: String?,
        expected: AppState.WalletRestoreError,
        from startPhase: AppState.Phase = .storeHalt
    ) async throws {
        let dir = try makeTemporaryDirectory()
        let appState = AppState(
            nodeService: NodeService(dataDir: dir),
            networkMonitor: MockNetworkMonitor(initialStatus: .online)
        )
        appState.phase = startPhase
        var phaseWhileAsking: AppState.Phase?
        var flowHeldWhileAsking = false
        ChannelExistsURLProtocol.answer = answer
        ChannelExistsURLProtocol.onRequest = {
            DispatchQueue.main.sync {
                MainActor.assumeIsolated {
                    phaseWhileAsking = appState.phase
                    flowHeldWhileAsking = appState.isNodeFlowInProgress
                }
            }
        }

        do {
            try await appState.restoreWalletFromMnemonic(Self.words)
            XCTFail("The guard must stop the restore")
        } catch let error as AppState.WalletRestoreError {
            XCTAssertEqual(error, expected)
        }

        XCTAssertEqual(phaseWhileAsking, startPhase, "The screen and its restore sheet must stay up")
        XCTAssertTrue(flowHeldWhileAsking, "A reconnect during the check must be turned away")
        XCTAssertEqual(appState.phase, startPhase)
        XCTAssertFalse(appState.isSyncing)
        XCTAssertFalse(appState.isNodeFlowInProgress)
    }
}

/// Counts starts and cancels each one, so no real node runs.
private final class CountingNodeService: NodeService {
    private(set) var startCount = 0
    var startsWhileAsking: Int?

    override func start(
        network _: Network,
        esploraURL _: String,
        mnemonic _: String,
        lspConfig _: LSPConfig
    ) async throws {
        startCount += 1
        throw CancellationError()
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
