package com.stablechannels.app.domain.balance

import com.stablechannels.app.models.Bitcoin
import com.stablechannels.app.models.USD
import com.stablechannels.app.util.BitcoinUnits

/**
 * Pure domain calculation splitting the claimable Lightning channel balance into stable-USD backing
 * sats and native BTC exposure. Both Home and Stable Position derive their figures from this so
 * neither drifts with spot price ticks or diverges by commitment fees.
 */
data class ChannelAllocation(
    val stableUSD: Double,
    val lightningBalanceSats: Long,
    val btcPrice: Double,
    val backingSatsOverride: Long? = null,
) {
    /** Satoshis backing the stable USD position. */
    val stableSats: Long
        get() {
            val lightning = lightningBalanceSats.coerceAtLeast(0L)
            if (backingSatsOverride != null) {
                return backingSatsOverride.coerceIn(0L, lightning)
            }
            if (!btcPrice.isFinite() || btcPrice <= 0.0) {
                return 0L
            }
            val calculated = BitcoinUnits.satsFromUsd(stableUSD, btcPrice)
            if (!calculated.isFinite() || calculated <= 0.0) return 0L
            // While backing is loading, the estimate also cannot exceed the claimable balance.
            return calculated.toLong().coerceAtMost(lightning)
        }

    /** Remaining claimable satoshis in the channel belonging to native BTC. */
    val nativeSats: Long
        get() {
            val lightning = lightningBalanceSats.coerceAtLeast(0L)
            return (lightning - stableSats).coerceAtLeast(0L)
        }

    /** Current fiat USD value of the native BTC position. */
    val nativeUSD: Double
        get() =
            if (!btcPrice.isFinite() || btcPrice <= 0.0 || nativeSats <= 0L) 0.0
            else USD.fromBitcoin(Bitcoin(nativeSats), btcPrice).amount

    companion object {
        /**
         * Builds an allocation for a live or cached [StableChannel]. Treats recorded [backingSats]
         * (including 0 after a below-par drain) as authoritative whenever [hasBackingSats] is true,
         * falling back to mark-to-market only when an upgrade launch cache has not recorded
         * `cached_backing_sats` yet.
         */
        fun forChannel(
            stableUSD: Double,
            lightningBalanceSats: Long,
            btcPrice: Double,
            backingSats: Long,
            hasBackingSats: Boolean = true,
        ): ChannelAllocation =
            ChannelAllocation(
                stableUSD = stableUSD,
                lightningBalanceSats = lightningBalanceSats,
                btcPrice = btcPrice,
                backingSatsOverride = if (hasBackingSats) backingSats else null,
            )
    }
}
