package com.stablechannels.app.domain

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class PriceCandlePolicyTest {
    @Test
    fun `accepts timestamps inside the storable range`() {
        assertTrue(PriceCandlePolicy.isStorable(1))
        assertTrue(PriceCandlePolicy.isStorable(1_700_000_000))
        assertTrue(PriceCandlePolicy.isStorable(PriceCandlePolicy.LATEST_TIMESTAMP))
    }

    @Test
    fun `rejects timestamps outside the storable range`() {
        assertFalse(PriceCandlePolicy.isStorable(0))
        assertFalse(PriceCandlePolicy.isStorable(-1))
        assertFalse(PriceCandlePolicy.isStorable(PriceCandlePolicy.LATEST_TIMESTAMP + 1))
        // optLong saturates an oversized JSON number to Long.MAX_VALUE.
        assertFalse(PriceCandlePolicy.isStorable(Long.MAX_VALUE))
    }

    @Test
    fun `a day must open and close inside its own range`() {
        assertTrue(
            PriceCandlePolicy.isConsistentDay(open = 10.0, high = 12.0, low = 9.0, close = 11.0)
        )
        assertTrue(
            PriceCandlePolicy.isConsistentDay(open = 10.0, high = 10.0, low = 10.0, close = 10.0)
        )
        assertFalse(
            PriceCandlePolicy.isConsistentDay(open = 13.0, high = 12.0, low = 9.0, close = 11.0)
        )
        assertFalse(
            PriceCandlePolicy.isConsistentDay(open = 10.0, high = 12.0, low = 9.0, close = 8.0)
        )
        assertFalse(
            PriceCandlePolicy.isConsistentDay(open = 10.0, high = 8.0, low = 9.0, close = 10.0)
        )
        assertFalse(
            PriceCandlePolicy.isConsistentDay(open = 0.0, high = 12.0, low = 0.0, close = 11.0)
        )
        assertFalse(
            PriceCandlePolicy.isConsistentDay(
                open = Double.NaN,
                high = 12.0,
                low = 9.0,
                close = 11.0,
            )
        )
    }
}
