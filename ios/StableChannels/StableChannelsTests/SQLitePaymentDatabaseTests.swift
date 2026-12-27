import Foundation
import SQLite3
import XCTest
@testable import StableChannels

final class SQLitePaymentDatabaseTests: XCTestCase {
    private var tempDBPath: String!

    override func setUp() {
        super.setUp()
        SQLitePaymentDatabase.didEnsureColumns = false
        let filename = "test_sqlite_payment_db_\(UUID().uuidString).sqlite"
        tempDBPath = (NSTemporaryDirectory() as NSString).appendingPathComponent(filename)
    }

    override func tearDown() {
        if let path = tempDBPath, FileManager.default.fileExists(atPath: path) {
            try? FileManager.default.removeItem(atPath: path)
        }
        super.tearDown()
    }

    private func executeRawSQL(path: String, sql: String) throws {
        var db: OpaquePointer?
        guard sqlite3_open(path, &db) == SQLITE_OK else {
            throw NSError(
                domain: "SQLitePaymentDatabaseTests",
                code: 1,
                userInfo: [NSLocalizedDescriptionKey: "Failed to open sqlite"]
            )
        }
        defer { sqlite3_close(db) }
        var errMsg: UnsafeMutablePointer<CChar>?
        if sqlite3_exec(db, sql, nil, nil, &errMsg) != SQLITE_OK {
            let error = errMsg != nil ? String(cString: errMsg!) : "Unknown error"
            sqlite3_free(errMsg)
            throw NSError(domain: "SQLitePaymentDatabaseTests", code: 2, userInfo: [NSLocalizedDescriptionKey: error])
        }
    }

    private func queryColumnNames(path: String, table: String) throws -> Set<String> {
        var db: OpaquePointer?
        guard sqlite3_open_v2(path, &db, SQLITE_OPEN_READONLY, nil) == SQLITE_OK else {
            throw NSError(
                domain: "SQLitePaymentDatabaseTests",
                code: 3,
                userInfo: [NSLocalizedDescriptionKey: "Failed to open sqlite"]
            )
        }
        defer { sqlite3_close(db) }

        var cols = Set<String>()
        var stmt: OpaquePointer?
        if sqlite3_prepare_v2(db, "PRAGMA table_info(\(table))", -1, &stmt, nil) == SQLITE_OK {
            while sqlite3_step(stmt) == SQLITE_ROW {
                if let namePtr = sqlite3_column_text(stmt, 1) {
                    cols.insert(String(cString: namePtr))
                }
            }
            sqlite3_finalize(stmt)
        }
        return cols
    }

    func testOpenDB_migratesPreMigrationSchemaFromExtensionPath() throws {
        // Pre-migration schema without is_placeholder or backing_applied
        let legacySchema = """
        CREATE TABLE payments (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            payment_id TEXT UNIQUE,
            payment_type TEXT NOT NULL,
            direction TEXT NOT NULL,
            amount_msat INTEGER NOT NULL,
            amount_usd REAL,
            btc_price REAL,
            status TEXT NOT NULL,
            created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now'))
        );
        CREATE TABLE channels (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            channel_id TEXT NOT NULL,
            user_channel_id TEXT NOT NULL UNIQUE,
            stable_sats INTEGER NOT NULL
        );
        """
        try executeRawSQL(path: tempDBPath, sql: legacySchema)

        let initialCols = try queryColumnNames(path: tempDBPath, table: "payments")
        XCTAssertFalse(initialCols.contains("is_placeholder"))
        XCTAssertFalse(initialCols.contains("backing_applied"))

        let db = SQLitePaymentDatabase(dbPath: tempDBPath)
        let result = db.recordPayment(
            paymentId: "migrated-payment-1",
            paymentType: "lightning",
            direction: "received",
            amountMsat: 50_000_000,
            amountUSD: 50.0,
            btcPrice: 100_000.0,
            backingDeltaSats: nil,
            userChannelId: nil,
            settlementId: nil
        )
        XCTAssertEqual(result, .inserted)

        let migratedCols = try queryColumnNames(path: tempDBPath, table: "payments")
        XCTAssertTrue(migratedCols.contains("is_placeholder"))
        XCTAssertTrue(migratedCols.contains("backing_applied"))
    }

