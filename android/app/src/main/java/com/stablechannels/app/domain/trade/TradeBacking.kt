package com.stablechannels.app.domain.trade

import com.stablechannels.app.domain.stability.SettlementPolicy
import com.stablechannels.app.domain.stability.StabilityAllocation
import com.stablechannels.app.util.BitcoinUnits
import com.stablechannels.app.util.Constants
import kotlin.math.abs

/** How much backing a trade or a SYNC leaves after the target changes. */
object TradeBacking {
    /** Two dollar targets closer than this are the same target. */
    const val EXPECTED_USD_TOLERANCE = 0.000000001

    /**
     * The backing to book when a correlated trade is accepted. Stability payments made while the
     * result was in flight move backing without a sync_version bump, so the trade's change is
     * applied to the backing as it is now, as the LSP applies a trade to its live books. The LSP
     * values that change at its own price, which it keeps within 0.5% of the quote; here it is the
     * change computed at the quote. Writing the prepared value instead would undo those payments
     * and the next check would pay them again.
     *
     * The rebase applies only while the dollar target is still the one the trade started from. A
     * send or a backing repair changes the target along with the backing; then the prepared value
     * is kept.
     *
     * A full exit stays at its prepared 0. A rebase that leaves no backing for a non-zero target
     * keeps the prepared value: zero backing would stop stability checks for the position. Trades
     * recorded without [oldBackingSats] or [oldExpectedUsd] keep the prepared value.
     */
    fun acceptedTradeBacking(
        newBackingSats: Long,
        oldBackingSats: Long?,
        currentBackingSats: Long,
        oldExpectedUsd: Double?,
        currentExpectedUsd: Double,
    ): Long {
        if (oldBackingSats == null || oldExpectedUsd == null || newBackingSats == 0L) {
            return newBackingSats
        }
        if (abs(currentExpectedUsd - oldExpectedUsd) > EXPECTED_USD_TOLERANCE) return newBackingSats
        val rebased = currentBackingSats + (newBackingSats - oldBackingSats)
        return if (rebased > 0L) rebased else newBackingSats
    }

    fun tradeBackingAfterDelta(
        receiverSats: Long,
        currentBackingSats: Long,
        currentExpectedUsd: Double,
        newExpectedUsd: Double,
        price: Double,
    ): Long? {
        val normalizedExpected = StabilityAllocation.normalizeExpectedUsd(newExpectedUsd)
        if (
            receiverSats < 0L ||
                currentBackingSats < 0L ||
                !currentExpectedUsd.isFinite() ||
                currentExpectedUsd < 0.0 ||
                !normalizedExpected.isFinite() ||
                normalizedExpected < 0.0 ||
                !price.isFinite() ||
                price <= 0.0
        )
            return null
        val receiverUsd = BitcoinUnits.usdFromSats(receiverSats, price)
        if (normalizedExpected > receiverUsd) return null
        if (normalizedExpected == 0.0) {
            val value = BitcoinUnits.usdFromSats(currentBackingSats, price)
            val drift = value - currentExpectedUsd
            return if (SettlementPolicy.driftNeedsSettlement(drift, currentExpectedUsd)) null
            else 0L
        }

        val currentTargetSats =
            StabilityAllocation.floorTargetSats(currentExpectedUsd, price) ?: return null
        val newTargetSats =
            StabilityAllocation.floorTargetSats(normalizedExpected, price) ?: return null
        var backing =
            try {
                if (normalizedExpected >= currentExpectedUsd) {
                    Math.addExact(
                        currentBackingSats,
                        Math.subtractExact(newTargetSats, currentTargetSats),
                    )
                } else {
                    Math.subtractExact(
                        currentBackingSats,
                        Math.subtractExact(currentTargetSats, newTargetSats),
                    )
                }
            } catch (_: ArithmeticException) {
                return null
            }
        if (backing < 0L) return null
        if (
            currentExpectedUsd < Constants.MINIMUM_STABLE_USD &&
                currentBackingSats == 0L &&
                backing <= receiverSats
        ) {
            val nativeUsd = BitcoinUnits.usdFromSats(receiverSats - backing, price)
            if (nativeUsd < 0.01) backing = receiverSats
        }
        return backing.takeIf { it > 0L && it <= receiverSats }
    }

    /**
     * Reconcile an authenticated target using our allocation and price, bounded by our balance.
     * Unlike a new trade, a correction must not fail just because its target exceeds capacity.
     * Zero-target settlement is handled separately by the caller.
     */
    fun syncBackingAfterDelta(
        receiverSats: Long,
        currentBackingSats: Long,
        currentExpectedUsd: Double,
        newExpectedUsd: Double,
        price: Double,
    ): Long? {
        if (
            receiverSats < 0L ||
                currentBackingSats < 0L ||
                !currentExpectedUsd.isFinite() ||
                currentExpectedUsd < 0.0 ||
                !newExpectedUsd.isFinite() ||
                newExpectedUsd <= 0.0 ||
                !price.isFinite() ||
                price <= 0.0
        )
            return null
        tradeBackingAfterDelta(
                receiverSats,
                currentBackingSats,
                currentExpectedUsd,
                newExpectedUsd,
                price,
            )
            ?.let {
                return it
            }

        // Use cumulative floors, as trades do, without repricing the existing position or
        // adopting the peer's backing. This preserves unsettled drift through corrections.
        val currentTargetSats =
            StabilityAllocation.floorTargetSats(currentExpectedUsd, price) ?: return null
        val newTargetSats =
            StabilityAllocation.floorTargetSats(newExpectedUsd, price) ?: return null
        val delta = newTargetSats - currentTargetSats
        val backing =
            if (delta >= 0L) {
                // Clamp before adding to avoid overflowing a Long on a large correction.
                val available = (receiverSats - currentBackingSats).coerceAtLeast(0L)
                currentBackingSats.coerceAtMost(receiverSats) + delta.coerceAtMost(available)
            } else {
                (currentBackingSats + delta).coerceIn(0L, receiverSats)
            }
        return backing.takeIf { it > 0L }
    }
}
