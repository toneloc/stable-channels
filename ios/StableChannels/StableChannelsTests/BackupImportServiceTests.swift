import XCTest
@testable import StableChannels

@MainActor
final class BackupImportServiceTests: XCTestCase {
    private var dir: URL!
    private let mnemonic = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about"

    override func setUp() async throws {
        dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        RateLimitService.shared.reset()
    }

    override func tearDown() async throws {
        RateLimitService.shared.reset()
        try? FileManager.default.removeItem(at: dir)
    }

    private func backup(named name: String, passphrase: String) throws -> URL {
        let url = dir.appendingPathComponent(name)
        try CryptoService.encrypt(mnemonic: mnemonic, passphrase: passphrase).data.write(to: url)
        return url
    }

    /// Importing a second backup with a known passphrase keeps the failures made against the first one.
    func testSuccessfulImportOfAnotherBackupKeepsEarlierFailures() throws {
        let victim = try backup(named: "victim.stablebackup", passphrase: "victim-secret")
        let own = try backup(named: "own.stablebackup", passphrase: "known")
        let service = BackupImportService()

        XCTAssertThrowsError(try service.importBackup(from: victim, passphrase: "guess-1"))
        XCTAssertThrowsError(try service.importBackup(from: victim, passphrase: "guess-2"))
        XCTAssertEqual(try service.importBackup(from: own, passphrase: "known").mnemonic, mnemonic)
        XCTAssertThrowsError(try service.importBackup(from: victim, passphrase: "guess-3"))

        XCTAssertTrue(RateLimitService.shared.isLocked)
        XCTAssertThrowsError(try service.importBackup(from: victim, passphrase: "victim-secret")) { error in
            guard case BackupError.rateLimitExceeded = error else { return XCTFail("expected lockout, got \(error)") }
        }
    }

    /// A file past the cap is refused before decrypting and does not count as a passphrase guess.
    func testOversizedFileIsRefusedWithoutCountingAsAGuess() throws {
        let url = dir.appendingPathComponent("huge.stablebackup")
        try Data(count: BackupImportService.maxFileBytes + 1).write(to: url)

        XCTAssertThrowsError(try BackupImportService().importBackup(from: url, passphrase: "any")) { error in
            guard case BackupError.fileTooLarge = error else { return XCTFail("expected fileTooLarge, got \(error)") }
        }
        XCTAssertEqual(RateLimitService.shared.attemptsRemaining, 5)
    }

    /// A real backup reads whole and imports.
    func testRealBackupImports() throws {
        let url = try backup(named: "own.stablebackup", passphrase: "known")
        XCTAssertEqual(try BackupImportService().importBackup(from: url, passphrase: "known").mnemonic, mnemonic)
    }
}