    func testRecordPayment_healUpdateFailureRollsBackBackingCredit() throws {
        let setupSQL = """
        CREATE TABLE payments (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            payment_id TEXT UNIQUE,
            payment_type TEXT NOT NULL,
            direction TEXT NOT NULL,
            amount_msat INTEGER NOT NULL,
            amount_usd REAL,
            btc_price REAL,
            status TEXT NOT NULL,
            is_placeholder INTEGER NOT NULL DEFAULT 0,
            backing_applied INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now'))
        );
        CREATE TABLE channels (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            channel_id TEXT NOT NULL,
            user_channel_id TEXT NOT NULL UNIQUE,
            expected_usd REAL NOT NULL DEFAULT 0.0,
            stable_sats INTEGER NOT NULL,
            updated_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now'))
        );
        INSERT INTO channels (channel_id, user_channel_id, stable_sats) VALUES ('chan-1', 'ucid-1', 50000);
        INSERT INTO payments (payment_id, payment_type, direction, amount_msat, status, is_placeholder, backing_applied)
        VALUES ('heal-fail-1', 'lightning', 'sent', 0, 'completed', 1, 0);

        CREATE TRIGGER force_heal_update_failure BEFORE UPDATE OF payment_type ON payments
        BEGIN
            SELECT RAISE(ABORT, 'forced heal failure');
        END;
        """
        try executeRawSQL(path: tempDBPath, sql: setupSQL)

        let db = SQLitePaymentDatabase(dbPath: tempDBPath)
        let result = db.recordPayment(
            paymentId: "heal-fail-1",
            paymentType: "stability",
            direction: "sent",
            amountMsat: 10_000_000,
            amountUSD: 10.0,
            btcPrice: 100_000.0,
            backingDeltaSats: 5000,
            userChannelId: "ucid-1",
            settlementId: "sid-must-not-burn"
        )
        XCTAssertEqual(result, .failed)

        // Verify backing was rolled back to 50000
        var sqlite: OpaquePointer?
        guard sqlite3_open_v2(tempDBPath, &sqlite, SQLITE_OPEN_READONLY, nil) == SQLITE_OK else {
            XCTFail("Failed to open db for verification")
            return
        }
        defer { sqlite3_close(sqlite) }

        var stmt: OpaquePointer?
        if sqlite3_prepare_v2(
            sqlite,
            "SELECT stable_sats FROM channels WHERE user_channel_id = 'ucid-1'",
            -1,
            &stmt,
            nil
        ) == SQLITE_OK {
            XCTAssertEqual(sqlite3_step(stmt), SQLITE_ROW)
            XCTAssertEqual(sqlite3_column_int64(stmt, 0), 50000)
            sqlite3_finalize(stmt)
        } else {
            XCTFail("Failed to prepare query on channels")
        }

        // Verify settlement ID was NOT burned
        var seenStmt: OpaquePointer?
        if sqlite3_prepare_v2(
            sqlite,
            "SELECT 1 FROM seen_stability_settlements WHERE settlement_id = 'sid-must-not-burn'",
            -1,
            &seenStmt,
            nil
        ) == SQLITE_OK {
            XCTAssertEqual(sqlite3_step(seenStmt), SQLITE_DONE) // No rows found
            sqlite3_finalize(seenStmt)
        }
    }

