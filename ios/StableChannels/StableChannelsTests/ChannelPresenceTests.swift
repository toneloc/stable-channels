import XCTest
@testable import StableChannels

final class ChannelPresenceTests: XCTestCase {
    func testSnapshotKeepsConfirmationsAndInboundCapacity() {
        let details = ChannelDetailsFixture.channel(confirmations: 3, inboundSats: 12_000)
        let snapshot = ChannelSnapshot(details)
        XCTAssertEqual(snapshot.confirmations, 3)
        XCTAssertEqual(snapshot.inboundCapacityMsat, 12_000_000)
    }
}
