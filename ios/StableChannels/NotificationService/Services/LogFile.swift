import Foundation

/// An append-only log file kept bounded. A full file moves aside to `<name>.1.<ext>`, replacing the
/// previous one, so a log never uses much more than twice its limit however many lines arrive.
/// Shared by the app's audit log and the notification extension's debug log.
enum LogFile {
    /// One writer at a time in this process, so a line and a rotation never interleave.
    private static let lock = NSLock()

    /// Appends `line` to the file at `path`, creating its folder and rotating first when it is full.
    static func append(_ line: String, to path: String, maxBytes: UInt64) {
        guard !path.isEmpty, let data = line.data(using: .utf8) else { return }
        lock.lock()
        defer { lock.unlock() }
        let url = URL(fileURLWithPath: path)
        try? FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
        rotateLocked(path, maxBytes: maxBytes)
        if let handle = try? FileHandle(forWritingTo: url) {
            defer { try? handle.close() }
            _ = try? handle.seekToEnd()
            try? handle.write(contentsOf: data)
        } else {
            try? data.write(to: url)
        }
    }

    /// Where the previous log goes when `path` rotates: `audit_log.txt` -> `audit_log.1.txt`.
    static func rotatedPath(for path: String) -> String {
        let url = URL(fileURLWithPath: path)
        let ext = url.pathExtension
        let base = url.deletingPathExtension().lastPathComponent
        let name = ext.isEmpty ? "\(base).1" : "\(base).1.\(ext)"
        return url.deletingLastPathComponent().appendingPathComponent(name).path
    }

    /// Moves the file at `path` aside once it holds `maxBytes` or more, so the next write starts a fresh file.
    static func rotateIfFull(_ path: String, maxBytes: UInt64) {
        lock.lock()
        defer { lock.unlock() }
        rotateLocked(path, maxBytes: maxBytes)
    }

    /// Callers hold `lock`.
    private static func rotateLocked(_ path: String, maxBytes: UInt64) {
        let fileManager = FileManager.default
        guard let size = (try? fileManager.attributesOfItem(atPath: path))?[.size] as? UInt64,
              size >= maxBytes else { return }
        let rotated = rotatedPath(for: path)
        try? fileManager.removeItem(atPath: rotated)
        try? fileManager.moveItem(atPath: path, toPath: rotated)
    }
}
