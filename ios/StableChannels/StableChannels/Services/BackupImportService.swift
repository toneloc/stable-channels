import Foundation

/// Imports a passphrase-encrypted backup file: rate limit, bounded read, then decrypt.
@MainActor
struct BackupImportService {
    /// A real backup is under 1 KB; a file past this is not one and is never read whole into memory.
    static let maxFileBytes = 64 * 1024

    var rateLimit: RateLimitService = .shared

    /// Throws `BackupError.rateLimitExceeded` while locked and `BackupError.fileTooLarge` for an oversized file.
    /// A decrypt failure counts against the limit. A success never clears earlier failures, so importing a
    /// different backup whose passphrase is known cannot reset the guess budget for another file.
    func importBackup(from url: URL, passphrase: String) throws -> BackupFile {
        try rateLimit.checkRateLimit()
        let accessing = url.startAccessingSecurityScopedResource()
        defer { if accessing { url.stopAccessingSecurityScopedResource() } }
        let data = try Self.readBounded(url, maxBytes: Self.maxFileBytes)
        do {
            return try CryptoService.decrypt(data: data, passphrase: passphrase)
        } catch {
            rateLimit.recordFailedAttempt()
            throw error
        }
    }

    /// Reads at most `maxBytes + 1` bytes, so a file that is huge, or grows after it was picked, never fills memory.
    static func readBounded(_ url: URL, maxBytes: Int) throws -> Data {
        let handle = try FileHandle(forReadingFrom: url)
        defer { try? handle.close() }
        let data = try handle.read(upToCount: maxBytes + 1) ?? Data()
        guard data.count <= maxBytes else { throw BackupError.fileTooLarge }
        return data
    }
}
