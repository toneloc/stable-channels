package com.stablechannels.app.ui.history

import android.app.Application
import androidx.compose.material3.MaterialTheme
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.test.junit4.createComposeRule
import com.stablechannels.app.domain.history.HistoryStatus
import com.stablechannels.app.domain.history.HistoryStatus.Tone
import com.stablechannels.app.domain.history.payment
import org.junit.Assert.assertEquals
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
class HistoryStatusViewTest {
    @get:Rule val compose = createComposeRule()

    @Test
    fun `each tone has its own color`() {
        val colors = mutableMapOf<Tone, Color>()
        var quiet = Color.Unspecified
        compose.setContent {
            Tone.entries.forEach { colors[it] = it.color }
            quiet = MaterialTheme.colorScheme.onSurfaceVariant
        }
        compose.waitForIdle()

        val expected =
            mapOf(
                Tone.DONE to Color(0xFF10B981),
                Tone.WAITING to Color(0xFFF59E0B),
                Tone.CONFIRMING to Color(0xFF3B82F6),
                Tone.FAILED to Color(0xFFEF4444),
                Tone.UNKNOWN to quiet,
            )
        assertEquals(expected, colors)
    }

    @Test
    fun `a deposit goes from waiting to confirming to confirmed`() {
        fun deposit(confirmations: Int, status: String = "pending") =
            payment(type = "onchain", status = status, confirmations = confirmations).shownStatus()

        assertEquals(HistoryStatus("0 of 3 confirmations", Tone.WAITING), deposit(0))
        assertEquals(HistoryStatus("2 of 3 confirmations", Tone.CONFIRMING), deposit(2))
        // The count is full, but the app has not finished the payment yet.
        assertEquals(HistoryStatus("3 of 3 confirmations", Tone.CONFIRMING), deposit(4))
        assertEquals(HistoryStatus("Confirmed", Tone.DONE), deposit(3, status = "completed"))
    }

    @Test
    fun `a payment with nothing to count shows its stored status`() {
        assertEquals(HistoryStatus.PENDING, payment(status = "pending").shownStatus())
        assertEquals(
            HistoryStatus.FAILED,
            payment(type = "splice_in", status = "failed").shownStatus(),
        )
    }
}
