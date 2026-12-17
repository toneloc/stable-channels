package com.stablechannels.app.domain.balance

import org.junit.Assert.assertEquals
import org.junit.Test

class ChannelAllocationTest {
    @Test
    fun `zero price returns zero stable sats and full native sats without override`() {
        val allocation =
            ChannelAllocation(
                stableUSD = 100.0,
                lightningBalanceSats = 200_000L,
                btcPrice = 0.0,
            )

        assertEquals(0L, allocation.stableSats)
        assertEquals(200_000L, allocation.nativeSats)
        assertEquals(0.0, allocation.nativeUSD, 0.0001)
    }

    @Test
    fun `backing sats override prevents price tick drift between home and position`() {
        // Exact Bug 11 scenario: $1.97 USD, 4,114 backing sats, 13,439 claimable sats, price ticks
        // from $47,903.58 to $47,909.00.
        val allocation =
            ChannelAllocation.forChannel(
                stableUSD = 1.97,
                lightningBalanceSats = 13_439L,
                btcPrice = 47_909.0,
                backingSats = 4_114L,
            )

        assertEquals(4_114L, allocation.stableSats)
        assertEquals(9_325L, allocation.nativeSats)
        assertEquals(13_439L, allocation.stableSats + allocation.nativeSats)
    }

    @Test
    fun `backing sats override is clamped to claimable lightning balance`() {
        val allocation =
            ChannelAllocation.forChannel(
                stableUSD = 50.0,
                lightningBalanceSats = 40_000L,
                btcPrice = 100_000.0,
                backingSats = 50_000L,
            )

        assertEquals(40_000L, allocation.stableSats)
        assertEquals(0L, allocation.nativeSats)
    }

    @Test
    fun `over-stabilized outbound anchor channel sums to claimable lightning balance`() {
        val allocation =
            ChannelAllocation.forChannel(
                stableUSD = 150.0,
                lightningBalanceSats = 149_056L,
                btcPrice = 100_000.0,
                backingSats = 150_000L,
            )

        assertEquals(149_056L, allocation.stableSats)
        assertEquals(0L, allocation.nativeSats)
        assertEquals(149_056L, allocation.stableSats + allocation.nativeSats)
    }

    @Test
    fun `backing sats override preserved when expected usd is zero`() {
        val allocation =
            ChannelAllocation.forChannel(
                stableUSD = 0.0,
                lightningBalanceSats = 150_000L,
                btcPrice = 100_000.0,
                backingSats = 52_000L,
            )

        assertEquals(52_000L, allocation.stableSats)
        assertEquals(98_000L, allocation.nativeSats)
    }

    @Test
    fun `recorded zero backing stays zero even when expected usd is positive`() {
        val allocation =
            ChannelAllocation.forChannel(
                stableUSD = 50.0,
                lightningBalanceSats = 150_000L,
                btcPrice = 100_000.0,
                backingSats = 0L,
                hasBackingSats = true,
            )

        assertEquals(0L, allocation.stableSats)
        assertEquals(150_000L, allocation.nativeSats)
    }

    @Test
    fun `falls back to mark to market when backing sats is missing from launch cache`() {
        val allocation =
            ChannelAllocation.forChannel(
                stableUSD = 50.0,
                lightningBalanceSats = 150_000L,
                btcPrice = 100_000.0,
                backingSats = 0L,
                hasBackingSats = false,
            )

        assertEquals(50_000L, allocation.stableSats)
        assertEquals(100_000L, allocation.nativeSats)
    }

    @Test
    fun `estimated backing is capped at the balance while channel data loads`() {
        val allocation =
            ChannelAllocation.forChannel(
                stableUSD = 50.0,
                lightningBalanceSats = 40_000L,
                btcPrice = 100_000.0,
                backingSats = 0L,
                hasBackingSats = false,
            )

        assertEquals(40_000L, allocation.stableSats)
        assertEquals(0L, allocation.nativeSats)
    }

    @Test
    fun `pathological prices do not overflow or produce negative sats`() {
        val tinyPrice =
            ChannelAllocation(
                stableUSD = 100.0,
                lightningBalanceSats = 100_000L,
                btcPrice = 1e-12,
            )
        assertEquals(100_000L, tinyPrice.stableSats)
        assertEquals(0L, tinyPrice.nativeSats)

        val nanPrice =
            ChannelAllocation(
                stableUSD = 100.0,
                lightningBalanceSats = 100_000L,
                btcPrice = Double.NaN,
            )
        assertEquals(0L, nanPrice.stableSats)
        assertEquals(100_000L, nanPrice.nativeSats)
    }
}
