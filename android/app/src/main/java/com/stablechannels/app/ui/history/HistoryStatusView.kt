package com.stablechannels.app.ui.history

import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.font.FontWeight
import com.stablechannels.app.domain.history.ConfirmationProgress
import com.stablechannels.app.domain.history.HistoryStatus
import com.stablechannels.app.domain.history.HistoryStatus.Tone
import com.stablechannels.app.domain.history.historyStatus
import com.stablechannels.app.domain.history.showsConfirmations
import com.stablechannels.app.models.PaymentRecord
import com.stablechannels.app.ui.ConfirmationLabels

/** The payment's status. Confirmations are counted by the same rules and words as on Home. */
internal fun PaymentRecord.shownStatus(): HistoryStatus {
    val progress =
        if (showsConfirmations) {
            ConfirmationProgress(
                count = confirmations,
                isComplete = ConfirmationLabels.isConfirmed(paymentType, status, confirmations),
                label = ConfirmationLabels.status(paymentType, status, confirmations),
            )
        } else null
    return historyStatus(progress)
}

internal val Tone.color: Color
    @Composable
    get() =
        when (this) {
            Tone.DONE -> Color(0xFF10B981)
            Tone.WAITING -> Color(0xFFF59E0B)
            Tone.CONFIRMING -> Color(0xFF3B82F6)
            Tone.FAILED -> Color(0xFFEF4444)
            Tone.UNKNOWN -> MaterialTheme.colorScheme.onSurfaceVariant
        }

@Composable
internal fun StatusBadge(status: HistoryStatus) {
    Text(
        text = status.label,
        style = MaterialTheme.typography.labelSmall,
        fontWeight = FontWeight.Medium,
        color = status.tone.color,
    )
}
