package com.stablechannels.app.domain.collateral

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class CollateralPresentationTest {
    private val status = LspCollateralPolicy.evaluate(1_000.0, 500_000, 100_000.0)!!

    @Test
    fun `coverage says whether there is something to measure`() {
        assertEquals(CollateralCoverage.Active(status), CollateralCoverage.of(status, 1_000.0))
        assertEquals(CollateralCoverage.Unavailable, CollateralCoverage.of(null, 1_000.0))
        assertEquals(CollateralCoverage.NotStabilized, CollateralCoverage.of(null, 0.0))
        assertNull(CollateralCoverage.of(null, 0.0).status)
    }

    @Test
    fun `ring shows the percent in a wider hole than the badge`() {
        val ring = CollateralRingContent(status, showsPercent = true, animatesIn = false)
        assertEquals(0.54f, ring.innerFraction, 0f)
        assertEquals("50%", ring.centerText)
        assertEquals(0.44f, ring.copy(showsPercent = false).innerFraction, 0f)
        assertEquals("\u2014", ring.copy(status = null).centerText)
    }

    @Test
    fun `ring sweeps in from zero only when it animates in`() {
        val ring = CollateralRingContent(status, showsPercent = true, animatesIn = true)
        assertEquals(0.0, ring.fillProgress(hasAppeared = false), 0.0)
        assertEquals(0.5, ring.fillProgress(hasAppeared = true), 0.0)
        assertEquals(0.5, ring.copy(animatesIn = false).fillProgress(hasAppeared = false), 0.0)
        assertEquals(0.0, ring.copy(status = null).fillProgress(hasAppeared = true), 0.0)
    }

    @Test
    fun `liquidity split leaves a gap only when both sides hold something`() {
        assertEquals(ChannelLiquidityLayout(2f, 25f, 75f), ChannelLiquidityLayout.of(102f, 0.25))
        assertEquals(ChannelLiquidityLayout(0f, 100f, 0f), ChannelLiquidityLayout.of(100f, 1.0))
        assertEquals(ChannelLiquidityLayout.of(100f, 0.0), ChannelLiquidityLayout.of(100f, -0.5))
        assertEquals(ChannelLiquidityLayout(0f, 100f, 0f), ChannelLiquidityLayout.of(100f, 7.0))
    }

    @Test
    fun `liquidity split never goes negative`() {
        assertEquals(ChannelLiquidityLayout(2f, 0f, 0f), ChannelLiquidityLayout.of(1f, 0.5))
    }

    @Test
    fun `liquidity side has a USD value only with a price`() {
        assertEquals(100.0, ChannelLiquidityLayout.usdValue(100_000, 100_000.0)!!, 1e-9)
        assertNull(ChannelLiquidityLayout.usdValue(100_000, 0.0))
        assertNull(ChannelLiquidityLayout.usdValue(100_000, Double.NaN))
    }
}
