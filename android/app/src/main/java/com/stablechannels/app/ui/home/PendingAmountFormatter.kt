package com.stablechannels.app.ui.home

import com.stablechannels.app.util.Constants
import com.stablechannels.app.util.btcSpacedFormatted
import com.stablechannels.app.util.usdFormatted

/**
 * Pure formatting for pending on-chain amounts, extracted so it's directly unit-testable (Compose
 * UI has no unit-test harness here). Falls back to a BTC figure instead of dropping the amount when
 * the price feed is momentarily unavailable.
 */
object PendingAmountFormatter {
    /** [sign] is "+" for incoming and "-" for outgoing amounts; empty for neutral moves. */
    fun amountText(
        amountSats: Long?,
        btcPrice: Double,
        sign: String = "",
        showBTC: Boolean = false,
    ): String? = amountSats?.let { sign + formatAmount(it, btcPrice, showBTC) }

    /** A funded account without a quote shows a dash in USD mode. */
    fun onchainHeaderText(onchainSats: Long, btcPrice: Double, showBTC: Boolean = false): String {
        if (!showBTC) {
            if (onchainSats <= 0) return 0.0.usdFormatted()
            if (!(btcPrice > 0)) return "\u2014"
        }
        return formatAmount(onchainSats, btcPrice, showBTC)
    }

    fun moveToLightningLabel(
        spendableSats: Long,
        btcPrice: Double,
        showBTC: Boolean = false,
    ): String = "Move ${formatAmount(spendableSats, btcPrice, showBTC)} to Lightning"

    private fun formatAmount(sats: Long, btcPrice: Double, showBTC: Boolean): String =
        if (!showBTC && btcPrice > 0) {
            ((sats.toDouble() / Constants.SATS_IN_BTC) * btcPrice).usdFormatted()
        } else {
            "${sats.btcSpacedFormatted()} BTC"
        }
}
