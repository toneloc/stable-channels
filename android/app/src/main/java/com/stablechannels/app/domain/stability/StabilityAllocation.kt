package com.stablechannels.app.domain.stability

import com.stablechannels.app.util.BitcoinUnits
import com.stablechannels.app.util.Constants
import kotlin.math.floor

/** Sat amounts behind a dollar target. */
object StabilityAllocation {
    /** A target under one cent counts as no target. */
    fun normalizeExpectedUsd(value: Double): Double =
        if (value.isFinite() && value >= 0.0 && value < Constants.MINIMUM_STABLE_USD) 0.0 else value

    /** Whole sats that back [usd] at [price], or null when that is not a real amount. */
    fun floorTargetSats(usd: Double, price: Double): Long? {
        val sats = BitcoinUnits.satsFromUsd(usd, price)
        val isAmount =
            price > 0.0 && price.isFinite() && sats >= 0.0 && sats < Long.MAX_VALUE.toDouble()
        return if (isAmount) floor(sats).toLong() else null
    }

    /**
     * The most backing a target change may leave without making the user owe more than before: the
     * new target's own sats plus the surplus already owed. Null when it cannot be worked out.
     */
    fun backingLimitWithoutNewDebt(
        currentBackingSats: Long,
        currentExpectedUsd: Double,
        newExpectedUsd: Double,
        price: Double,
    ): Long? {
        val currentTarget = floorTargetSats(currentExpectedUsd, price) ?: return null
        val newTarget = floorTargetSats(newExpectedUsd, price) ?: return null
        val alreadyOwed = maxOf(currentBackingSats, currentTarget) - currentTarget
        return if (newTarget <= Long.MAX_VALUE - alreadyOwed) newTarget + alreadyOwed else null
    }
}
