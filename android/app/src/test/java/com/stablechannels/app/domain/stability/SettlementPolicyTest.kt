package com.stablechannels.app.domain.stability

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class SettlementPolicyTest {
    @Test
    fun driftSettlesOnlyPastBothThresholds() {
        val settles = SettlementPolicy::driftNeedsSettlement
        assertTrue(settles(0.25, 100.0))
        assertTrue(settles(-0.25, 100.0))
        assertFalse("under the dollar threshold", settles(0.24, 100.0))
        assertFalse("under the percent threshold", settles(0.90, 1_000.0))
        assertTrue(settles(1.10, 1_000.0))
        assertTrue("a closed position still settles what is left", settles(0.25, 0.0))
        assertFalse(settles(Double.NaN, 100.0))
    }

    @Test
    fun aTargetUnderOneCentCountsAsOneCent() {
        assertEquals(1.0, SettlementPolicy.percentFromPar(-1.0, 100.0), 1e-9)
        assertEquals(100.0, SettlementPolicy.percentFromPar(0.01, 0.0), 1e-9)
    }

    @Test
    fun aSettlementIsWholeSatsForEitherDirectionOfDrift() {
        val amount = SettlementPolicy::settlementAmountMsat
        assertEquals(1_000_000L, amount(1.0, 100_000.0))
        assertEquals(1_000_000L, amount(-1.0, 100_000.0))
        assertEquals(1_111_000L, amount(1.0, 90_000.0))
        assertEquals(0L, amount(1.0, 0.0))
        assertEquals(0L, amount(Double.NaN, 100_000.0))
    }
}
