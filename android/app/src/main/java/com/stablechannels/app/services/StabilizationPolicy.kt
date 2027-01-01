package com.stablechannels.app.services

import com.stablechannels.app.domain.stability.StabilityAllocation
import com.stablechannels.app.domain.trade.TradeBacking
import com.stablechannels.app.util.BitcoinUnits
import com.stablechannels.app.util.Constants
import java.util.Locale
import kotlin.math.ceil
import kotlin.math.floor

/** Trade-entry only. Keep settlements/reconciliation and USD -> BTC reductions uncapped. */
object StabilizationPolicy {
    fun backingCap(postFeeSpendable: Long): Long? {
        if (postFeeSpendable < 0) return null
        // Quotient/remainder avoids overflowing even on malformed Long.MAX_VALUE inputs.
        val percent =
            (postFeeSpendable / 100) * Constants.MAX_STABLE_ALLOCATION_PERCENT +
                ((postFeeSpendable % 100) * Constants.MAX_STABLE_ALLOCATION_PERCENT) / 100
        return percent
    }

    fun clientLimit(postFeeSpendable: Long): Long? =
        backingCap(postFeeSpendable)
            ?.let { it - Constants.CLIENT_SAFETY_MARGIN_SATS }
            ?.takeIf { it > 0L }

    /**
     * Whether the LSP's side of the channel, [lspSats], is enough for a USD balance of [targetUsd].
     * A channel the user funded starts with nothing on the LSP's side, and the LSP pays the user
     * from that side when the price falls.
     */
    fun lspBacks(lspSats: Long, targetUsd: Double, price: Double): Boolean =
        // Multiplied out, so a side of exactly the required share is not lost to a division.
        lspSats.toDouble() * price * 100.0 >=
            targetUsd * Constants.MIN_LSP_FUNDING_PERCENT * Constants.SATS_IN_BTC

    const val RESERVE_NOTE = "Keeps a small BTC reserve in the channel."
    const val LSP_FUNDING_NOTE = "Limited by Stable Channels’ available funding."
    const val WAITING_FOR_LSP_FUNDING =
        "BTC → USD is unavailable right now. Stable Channels needs more funds on its side " +
            "of your Lightning account."

    fun limitNote(lspLimited: Boolean) = if (lspLimited) LSP_FUNDING_NOTE else RESERVE_NOTE

    fun maximumMessage(cents: Long) =
        String.format(Locale.US, "Maximum additional trade: $%.2f", cents / 100.0)

    fun limitExceededMessage(cents: Long, lspLimited: Boolean = false) =
        maximumMessage(cents) + "\n" + limitNote(lspLimited)
}

/** The most that can be moved from BTC to USD now, and whether the LSP's side is what limits it. */
data class SellLimit(val maxCents: Long, val lspLimited: Boolean) {
    /** Nothing can be stabilized until the LSP has added funds to the channel. */
    val waitingForLsp: Boolean
        get() = lspLimited && maxCents == 0L
}

class TradeValidationException(message: String) : IllegalArgumentException(message)

data class StabilizationSnapshot(
    val receiverSats: Long,
    val spendableSats: Long,
    val backingSats: Long,
    val expectedUsd: Double,
    val price: Double,
    /** The LSP's side of the channel as the wallet can receive it; null leaves it unchecked. */
    val lspSats: Long? = null,
) {
    fun accepts(orderCents: Long): Boolean {
        return fits(orderCents, false)
    }

    fun sellLimit(): SellLimit {
        val max = maxOrderCents()
        return SellLimit(max, lspSats != null && copy(lspSats = null).maxOrderCents() > max)
    }

    private fun fits(orderCents: Long, searching: Boolean): Boolean {
        if (
            orderCents <= 0 ||
                receiverSats < 0 ||
                spendableSats < 0 ||
                backingSats < 0 ||
                !price.isFinite() ||
                price <= 0 ||
                !expectedUsd.isFinite() ||
                expectedUsd < 0
        )
            return false
        val amount = orderCents / 100.0
        val required = ceil(BitcoinUnits.satsFromUsd(amount, price))
        if (
            !required.isFinite() ||
                required > (receiverSats - backingSats).coerceAtLeast(0).toDouble()
        )
            return false
        val target =
            StabilityAllocation.normalizeExpectedUsd(
                expectedUsd + (amount - amount * Constants.STABLE_CHANNEL_TRADE_FEE_RATE)
            )
        if (target < expectedUsd || (!searching && target == expectedUsd)) return false
        if (lspSats != null && !StabilizationPolicy.lspBacks(lspSats, target, price)) return false
        val fee =
            (TradeProtocol.expectedTradeFeeMsat(expectedUsd, target, price) ?: return false) / 1000
        if (fee > receiverSats || fee > spendableSats) return false
        val limit = StabilizationPolicy.clientLimit(spendableSats - fee) ?: return false
        if (target > BitcoinUnits.usdFromSats(receiverSats - fee, price)) return false
        // Search the upper bound without treating a one-cent no-op as proof that larger
        // orders cannot fit. Actual submission still requires a nonzero target/backing.
        if (
            searching &&
                backingSats == 0L &&
                StabilityAllocation.floorTargetSats(target, price) ==
                    StabilityAllocation.floorTargetSats(expectedUsd, price)
        )
            return true
        val backing =
            TradeBacking.tradeBackingAfterDelta(
                receiverSats - fee,
                backingSats,
                expectedUsd,
                target,
                price,
            ) ?: return false
        return backing <= limit
    }

    fun maxOrderCents(): Long {
        if (
            !price.isFinite() ||
                price <= 0 ||
                !expectedUsd.isFinite() ||
                expectedUsd < 0 ||
                receiverSats < 0 ||
                backingSats < 0
        )
            return 0
        val cents =
            floor(
                BitcoinUnits.usdFromSats((receiverSats - backingSats).coerceAtLeast(0), price) * 100
            )
        if (!cents.isFinite() || cents < 1 || cents >= Long.MAX_VALUE.toDouble()) return 0
        var low = 0L
        var high = cents.toLong()
        while (low < high) {
            val distance = high - low
            val mid = low + distance / 2 + distance % 2
            if (fits(mid, true)) low = mid else high = mid - 1
        }
        return if (low > 0 && accepts(low)) low else 0
    }
}
