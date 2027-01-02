package com.stablechannels.app.domain.history

import com.stablechannels.app.models.Bitcoin
import com.stablechannels.app.models.PaymentRecord
import com.stablechannels.app.models.TradeAction
import com.stablechannels.app.models.TradeRecord
import com.stablechannels.app.models.USD

private val ONCHAIN_TYPES = setOf("onchain", "channel_close", "splice_in", "splice_out")
private val TXID = Regex("[0-9a-fA-F]{64}")

/** An onchain deposit or send, a splice or a channel close. */
val PaymentRecord.isOnchain: Boolean
    get() = paymentType in ONCHAIN_TYPES

/** The name of the stored payment type. A type this build does not know is shown as stored. */
val PaymentRecord.typeLabel: String
    get() =
        when (paymentType) {
            "stability" -> "Stability"
            // A payment to a Lightning address is stored as lnurl.
            "lightning",
            "lnurl" -> "Lightning"
            "bolt12" -> "Bolt12"
            "onchain" -> "Onchain"
            "splice_in" -> "Splice In"
            "splice_out" -> "Splice Out"
            "channel_close" -> "Channel Close"
            else -> paymentType
        }

val PaymentRecord.directionLabel: String
    get() = if (isIncoming) "Received" else "Sent"

/** Which way the money went. An action this build does not know is shown as stored. */
val TradeRecord.actionLabel: String
    get() =
        when (tradeAction) {
            TradeAction.BUY_BTC -> "USD → BTC"
            TradeAction.SELL_BTC -> "BTC → USD"
            null -> action
        }

/** The stored dollar value, else the value at the stored price, else at [currentPrice]. */
fun PaymentRecord.displayUsd(currentPrice: Double): Double? {
    amountUSD
        ?.takeIf { it.isFinite() }
        ?.let {
            return it
        }
    val price = listOfNotNull(btcPrice, currentPrice).firstOrNull { it.isFinite() && it > 0 }
    return price?.let { USD.fromBitcoin(Bitcoin(amountSats), it).amount }
}

/** The transaction id to look up, or null. An old deposit has it only in its payment id. */
fun PaymentRecord.explorerTxid(): String? {
    val stored = txid?.substringBefore(":")
    val fromPaymentId = paymentId?.takeIf { paymentType == "onchain" }
    return listOfNotNull(stored, fromPaymentId?.removePrefix("onchain_receive_"))
        .map { it.trim() }
        .firstOrNull { TXID.matches(it) }
}
