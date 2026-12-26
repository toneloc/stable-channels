package com.stablechannels.app.domain.collateral

import com.stablechannels.app.models.Bitcoin
import com.stablechannels.app.models.USD

/** What the Provider coverage section on Stable Position says. */
sealed interface CollateralCoverage {
    data class Active(val value: LspCollateralStatus) : CollateralCoverage

    /** Stabilized USD is held, but no ready stable channel is loaded to measure it against. */
    data object Unavailable : CollateralCoverage

    data object NotStabilized : CollateralCoverage

    val status: LspCollateralStatus?
        get() = (this as? Active)?.value

    companion object {
        fun of(status: LspCollateralStatus?, stabilizedUSD: Double): CollateralCoverage =
            when {
                status != null -> Active(status)
                stabilizedUSD > 0 -> Unavailable
                else -> NotStabilized
            }
    }
}

/** What the collateral ring draws for a status. */
data class CollateralRingContent(
    val status: LspCollateralStatus?,
    val showsPercent: Boolean,
    val animatesIn: Boolean,
) {
    /** The percent needs a wider hole than the small badge's info glyph. */
    val innerFraction: Float
        get() = if (showsPercent) 0.54f else 0.44f

    val centerText: String
        get() = status?.percentText ?: "\u2014"

    /** Starts empty until it appears when it sweeps in. */
    fun fillProgress(hasAppeared: Boolean): Double =
        if (status == null || (animatesIn && !hasAppeared)) 0.0 else status.ringProgress
}

/** Widths of the two sides of the channel liquidity bar. */
data class ChannelLiquidityLayout(val gap: Float, val userWidth: Float, val providerWidth: Float) {
    companion object {
        const val SPLIT_GAP = 2f

        /** The gap only shows when both sides hold something. */
        fun of(totalWidth: Float, userShare: Double): ChannelLiquidityLayout {
            val share = userShare.coerceIn(0.0, 1.0).toFloat()
            val gap = if (share > 0f && share < 1f) SPLIT_GAP else 0f
            val usable = maxOf(totalWidth - gap, 0f)
            val userWidth = usable * share
            return ChannelLiquidityLayout(gap, userWidth, maxOf(usable - userWidth, 0f))
        }

        /** The USD value under a side, null until there is a price. */
        fun usdValue(sats: Long, price: Double): Double? =
            if (price > 0) USD.fromBitcoin(Bitcoin(sats), price).amount else null
    }
}
