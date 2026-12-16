package com.stablechannels.app.ui.home

import com.stablechannels.app.util.btcSpacedFormatted
import com.stablechannels.app.util.usdFormatted
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * Pins PendingAmountFormatter (#316 follow-up review finding): PendingRow's amount and the "Move
 * ... to Lightning" label switched from BTC to USD display, but showed nothing at all when the
 * price feed was momentarily unavailable (btcPrice <= 0) instead of a graceful fallback. Both now
 * fall back to a BTC figure in that case rather than silently dropping the amount.
 *
 * Compose has no unit-test harness in this project, so the formatting was pulled out of the
 * Composables into this plain object specifically to be testable here (see
 * BalanceScaleKinematicsTest for the same extraction pattern elsewhere in the codebase).
 */
class PendingAmountFormatterTest {

    @Test
    fun formatsAsUsdWhenPriceIsAvailable() {
        val text = PendingAmountFormatter.amountText(amountSats = 100_000L, btcPrice = 50_000.0)
        assertTrue(text!!.startsWith("$"))
    }

    @Test
    fun fallsBackToBtcWhenPriceIsUnavailable() {
        val text = PendingAmountFormatter.amountText(amountSats = 100_000L, btcPrice = 0.0)
        assertTrue(text!!.endsWith("BTC"))
    }

    @Test
    fun fallsBackToBtcWhenPriceIsNegative() {
        val text = PendingAmountFormatter.amountText(amountSats = 100_000L, btcPrice = -1.0)
        assertTrue(text!!.endsWith("BTC"))
    }

    @Test
    fun prefixesSignOnUsdAndBtcAmounts() {
        assertTrue(
            PendingAmountFormatter.amountText(100_000L, 50_000.0, sign = "-")!!.startsWith("-$")
        )
        assertTrue(PendingAmountFormatter.amountText(100_000L, 0.0, sign = "+")!!.startsWith("+0."))
    }

    @Test
    fun nullAmountSatsReturnsNull() {
        assertNull(PendingAmountFormatter.amountText(amountSats = null, btcPrice = 50_000.0))
    }

    @Test
    fun moveToLightningLabelUsesUsdWhenPriceIsAvailable() {
        val label =
            PendingAmountFormatter.moveToLightningLabel(
                spendableSats = 100_000L,
                btcPrice = 50_000.0,
            )
        assertTrue(label.contains("$"))
        assertTrue(label.endsWith("to Lightning"))
    }

    @Test
    fun moveToLightningLabelFallsBackToBtcWhenPriceIsUnavailable() {
        val label =
            PendingAmountFormatter.moveToLightningLabel(spendableSats = 100_000L, btcPrice = 0.0)
        assertTrue(label.contains("BTC"))
        assertTrue(label.endsWith("to Lightning"))
        assertEquals(false, label.contains("$"))
    }

    @Test
    fun onchainHeaderShowsUsdWhenPriceIsAvailable() {
        assertEquals(
            50.0.usdFormatted(),
            PendingAmountFormatter.onchainHeaderText(onchainSats = 100_000L, btcPrice = 50_000.0),
        )
    }

    @Test
    fun onchainHeaderShowsPlaceholderWithoutQuote() {
        // The wallet holds sats and lacks only the quote, so $0.00 would misstate the balance
        assertEquals("\u2014", PendingAmountFormatter.onchainHeaderText(100_000L, 0.0))
        assertEquals("\u2014", PendingAmountFormatter.onchainHeaderText(100_000L, -1.0))
    }

    @Test
    fun onchainHeaderShowsZeroForEmptyBalanceWithoutQuote() {
        assertEquals(0.0.usdFormatted(), PendingAmountFormatter.onchainHeaderText(0L, 0.0))
    }

    @Test
    fun btcModeShowsOnchainBalanceWithOrWithoutQuote() {
        val sats = 100_000L
        val expected = "${sats.btcSpacedFormatted()} BTC"
        for (price in listOf(50_000.0, 0.0)) {
            assertEquals(
                expected,
                PendingAmountFormatter.onchainHeaderText(sats, price, showBTC = true),
            )
        }
        assertEquals(
            "${0L.btcSpacedFormatted()} BTC",
            PendingAmountFormatter.onchainHeaderText(0L, 0.0, showBTC = true),
        )
    }

    @Test
    fun btcModeShowsSpendableAmountAndSignedPendingAmountsWithQuote() {
        val sats = 100_000L
        val expected = "${sats.btcSpacedFormatted()} BTC"
        assertEquals(
            "Move $expected to Lightning",
            PendingAmountFormatter.moveToLightningLabel(sats, 50_000.0, showBTC = true),
        )
        for (sign in listOf("", "+", "-")) {
            assertEquals(
                sign + expected,
                PendingAmountFormatter.amountText(sats, 50_000.0, sign, showBTC = true),
            )
        }
        assertNull(PendingAmountFormatter.amountText(null, 50_000.0, showBTC = true))
    }
}
