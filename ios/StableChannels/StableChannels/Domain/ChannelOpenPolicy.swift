import Foundation

enum ChannelOpenPolicy {
    static let minChannelSats: UInt64 = 20_000

    enum Reason: Equatable {
        case noFunds, belowMinimum(minSats: UInt64), opening, waitingForConfirmation, closing, moveInFlight
    }

    enum Decision: Equatable {
        case offerOpen(spendableSats: UInt64), offerMove, none(Reason)
    }

    static func decide(
        presence: ChannelPresence,
        isChannelClosing: Bool,
        spendableOnchainSats: UInt64,
        isMovePending: Bool
    ) -> Decision {
        if isChannelClosing {
            return .none(.closing)
        }
        switch presence {
        case .opening:
            return .none(.opening)
        case .readyUnconfirmed:
            return .none(.waitingForConfirmation)
        case .readyConfirmed:
            if isMovePending {
                return .none(.moveInFlight)
            }
            return spendableOnchainSats > 0 ? .offerMove : .none(.noFunds)
        case .none:
            if spendableOnchainSats == 0 {
                return .none(.noFunds)
            }
            if spendableOnchainSats < minChannelSats {
                return .none(.belowMinimum(minSats: minChannelSats))
            }
            return .offerOpen(spendableSats: spendableOnchainSats)
        }
    }
}
