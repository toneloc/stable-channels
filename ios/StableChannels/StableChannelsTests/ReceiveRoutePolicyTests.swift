import XCTest
@testable import StableChannels

final class ReceiveRoutePolicyTests: XCTestCase {
    func testNoChannelReceivesThroughAJitChannel() {
        XCTAssertEqual(ReceiveRoutePolicy.route(presence: .none), .jitChannel)
    }

    func testReadyChannelReceivesOnIt() {
        XCTAssertEqual(ReceiveRoutePolicy.route(presence: .readyUnconfirmed), .existingChannel)
        XCTAssertEqual(ReceiveRoutePolicy.route(presence: .readyConfirmed), .existingChannel)
    }

    func testOpeningChannelStillUsesJitToday() {
        XCTAssertEqual(ReceiveRoutePolicy.route(presence: .opening), .jitChannel)
    }
}
