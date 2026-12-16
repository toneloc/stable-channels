package com.stablechannels.app.domain.balance

import com.stablechannels.app.util.Constants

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
            if (
                !stableUSD.isFinite() || stableUSD <= 0.0 || !btcPrice.isFinite() || btcPrice <= 0.0
            ) {
                return 0L
            }
            val calculated = (stableUSD / btcPrice) * Constants.SATS_IN_BTC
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
            else (nativeSats.toDouble() / Constants.SATS_IN_BTC) * btcPrice

    companion object {
        /**
         * Builds an allocation for a live or cached [StableChannel]. Uses [backingSats] as
         * authoritative whenever present (or when there is no USD target), falling back to
         * mark-to-market only if a non-zero USD target has not loaded its backing sats yet.
         */
        fun forChannel(
            stableUSD: Double,
            lightningBalanceSats: Long,
            btcPrice: Double,
            backingSats: Long,
        ): ChannelAllocation =
            ChannelAllocation(
                stableUSD = stableUSD,
                lightningBalanceSats = lightningBalanceSats,
                btcPrice = btcPrice,
                backingSatsOverride =
                    if (backingSats > 0L || stableUSD <= 0.0) backingSats else null,
            )
    }
}
