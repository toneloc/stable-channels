package com.stablechannels.app.domain.balance

import android.content.SharedPreferences

/**
 * Saves, restores, and clears the channel-position subset of the `balance_cache` launch prefs.
 * Tracks whether `cached_backing_sats` was explicitly stored so a real recorded 0 stays distinct
 * from an upgrade cache written by an older release that lacked the key.
 */
object BalanceLaunchCache {
    const val KEY_CHANNEL_ID = "cached_channel_id"
    const val KEY_USER_CHANNEL_ID = "cached_user_channel_id"
    const val KEY_EXPECTED_USD = "cached_expected_usd"
    const val KEY_BACKING_SATS = "cached_backing_sats"

    data class Snapshot(
        val channelId: String,
        val userChannelId: String,
        val expectedUsd: Double,
        val backingSats: Long,
        val hasBackingSats: Boolean,
    )

    fun restore(prefs: SharedPreferences): Snapshot? {
        val userChannelId = prefs.getString(KEY_USER_CHANNEL_ID, null) ?: return null
        val hasBacking = prefs.contains(KEY_BACKING_SATS)
        return Snapshot(
            channelId = prefs.getString(KEY_CHANNEL_ID, null) ?: "",
            userChannelId = userChannelId,
            expectedUsd = prefs.getFloat(KEY_EXPECTED_USD, 0f).toDouble(),
            backingSats = if (hasBacking) prefs.getLong(KEY_BACKING_SATS, 0L) else 0L,
            hasBackingSats = hasBacking,
        )
    }

    fun save(
        editor: SharedPreferences.Editor,
        channelId: String,
        userChannelId: String,
        expectedUsd: Double,
        backingSats: Long,
    ): SharedPreferences.Editor =
        editor
            .putString(KEY_CHANNEL_ID, channelId)
            .putString(KEY_USER_CHANNEL_ID, userChannelId)
            .putFloat(KEY_EXPECTED_USD, expectedUsd.toFloat())
            .putLong(KEY_BACKING_SATS, backingSats)

    fun clear(editor: SharedPreferences.Editor): SharedPreferences.Editor =
        editor
            .remove(KEY_CHANNEL_ID)
            .remove(KEY_USER_CHANNEL_ID)
            .remove(KEY_EXPECTED_USD)
            .remove(KEY_BACKING_SATS)
}
