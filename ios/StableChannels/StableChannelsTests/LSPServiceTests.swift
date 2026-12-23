import LDKNode
import XCTest
@testable import StableChannels

private final class MockLspURLProtocol: URLProtocol {
    nonisolated(unsafe) static var handler: ((URLRequest) throws -> (HTTPURLResponse, Data))?
    nonisolated(unsafe) static var lastRequestBody: Data?

    override static func canInit(with _: URLRequest) -> Bool { true }
    override static func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        var body = request.httpBody
        if body == nil, let stream = request.httpBodyStream {
            stream.open()
            var data = Data()
            var buffer = [UInt8](repeating: 0, count: 1024)
            while stream.hasBytesAvailable {
                let count = stream.read(&buffer, maxLength: buffer.count)
                if count <= 0 { break }
                data.append(buffer, count: count)
            }
            stream.close()
            body = data
        }
        Self.lastRequestBody = body

        guard let handler = Self.handler else {
            client?.urlProtocol(self, didFailWithError: URLError(.badServerResponse))
            return
        }
        do {
            let (response, data) = try handler(request)
            client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
            client?.urlProtocol(self, didLoad: data)
            client?.urlProtocolDidFinishLoading(self)
        } catch {
            client?.urlProtocol(self, didFailWithError: error)
        }
    }

    override func stopLoading() {}
}

/// The switch must refuse before it ever touches the node, so a bare stub is enough.
private struct IdleNodeStub: NodeServiceProtocol {
    var node: Node? { nil }
    var isRunning: Bool { false }
    var nodeId: String { "" }
    var activeNetwork: Network? { nil }
    var channels: [ChannelDetails] { [] }
    var savedMnemonic: String? { nil }
    func start(network _: Network, esploraURL _: String, mnemonic _: String, lspConfig _: LSPConfig) async throws {}
    func stop() {}
    func syncWallets() throws {}
}

@MainActor
final class LSPServiceTests: XCTestCase {
    private func makeSession() -> URLSession {
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [MockLspURLProtocol.self]
        return URLSession(configuration: config)
    }

    override func tearDown() {
        MockLspURLProtocol.handler = nil
        MockLspURLProtocol.lastRequestBody = nil
        super.tearDown()
    }

    func testChannelExistsParsesTrueFalseAndFailsOpenOnErrors() async throws {
        let service = LSPService()
        let session = makeSession()
        let url = try XCTUnwrap(URL(string: "https://example.com/channel-exists"))

        MockLspURLProtocol.handler = { _ in
            (HTTPURLResponse(url: url, statusCode: 200, httpVersion: nil, headerFields: nil)!,
             Data("{\"exists\":true}".utf8))
        }
        let existsTrue = await service.channelExists(nodeId: "node-1", urlString: url.absoluteString, session: session)
        XCTAssertEqual(existsTrue, true)

        MockLspURLProtocol.handler = { _ in
            (HTTPURLResponse(url: url, statusCode: 200, httpVersion: nil, headerFields: nil)!,
             Data("{\"exists\":false}".utf8))
        }
        let existsFalse = await service.channelExists(nodeId: "node-1", urlString: url.absoluteString, session: session)
        XCTAssertEqual(existsFalse, false)

        MockLspURLProtocol.handler = { _ in
            (HTTPURLResponse(url: url, statusCode: 500, httpVersion: nil, headerFields: nil)!, Data())
        }
        let serverError = await service.channelExists(nodeId: "node-1", urlString: url.absoluteString, session: session)
        XCTAssertNil(serverError)

        let emptyNode = await service.channelExists(nodeId: "", urlString: url.absoluteString, session: session)
        XCTAssertNil(emptyNode)
    }

