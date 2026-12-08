import Foundation

enum ReceiveUnavailable: Equatable {
    case aboveLspBalance(maxSats: UInt64)
    case lspSideUnfunded
    case accountOpening
    case accountClosing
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
        case .none:
            return .jitChannel
        case .opening:
            // A JIT invoice paid now would open a second channel.
            return .unavailable(.accountOpening)
        case .closing:
            return .unavailable(.accountClosing)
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

    static func message(_ reason: ReceiveUnavailable, price: Double) -> String {
        switch reason {
        case .aboveLspBalance(let maxSats):
            // The amount is typed in USD, so quote the limit in USD, rounded down to an amount that fits.
            if price.isFinite, price > 0 {
                let usd = (BitcoinUnits.usd(sats: maxSats, price: price) * 100).rounded(.down) / 100
                return String(
                    localized: "error_receive_above_lsp_balance_usd",
                    defaultValue: "You can receive up to \(usd.usdFormatted) over Lightning right now."
                )
            }
            return String(
                localized: "error_receive_above_lsp_balance",
                defaultValue: "You can receive up to \(maxSats.satsFormatted) right now."
            )
        case .lspSideUnfunded:
            return String(
                localized: "error_receive_lsp_side_unfunded",
                defaultValue: "Receiving over Lightning turns on once Stable Channels adds its side of your account."
            )
        case .accountOpening:
            return String(
                localized: "error_receive_account_opening",
                defaultValue: "Your account is being opened. Receiving over Lightning turns on once Stable Channels adds its side."
            )
        case .accountClosing:
            return String(
                localized: "error_receive_account_closing",
                defaultValue: "Your account is being closed. You can't receive over Lightning while it closes."
            )
        }
    }
}
