import Foundation

/// Whether LDK's store is safe to start the node on. ldk-node builds a fresh, empty channel manager when
/// the manager row is missing or unreadable, while it still loads the channel monitors; the peer then
/// force-closes a channel this node no longer knows. A stale manager is safe: LDK replays the monitors.
enum LdkStoreIntegrity {
    /// What the inspector read from the store.
    struct Snapshot: Equatable {
        let databaseExists: Bool
        /// `PRAGMA quick_check` answered "ok".
        let quickCheckPassed: Bool
        /// Length of the manager row's value; nil when there is no row.
        let managerBytes: Int?
        /// Rows in the `monitors` namespace; archived monitors are not counted.
        let monitorCount: Int

        static let missing = Snapshot(
            databaseExists: false,
            quickCheckPassed: false,
            managerBytes: nil,
            monitorCount: 0
        )
    }

    /// Why a start must not go on.
    enum HaltReason: Error, Equatable {
        case managerMissing
        case managerEmpty
    }

    enum Verdict: Equatable {
        /// No wallet state yet; ldk-node creates it.
        case fresh
        case healthy
        case halt(HaltReason)
        /// The store could not be judged; the start goes on.
        case unknown
    }

    /// Halts only when monitors exist without a manager to load them into. Anything else starts, so a
    /// healthy or fresh wallet is never blocked by the check itself.
    static func verdict(for snapshot: Snapshot) -> Verdict {
        guard snapshot.databaseExists else { return .fresh }
        let hasManager = (snapshot.managerBytes ?? 0) > 0
        if snapshot.monitorCount > 0, !hasManager {
            return .halt(snapshot.managerBytes == nil ? .managerMissing : .managerEmpty)
        }
        guard snapshot.quickCheckPassed else { return .unknown }
        return hasManager ? .healthy : .fresh
    }
}
