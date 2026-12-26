package com.stablechannels.app.domain.collateral

import com.stablechannels.app.domain.ChannelSides
import com.stablechannels.app.models.Bitcoin
import com.stablechannels.app.models.USD
import kotlin.math.floor
import kotlin.math.min

/** Health tier of the provider's collateral backing a stabilized USD balance. */
enum class LspCollateralHealth {
    HEALTHY,
    CAUTION,
    LOW,
}

/** How well the provider's channel side covers the user's stabilized USD balance. */
data class LspCollateralStatus(
    val stabilizedUSD: Double,
    val providerUSD: Double,
    /** Provider USD divided by stabilized USD: 1.0 is 100%. */
    val collateralRatio: Double,
    /** Ring circumference progress in `[0, 1]`. */
    val ringProgress: Double,
    val collateralPercent: Int,
    val health: LspCollateralHealth,
) {
    val percentText: String
        get() = "$collateralPercent%"
}

/** Provider collateral ratio and health. Display only: it never changes settlement. */
object LspCollateralPolicy {
    /** At or above 75%, minor BTC moves keep the status Healthy instead of flickering. */
    const val HEALTHY_RATIO_THRESHOLD = 0.75

    /** Below 25%, collateral is Low. */
    const val LOW_RATIO_THRESHOLD = 0.25

    /** The percent shown stops here, so a dust stabilized balance cannot overflow. */
    const val MAX_PERCENT = 9_999

    /** Live spot price, falling back to the channel's last booked price, else 0. */
    fun spotOrBookedPrice(spot: Double, booked: Double): Double =
        when {
            spot > 0 -> spot
            booked > 0 -> booked
            else -> 0.0
        }

    /** The status of the ready stable channel's sides, null until that channel is ready. */
    fun evaluate(sides: ChannelSides?, stabilizedUSD: Double, price: Double): LspCollateralStatus? =
        sides?.let {
            evaluate(stabilizedUSD, it.providerSats, price)
        }

    fun evaluate(stabilizedUSD: Double, providerSats: Long, price: Double): LspCollateralStatus? {
        if (!stabilizedUSD.isFinite() || stabilizedUSD <= 0) return null
        if (!price.isFinite() || price <= 0) return null

        val providerUSD = USD.fromBitcoin(Bitcoin(providerSats), price).amount
        val rawRatio = providerUSD / stabilizedUSD
        val ratio = if (rawRatio.isFinite()) maxOf(0.0, rawRatio) else 0.0
        // Half rounds up, as on iOS; kotlin.math.round rounds half to even.
        val percent = min(floor(ratio * 100 + 0.5), MAX_PERCENT.toDouble())

        return LspCollateralStatus(
            stabilizedUSD = stabilizedUSD,
            providerUSD = providerUSD,
            collateralRatio = ratio,
            ringProgress = min(ratio, 1.0),
            collateralPercent = percent.toInt(),
            health = health(ratio),
        )
    }

    fun health(ratio: Double): LspCollateralHealth =
        when {
            !ratio.isFinite() || ratio <= 0 -> LspCollateralHealth.LOW
            ratio >= HEALTHY_RATIO_THRESHOLD -> LspCollateralHealth.HEALTHY
            ratio >= LOW_RATIO_THRESHOLD -> LspCollateralHealth.CAUTION
            else -> LspCollateralHealth.LOW
        }
}
