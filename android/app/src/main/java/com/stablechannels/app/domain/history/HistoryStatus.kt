package com.stablechannels.app.domain.history

import com.stablechannels.app.models.PaymentRecord
import com.stablechannels.app.models.TradeRecord

/** What History says about a payment or conversion: words, and a tone the screen colours. */
data class HistoryStatus(val label: String, val tone: Tone) {
    enum class Tone {
        DONE,
        WAITING,
        CONFIRMING,
        FAILED,
        UNKNOWN,
    }

    companion object {
        val COMPLETED = HistoryStatus("Completed", Tone.DONE)
        val PENDING = HistoryStatus("Pending", Tone.WAITING)
        val FAILED = HistoryStatus("Failed", Tone.FAILED)

        /** A status this build does not know is shown as stored. */
        internal fun unknown(stored: String) =
            HistoryStatus(stored.replaceFirstChar { it.uppercase() }, Tone.UNKNOWN)
    }
}

/** How far along an onchain payment is, with the words for it. */
data class ConfirmationProgress(val count: Int, val isComplete: Boolean, val label: String)

/** Only a payment with something to count shows its confirmations, so a failed splice does not. */
val PaymentRecord.showsConfirmations: Boolean
    get() = isOnchain && (status == "pending" || confirmations > 0)

/** Pass the confirmations of a payment that shows them, else null. */
fun PaymentRecord.historyStatus(progress: ConfirmationProgress?): HistoryStatus {
    if (progress != null) {
        val tone =
            when {
                progress.isComplete -> HistoryStatus.Tone.DONE
                progress.count > 0 -> HistoryStatus.Tone.CONFIRMING
                else -> HistoryStatus.Tone.WAITING
            }
        return HistoryStatus(progress.label, tone)
    }
    return when (status) {
        "completed" -> HistoryStatus.COMPLETED
        "pending" -> HistoryStatus.PENDING
        "failed" -> HistoryStatus.FAILED
        else -> HistoryStatus.unknown(status)
    }
}

/** Done only once the provider's answer is in. Until then it waits, even with the fee paid. */
val TradeRecord.historyStatus: HistoryStatus
    get() =
        when (status) {
            "completed",
            "accepted" -> HistoryStatus.COMPLETED
            "pending",
            "prepared",
            "sent" -> HistoryStatus.PENDING
            "fee_paid" -> HistoryStatus("Awaiting result", HistoryStatus.Tone.WAITING)
            "uncertain" -> HistoryStatus("Result delayed", HistoryStatus.Tone.WAITING)
            "failed",
            "rejected",
            "send_failed" -> HistoryStatus.FAILED
            else -> HistoryStatus.unknown(status)
        }
