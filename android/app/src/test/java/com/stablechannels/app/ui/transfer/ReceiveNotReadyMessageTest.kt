package com.stablechannels.app.ui.transfer

import com.stablechannels.app.services.ChannelOpenMessages
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import org.lightningdevkit.ldknode.ChannelDetails
import org.lightningdevkit.ldknode.ChannelShutdownState
import org.mockito.Mockito.mock
import org.mockito.Mockito.`when`

/** What Receive says while the wallet's channel is being opened or closed (#553). */
class ReceiveNotReadyMessageTest {
    private fun channel(ready: Boolean = false, shutdown: ChannelShutdownState? = null) =
        mock(ChannelDetails::class.java).also {
            `when`(it.isChannelReady).thenReturn(ready)
            `when`(it.channelShutdownState).thenReturn(shutdown)
        }

    @Test
    fun `a ready channel or no channel has nothing to say`() {
        assertNull(receiveNotReadyMessage(emptyList(), openInProgress = false))
        assertNull(receiveNotReadyMessage(listOf(channel(ready = true)), openInProgress = false))
        // A ready channel can receive whatever else is listed or saved.
        val ready = channel(ready = true)
        val closing = channel(shutdown = ChannelShutdownState.SHUTDOWN_INITIATED)
        assertNull(receiveNotReadyMessage(listOf(closing, ready), openInProgress = true))
    }

    @Test
    fun `a channel that is being opened says so`() {
        val opening = ChannelOpenMessages.RECEIVE_WHILE_OPENING
        // The open is saved before the node lists its channel.
        assertEquals(opening, receiveNotReadyMessage(emptyList(), openInProgress = true))
        assertEquals(opening, receiveNotReadyMessage(listOf(channel()), openInProgress = true))
        // Listed and not ready with no open saved, as after a restore.
        assertEquals(opening, receiveNotReadyMessage(listOf(channel()), openInProgress = false))
        val notShuttingDown = channel(shutdown = ChannelShutdownState.NOT_SHUTTING_DOWN)
        assertEquals(opening, receiveNotReadyMessage(listOf(notShuttingDown), false))
    }

    @Test
    fun `the only channel closing says it is being closed, in every state of the close`() {
        for (state in ChannelShutdownState.values()) {
            if (state == ChannelShutdownState.NOT_SHUTTING_DOWN) continue
            assertEquals(
                state.name,
                RECEIVE_WHILE_CLOSING,
                receiveNotReadyMessage(listOf(channel(shutdown = state)), openInProgress = false),
            )
        }
    }

    @Test
    fun `a closing channel next to an opening one, or a saved open, is still an open`() {
        val opening = ChannelOpenMessages.RECEIVE_WHILE_OPENING
        val closing = channel(shutdown = ChannelShutdownState.NEGOTIATING_CLOSING_FEE)
        val other = channel()
        assertEquals(opening, receiveNotReadyMessage(listOf(closing, other), false))
        // An open the user is cancelling: its channel closes while the open is still saved.
        assertEquals(opening, receiveNotReadyMessage(listOf(closing), openInProgress = true))
    }
}
