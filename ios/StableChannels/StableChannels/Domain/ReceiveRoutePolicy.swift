import Foundation

enum ReceiveUnavailable: Equatable {
    case aboveLspBalance(maxSats: UInt64)
    case lspSideUnfunded
}

enum ReceiveRoute: Equatable {
    case jitChannel
    case existingChannel
    case unavailable(ReceiveUnavailable)
}

enum ReceiveRoutePolicy {
    static func route(
        presence: ChannelPresence,
        amountSats: UInt64?,
        lspSpendableSats: UInt64
    ) -> ReceiveRoute {
        switch presence {
        case .none, .opening:
            return .jitChannel
        case .readyUnconfirmed, .readyConfirmed:
            if lspSpendableSats == 0 {
                return .unavailable(.lspSideUnfunded)
            }
            if let amountSats, !LspBackingPolicy.allowsReceive(
                amountSats: amountSats,
                lspSpendableSats: lspSpendableSats
            ) {
                return .unavailable(.aboveLspBalance(maxSats: lspSpendableSats))
            }
            return .existingChannel
        }
    }

    static func message(_ reason: ReceiveUnavailable) -> String {
        switch reason {
        case .aboveLspBalance(let maxSats):
            return "You can receive up to \(maxSats.satsFormatted) right now."
        case .lspSideUnfunded:
            return "Receiving over Lightning turns on once Stable Channels adds its side of your account."
        }
    }
}
