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
    fun amountText(amountSats: Long?, btcPrice: Double, sign: String = ""): String? {
        if (amountSats == null) return null
        val amountUSD =
            if (btcPrice > 0) (amountSats.toDouble() / Constants.SATS_IN_BTC) * btcPrice else null
        return sign + (amountUSD?.usdFormatted() ?: "${amountSats.btcSpacedFormatted()} BTC")
    }

    /**
     * The Onchain Account header's USD figure. Returns a dash when the wallet holds onchain sats
     * and has no BTC/USD quote; the Total Balance shows "Fetching price..." in that state.
     */
    fun onchainHeaderText(onchainSats: Long, btcPrice: Double): String {
        if (onchainSats <= 0) return 0.0.usdFormatted()
        if (btcPrice <= 0) return "\u2014"
        return ((onchainSats.toDouble() / Constants.SATS_IN_BTC) * btcPrice).usdFormatted()
    }

    fun moveToLightningLabel(spendableSats: Long, btcPrice: Double): String {
        return if (btcPrice > 0) {
            val spendableUSD = (spendableSats.toDouble() / Constants.SATS_IN_BTC) * btcPrice
            "Move ${spendableUSD.usdFormatted()} to Lightning"
        } else {
            "Move ${spendableSats.btcSpacedFormatted()} BTC to Lightning"
        }
    }
}
