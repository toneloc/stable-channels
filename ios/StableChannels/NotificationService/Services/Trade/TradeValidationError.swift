import Foundation

// This file belongs to BOTH the app and notification extension targets.

/// Why a trade could not be prepared or executed on this device. Distinct from a signed
/// TRADE_REJECTED_V1 reason code: these are decided locally, before anything is signed or
/// sent, so no fee has been spent and there is nothing to reconcile with the LSP.
///
/// Every local refusal must map to one of these. Collapsing them into a bare `nil` is what
/// let a failed local check surface as one generic order-failure message (issue #272).
/// The taxonomy and copy mirror Android's `TradeFailure`.
enum TradeValidationError: LocalizedError, Equatable {
    case invalidAmount
    case invalidPrice
    case exceedsStableBalance
    case channelNotReady
    case feeUnavailable
    case feeExceedsBalance
    case allocationUnavailable
    case stabilizationLimit(UInt64)
    /// LDK may fail to persist its payment row after the fee keysend started. The prepared
    /// row stays recoverable and blocks the next order until the outcome is known.
    case sendOutcomeUnknown
    case unavailableInThisBuild
    case lspSideUnfunded
    case exceedsLspBacking(UInt64)
    case lspSideNotLoaded

    /// Fixed local copy. Says what happened and, where the user can act, what to do about it.
    var errorDescription: String? {
        switch self {
        case .invalidAmount: return "Enter a valid amount and try again."
        case .invalidPrice: return "A fresh BTC/USD consensus is required before trading."
        case .exceedsStableBalance: return "That is more than your stabilized balance. Reduce the amount."
        case .channelNotReady: return "This channel is not ready to trade yet."
        case .feeUnavailable: return "The trade fee could not be calculated. Refresh the price and try again."
        case .feeExceedsBalance: return "Your balance cannot cover this trade and its fee. Reduce the amount."
        case .allocationUnavailable: return "That is more than this channel can convert right now. Reduce the amount."
        case .stabilizationLimit(let cents): return StabilizationPolicy.limitExceededMessage(cents)
        case .sendOutcomeUnknown:
            return "The trade may have been sent, but its status could not be saved. "
                + "Keep the wallet connected and check History. Do not place the order again."
        case .unavailableInThisBuild: return "Not available in this version."
        case .lspSideUnfunded:
            return "Your Target USD feature will become available once the provider adds funds."
        case .exceedsLspBacking(let cents):
            return StabilizationPolicy.maximumMessage(cents) + "\nThat is what Stable Channels can back right now."
        case .lspSideNotLoaded:
            return "Reconnect to check what Stable Channels can back right now."
        }
    }
}
