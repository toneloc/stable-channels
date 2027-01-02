import Foundation

/// What History says about a payment or conversion: a word, and a tone that the views turn into a colour.
struct HistoryStatus: Equatable {
    enum Tone: Equatable {
        case done, waiting, confirming, failed, unknown
    }

    let label: String
    let tone: Tone

    static let completed = HistoryStatus(
        label: String(localized: "history_status_completed", defaultValue: "Completed"),
        tone: .done
    )
    static let pending = HistoryStatus(
        label: String(localized: "history_status_pending", defaultValue: "Pending"),
        tone: .waiting
    )
    /// The fee of a conversion is paid, and the provider has not answered yet.
    static let awaitingResult = HistoryStatus(
        label: String(localized: "history_status_awaiting_result", defaultValue: "Awaiting result"),
        tone: .waiting
    )
    /// The provider's answer is late, or the app could not use it.
    static let resultDelayed = HistoryStatus(
        label: String(localized: "history_status_result_delayed", defaultValue: "Result delayed"),
        tone: .waiting
    )
    static let failed = HistoryStatus(
        label: String(localized: "history_status_failed", defaultValue: "Failed"),
        tone: .failed
    )

    /// A status this build does not know. It is shown as stored.
    static func unknown(_ status: String) -> HistoryStatus {
        HistoryStatus(label: status.capitalized, tone: .unknown)
    }
}

extension PaymentRecord {
    var historyStatus: HistoryStatus {
        if shouldShowConfirmationProgress {
            let progress = confirmationProgress
            let tone: HistoryStatus.Tone = progress.isComplete ? .done : progress.raw > 0 ? .confirming : .waiting
            return HistoryStatus(label: progress.label, tone: tone)
        }
        switch status {
        case "completed": return .completed
        case "pending": return .pending
        // 'expired' is a DB-level state (splice initiation swept by the
        // no-txid timeout, still recoverable by a late negotiation); to the
        // user it is indistinguishable from a failed splice.
        case "failed", "expired": return .failed
        default: return .unknown(status)
        }
    }
}

extension TradeRecord {
    /// Completed only once the provider has accepted it. Until then it waits, even with the fee paid.
    var historyStatus: HistoryStatus {
        switch status {
        case "completed", "accepted": return .completed
        case "pending", "prepared", "sent": return .pending
        case "fee_paid": return .awaitingResult
        case "uncertain": return .resultDelayed
        case "failed", "rejected", "send_failed": return .failed
        default: return .unknown(status)
        }
    }
}