    func testLegacyCompletedPayments_migrationBackfillsBackingApplied() throws {
        let legacySchema = """
        CREATE TABLE payments (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            payment_id TEXT UNIQUE,
            payment_type TEXT NOT NULL,
            direction TEXT NOT NULL,
            amount_msat INTEGER NOT NULL,
            amount_usd REAL,
            btc_price REAL,
            status TEXT NOT NULL,
            created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now'))
        );
        CREATE TABLE channels (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            channel_id TEXT NOT NULL,
            user_channel_id TEXT NOT NULL UNIQUE,
            stable_sats INTEGER NOT NULL
        );
        INSERT INTO payments (payment_id, payment_type, direction, amount_msat, status)
        VALUES ('legacy-completed-1', 'lightning', 'sent', 25000000, 'completed');
        """
        try executeRawSQL(path: tempDBPath, sql: legacySchema)

        let db = SQLitePaymentDatabase(dbPath: tempDBPath)
        _ = db.recordPayment(
            paymentId: "trigger-migration-1",
            paymentType: "lightning",
            direction: "received",
            amountMsat: 1000,
            amountUSD: 1.0,
            btcPrice: 100000.0,
            backingDeltaSats: nil,
            userChannelId: nil,
            settlementId: nil
        )

        var sqlite: OpaquePointer?
        guard sqlite3_open_v2(tempDBPath, &sqlite, SQLITE_OPEN_READONLY, nil) == SQLITE_OK else {
            XCTFail("Failed to open sqlite")
            return
        }
        defer { sqlite3_close(sqlite) }

        var stmt: OpaquePointer?
        if sqlite3_prepare_v2(
            sqlite,
            "SELECT backing_applied, is_placeholder FROM payments WHERE payment_id = 'legacy-completed-1'",
            -1,
            &stmt,
            nil
        ) == SQLITE_OK {
            XCTAssertEqual(sqlite3_step(stmt), SQLITE_ROW)
            XCTAssertEqual(sqlite3_column_int64(stmt, 0), 1)
            XCTAssertEqual(sqlite3_column_int64(stmt, 1), 0)
            sqlite3_finalize(stmt)
        } else {
            XCTFail("Failed to prepare query on payments")
        }
    }

    func testLegacyPlaceholderPayments_migrationLeavesBackingAppliedZero() throws {
        let legacySchemaWithPlaceholder = """
        CREATE TABLE payments (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            payment_id TEXT UNIQUE,
            payment_type TEXT NOT NULL,
            direction TEXT NOT NULL,
            amount_msat INTEGER NOT NULL,
            amount_usd REAL,
            btc_price REAL,
            status TEXT NOT NULL,
            is_placeholder INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now'))
        );
        CREATE TABLE channels (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            channel_id TEXT NOT NULL,
            user_channel_id TEXT NOT NULL UNIQUE,
            stable_sats INTEGER NOT NULL
        );
        INSERT INTO payments (payment_id, payment_type, direction, amount_msat, status, is_placeholder)
        VALUES ('legacy-placeholder-1', 'lightning', 'sent', 0, 'completed', 1);
        """
        try executeRawSQL(path: tempDBPath, sql: legacySchemaWithPlaceholder)

        let db = SQLitePaymentDatabase(dbPath: tempDBPath)
        _ = db.recordPayment(
            paymentId: "trigger-migration-2",
            paymentType: "lightning",
            direction: "received",
            amountMsat: 1000,
            amountUSD: 1.0,
            btcPrice: 100000.0,
            backingDeltaSats: nil,
            userChannelId: nil,
            settlementId: nil
        )

        var sqlite: OpaquePointer?
        guard sqlite3_open_v2(tempDBPath, &sqlite, SQLITE_OPEN_READONLY, nil) == SQLITE_OK else {
            XCTFail("Failed to open sqlite")
            return
        }
        defer { sqlite3_close(sqlite) }

        var stmt: OpaquePointer?
        if sqlite3_prepare_v2(
            sqlite,
            "SELECT backing_applied, is_placeholder FROM payments WHERE payment_id = 'legacy-placeholder-1'",
            -1,
            &stmt,
            nil
        ) == SQLITE_OK {
            XCTAssertEqual(sqlite3_step(stmt), SQLITE_ROW)
            XCTAssertEqual(sqlite3_column_int64(stmt, 0), 0)
            XCTAssertEqual(sqlite3_column_int64(stmt, 1), 1)
            sqlite3_finalize(stmt)
        } else {
            XCTFail("Failed to prepare query on payments")
        }
    }

