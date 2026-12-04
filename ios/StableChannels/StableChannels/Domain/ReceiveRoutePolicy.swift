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
        receivableSats: UInt64
    ) -> ReceiveRoute {
        switch presence {
        case .none, .opening:
            return .jitChannel
        case .readyUnconfirmed, .readyConfirmed:
            if receivableSats == 0 {
                return .unavailable(.lspSideUnfunded)
            }
            if let amountSats, !LspBackingPolicy.allowsReceive(
                amountSats: amountSats,
                lspSpendableSats: receivableSats
            ) {
                return .unavailable(.aboveLspBalance(maxSats: receivableSats))
            }
            return .existingChannel
        }
    }

    static func message(_ reason: ReceiveUnavailable) -> String {
        switch reason {
        case .aboveLspBalance(let maxSats):
            return String(
                localized: "error_receive_above_lsp_balance",
                defaultValue: "You can receive up to \(maxSats.satsFormatted) right now."
            )
        case .lspSideUnfunded:
            return String(
                localized: "error_receive_lsp_side_unfunded",
                defaultValue: "Receiving over Lightning turns on once Stable Channels adds its side of your account."
            )
        }
    }
}
