package com.stablechannels.app.services

import com.stablechannels.app.domain.ChannelSnapshot
import org.junit.Assert.assertEquals
import org.junit.Test
import org.lightningdevkit.ldknode.ChannelDetails
import org.mockito.Mockito.mock
import org.mockito.Mockito.`when`

class ChannelSnapshotsTest {
    @Test
    fun `a snapshot keeps each side of the channel on its own side`() {
        val channel = mock(ChannelDetails::class.java)
        `when`(channel.userChannelId).thenReturn("stable")
        `when`(channel.isChannelReady).thenReturn(true)
        `when`(channel.outboundCapacityMsat).thenReturn(60_000_000UL)
        `when`(channel.inboundCapacityMsat).thenReturn(40_000_000UL)

        assertEquals(
            ChannelSnapshot(
                userChannelId = "stable",
                isChannelReady = true,
                outboundCapacityMsat = 60_000_000,
                inboundCapacityMsat = 40_000_000,
            ),
            channel.toSnapshot(),
        )
    }
}