    func testRecordPayment_unappliedPlaceholderRecovery_preservesOwedDebit() throws {
        let setupSQL = """
        CREATE TABLE payments (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            payment_id TEXT UNIQUE,
            payment_type TEXT NOT NULL,
            direction TEXT NOT NULL,
            amount_msat INTEGER NOT NULL,
            amount_usd REAL,
            btc_price REAL,
            status TEXT NOT NULL,
            is_placeholder INTEGER NOT NULL DEFAULT 0,
            backing_applied INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now'))
        );
        CREATE TABLE channels (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            channel_id TEXT NOT NULL,
            user_channel_id TEXT NOT NULL UNIQUE,
            expected_usd REAL NOT NULL DEFAULT 0.0,
            stable_sats INTEGER NOT NULL,
            updated_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now'))
        );
        INSERT INTO channels (channel_id, user_channel_id, stable_sats) VALUES ('chan-1', 'ucid-recover-1', 50000);
        INSERT INTO payments (payment_id, payment_type, direction, amount_msat, status, is_placeholder, backing_applied)
        VALUES ('recover-placeholder-1', 'lightning', 'sent', 0, 'completed', 1, 0);
        """
        try executeRawSQL(path: tempDBPath, sql: setupSQL)

        let db = SQLitePaymentDatabase(dbPath: tempDBPath)
        let healResult = db.recordPayment(
            paymentId: "recover-placeholder-1",
            paymentType: "stability",
            direction: "sent",
            amountMsat: 10_000_000,
            amountUSD: 10.0,
            btcPrice: 100_000.0,
            backingDeltaSats: -10_000,
            userChannelId: "ucid-recover-1",
            settlementId: "sid-heal-1"
        )
        XCTAssertEqual(healResult, .inserted)

        var sqlite: OpaquePointer?
        guard sqlite3_open_v2(tempDBPath, &sqlite, SQLITE_OPEN_READONLY, nil) == SQLITE_OK else {
            XCTFail("Failed to open sqlite")
            return
        }
        defer { sqlite3_close(sqlite) }

        var chanStmt: OpaquePointer?
        if sqlite3_prepare_v2(
            sqlite,
            "SELECT stable_sats FROM channels WHERE user_channel_id = 'ucid-recover-1'",
            -1,
            &chanStmt,
            nil
        ) == SQLITE_OK {
            XCTAssertEqual(sqlite3_step(chanStmt), SQLITE_ROW)
            XCTAssertEqual(sqlite3_column_int64(chanStmt, 0), 40000)
            sqlite3_finalize(chanStmt)
        } else {
            XCTFail("Failed to query channel")
        }

        var payStmt: OpaquePointer?
        if sqlite3_prepare_v2(
            sqlite,
            "SELECT is_placeholder, backing_applied FROM payments WHERE payment_id = 'recover-placeholder-1'",
            -1,
            &payStmt,
            nil
        ) == SQLITE_OK {
            XCTAssertEqual(sqlite3_step(payStmt), SQLITE_ROW)
            XCTAssertEqual(sqlite3_column_int64(payStmt, 0), 0)
            XCTAssertEqual(sqlite3_column_int64(payStmt, 1), 1)
            sqlite3_finalize(payStmt)
        } else {
            XCTFail("Failed to query payments")
        }

        let dupResult = db.recordPayment(
            paymentId: "recover-placeholder-1",
            paymentType: "stability",
            direction: "sent",
            amountMsat: 10_000_000,
            amountUSD: 10.0,
            btcPrice: 100_000.0,
            backingDeltaSats: -10_000,
            userChannelId: "ucid-recover-1",
            settlementId: "sid-dup-1"
        )
        XCTAssertEqual(dupResult, .duplicate)

        var chanStmt2: OpaquePointer?
        if sqlite3_prepare_v2(
            sqlite,
            "SELECT stable_sats FROM channels WHERE user_channel_id = 'ucid-recover-1'",
            -1,
            &chanStmt2,
            nil
        ) == SQLITE_OK {
            XCTAssertEqual(sqlite3_step(chanStmt2), SQLITE_ROW)
            XCTAssertEqual(sqlite3_column_int64(chanStmt2, 0), 40000)
            sqlite3_finalize(chanStmt2)
        }

        var seenStmt: OpaquePointer?
        if sqlite3_prepare_v2(
            sqlite,
            "SELECT 1 FROM seen_stability_settlements WHERE settlement_id = 'sid-dup-1'",
            -1,
            &seenStmt,
            nil
        ) == SQLITE_OK {
            XCTAssertEqual(
                sqlite3_step(seenStmt),
                SQLITE_DONE,
                "seen vs burned divergence: placeholder recovery returns duplicate and does not insert into seen_settlement_ids"
            )
            sqlite3_finalize(seenStmt)
        }
    }

