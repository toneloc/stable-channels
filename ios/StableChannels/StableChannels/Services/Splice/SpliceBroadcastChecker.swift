import Foundation
import OSLog

/// Outcome of asking Esplora whether it has ever heard of a txid.
public enum TxBroadcastStatus: Equatable, Sendable {
    case exists
    case notFound
    case inconclusive
}

/// Defines a contract for verifying whether a transaction made it on-chain/mempool.
public protocol SpliceBroadcastChecking: Sendable {
    func checkStatus(txid: String, endpointURLs: [String]) async -> TxBroadcastStatus
}

/// Checks whether Esplora has ever heard of a txid (broadcast, mempool, or confirmed) — used to
/// tell a genuinely abandoned/never-broadcast splice tx apart from a stale failure event for a
/// splice that did make it on-chain.
///
/// The result is tri-state:
/// - `.exists`: Any endpoint returned a successful (2xx) response for the tx.
/// - `.notFound`: Every reachable endpoint returned an explicit 404 across all retries.
/// - `.inconclusive`: Timeouts, 5xx, or network errors where non-existence cannot be proven.
public final class SpliceBroadcastChecker: SpliceBroadcastChecking, Sendable {
    private let urlSession: URLSession
    private let retries: Int
    private let retryDelayNanoseconds: UInt64
    private let sleeper: @Sendable (UInt64) async throws -> Void

    private static let logger = Logger(subsystem: "com.stablechannels.app", category: "SpliceBroadcastChecker")

    private enum EndpointOutcome {
        case exists
        case notFound
        case error
    }

    public init(
        urlSession: URLSession = .shared,
        retries: Int = 3,
        retryDelaySeconds: TimeInterval = 2.0,
        sleeper: @escaping @Sendable (UInt64) async throws -> Void = { try await Task.sleep(nanoseconds: $0) }
    ) {
        self.urlSession = urlSession
        self.retries = retries
        self.retryDelayNanoseconds = UInt64(retryDelaySeconds * 1_000_000_000)
        self.sleeper = sleeper
    }

    public func checkStatus(txid: String, endpointURLs: [String]) async -> TxBroadcastStatus {
        let normalizedTxid = txid.components(separatedBy: ":").first ?? txid
        // Not /status: Esplora answers it with 200 even for a txid it has never seen (#467).
        let requests: [(baseURL: String, url: URL)] = endpointURLs.compactMap { raw in
            let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
                .trimmingCharacters(in: CharacterSet(charactersIn: "/"))
            guard !trimmed.isEmpty, let url = URL(string: "\(trimmed)/tx/\(normalizedTxid)/hex") else {
                return nil
            }
            return (trimmed, url)
        }
        guard !requests.isEmpty else { return .inconclusive }

        for attempt in 0..<retries {
            let outcome = await queryAttempt(requests: requests, normalizedTxid: normalizedTxid)
            if outcome == .exists {
                return .exists
            }
            if attempt == retries - 1 {
                return outcome
            }
            do {
                try await sleeper(retryDelayNanoseconds)
            } catch {
                return .inconclusive
            }
        }
        return .inconclusive
    }

    /// Queries all configured endpoints concurrently per attempt, returning `.exists` as soon as
    /// any responds 2xx and `.notFound` only when every reachable endpoint returned 404.
    private func queryAttempt(
        requests: [(baseURL: String, url: URL)],
        normalizedTxid: String
    ) async -> TxBroadcastStatus {
        if requests.count == 1, let single = requests.first {
            let result = await fetchEndpoint(url: single.url, baseURL: single.baseURL, normalizedTxid: normalizedTxid)
            switch result {
            case .exists: return .exists
            case .notFound: return .notFound
            case .error: return .inconclusive
            }
        }

        return await withTaskGroup(of: EndpointOutcome.self) { group in
            for item in requests {
                group.addTask {
                    await self.fetchEndpoint(url: item.url, baseURL: item.baseURL, normalizedTxid: normalizedTxid)
                }
            }
            var allNotFound = true
            var anyReached = false
            while let result = await group.next() {
                switch result {
                case .exists:
                    group.cancelAll()
                    return .exists
                case .notFound:
                    anyReached = true
                case .error:
                    allNotFound = false
                }
            }
            return anyReached && allNotFound ? .notFound : .inconclusive
        }
    }

    private func fetchEndpoint(url: URL, baseURL: String, normalizedTxid: String) async -> EndpointOutcome {
        var request = URLRequest(url: url)
        request.httpMethod = "GET"
        request.timeoutInterval = 5.0

        do {
            let (_, response) = try await urlSession.data(for: request)
            guard let http = response as? HTTPURLResponse else {
                return .error
            }
            if (200...299).contains(http.statusCode) {
                return .exists
            }
            return http.statusCode == 404 ? .notFound : .error
        } catch {
            Self.logger
                .warning("Existence check for \(normalizedTxid) failed on \(baseURL): \(error.localizedDescription)")
            return .error
        }
    }
}
