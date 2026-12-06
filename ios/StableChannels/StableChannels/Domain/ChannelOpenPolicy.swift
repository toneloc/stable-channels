import Foundation

/// When the wallet may open a channel from on-chain funds, or Move them into the one it has. No minimum amount.
enum ChannelOpenPolicy {
    enum Reason: Equatable {
        case noFunds, opening, waitingForConfirmation, closing, moveInFlight, channelExists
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
            return spendableOnchainSats > 0 ? .offerOpen(spendableSats: spendableOnchainSats) : .none(.noFunds)
        }
    }
}
