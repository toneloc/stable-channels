import XCTest
@testable import StableChannels

final class ChannelOpenPolicyTests: XCTestCase {
    func testDecisionTable() {
        let min = ChannelOpenPolicy.minChannelSats
        let rows: [(ChannelPresence, Bool, UInt64, Bool, ChannelOpenPolicy.Decision)] = [
            (.none, false, 0, false, .none(.noFunds)),
            (.none, false, min - 1, false, .none(.belowMinimum(minSats: min))),
            (.none, false, min, false, .offerOpen(spendableSats: min)),
            (.opening, false, 50_000, false, .none(.opening)),
            (.readyUnconfirmed, false, 50_000, false, .none(.waitingForConfirmation)),
            (.readyConfirmed, false, 50_000, false, .offerMove),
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
        let min = ChannelOpenPolicy.minChannelSats
        for spendable in [UInt64(0), min, 1_000_000] {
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
