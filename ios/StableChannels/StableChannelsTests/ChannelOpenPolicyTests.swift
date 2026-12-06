import XCTest
@testable import StableChannels

final class ChannelOpenPolicyTests: XCTestCase {
    /// No minimum: any confirmed on-chain amount can open a channel.
    func testDecisionTable() {
        let rows: [(ChannelPresence, Bool, UInt64, Bool, ChannelOpenPolicy.Decision)] = [
            (.none, false, 0, false, .none(.noFunds)),
            (.none, false, 1, false, .offerOpen(spendableSats: 1)),
            (.none, false, 50_000, false, .offerOpen(spendableSats: 50_000)),
            (.opening, false, 50_000, false, .none(.opening)),
            (.readyUnconfirmed, false, 50_000, false, .none(.waitingForConfirmation)),
            (.readyConfirmed, false, 50_000, false, .offerMove),
            (.readyConfirmed, false, 1, false, .offerMove),
            (.readyConfirmed, false, 0, false, .none(.noFunds)),
            (.readyConfirmed, false, 50_000, true, .none(.moveInFlight)),
            (.none, true, 50_000, false, .none(.closing)),
            (.readyConfirmed, true, 50_000, false, .none(.closing))
        ]

        for (index, row) in rows.enumerated() {
            let actual = ChannelOpenPolicy.decide(
                presence: row.0,
                isChannelClosing: row.1,
                spendableOnchainSats: row.2,
                isMovePending: row.3
            )
            XCTAssertEqual(actual, row.4, "Row \(index) failed")
        }
    }

    func testOpeningNeverOffersOpenOrMove() {
        for spendable in [UInt64(0), 1, 1_000_000] {
            for isMovePending in [false, true] {
                let decision = ChannelOpenPolicy.decide(
                    presence: .opening,
                    isChannelClosing: false,
                    spendableOnchainSats: spendable,
                    isMovePending: isMovePending
                )
                switch decision {
                case .offerOpen, .offerMove:
                    XCTFail("Expected .opening never to offer open or move, got \(decision)")
                case .none:
                    break
                }
            }
        }
    }
}
