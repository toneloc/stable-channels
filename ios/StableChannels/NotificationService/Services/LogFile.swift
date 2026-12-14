import Foundation

/// An append-only log file kept bounded. A full file moves aside to `<name>.1.<ext>`, replacing the
/// previous one, so a log never uses much more than twice its limit however many lines arrive.
/// Shared by the app's audit log and the notification extension's debug log.
enum LogFile {
    /// One writer at a time in this process, so a line and a rotation never interleave.
    private static let lock = NSLock()

    /// The file the last line went to, kept open so a line costs one seek and one write. Writes are
    /// unbuffered, so nothing waits in memory when the process ends. Guarded by `lock`.
    /// shortcut: a file deleted by someone else while open is not recreated until the path changes or a
    /// rotation; nothing deletes a live log today, check `fileExists` per line if that changes.
    private static var current: (path: String, handle: FileHandle)?

    /// Appends `line` to the file at `path`, creating its folder and rotating first when it is full.
    static func append(_ line: String, to path: String, maxBytes: UInt64) {
        guard !path.isEmpty, let data = line.data(using: .utf8) else { return }
        lock.lock()
        defer { lock.unlock() }
        do {
            try writeLocked(data, to: path, maxBytes: maxBytes)
        } catch {
            // The kept handle may have gone bad; one retry on a freshly opened file keeps the line.
            closeLocked()
            try? writeLocked(data, to: path, maxBytes: maxBytes)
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

    /// Callers hold `lock`. The end offset is the file size, so only a full file is stat'ed again.
    private static func writeLocked(_ data: Data, to path: String, maxBytes: UInt64) throws {
        if try handleLocked(for: path).seekToEnd() >= maxBytes {
            rotateLocked(path, maxBytes: maxBytes)
        }
        try handleLocked(for: path).write(contentsOf: data)
    }

    /// Callers hold `lock`. The open handle for `path`, opening it, and creating the file and its folder, when needed.
    private static func handleLocked(for path: String) throws -> FileHandle {
        if let current, current.path == path { return current.handle }
        closeLocked()
        if !FileManager.default.fileExists(atPath: path) {
            let folder = URL(fileURLWithPath: path).deletingLastPathComponent()
            try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
            FileManager.default.createFile(atPath: path, contents: nil)
        }
        let handle = try FileHandle(forWritingTo: URL(fileURLWithPath: path))
        current = (path, handle)
        return handle
    }

    /// Callers hold `lock`.
    private static func closeLocked() {
        try? current?.handle.close()
        current = nil
    }

    /// Callers hold `lock`.
    private static func rotateLocked(_ path: String, maxBytes: UInt64) {
        let fileManager = FileManager.default
        guard let size = (try? fileManager.attributesOfItem(atPath: path))?[.size] as? UInt64,
              size >= maxBytes else { return }
        if current?.path == path { closeLocked() }
        let rotated = rotatedPath(for: path)
        try? fileManager.removeItem(atPath: rotated)
        try? fileManager.moveItem(atPath: path, toPath: rotated)
    }
}
