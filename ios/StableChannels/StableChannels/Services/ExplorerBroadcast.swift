import Foundation

/// Posts one raw transaction to one block explorer.
enum ExplorerBroadcast {
    enum Outcome: Sendable {
        /// The explorer's answer, normally the txid.
        case accepted(String)
        /// Why the explorer did not take it: its status and reply, or the transport error.
        case rejected(String)
    }

    /// Nil when `base` is not a usable URL.
    static func post(session: URLSession, base: String, hex: String) async -> Outcome? {
        guard let url = URL(string: base.trimmingCharacters(in: CharacterSet(charactersIn: "/")) + "/tx") else {
            return nil
        }
        var request = URLRequest(url: url)
        request.httpMethod = "POST"
        request.setValue("text/plain", forHTTPHeaderField: "Content-Type")
        request.httpBody = Data(hex.utf8)
        request.timeoutInterval = 10
        do {
            let (data, response) = try await session.data(for: request)
            let text = String(decoding: data, as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)
            let status = (response as? HTTPURLResponse)?.statusCode ?? 0
            return (200 ..< 300).contains(status) ? .accepted(text) : .rejected("\(status) \(text.prefix(200))")
        } catch {
            return .rejected(error.localizedDescription)
        }
    }
}
