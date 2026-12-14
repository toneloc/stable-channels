import Foundation

/// File-based audit logging — port of src/audit.rs
enum AuditService {
    private static var logPath: String?
    static var onLog: ((String, [String: Any]) -> Void)?

    /// Size at which the log rotates. The previous file is kept as `<name>.1.<ext>`, so the
    /// log never uses much more than twice this on disk, however many events arrive.
    static var maxFileBytes: UInt64 = 5 * 1024 * 1024

    /// Formatting is thread safe, so one formatter serves every line.
    private static let timestampFormatter: ISO8601DateFormatter = {
        let formatter = ISO8601DateFormatter()
        formatter.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        return formatter
    }()

    static func setLogPath(_ path: String) {
        logPath = path
    }

    static func log(_ event: String, data: [String: Any]) {
        onLog?(event, data)
        guard let path = logPath, !path.isEmpty else { return }
        let entry: [String: Any] = [
            "ts": timestampFormatter.string(from: Date()),
            "event": event,
            "data": jsonSafe(data)
        ]
        guard let json = try? JSONSerialization.data(withJSONObject: entry),
              let text = String(data: json, encoding: .utf8) else { return }
        LogFile.append(text + "\n", to: path, maxBytes: maxFileBytes)
    }

    /// `JSONSerialization` raises, and the app crashes, on a value it cannot encode such as a `Date`;
    /// such values are logged as text.
    static func jsonSafe(_ data: [String: Any]) -> [String: Any] {
        data.mapValues { isJSONValue($0) ? $0 : String(describing: $0) }
    }

    /// Plain strings, integers, flags and their collections skip boxing the value for `isValidJSONObject`;
    /// anything else still takes that check, so each value is kept or turned to text exactly as before.
    private static func isJSONValue(_ value: Any) -> Bool {
        switch value {
        case is String, is Int, is Int64, is UInt64, is Int32, is UInt32, is Bool: true
        case let number as Double: number.isFinite
        case let array as [Any]: array.allSatisfy(isJSONValue)
        case let dictionary as [String: Any]: dictionary.values.allSatisfy(isJSONValue)
        default: JSONSerialization.isValidJSONObject(["value": value])
        }
    }
}
