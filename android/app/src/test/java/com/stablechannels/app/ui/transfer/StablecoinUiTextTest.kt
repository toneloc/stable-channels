package com.stablechannels.app.ui.transfer

import com.stablechannels.app.services.SwapFee
import com.stablechannels.app.services.SwapState
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** The words users read on the stablecoin screens, derived from server fields. */
class StablecoinUiTextTest {

    @Test
    fun refundReasonsAreInPlainWordsWithTheExactAmount() {
        fun reason(code: String?) =
            refundReasonText(StablecoinSamples.attempt(SwapState.REFUND_REQUIRED, reason = code))
        assertEquals(
            "You sent less than 25.48 USDT, so it couldn't be converted.",
            reason("underpaid"),
        )
        assertTrue(reason("overpaid").startsWith("You sent more than 25.48 USDT"))
        assertEquals(
            "Your payment arrived after the deposit window closed.",
            reason("late_deposit"),
        )
        assertTrue(reason("underpaid_and_late").contains("less than 25.48 USDT"))
        assertTrue(reason("overpaid_and_late").contains("after the window closed"))
        assertEquals("The exchange couldn't convert this payment.", reason(null))
    }

    @Test
    fun refundAddressHintNamesTheNetworkFormat() {
        assertTrue(refundAddressHint("Tron").contains("starting with T"))
        assertTrue(refundAddressHint("Ethereum").contains("starting with 0x"))
        assertEquals("Your Solana address", refundAddressHint("Solana"))
    }

    @Test
    fun exchangeFeeIsDepositValueMinusPayoutAndHiddenWithoutAFee() {
        assertEquals(0.48, exchangeFeeUsd(SwapFee("25.48", "25.00"))!!, 1e-9)
        assertNull(exchangeFeeUsd(null))
        assertNull(exchangeFeeUsd(SwapFee("", "25.00")))
        // A zero or negative "fee" is not shown.
        assertNull(exchangeFeeUsd(SwapFee("25.00", "25.00")))
        assertNull(exchangeFeeUsd(SwapFee("24.00", "25.00")))
    }

    @Test
    fun countdownIsMinutesAndSecondsAndNeverNegative() {
        assertEquals("09:41", countdownText(581))
        assertEquals("00:00", countdownText(-5))
    }

    @Test
    fun railMinimumConvertsToUsdOnlyWithAPrice() {
        assertNull(msatToUsd(10_611_000, 0.0))
        // 10,611 sats at $83,000 ≈ $8.81
        assertEquals(8.807, msatToUsd(10_611_000, 83_000.0)!!, 0.001)
    }
}
