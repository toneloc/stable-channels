import XCTest
@testable import StableChannels

final class NodeFlowCountTests: XCTestCase {
    func testNoFlow_isNotRunning() {
        XCTAssertFalse(NodeFlowCount().isRunning)
    }

    /// The build of our own close ending inside a restore's channel check leaves the restore's flow running.
    func testOneFlowEndingInsideAnother_keepsItRunning() {
        var flows = NodeFlowCount()
        flows.begin()
        flows.begin()

        flows.finish()

        XCTAssertTrue(flows.isRunning)
        flows.finish()
        XCTAssertFalse(flows.isRunning)
    }

    func testAnExtraFinish_neverGoesBelowZero() {
        var flows = NodeFlowCount()
        flows.finish()
        flows.begin()

        XCTAssertTrue(flows.isRunning)
        XCTAssertEqual(flows.running, 1)
    }
}
