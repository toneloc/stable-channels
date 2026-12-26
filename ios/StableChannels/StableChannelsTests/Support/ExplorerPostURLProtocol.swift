import Foundation

extension URLProtocol {
    /// Finishes the request with this answer.
    func respond(_ url: URL, _ status: Int, _ body: String) {
        let response = HTTPURLResponse(url: url, statusCode: status, httpVersion: nil, headerFields: nil)!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: Data(body.utf8))
        client?.urlProtocolDidFinishLoading(self)
    }
}

extension URLRequest {
    /// The body as sent: URLSession hands a URLProtocol the body as a stream.
    var sentBody: Data? {
        if let httpBody { return httpBody }
        guard let stream = httpBodyStream else { return nil }
        stream.open()
        defer { stream.close() }
        var data = Data()
        var buffer = [UInt8](repeating: 0, count: 1024)
        while stream.hasBytesAvailable {
            let count = stream.read(&buffer, maxLength: buffer.count)
            if count <= 0 { break }
            data.append(buffer, count: count)
        }
        return data
    }
}

/// Answers `POST /tx` per explorer host, so tests can make one explorer slow or silent.
final class ExplorerPostURLProtocol: URLProtocol {
    enum Behavior {
        case accept(String)
        case reject(status: Int, body: String)
        /// Answers with the txid after this many seconds.
        case acceptAfter(TimeInterval, String)
        /// Never answers; the request ends only by its timeout or a cancel.
        case stall
    }

    /// Requests arrive on URLSession threads, hence the lock.
    private static let lock = NSLock()
    private static var behaviors: [String: Behavior] = [:]

    static func set(_ behaviors: [String: Behavior]) {
        lock.lock()
        defer { lock.unlock() }
        self.behaviors = behaviors
    }

    static var session: URLSession {
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [ExplorerPostURLProtocol.self]
        return URLSession(configuration: config)
    }

    override class func canInit(with _: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        let url = request.url!
        Self.lock.lock()
        let behavior = Self.behaviors[url.host ?? ""] ?? .reject(status: 503, body: "")
        Self.lock.unlock()
        switch behavior {
        case let .accept(txid): respond(url, 200, txid)
        case let .reject(status, body): respond(url, status, body)
        case let .acceptAfter(delay, txid):
            DispatchQueue.global().asyncAfter(deadline: .now() + delay) { self.respond(url, 200, txid) }
        case .stall: break
        }
    }

    override func stopLoading() {}
}
