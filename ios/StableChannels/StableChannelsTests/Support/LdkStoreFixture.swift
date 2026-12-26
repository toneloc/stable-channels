import Foundation
import SQLite3
@testable import StableChannels

/// A wallet folder's LDK store in ldk-node's table layout, for the store-check tests.
enum LdkStoreFixture {
    static let manager = "INSERT INTO ldk_node_data VALUES ('', '', 'manager', randomblob(900));"
    static let monitor = "INSERT INTO ldk_node_data VALUES ('monitors', '', 'aa_0', randomblob(400));"
    static let archived = "INSERT INTO ldk_node_data VALUES ('archived_monitors', '', 'bb_0', randomblob(400));"

    /// Creates ldk-node's table in `dataDir` and runs `sql` on it.
    static func make(in dataDir: URL, _ sql: String = "") throws {
        let store = LdkDbMaintenance(dataDir: dataDir, log: { _ in })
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
}