    func testCacheAndClearSpendableBackingRespectsNodeRunningState() throws {
        let suite = "LSPServiceTests.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }

        let service = LSPService()
        service.cacheSpendableBacking(42_000, isNodeRunning: false, sharedDefaults: defaults)
        XCTAssertEqual(defaults.integer(forKey: LSPService.spendableBackingCacheKey), 0)

        service.cacheSpendableBacking(42_000, isNodeRunning: true, sharedDefaults: defaults)
        XCTAssertEqual(defaults.integer(forKey: LSPService.spendableBackingCacheKey), 42_000)

        service.clearSpendableBacking(sharedDefaults: defaults)
        XCTAssertEqual(defaults.integer(forKey: LSPService.spendableBackingCacheKey), 0)
    }

    func testReregisterPushTokenPostsPayloadWhenTokenAndNodeIdExist() async throws {
        let suite = "LSPServiceTests.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        defaults.set("apns-token-123", forKey: "apns_device_token")

        let called = expectation(description: "push register request sent")
        let url = try XCTUnwrap(URL(string: "https://example.com/push-register"))
        MockLspURLProtocol.handler = { _ in
            called.fulfill()
            return (HTTPURLResponse(url: url, statusCode: 200, httpVersion: nil, headerFields: nil)!, Data())
        }

        let service = LSPService()
        service.reregisterPushTokenIfNeeded(
            nodeId: "02abcdef",
            userDefaults: defaults,
            urlString: url.absoluteString,
            session: makeSession()
        )

        await fulfillment(of: [called], timeout: 2.0)
        let body = try XCTUnwrap(MockLspURLProtocol.lastRequestBody)
        let json = try XCTUnwrap(JSONSerialization.jsonObject(with: body) as? [String: String])
        XCTAssertEqual(json["device_token"], "apns-token-123")
        XCTAssertEqual(json["node_id"], "02abcdef")
        XCTAssertEqual(json["platform"], "ios")
    }

    /// At launch the node may not exist yet; the token still goes out, with an empty node ID.
    func testRegisterPushTokenSendsTheTokenEvenBeforeTheNodeHasAnID() async throws {
        let url = try XCTUnwrap(URL(string: "https://example.com/push-register"))
        MockLspURLProtocol.handler = { _ in
            (HTTPURLResponse(url: url, statusCode: 200, httpVersion: nil, headerFields: nil)!, Data())
        }

        await LSPService.registerPushToken("apns-token-456", nodeId: "", url: url, session: makeSession())

        let body = try XCTUnwrap(MockLspURLProtocol.lastRequestBody)
        let json = try XCTUnwrap(JSONSerialization.jsonObject(with: body) as? [String: String])
        XCTAssertEqual(json["device_token"], "apns-token-456")
        XCTAssertEqual(json["node_id"], "")
        XCTAssertEqual(json["environment"], "sandbox")
    }

    /// A failed request is logged and dropped; it must not throw into app launch.
    func testRegisterPushTokenSurvivesANetworkError() async throws {
        let url = try XCTUnwrap(URL(string: "https://example.com/push-register"))
        MockLspURLProtocol.handler = { _ in throw URLError(.notConnectedToInternet) }

        await LSPService.registerPushToken("apns-token-789", nodeId: "02ab", url: url, session: makeSession())
    }

    func testSwitchLSPRejectsWithActiveChannelOrOffline() async {
        let service = LSPService(initialConfig: .default)
        let other = LSPConfig(alias: "other-lsp", pubkey: "02ab", address: "127.0.0.1:9735", token: nil)
        var succeeded = false

        let withChannel = await service.switchLSP(
            to: other, nodeService: IdleNodeStub(), chainURL: "", hasActiveChannel: true,
            onSuccess: { succeeded = true }
        )
        XCTAssertFalse(withChannel)

        let offline = await service.switchLSP(
            to: other, nodeService: IdleNodeStub(), chainURL: "", isOnline: false,
            onSuccess: { succeeded = true }
        )
        XCTAssertFalse(offline)
        XCTAssertFalse(succeeded)
        XCTAssertEqual(service.activeLSP, .default)
    }
}
