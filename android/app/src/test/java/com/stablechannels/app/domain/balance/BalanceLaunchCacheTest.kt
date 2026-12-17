package com.stablechannels.app.domain.balance

import android.content.Context
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class BalanceLaunchCacheTest {
    private val context = RuntimeEnvironment.getApplication()
    private val prefs = context.getSharedPreferences("balance_cache", Context.MODE_PRIVATE)

    @Before
    fun setUp() {
        prefs.edit().clear().commit()
    }

    @Test
    fun `save and restore round trips backing sats including explicit zero`() {
        BalanceLaunchCache.save(
                editor = prefs.edit(),
                channelId = "chan_1",
                userChannelId = "ucid_1",
                expectedUsd = 25.0,
                backingSats = 0L,
            )
            .commit()

        val restored = BalanceLaunchCache.restore(prefs)
        assertNotNull(restored)
        assertEquals("chan_1", restored!!.channelId)
        assertEquals("ucid_1", restored.userChannelId)
        assertEquals(25.0, restored.expectedUsd, 0.001)
        assertEquals(0L, restored.backingSats)
        assertTrue(restored.hasBackingSats)

        BalanceLaunchCache.save(
                editor = prefs.edit(),
                channelId = "chan_1",
                userChannelId = "ucid_1",
                expectedUsd = 25.0,
                backingSats = 42_000L,
            )
            .commit()

        val restoredNonZero = BalanceLaunchCache.restore(prefs)
        assertEquals(42_000L, restoredNonZero!!.backingSats)
        assertTrue(restoredNonZero.hasBackingSats)
    }

    @Test
    fun `restore marks hasBackingSats false when upgrade cache lacks key`() {
        prefs
            .edit()
            .putString(BalanceLaunchCache.KEY_CHANNEL_ID, "chan_upgrade")
            .putString(BalanceLaunchCache.KEY_USER_CHANNEL_ID, "ucid_upgrade")
            .putFloat(BalanceLaunchCache.KEY_EXPECTED_USD, 10.0f)
            .commit()

        val restored = BalanceLaunchCache.restore(prefs)
        assertNotNull(restored)
        assertEquals(0L, restored!!.backingSats)
        assertFalse(restored.hasBackingSats)
    }

    @Test
    fun `clear removes all cached channel keys including backing sats`() {
        BalanceLaunchCache.save(
                editor = prefs.edit(),
                channelId = "chan_clear",
                userChannelId = "ucid_clear",
                expectedUsd = 10.0,
                backingSats = 12_345L,
            )
            .commit()

        BalanceLaunchCache.clear(prefs.edit()).commit()

        assertNull(BalanceLaunchCache.restore(prefs))
        assertFalse(prefs.contains(BalanceLaunchCache.KEY_CHANNEL_ID))
        assertFalse(prefs.contains(BalanceLaunchCache.KEY_USER_CHANNEL_ID))
        assertFalse(prefs.contains(BalanceLaunchCache.KEY_EXPECTED_USD))
        assertFalse(prefs.contains(BalanceLaunchCache.KEY_BACKING_SATS))
    }
}
