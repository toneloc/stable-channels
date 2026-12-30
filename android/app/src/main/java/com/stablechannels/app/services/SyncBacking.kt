package com.stablechannels.app.services

import com.stablechannels.app.domain.stability.StabilityAllocation
import com.stablechannels.app.domain.trade.TradeBacking

/** The backing the wallet keeps when the LSP corrects the target outside a trade. */
object SyncBacking {
    /** Null when the correction cannot be applied yet. */
    fun afterUncorrelatedSync(
        receiverSats: Long,
        currentBackingSats: Long,
        currentExpectedUsd: Double,
        sync: TradeControlMessage.Sync,
        price: Double,
        answersWaitingSend: Boolean,
    ): Long? {
        // The LSP serialises its raw target, and its reconcile can leave a sub-cent remainder;
        // that is a zero target, as the desktop's normalize_trade_expected_usd treats it.
        val newExpectedUsd = StabilityAllocation.normalizeExpectedUsd(sync.expectedUsd)
        // Two corrections take the LSP's own backing figure. A zero target keeps leftover backing
        // the LSP still books, so its residue settles (#322), and releases the rest. A sync that
        // answers a send still waiting for the LSP's books carries the backing the LSP booked for
        // that send, at its own price; worked out from the target change at today's price instead,
        // the next stability payment would pay or claim the gap. In both, the figure may lower the
        // backing but never leave the user owing more than before the sync.
        if (newExpectedUsd == 0.0 || (answersWaitingSend && sync.backingSats > 0L)) {
            val booked = minOf(currentBackingSats, sync.backingSats, receiverSats)
            // Nothing stays, so there is no limit to work out. A reset must apply even when the old
            // target has no sats value.
            if (newExpectedUsd == 0.0 && booked == 0L) return 0L
            val limit =
                StabilityAllocation.backingLimitWithoutNewDebt(
                    currentBackingSats,
                    currentExpectedUsd,
                    newExpectedUsd,
                    price,
                ) ?: return null
            val backing = minOf(booked, limit)
            return backing.takeIf { newExpectedUsd == 0.0 || it > 0L }
        }
        // Other corrections keep the wallet's own backing.
        if (currentBackingSats > 0L && sync.expectedUsd == currentExpectedUsd) {
            return currentBackingSats.coerceAtMost(receiverSats)
        }
        return TradeBacking.syncBackingAfterDelta(
            receiverSats,
            currentBackingSats,
            currentExpectedUsd,
            sync.expectedUsd,
            price,
        )
    }
}
