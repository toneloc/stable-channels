import Foundation
import SQLite3

struct PaymentPersistenceResult {
    let isNewPayment: Bool
    let backingSats: UInt64?
}

enum DatabaseError: LocalizedError {
    case openFailed(String)
    case prepareFailed(String)
    case executeFailed(String)
    /// No channels row exists for the given user_channel_id — recoverable by
    /// recreating the row from in-memory state, unlike a plain execute failure.
    case missingChannelRow(String)

    var errorDescription: String? {
        switch self {
        case .openFailed(let msg): return "Database open failed: \(msg)"
        case .prepareFailed(let msg): return "SQL prepare failed: \(msg)"
        case .executeFailed(let msg): return "SQL execute failed: \(msg)"
        case .missingChannelRow(let ucid): return "No channel row for user_channel_id=\(ucid)"
        }
    }
}

enum SQLValue {
    case text(String)
    case integer(Int64)
    case real(Double)
    case null
}

extension [Any?] {
    func string(_ idx: Int, default def: String = "") -> String {
        guard idx < count else { return def }
        return self[idx] as? String ?? def
    }

    func optString(_ idx: Int) -> String? {
        guard idx < count else { return nil }
        return self[idx] as? String
    }

    func double(_ idx: Int, default def: Double = 0.0) -> Double {
        guard idx < count else { return def }
        return self[idx] as? Double ?? def
    }

    func optDouble(_ idx: Int) -> Double? {
        guard idx < count else { return nil }
        return self[idx] as? Double
    }

    func int64(_ idx: Int, default def: Int64 = 0) -> Int64 {
        guard idx < count else { return def }
        return self[idx] as? Int64 ?? def
    }

    func optInt64(_ idx: Int) -> Int64? {
        guard idx < count else { return nil }
        return self[idx] as? Int64
    }

    func uInt64(_ idx: Int, default def: UInt64 = 0) -> UInt64 {
        guard idx < count else { return def }
        return UInt64((self[idx] as? Int64) ?? Int64(def))
    }

    func optUInt64(_ idx: Int) -> UInt64? {
        guard idx < count else { return nil }
        return (self[idx] as? Int64).map { UInt64($0) }
    }

    func uInt32(_ idx: Int, default def: UInt32 = 0) -> UInt32 {
        guard idx < count else { return def }
        return UInt32((self[idx] as? Int64) ?? Int64(def))
    }

    func optUInt32(_ idx: Int) -> UInt32? {
        guard idx < count else { return nil }
        return (self[idx] as? Int64).map { UInt32($0) }
    }

    func bool(_ idx: Int, default def: Bool = false) -> Bool {
        guard idx < count else { return def }
        return (self[idx] as? Int64 ?? 0) != 0
    }
}

final class RawSQL {
    var getDB: () -> OpaquePointer?
    private let lock = NSRecursiveLock()

    init(getDB: @escaping () -> OpaquePointer?) {
        self.getDB = getDB
    }

    private let SQLITE_TRANSIENT = unsafeBitCast(-1, to: sqlite3_destructor_type.self)

    @discardableResult
    private func synchronized<T>(_ block: () throws -> T) rethrows -> T {
        lock.lock()
        defer { lock.unlock() }
        return try block()
    }

    func bindParams(_ stmt: OpaquePointer?, params: [SQLValue]) {
        for (i, param) in params.enumerated() {
            let idx = Int32(i + 1)
            switch param {
            case .text(let s):
                _ = s.withCString { cStr in
                    sqlite3_bind_text(stmt, idx, cStr, -1, SQLITE_TRANSIENT)
                }
            case .integer(let n): sqlite3_bind_int64(stmt, idx, n)
            case .real(let d): sqlite3_bind_double(stmt, idx, d)
            case .null: sqlite3_bind_null(stmt, idx)
            }
        }
    }

    func execute(_ sql: String, params: [SQLValue] = []) throws {
        _ = try executeReturningChanges(sql, params: params)
    }

    /// Executes a statement and returns how many rows it changed, atomically with
    /// the statement itself (sqlite3_changes is per-connection, so reading it in a
    /// separate call could observe another statement's count).
    func executeReturningChanges(_ sql: String, params: [SQLValue] = []) throws -> Int {
        try execute(sql, params: params) { Int(sqlite3_changes($0)) }
    }

    /// Executes an INSERT and returns its row id, read under the same lock as the statement
    /// (sqlite3_last_insert_rowid is per-connection, like sqlite3_changes).
    func executeReturningRowId(_ sql: String, params: [SQLValue] = []) throws -> Int64 {
        try execute(sql, params: params) { sqlite3_last_insert_rowid($0) }
    }

