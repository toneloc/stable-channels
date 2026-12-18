@testable import StableChannels
import XCTest

final class LdkStoreIntegrityTests: XCTestCase {
    private func verdict(
        exists: Bool = true,
        quickCheck: Bool = true,
        manager: Int? = 1200,
        monitors: Int = 1
    ) -> LdkStoreIntegrity.Verdict {
        LdkStoreIntegrity.verdict(for: .init(
            databaseExists: exists,
            quickCheckPassed: quickCheck,
            managerBytes: manager,
            monitorCount: monitors
        ))
    }

    func testNoDatabase_isFresh() {
        XCTAssertEqual(LdkStoreIntegrity.verdict(for: .missing), .fresh)
    }

    func testManagerAndMonitors_isHealthy() {
        XCTAssertEqual(verdict(), .healthy)
    }

    func testManagerWithoutChannels_isHealthy() {
        XCTAssertEqual(verdict(monitors: 0), .healthy)
    }

    func testMonitorsWithoutManager_halts() {
        XCTAssertEqual(verdict(manager: nil), .halt(.managerMissing))
    }

    func testMonitorsWithEmptyManager_halts() {
        XCTAssertEqual(verdict(manager: 0), .halt(.managerEmpty))
    }

    func testMonitorsWithoutManager_haltEvenWhenQuickCheckFails() {
        XCTAssertEqual(verdict(quickCheck: false, manager: nil), .halt(.managerMissing))
    }

    func testQuickCheckFailedWithReadableManager_isUnknown() {
        XCTAssertEqual(verdict(quickCheck: false), .unknown)
    }

    /// A store with no live channels (nothing, or archived monitors only) starts as a new node would.
    func testNoMonitorsAndNoManager_isFresh() {
        XCTAssertEqual(verdict(manager: nil, monitors: 0), .fresh)
        XCTAssertEqual(verdict(manager: 0, monitors: 0), .fresh)
    }
}
