package com.stablechannels.app.services

import com.stablechannels.app.services.OnboardingSwapResume.Action
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class OnboardingSwapResumeTest {
    private val created = 1_800_000_000L
    private val expiry = 3_600L

    private fun decide(now: Long, hasChannel: Boolean = false) =
        OnboardingSwapResume.decide(created, expiry, hasChannel, now)

    @Test
    fun channelMeansOnboardingFinished() {
        assertEquals(Action.SETTLE_AND_FORGET, decide(created + 10, hasChannel = true))
        assertEquals(Action.SETTLE_AND_FORGET, decide(created + 30 * 86_400, hasChannel = true))
    }

    @Test
    fun liveInvoiceReopensTheDepositScreen() {
        assertEquals(Action.SHOW, decide(created))
        assertEquals(Action.SHOW, decide(created + expiry - 1))
    }

    @Test
    fun expiredInvoiceStillChecksForARefundForSevenDays() {
        assertEquals(Action.CHECK_REFUND, decide(created + expiry))
        assertEquals(
            Action.CHECK_REFUND,
            decide(created + OnboardingSwapResume.REFUND_WINDOW_SECS - 1),
        )
        assertEquals(Action.FORGET, decide(created + OnboardingSwapResume.REFUND_WINDOW_SECS))
    }

    @Test
    fun onlyRefundStatesKeepAnExpiredSwap() {
        assertTrue(OnboardingSwapResume.isRefundPath(SwapState.REFUND_REQUIRED))
        assertTrue(OnboardingSwapResume.isRefundPath(SwapState.REFUND_PENDING))
        assertFalse(OnboardingSwapResume.isRefundPath(SwapState.REFUNDED))
        assertFalse(OnboardingSwapResume.isRefundPath(SwapState.EXPIRED))
        assertFalse(OnboardingSwapResume.isRefundPath(SwapState.AWAITING_DEPOSIT))
    }
}