    /// Runs one statement and reads `result` from the connection before releasing the lock.
    private func execute<T>(_ sql: String, params: [SQLValue], result read: (OpaquePointer) -> T) throws -> T {
        try synchronized {
            guard let db = getDB() else {
                throw DatabaseError.executeFailed("Database handle is nil")
            }
            let stmt = try statement(sql, db: db)
            var failed = false
            defer { release(stmt, sql: sql, failed: failed) }

            bindParams(stmt, params: params)

            let result = sqlite3_step(stmt)
            guard result == SQLITE_DONE || result == SQLITE_ROW else {
                failed = true
                throw DatabaseError.executeFailed(String(cString: sqlite3_errmsg(db)))
            }
            return read(db)
        }
    }

    func query(_ sql: String, params: [SQLValue] = []) throws -> [[Any?]] {
        try synchronized {
            guard let db = getDB() else {
                throw DatabaseError.executeFailed("Database handle is nil")
            }
            let stmt = try statement(sql, db: db)
            var failed = false
            defer { release(stmt, sql: sql, failed: failed) }

            bindParams(stmt, params: params)

            var rows: [[Any?]] = []
            let colCount = sqlite3_column_count(stmt)
            var step = sqlite3_step(stmt)
            while step == SQLITE_ROW {
                var row: [Any?] = []
                for col in 0..<colCount {
                    switch sqlite3_column_type(stmt, col) {
                    case SQLITE_INTEGER: row.append(sqlite3_column_int64(stmt, col))
                    case SQLITE_FLOAT: row.append(sqlite3_column_double(stmt, col))
                    case SQLITE_TEXT: row.append(String(cString: sqlite3_column_text(stmt, col)))
                    case SQLITE_NULL: row.append(nil)
                    default: row.append(nil)
                    }
                }
                rows.append(row)
                step = sqlite3_step(stmt)
            }
            // A cached statement can outlive its table: the error then comes from the step, not the prepare.
            guard step == SQLITE_DONE else {
                failed = true
                throw DatabaseError.executeFailed(String(cString: sqlite3_errmsg(db)))
            }
            return rows
        }
    }

    /// Prepared statements by SQL text, used only under `lock`; emptied when full (dynamic SQL adds many).
    private var statements: [String: OpaquePointer] = [:]
    private static let statementCacheLimit = 64

    /// The cached statement for `sql`, prepared on first use. Call under `lock`.
    private func statement(_ sql: String, db: OpaquePointer) throws -> OpaquePointer {
        if let cached = statements[sql] { return cached }
        var prepared: OpaquePointer?
        guard sqlite3_prepare_v2(db, sql, -1, &prepared, nil) == SQLITE_OK, let stmt = prepared else {
            throw DatabaseError.prepareFailed(String(cString: sqlite3_errmsg(db)))
        }
        if statements.count >= Self.statementCacheLimit { finalizeStatements() }
        statements[sql] = stmt
        return stmt
    }

    /// Resets a statement after use; one that failed leaves the cache, to be prepared again next time.
    private func release(_ stmt: OpaquePointer, sql: String, failed: Bool) {
        sqlite3_reset(stmt)
        sqlite3_clear_bindings(stmt)
        guard failed else { return }
        statements[sql] = nil
        sqlite3_finalize(stmt)
    }

    /// Finalizes every cached statement. sqlite3_close fails while any statement is unfinalized.
    func finalizeStatements() {
        synchronized {
            statements.values.forEach { sqlite3_finalize($0) }
            statements.removeAll()
        }
    }

    private var transactionDepth = 0

    /// Execute a block within a database transaction.
    /// Rolls back automatically if the block throws an error.
    /// Note: Re-entrant calls join the existing transaction; the 'mode' argument is ignored on re-entry.
    func inTransaction<T>(mode: String = "IMMEDIATE", _ body: () throws -> T) throws -> T {
        try synchronized {
            if transactionDepth > 0 {
                return try body()
            }
            transactionDepth += 1
            defer { transactionDepth -= 1 }
            try execute("BEGIN \(mode)")
            do {
                let result = try body()
                try execute("COMMIT")
                return result
            } catch {
                try? execute("ROLLBACK")
                throw error
            }
        }
    }
}

/// Durable marker row for an in-flight outgoing stability payment.
/// `paymentId` is empty between the claim and the keysend returning an id.
struct PendingStabilitySend: Equatable {
    let paymentId: String
    let amountMsat: UInt64
    let price: Double
    let createdAt: Int64
}

struct OnchainReceiveResolution: Hashable {
    let id: Int64
    let address: String
    let txid: String?
    let status: String
    let createdAt: Int64
    let resolvedAt: Int64?
}

struct PendingOnchainPayment: Hashable {
    let paymentId: String
    let amountMsat: Int64
    let createdAt: Int64
}

struct PendingOperation: Equatable {
    let opId: String
    let opType: String
    let fundingOutpointTxid: String?
    let fundingOutpointVout: UInt32?
    let closingTxid: String?
    let balanceSats: UInt64?
    let balanceUsd: Double?
    let btcPrice: Double?
    let counterparty: String?
    let status: String
    let createdAt: Int64
    let resolvedAt: Int64?
}

struct BlockHeaderRecord: Equatable {
    let height: UInt32
    let hash: String
    let prevHash: String
    let timestamp: UInt32
}
