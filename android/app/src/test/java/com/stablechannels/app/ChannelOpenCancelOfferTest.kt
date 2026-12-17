package com.stablechannels.app

import android.content.Context
import com.stablechannels.app.services.NodeService
import com.stablechannels.app.services.PendingChannelOpen
import com.stablechannels.app.services.PendingChannelOpenStore
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Test
import org.junit.runner.RunWith
import org.lightningdevkit.ldknode.ChannelDetails
import org.lightningdevkit.ldknode.Node
import org.lightningdevkit.ldknode.NodeStatus
import org.mockito.Mockito.mock
import org.mockito.Mockito.`when`
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

/**
 * Whether Home offers Cancel for an open whose funding never reached the network, while the node
 * still lists its channel (#553).
 */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class ChannelOpenCancelOfferTest {
    private val unseen =
        PendingChannelOpen(
            startedAtMs = 1,
            amountSats = 100_000,
            userChannelId = "42",
            fundingTxid = "ab".repeat(32),
            fundedAtMs = 2,
            walletSynced = true,
        )
    private var state: AppState? = null

    @After
    fun tearDown() {
        state?.let { setNode(it, null) }
    }

    /** The node as it is once started; its setter is the service's own. */
    private fun setNode(appState: AppState, node: Node?) {
        NodeService::class
            .java
            .getDeclaredField("node")
            .apply { isAccessible = true }
            .set(appState.nodeService, node)
    }

    /** A node that lists the open's channel, and whose wallet synced well after the funding. */
    private fun nodeListingTheChannel(): Node {
        // Built first: a mock cannot be stubbed inside another mock's stubbing.
        val channel = mock(ChannelDetails::class.java)
        `when`(channel.userChannelId).thenReturn("42")
        val counterparty = mock(org.lightningdevkit.ldknode.ChannelCounterparty::class.java)
        `when`(counterparty.nodeId).thenReturn("02" + "11".repeat(32))
        `when`(channel.counterparty).thenReturn(counterparty)
        val status = mock(NodeStatus::class.java)
        `when`(status.latestOnchainWalletSyncTimestamp).thenReturn(1_000uL)
        val node = mock(Node::class.java)
        `when`(node.listChannels()).thenReturn(listOf(channel))
        `when`(node.status()).thenReturn(status)
        return node
    }

    /**
     * Whether Cancel is offered after a refresh, with [cancelAskedOf] asked to close the channel.
     */
    private fun cancelOffered(
        open: PendingChannelOpen,
        running: Node,
        cancelAskedOf: Node?,
    ): Boolean? {
        val app = RuntimeEnvironment.getApplication()
        val prefs =
            app.getSharedPreferences(
                AppState.Companion.BalanceCacheKey.PREFS_NAME,
                Context.MODE_PRIVATE,
            )
        PendingChannelOpenStore(prefs).save(open)
        val appState = AppState(app).also { state = it }
        setNode(appState, running)
        appState.nodeService.refreshChannels()
        AppState::class
            .java
            .getDeclaredField("channelOpenCancelNode")
            .apply { isAccessible = true }
            .set(appState, cancelAskedOf)
        AppState::class
            .java
            .getDeclaredMethod("reconcileChannelOpen")
            .apply { isAccessible = true }
            .invoke(appState)
        return appState.channelOpenProgress.value?.canCancel
    }

    @Test
    fun `an open whose funding is unseen offers Cancel`() {
        val node = nodeListingTheChannel()

        assertEquals(true, cancelOffered(unseen, running = node, cancelAskedOf = null))
    }

    @Test
    fun `Cancel is not offered again while the node that was asked for it runs`() {
        val node = nodeListingTheChannel()
        val asked = unseen.copy(cancelRequested = true, cancelChannelId = "cd".repeat(32))

        assertEquals(false, cancelOffered(asked, running = node, cancelAskedOf = node))
    }

    @Test
    fun `after a restart an open that is still there can be cancelled again`() {
        val node = nodeListingTheChannel()
        val asked = unseen.copy(cancelRequested = true, cancelChannelId = "cd".repeat(32))

        // The saved mark alone does not hide it, and neither does a node that no longer runs.
        assertEquals(true, cancelOffered(asked, running = node, cancelAskedOf = null))
        val stopped = mock(Node::class.java)
        assertEquals(true, cancelOffered(asked, running = node, cancelAskedOf = stopped))
    }
}