    func testMigration_markerMissingWithExistingColumnPreservesOwedStabilityDebitFlag() throws {
        let schema = """
        CREATE TABLE payments (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            payment_id TEXT UNIQUE,
            payment_type TEXT NOT NULL,
            direction TEXT NOT NULL,
            amount_msat INTEGER NOT NULL,
            amount_usd REAL,
            btc_price REAL,
            status TEXT NOT NULL,
            is_placeholder INTEGER NOT NULL DEFAULT 0,
            backing_applied INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now'))
        );
        CREATE TABLE channels (
            channel_id TEXT PRIMARY KEY,
            user_channel_id TEXT UNIQUE,
            stable_sats INTEGER NOT NULL DEFAULT 0,
            updated_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now'))
        );
        INSERT INTO payments (payment_id, payment_type, direction, amount_msat, status, is_placeholder, backing_applied)
        VALUES ('owed-debit-1', 'stability', 'sent', 10000000, 'completed', 0, 0);
        INSERT INTO channels (channel_id, user_channel_id, stable_sats)
        VALUES ('chan-1', 'ucid-owed-1', 50000);
        """

        try executeRawSQL(path: tempDBPath, sql: schema)

        SQLitePaymentDatabase.didEnsureColumns = false
        let db = SQLitePaymentDatabase(dbPath: tempDBPath)

        // Trigger openDB and the marker-only migration path. Because backing_applied already
        // exists, a 0 may be an owed debit and must not be blanket-stamped as applied.
        _ = db.recordPayment(
            paymentId: "trigger-marker-only-1",
            paymentType: "lightning",
            direction: "received",
            amountMsat: 1000,
            amountUSD: 1.0,
            btcPrice: 100000.0,
            backingDeltaSats: nil,
            userChannelId: nil,
            settlementId: nil
        )

        var sqlite: OpaquePointer?
        guard sqlite3_open_v2(tempDBPath, &sqlite, SQLITE_OPEN_READONLY, nil) == SQLITE_OK else {
            XCTFail("Failed to open sqlite")
            return
        }
        defer { sqlite3_close(sqlite) }

        var stmt: OpaquePointer?
        if sqlite3_prepare_v2(
            sqlite,
            "SELECT backing_applied, is_placeholder FROM payments WHERE payment_id = 'owed-debit-1'",
            -1,
            &stmt,
            nil
        ) == SQLITE_OK {
            XCTAssertEqual(sqlite3_step(stmt), SQLITE_ROW)
            XCTAssertEqual(sqlite3_column_int64(stmt, 0), 0)
            XCTAssertEqual(sqlite3_column_int64(stmt, 1), 0)
            sqlite3_finalize(stmt)
        } else {
            XCTFail("Failed to prepare query on payments")
        }

        var migStmt: OpaquePointer?
        if sqlite3_prepare_v2(
            sqlite,
            "SELECT 1 FROM schema_migrations WHERE name = 'migration_backing_applied_v1'",
            -1,
            &migStmt,
            nil
        ) == SQLITE_OK {
            XCTAssertEqual(sqlite3_step(migStmt), SQLITE_ROW)
            sqlite3_finalize(migStmt)
        } else {
            XCTFail("Failed to query schema_migrations")
        }
    }
}

// MARK: - Incoming stability allocation (#320)

extension SQLitePaymentDatabaseTests {
    private func seedIncomingBooks(backing: Int64) throws {
        try executeRawSQL(path: tempDBPath, sql: """
        CREATE TABLE payments (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            payment_id TEXT UNIQUE,
            payment_type TEXT NOT NULL,
            direction TEXT NOT NULL,
            amount_msat INTEGER NOT NULL,
            amount_usd REAL,
            btc_price REAL,
            status TEXT NOT NULL,
            is_placeholder INTEGER NOT NULL DEFAULT 0,
            backing_applied INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now'))
        );
        CREATE TABLE channels (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            channel_id TEXT NOT NULL,
            user_channel_id TEXT NOT NULL UNIQUE,
            expected_usd REAL NOT NULL DEFAULT 0.0,
            stable_sats INTEGER NOT NULL,
            updated_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now'))
        );
        INSERT INTO channels (channel_id, user_channel_id, expected_usd, stable_sats)
        VALUES ('chan-320', 'ucid-320', 10.0, \(backing));
        """)
    }

