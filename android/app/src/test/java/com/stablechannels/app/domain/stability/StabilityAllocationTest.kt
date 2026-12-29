package com.stablechannels.app.domain.stability

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class StabilityAllocationTest {
    private val limit = StabilityAllocation::backingLimitWithoutNewDebt

    @Test
    fun theLimitIsTheNewTargetPlusWhatWasOwed() {
        // Nothing owed before: only the new target's own sats.
        assertEquals(0L, limit(10_000, 10.0, 0.0, 100_000.0))
        assertEquals(5_000L, limit(10_000, 10.0, 5.0, 100_000.0))
        assertEquals(20_000L, limit(10_000, 10.0, 20.0, 100_000.0))
        // 500 sats owed before stay owed.
        assertEquals(500L, limit(10_500, 10.0, 0.0, 100_000.0))
        assertEquals(5_500L, limit(10_500, 10.0, 5.0, 100_000.0))
        // Backing below the target is a shortfall, not a debt.
        assertEquals(5_000L, limit(9_000, 10.0, 5.0, 100_000.0))
    }

    @Test
    fun theLimitRefusesAmountsThatAreNotReal() {
        for (invalid in listOf(-1.0, Double.NaN, Double.POSITIVE_INFINITY, Double.MAX_VALUE)) {
            assertNull(limit(10_000, invalid, 5.0, 100_000.0))
            assertNull(limit(10_000, 10.0, invalid, 100_000.0))
        }
        assertNull("the sum wraps", limit(Long.MAX_VALUE, 0.0, 10.0, 100_000.0))
    }

    @Test
    fun aPriceThatIsNotRealGivesNoSats() {
        for (price in listOf(0.0, -1.0, Double.NaN, Double.POSITIVE_INFINITY)) {
            assertNull(StabilityAllocation.floorTargetSats(10.0, price))
            assertNull(limit(10_000, 10.0, 5.0, price))
        }
    }
}
