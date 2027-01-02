package com.stablechannels.app.ui.history

import com.stablechannels.app.models.PaymentRecord
import com.stablechannels.app.models.TradeRecord
import com.stablechannels.app.services.DatabaseService

/** Result of reading History rows from the database. */
internal sealed interface HistoryLoad {
    data class Loaded(val trades: List<TradeRecord>, val payments: List<PaymentRecord>) :
        HistoryLoad

    data class Failed(val message: String) : HistoryLoad
}

internal const val HISTORY_UNAVAILABLE_MESSAGE = "Payment history is unavailable right now."
internal const val HISTORY_LOAD_FAILED_MESSAGE = "Couldn't load history. Pull to try again."

/**
 * Reads History rows, reporting a missing database or a failed read as [HistoryLoad.Failed] so the
 * caller can keep the last good rows instead of blanking the list or crashing.
 */
internal fun readHistory(db: DatabaseService?): HistoryLoad {
    if (db == null) return HistoryLoad.Failed(HISTORY_UNAVAILABLE_MESSAGE)
    return try {
        HistoryLoad.Loaded(trades = db.getRecentTrades(), payments = db.historyPayments())
    } catch (_: Exception) {
        HistoryLoad.Failed(HISTORY_LOAD_FAILED_MESSAGE)
    }
}

/**
 * The newest 50 stability payments and the newest 50 others. They are read apart, so many small
 * stability payments push no deposit or send out.
 */
private fun DatabaseService.historyPayments(): List<PaymentRecord> =
    (getRecentPayments(stability = true) + getRecentPayments(stability = false)).sortedWith(
        compareByDescending<PaymentRecord> { it.createdAt }.thenByDescending { it.id }
    )
