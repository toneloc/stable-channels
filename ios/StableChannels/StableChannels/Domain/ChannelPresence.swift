import Foundation

enum ChannelPresence: Equatable {
    case none, opening, closing, readyUnconfirmed, readyConfirmed

    static func of(_ channels: [ChannelSnapshot]) -> ChannelPresence {
        if channels
            .contains(where: { isMoveTarget(isChannelReady: $0.isChannelReady, confirmations: $0.confirmations) }) {
            return .readyConfirmed
        } else if channels.contains(where: \.isChannelReady) {
            return .readyUnconfirmed
        } else if !channels.isEmpty, channels.allSatisfy(\.isClosing) {
            // A closing channel is no longer ready, which must not read as an account being opened.
            return .closing
        } else if !channels.isEmpty {
            return .opening
        } else {
            return .none
        }
    }

    static func isMoveTarget(isChannelReady: Bool, confirmations: UInt32?) -> Bool {
        isChannelReady && (confirmations ?? 0) > 0
    }

    var hasReadyChannel: Bool {
        self == .readyUnconfirmed || self == .readyConfirmed
    }

    var canMove: Bool {
        self == .readyConfirmed
    }

    /// A saved open is an opening account before the node lists its channel.
    func withSavedOpen(_ hasSavedOpen: Bool) -> ChannelPresence {
        self == .none && hasSavedOpen ? .opening : self
    }
}
