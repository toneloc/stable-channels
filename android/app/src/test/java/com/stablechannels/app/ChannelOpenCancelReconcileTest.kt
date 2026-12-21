package com.stablechannels.app

import android.content.Context
import com.stablechannels.app.services.ChannelOpenMessages
import com.stablechannels.app.services.ChannelOpenPolicy
import com.stablechannels.app.services.ClosedOpen
import com.stablechannels.app.services.OpenCandidate
import com.stablechannels.app.services.PendingChannelOpen
import com.stablechannels.app.services.PendingChannelOpenStore
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

/**
 * A saved open whose channel the node no longer lists, with no event waiting: the state after the
 * push service handled the channel's close, or before the close is queued (#543).
 */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class ChannelOpenCancelReconcileTest {
    private val funding = "ab".repeat(32)
    private val channelId = "cd".repeat(32)
    private val unseen =
        PendingChannelOpen(
            startedAtMs = 1,
            amountSats = 100_000,
            userChannelId = "42",
            fundingTxid = funding,
            fundedAtMs = 2,
            walletSynced = true,
        )

    private fun store() =
        PendingChannelOpenStore(
            RuntimeEnvironment.getApplication()
                .getSharedPreferences(
                    AppState.Companion.BalanceCacheKey.PREFS_NAME,
                    Context.MODE_PRIVATE,
                )
        )

    /** The app with [open] saved, after one reconcile against a node that lists no channel. */
    private fun reconciled(open: PendingChannelOpen): AppState {
        store().save(open)
        val state = AppState(RuntimeEnvironment.getApplication())
        AppState::class
            .java
            .getDeclaredMethod("reconcileChannelOpen")
            .apply { isAccessible = true }
            .invoke(state)
        return state
    }

    @Test
    fun `a cancelled open whose close never came as an event is booked as cancelled`() {
        val state = reconciled(unseen.copy(cancelRequested = true, cancelChannelId = channelId))

        assertNull(store().load())
        // The balance leaves this channel out, and a close that still comes is a repeat.
        assertEquals(mapOf(channelId to funding), store().cancelledOpens())
        assertEquals("42", store().endedUnfundedId)
        assertEquals(ChannelOpenMessages.CANCELLED, state.homeStatus.value.message)
    }

    @Test
    fun `an open that sent no funding ends with a marker, so its close coming late is a repeat`() {
        val state = reconciled(PendingChannelOpen(1, 100_000, userChannelId = "42"))

        assertNull(store().load())
        assertEquals("42", store().endedUnfundedId)
        assertEquals(emptyMap<String, String>(), store().cancelledOpens())
        assertEquals(ChannelOpenMessages.NOT_CREATED, state.homeStatus.value.message)
        assertEquals(
            ClosedOpen.UNFUNDED_AGAIN,
            ChannelOpenPolicy.closedOpen(null, store().endedUnfundedId, OpenCandidate("42")),
        )
    }

    @Test
    fun `an open that sent no funding and has no id ends without a marker`() {
        reconciled(PendingChannelOpen(1, 100_000))

        assertNull(store().load())
        assertNull(store().endedUnfundedId)
    }

    @Test
    fun `an open that was not cancelled ends without a cancelled channel`() {
        reconciled(unseen)

        assertNull(store().load())
        assertEquals(emptyMap<String, String>(), store().cancelledOpens())
        assertNull(store().endedUnfundedId)
    }

    @Test
    fun `a cancel whose funding showed up since is not booked as cancelled`() {
        reconciled(
            unseen.copy(cancelRequested = true, cancelChannelId = channelId, fundingSeen = true)
        )

        assertNull(store().load())
        assertEquals(emptyMap<String, String>(), store().cancelledOpens())
        assertNull(store().endedUnfundedId)
    }
}
