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
        case let .notAllowed(reason) where [.belowMinimum, .depositSettling, .closedFundsSettling].contains(reason):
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
    /// The channel went while the cancel looked, so nothing was funded and there is nothing to close.
    case channelGone

    /// What a cancel that did not go ahead tells the user; an allowed one whose open moved on meanwhile failed.
    init(notCancelled check: ChannelOpenPolicy.CancelCheck) {
        switch check {
        case .tooLate: self = .tooLate
        case .channelGone: self = .channelGone
        case .unanswered, .allowed: self = .failed
        }
    }

    var message: String? {
        switch self {
        case .requested:
            nil
        case .channelGone:
            ChannelOpenStep.refusedMessage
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
    /// The node's event as the open's rule reads it; its direction comes from the node's list.
    init(
        _ kind: Kind,
        userChannelId: String,
        counterparty: String?,
        listed: [ChannelSnapshot],
        closeReason: ClosureReason?
    ) {
        self.init(
            kind: kind,
            userChannelId: userChannelId,
            counterpartyNodeId: counterparty,
            isOutbound: listed.first { $0.userChannelId == userChannelId }?.isOutbound,
            closeProvesFunding: Self.provesFunding(closeReason),
            closeConfirmsCommitment: Self.confirmsCommitment(closeReason)
        )
    }

    /// A commitment on chain, or a cooperative close, which LDK reports apart for an unfunded channel.
    static func provesFunding(_ reason: ClosureReason?) -> Bool {
        confirmsCommitment(reason) || ClosedChannelFunds.isCooperative(reason)
    }

    static func confirmsCommitment(_ reason: ClosureReason?) -> Bool {
        if case .commitmentTxConfirmed = reason { return true }
        return false
    }
}
