import Foundation
import LDKNode

enum ChannelOpenFailure: Error, Equatable {
    case insufficientFunds, lspUnreachable, refused(String)

    static let fallbackMessage = "The account could not be opened. Nothing was spent. Try again."
    static let fundedMessage = String(
        localized: "error_channel_open_failed_funded",
        defaultValue: "Your account is being opened. Your bitcoin is in the opening channel."
    )

    /// Once funded the coins are in the opening channel, whatever failed after that. Before, any failure
    /// the opener did not type gets the wallet's usual copy.
    static func from(_ error: Error, funded: Bool) -> ChannelOpenFailure {
        if funded {
            return .refused(fundedMessage)
        }
        return error as? ChannelOpenFailure ?? .refused(WalletErrorMessages.operation(error, fallback: fallbackMessage))
    }

    var message: String {
        switch self {
        case .insufficientFunds:
            String(
                localized: "error_channel_open_balance_changed",
                defaultValue: "Your onchain balance changed. Check the amount and try again."
            )
        case .lspUnreachable:
            String(
                localized: "error_channel_open_unreachable",
                defaultValue: "Couldn't reach the provider. Nothing was moved."
            )
        case let .refused(message):
            message
        }
    }
}

enum ChannelOpenOutcome: Equatable {
    case started(userChannelId: String)
    case notAllowed(ChannelOpenPolicy.Reason)
    case failed(ChannelOpenFailure)

    /// What to show when nothing started; nil once the open did.
    var message: String? {
        switch self {
        case .started:
            nil
        case let .failed(failure):
            failure.message
        case .notAllowed(.openPending):
            String(localized: "error_channel_open_already_opening", defaultValue: "An account is already being opened.")
        case .notAllowed(.noFeeEstimate):
            String(
                localized: "error_channel_open_no_fee",
                defaultValue: "The network fee could not be estimated. Try again later."
            )
        case let .notAllowed(reason) where reason == .belowMinimum || reason == .depositSettling:
            ChannelOpenPolicy.blockedNote(reason, invoiceSecsLeft: 0)
        case .notAllowed:
            String(
                localized: "error_channel_open_not_available",
                defaultValue: "Opening an account is not available right now."
            )
        }
    }
}

enum ChannelOpenCancelOutcome: Equatable {
    /// The node was asked to close the channel; the open ends when that close arrives.
    case requested
    /// The funding may be on the network, or a cancel was already asked for.
    case tooLate
    /// The node did not close the channel; the open goes on.
    case failed

    var message: String? {
        switch self {
        case .requested:
            nil
        case .tooLate:
            String(
                localized: "error_channel_open_cancel_too_late",
                defaultValue: "The transaction has reached the network, so the account is still being opened."
            )
        case .failed:
            String(
                localized: "error_channel_open_cancel_failed",
                defaultValue: "Opening could not be cancelled right now. Try again later."
            )
        }
    }
}

/// LDK's close reason read at the service edge, so the open's domain types stay free of the node's types.
extension ChannelOpenEvent {
    /// A commitment on chain, or a cooperative close, which LDK reports apart for an unfunded channel.
    static func provesFunding(_ reason: ClosureReason?) -> Bool {
        confirmsCommitment(reason) || ClosedChannelFunds.isCooperative(reason)
    }

    static func confirmsCommitment(_ reason: ClosureReason?) -> Bool {
        if case .commitmentTxConfirmed = reason { return true }
        return false
    }
}
