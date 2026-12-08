import Foundation
import UserNotifications

/// Logging infrastructure
protocol Logger {
    func log(_ message: String)
}

struct FileLogger: Logger {
    /// The extension runs on every push, so its debug log rotates like the app's audit log.
    static let maxFileBytes: UInt64 = 1024 * 1024

    private let appGroup: String
    private let fileName: String

    init(appGroup: String, fileName: String = "nse_debug.log") {
        self.appGroup = appGroup
        self.fileName = fileName
    }

    func log(_ message: String) {
        NSLog("[NSE] \(message)")
        guard let container = FileManager.default
            .containerURL(forSecurityApplicationGroupIdentifier: appGroup) else { return }
        let logFile = container.appendingPathComponent(fileName)
        LogFile.append("\(Date()): \(message)\n", to: logFile.path, maxBytes: Self.maxFileBytes)
    }
}
