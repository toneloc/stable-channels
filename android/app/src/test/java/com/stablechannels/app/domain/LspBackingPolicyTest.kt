package com.stablechannels.app.domain

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class LspBackingPolicyTest {
    private fun channel(id: String, out: Long, inbound: Long, ready: Boolean = true) =
        ChannelSnapshot(id, ready, out * 1_000, inbound * 1_000)

    @Test
    fun `sides read only the ready stable channel`() {
        val other = channel("other", 20_000, 90_000)
        val stable = channel("stable", 30_000, 10_000)
        val opening = channel("stable", 0, 2_000, ready = false)
        assertEquals(
            ChannelSides(30_000, 10_000),
            LspBackingPolicy.stableSides(listOf(other, stable), "stable"),
        )
        assertNull(LspBackingPolicy.stableSides(listOf(other, opening), "stable"))
        assertNull(LspBackingPolicy.stableSides(emptyList(), ""))
    }

    @Test
    fun `sides drop the sub satoshi remainder`() {
        assertEquals(ChannelSides(1, 2), ChannelSides.of(ChannelSnapshot("a", true, 1_999, 2_001)))
    }

    @Test
    fun `user share is null for an empty channel and splits otherwise`() {
        assertNull(ChannelSides(0, 0).userShare)
        assertEquals(0.0, ChannelSides(0, 10).userShare!!, 0.0)
        assertEquals(1.0, ChannelSides(10, 0).userShare!!, 0.0)
        assertEquals(0.75, ChannelSides(30, 10).userShare!!, 1e-4)
    }
}
