import XCTest
@testable import StableChannels

final class ChannelPresenceTests: XCTestCase {
    private func snapshot(isReady: Bool, confirmations: UInt32?) -> ChannelSnapshot {
        ChannelSnapshot(
            userChannelId: "c1",
            channelId: "c1",
            counterpartyNodeId: "020202",
            isChannelReady: isReady,
            outboundCapacityMsat: 50_000_000,
            unspendablePunishmentReserve: 1_000,
            channelValueSats: 100_000,
            confirmations: confirmations,
            inboundCapacityMsat: 50_000_000
        )
    }

    func testSnapshotKeepsConfirmationsAndInboundCapacity() {
        let details = ChannelDetailsFixture.channel(confirmations: 3, inboundSats: 12_000)
        let snapshot = ChannelSnapshot(details)
        XCTAssertEqual(snapshot.confirmations, 3)
        XCTAssertEqual(snapshot.inboundCapacityMsat, 12_000_000)
    }

    /// The node's shutdown state, not readiness, tells a closing channel from an opening one.
    func testAChannelOnlyClosingIsClosingNotOpening() {
        XCTAssertFalse(ChannelSnapshot(ChannelDetailsFixture.channel()).isClosing)
        XCTAssertFalse(ChannelSnapshot(ChannelDetailsFixture.channel(shutdown: .notShuttingDown)).isClosing)
        let closing = ChannelSnapshot(ChannelDetailsFixture.channel(isReady: false, shutdown: .shutdownInitiated))
        XCTAssertTrue(closing.isClosing)

        XCTAssertEqual(ChannelPresence.of([closing]), .closing)
        let opening = ChannelSnapshot(ChannelDetailsFixture.channel(id: "c2", isReady: false))
        XCTAssertEqual(ChannelPresence.of([closing, opening]), .opening)
        XCTAssertEqual(ChannelPresence.of([closing, snapshot(isReady: true, confirmations: 6)]), .readyConfirmed)
        XCTAssertEqual(ChannelPresence.closing.withSavedOpen(true), .closing)
    }

    func testSnapshotKeepsDirectionAndFunding() {
        let snapshot = ChannelSnapshot(ChannelDetailsFixture.channel(isOutbound: true, fundingTxid: "tx1"))
        XCTAssertTrue(snapshot.isOutbound)
        XCTAssertEqual(snapshot.fundingTxid, "tx1")
        XCTAssertNil(ChannelSnapshot(ChannelDetailsFixture.channel()).fundingTxid)
    }

    func testPresenceComesFromTheChannelListOnly() {
        XCTAssertEqual(ChannelPresence.of([]), .none)
        XCTAssertEqual(ChannelPresence.of([snapshot(isReady: false, confirmations: nil)]), .opening)
        XCTAssertEqual(ChannelPresence.of([snapshot(isReady: true, confirmations: 0)]), .readyUnconfirmed)
        XCTAssertEqual(ChannelPresence.of([snapshot(isReady: true, confirmations: nil)]), .readyUnconfirmed)
        XCTAssertEqual(ChannelPresence.of([snapshot(isReady: true, confirmations: 3)]), .readyConfirmed)
    }

    func testEachStateSaysWhetherAChannelIsReadyAndCanMove() {
        let cases: [(ChannelPresence, ready: Bool, canMove: Bool)] = [
            (.none, false, false),
            (.opening, false, false),
            (.readyUnconfirmed, true, false),
            (.readyConfirmed, true, true)
        ]
        for (presence, ready, canMove) in cases {
            XCTAssertEqual(presence.hasReadyChannel, ready, "hasReadyChannel for \(presence)")
            XCTAssertEqual(presence.canMove, canMove, "canMove for \(presence)")
        }
    }

    func testAReadyConfirmedChannelWinsOverAnOpeningOne() {
        let opening = snapshot(isReady: false, confirmations: nil)
        let confirmed = snapshot(isReady: true, confirmations: 1)
        XCTAssertEqual(ChannelPresence.of([opening, confirmed]), .readyConfirmed)
    }

    /// A saved open is an opening account before the node lists its channel.
    func testASavedOpenIsOpeningWhileNoChannelIsListed() {
        XCTAssertEqual(ChannelPresence.none.withSavedOpen(true), .opening)
        XCTAssertEqual(ChannelPresence.none.withSavedOpen(false), .none)
        XCTAssertEqual(ChannelPresence.opening.withSavedOpen(true), .opening)
        // An open kept past its ready holds Move back: the wallet may still count the coins its funding spent.
        XCTAssertEqual(ChannelPresence.readyConfirmed.withSavedOpen(true), .readyUnconfirmed)
        XCTAssertFalse(ChannelPresence.readyConfirmed.withSavedOpen(true).canMove)
        XCTAssertTrue(ChannelPresence.readyConfirmed.withSavedOpen(true).hasReadyChannel)
        XCTAssertEqual(ChannelPresence.readyConfirmed.withSavedOpen(false), .readyConfirmed)
    }

    func testMoveTargetNeedsReadyAndConfirmed() {
        XCTAssertTrue(ChannelPresence.isMoveTarget(isChannelReady: true, confirmations: 1))
        XCTAssertFalse(ChannelPresence.isMoveTarget(isChannelReady: true, confirmations: 0))
        XCTAssertFalse(ChannelPresence.isMoveTarget(isChannelReady: true, confirmations: nil))
        XCTAssertFalse(ChannelPresence.isMoveTarget(isChannelReady: false, confirmations: 6))
    }
}
