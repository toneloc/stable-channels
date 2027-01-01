package com.stablechannels.app.domain.stability

import com.stablechannels.app.models.USD
import com.stablechannels.app.util.Constants
import kotlin.math.abs

/** When a stable position has drifted far enough to settle, and what that settlement pays. */
object SettlementPolicy {
    /**
     * The drift as a percentage of the target. A target under one cent counts as one cent, so what
     * is left of a closed position can still settle.
     */
    fun percentFromPar(dollarsFromPar: Double, targetUsd: Double): Double =
        abs(dollarsFromPar / maxOf(targetUsd, Constants.MINIMUM_STABLE_USD)) * 100.0

    fun driftNeedsSettlement(dollarsFromPar: Double, targetUsd: Double): Boolean =
        abs(dollarsFromPar) >= Constants.STABILITY_THRESHOLD_USD &&
            percentFromPar(dollarsFromPar, targetUsd) >= Constants.STABILITY_THRESHOLD_PERCENT

    /**
     * Whole sats only: the signed amount must match the keysend exactly (mirrors src/stable.rs).
     */
    fun settlementAmountMsat(dollarsFromPar: Double, price: Double): Long =
        if (price > 0.0) USD(abs(dollarsFromPar)).toMsats(price) / 1000L * 1000L else 0L
}
