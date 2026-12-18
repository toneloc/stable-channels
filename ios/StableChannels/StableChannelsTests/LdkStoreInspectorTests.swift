@testable import StableChannels
import SQLite3
import XCTest

/// `SQLiteLdkStoreInspector` on temp-dir fixtures with ldk-node's table layout.
final class LdkStoreInspectorTests: XCTestCase {
    private var dataDir: URL!
    private var store: LdkDbMaintenance!
    private var logs: [String] = []

    override func setUpWithError() throws {
        dataDir = try makeTemporaryDirectory()
        store = LdkDbMaintenance(dataDir: dataDir, log: { _ in })
        logs = []
    }

    private func verdict() -> LdkStoreIntegrity.Verdict {
        SQLiteLdkStoreInspector(dataDir: dataDir).verdict { self.logs.append($0) }
    }

    /// Creates ldk-node's table and runs `sql` on it.
    private func makeStore(_ sql: String = "") throws {
        try store.withDatabase(flags: SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE) { db in
            try store.exec(db, """
            CREATE TABLE ldk_node_data (
                primary_namespace TEXT NOT NULL, secondary_namespace TEXT DEFAULT '' NOT NULL,
                key TEXT NOT NULL CHECK (key <> ''), value BLOB,
                PRIMARY KEY (primary_namespace, secondary_namespace, key));
            \(sql)
            """)
        }
    }

    private let manager = "INSERT INTO ldk_node_data VALUES ('', '', 'manager', randomblob(900));"
    private let monitor = "INSERT INTO ldk_node_data VALUES ('monitors', '', 'aa_0', randomblob(400));"
    private let archived = "INSERT INTO ldk_node_data VALUES ('archived_monitors', '', 'bb_0', randomblob(400));"

    func testHealthyStore_isHealthy() throws {
        try makeStore(manager + monitor)

        let snapshot = try SQLiteLdkStoreInspector(dataDir: dataDir).snapshot()

        XCTAssertEqual(
            snapshot,
            .init(databaseExists: true, quickCheckPassed: true, managerBytes: 900, monitorCount: 1)
        )
        XCTAssertEqual(verdict(), .healthy)
    }

    func testNoDatabase_isFreshAndCreatesNothing() {
        XCTAssertEqual(verdict(), .fresh)
        XCTAssertFalse(store.hasDatabase)
    }

    func testMonitorsWithoutManager_halts() throws {
        try makeStore(monitor)
        XCTAssertEqual(verdict(), .halt(.managerMissing))
    }

    func testMonitorsWithEmptyManager_halts() throws {
        try makeStore(monitor + "INSERT INTO ldk_node_data VALUES ('', '', 'manager', x'');")
        XCTAssertEqual(verdict(), .halt(.managerEmpty))
    }

    /// Only the root-namespace manager row counts; a `manager` key elsewhere is not it.
    func testManagerKeyInAnotherNamespace_halts() throws {
        try makeStore(monitor + "INSERT INTO ldk_node_data VALUES ('other', '', 'manager', randomblob(900));")
        XCTAssertEqual(verdict(), .halt(.managerMissing))
    }

    func testArchivedMonitorsOnly_isFresh() throws {
        try makeStore(archived)
        XCTAssertEqual(verdict(), .fresh)
    }

    func testArchivedMonitorsWithManager_isHealthy() throws {
        try makeStore(manager + archived)
        XCTAssertEqual(verdict(), .healthy)
    }

    func testCorruptFile_isUnknown() throws {
        try Data((0 ..< 8192).map { _ in UInt8.random(in: 0 ... 255) }).write(to: store.databaseURL)

        XCTAssertEqual(verdict(), .unknown)
        XCTAssertTrue(logs.contains { $0.contains("could not read") })
    }

    /// A crash's hot journal cannot be rolled back read-only, so the check reports unknown and touches neither file.
    func testHotJournal_isUnknownAndLeavesFilesAlone() throws {
        try makeStore(monitor)
        let journalURL = dataDir.appendingPathComponent(LdkDbMaintenance.databaseFilename + "-journal")
        // A rollback-journal header: magic, one record, nonce, original page count, sector and page size.
        var header = Data([0xD9, 0xD5, 0x05, 0xF9, 0x20, 0xA1, 0x63, 0xD7])
        for field: UInt32 in [1, 0, 1, 512, 4096] {
            withUnsafeBytes(of: field.bigEndian) { header.append(contentsOf: $0) }
        }
        header.append(Data(count: 512 - header.count))
        try header.write(to: journalURL)
        let databaseBefore = try Data(contentsOf: store.databaseURL)

        XCTAssertEqual(verdict(), .unknown)
        XCTAssertEqual(try Data(contentsOf: store.databaseURL), databaseBefore)
        XCTAssertEqual(try Data(contentsOf: journalURL), header)
    }

    func testInspection_neverWritesTheStore() throws {
        try makeStore(manager + monitor)
        let before = try Data(contentsOf: store.databaseURL)

        _ = verdict()

        XCTAssertEqual(try Data(contentsOf: store.databaseURL), before)
    }
}