    private func scalar(_ sql: String) -> Int64? {
        var sqlite: OpaquePointer?
        guard sqlite3_open_v2(tempDBPath, &sqlite, SQLITE_OPEN_READONLY, nil) == SQLITE_OK else { return nil }
        defer { sqlite3_close(sqlite) }
        var stmt: OpaquePointer?
        guard sqlite3_prepare_v2(sqlite, sql, -1, &stmt, nil) == SQLITE_OK else { return nil }
        defer { sqlite3_finalize(stmt) }
        return sqlite3_step(stmt) == SQLITE_ROW ? sqlite3_column_int64(stmt, 0) : nil
    }

    private func receiveStability(_ db: SQLitePaymentDatabase, _ paymentId: String,
                                  price: Double) -> PaymentInsertResult {
        db.recordPayment(
            paymentId: paymentId,
            paymentType: "stability",
            direction: "received",
            amountMsat: 5_000_000,
            amountUSD: 5.0,
            btcPrice: price,
            backingDeltaSats: 5_000,
            userChannelId: "ucid-320",
            settlementId: nil
        )
    }

    func testRecordPayment_incomingStabilityCreditsOnlyTheShortfall() throws {
        try seedIncomingBooks(backing: 9_000)
        let db = SQLitePaymentDatabase(dbPath: tempDBPath)
        XCTAssertEqual(receiveStability(db, "nse-320-1", price: 100_000), .inserted)
        XCTAssertEqual(scalar("SELECT stable_sats FROM channels WHERE user_channel_id = 'ucid-320'"), 10_000)
        XCTAssertEqual(scalar("SELECT amount_msat FROM payments WHERE payment_id = 'nse-320-1'"), 5_000_000)
    }

    func testRecordPayment_incomingStabilityWithoutPriceRollsBack() throws {
        try seedIncomingBooks(backing: 9_000)
        let db = SQLitePaymentDatabase(dbPath: tempDBPath)
        XCTAssertNotEqual(receiveStability(db, "nse-320-2", price: 0), .inserted)
        XCTAssertEqual(scalar("SELECT stable_sats FROM channels WHERE user_channel_id = 'ucid-320'"), 9_000)
        XCTAssertEqual(scalar("SELECT COUNT(*) FROM payments WHERE payment_id = 'nse-320-2'"), 0)
    }

    // MARK: - Unrequested SYNC

    private func seedStablePosition(backing: Int64) throws {
        try executeRawSQL(path: tempDBPath, sql: """
        CREATE TABLE channels (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            channel_id TEXT NOT NULL,
            user_channel_id TEXT NOT NULL UNIQUE,
            expected_usd REAL NOT NULL,
            stable_sats INTEGER NOT NULL,
            native_sats INTEGER NOT NULL,
            receiver_sats INTEGER NOT NULL,
            sync_version INTEGER NOT NULL DEFAULT 0,
            latest_price REAL,
            updated_at INTEGER
        );
        INSERT INTO channels (channel_id, user_channel_id, expected_usd, stable_sats, native_sats, receiver_sats)
        VALUES ('chan', '7', 100.0, \(backing), \(200_000 - backing), 200000);
        """)
    }

    private func applyZeroTargetSync(backing: UInt64) -> StableControlDatabaseResult {
        let sync = TradeControlMessage.Sync(
            channelId: "chan",
            userChannelId: "7",
            expectedUSD: 0,
            backingSats: backing,
            syncVersion: 1,
            correlation: nil
        )
        return SQLitePaymentDatabase(dbPath: tempDBPath).applyTradeControl(.sync(sync), trustedPrice: 100_000)
    }

    func testUnrequestedZeroTargetSyncCannotCreateAnOutgoingSettlement() throws {
        try seedStablePosition(backing: 100_000)
        guard case .applied = applyZeroTargetSync(backing: 100_000) else { return XCTFail("sync not applied") }
        XCTAssertEqual(scalar("SELECT stable_sats FROM channels"), 0)
        XCTAssertEqual(scalar("SELECT native_sats FROM channels"), 200_000)
    }

    func testZeroTargetSyncKeepsWhatWasAlreadyOwed() throws {
        try seedStablePosition(backing: 105_000)
        guard case .applied = applyZeroTargetSync(backing: 105_000) else { return XCTFail("sync not applied") }
        XCTAssertEqual(scalar("SELECT stable_sats FROM channels"), 5_000)
        XCTAssertEqual(scalar("SELECT native_sats FROM channels"), 195_000)
    }
}
