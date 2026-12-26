package com.stablechannels.app.domain.collateral

import com.stablechannels.app.domain.ChannelSides
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class LspCollateralStatusTest {
    /** $1,000 stabilized at $100,000/BTC, so 1,000,000 provider sats are 100%. */
    private fun status(providerSats: Long, stabilizedUSD: Double = 1_000.0) =
        LspCollateralPolicy.evaluate(stabilizedUSD, providerSats, 100_000.0)!!

    @Test
    fun `fully collateralized position is healthy with a full ring`() {
        val status = status(1_000_000)
        assertEquals(1_000.0, status.providerUSD, 1e-4)
        assertEquals(1.0, status.collateralRatio, 1e-4)
        assertEquals(1.0, status.ringProgress, 1e-4)
        assertEquals(100, status.collateralPercent)
        assertEquals(LspCollateralHealth.HEALTHY, status.health)
    }

    @Test
    fun `half collateralized position is caution with a half ring`() {
        val status = status(500_000)
        assertEquals(0.5, status.ringProgress, 1e-4)
        assertEquals(50, status.collateralPercent)
        assertEquals(LspCollateralHealth.CAUTION, status.health)
    }

    @Test
    fun `over collateralized clamps the ring but keeps the ratio`() {
        val status = status(1_500_000)
        assertEquals(1.5, status.collateralRatio, 1e-4)
        assertEquals(1.0, status.ringProgress, 1e-4)
        assertEquals(150, status.collateralPercent)
    }

    @Test
    fun `dust stabilized balance caps the percent`() {
        val status = status(100_000_000, stabilizedUSD = 0.000_000_01)
        assertEquals(LspCollateralPolicy.MAX_PERCENT, status.collateralPercent)
        assertEquals(1.0, status.ringProgress, 1e-4)
    }

    @Test
    fun `half a percent rounds up`() {
        assertEquals(3, status(25_000).collateralPercent)
    }

    @Test
    fun `critically low and zero collateral are low`() {
        assertEquals(LspCollateralHealth.LOW, status(100_000).health)
        val empty = status(0)
        assertEquals(0, empty.collateralPercent)
        assertEquals(0.0, empty.ringProgress, 0.0)
        assertEquals(LspCollateralHealth.LOW, empty.health)
    }

    @Test
    fun `threshold boundaries`() {
        fun health(ratio: Double) = LspCollateralPolicy.health(ratio)
        assertEquals(LspCollateralHealth.HEALTHY, health(0.75))
        assertEquals(LspCollateralHealth.CAUTION, health(0.7499))
        assertEquals(LspCollateralHealth.CAUTION, health(0.25))
        assertEquals(LspCollateralHealth.LOW, health(0.2499))
        assertEquals(LspCollateralHealth.LOW, health(0.0))
        assertEquals(LspCollateralHealth.LOW, health(Double.NaN))
        assertEquals(LspCollateralHealth.LOW, health(Double.POSITIVE_INFINITY))
    }

    @Test
    fun `no status without a stabilized balance, a price or a ready channel`() {
        val sides = ChannelSides(50_000, 50_000)
        assertNull(LspCollateralPolicy.evaluate(sides, 0.0, 100_000.0))
        assertNull(LspCollateralPolicy.evaluate(sides, -1.0, 100_000.0))
        assertNull(LspCollateralPolicy.evaluate(sides, Double.NaN, 100_000.0))
        assertNull(LspCollateralPolicy.evaluate(sides, Double.POSITIVE_INFINITY, 100_000.0))
        assertNull(LspCollateralPolicy.evaluate(sides, 50.0, 0.0))
        assertNull(LspCollateralPolicy.evaluate(sides, 50.0, Double.NaN))
        assertNull(LspCollateralPolicy.evaluate(sides, 50.0, Double.POSITIVE_INFINITY))
        assertNull(LspCollateralPolicy.evaluate(null, 50.0, 100_000.0))
    }

    @Test
    fun `evaluate reads the provider side`() {
        val status = LspCollateralPolicy.evaluate(ChannelSides(90_000, 40_000), 40.0, 100_000.0)!!
        assertEquals(40.0, status.providerUSD, 1e-4)
        assertEquals(100, status.collateralPercent)
    }

    @Test
    fun `price is spot, then the booked price, then zero`() {
        assertEquals(100.0, LspCollateralPolicy.spotOrBookedPrice(100.0, 50.0), 0.0)
        assertEquals(50.0, LspCollateralPolicy.spotOrBookedPrice(0.0, 50.0), 0.0)
        assertEquals(50.0, LspCollateralPolicy.spotOrBookedPrice(Double.NaN, 50.0), 0.0)
        assertEquals(0.0, LspCollateralPolicy.spotOrBookedPrice(0.0, 0.0), 0.0)
    }
}
