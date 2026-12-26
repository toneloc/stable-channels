import Foundation
import SQLite3

/// Reads ldk-node's SQLite store for the facts `LdkStoreIntegrity` judges, shared by the app and the
/// notification extension. Never writes. Callers hold the wallet-dir lock (NodeDirLock) with no node running.
struct SQLiteLdkStoreInspector {
    let dataDir: URL

    /// Throws the halt reason when a node start must not run on this store.
    func requireStartable(log: (String) -> Void) throws {
        if case let .halt(reason) = verdict(log: log) { throw reason }
    }

    /// The verdict for a node start. A store that cannot be read is `.unknown`, so a failed check never
    /// blocks a start.
    func verdict(log: (String) -> Void) -> LdkStoreIntegrity.Verdict {
        do {
            let read = try snapshot()
            let result = LdkStoreIntegrity.verdict(for: read)
            log("LDK store check: \(result), \(read)")
            return result
        } catch {
            log("LDK store check could not read the store, starting anyway: \(error)")
            return .unknown
        }
    }

    func snapshot() throws -> LdkStoreIntegrity.Snapshot {
        let store = LdkDbMaintenance(dataDir: dataDir)
        guard store.hasDatabase else { return .missing }
        // Read-only, so a crash's hot journal fails the read instead of being rolled back by this check.
        return try store.withDatabase(flags: SQLITE_OPEN_READONLY) { db in
            let check = try store.query(db, "PRAGMA quick_check") { stmt in
                sqlite3_column_text(stmt, 0).map { String(cString: $0) } ?? ""
            }
            let managerBytes = try store.query(
                db,
                """
                SELECT LENGTH(value) FROM ldk_node_data \
                WHERE primary_namespace = '' AND secondary_namespace = '' AND key = 'manager'
                """
            ) { Int(sqlite3_column_int64($0, 0)) }
            let monitorCount = try store.query(
                db,
                "SELECT COUNT(*) FROM ldk_node_data WHERE primary_namespace = 'monitors'"
            ) { Int(sqlite3_column_int64($0, 0)) }
            return LdkStoreIntegrity.Snapshot(
                databaseExists: true,
                quickCheckPassed: check == "ok",
                managerBytes: managerBytes,
                monitorCount: monitorCount ?? 0
            )
        }
    }
}
