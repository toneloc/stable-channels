package com.stablechannels.app.services

import android.content.SharedPreferences
import org.json.JSONObject

/**
 * An open of a channel from the wallet's own on-chain funds (#283), saved before the node is asked
 * to open it. While one is saved no second open can start: two opens inside the wallet's sync
 * window spend the same coins and leave a dead channel behind.
 */
data class PendingChannelOpen(
    val startedAtMs: Long,
    val amountSats: Long,
    val userChannelId: String? = null,
    /** Set once the funding transaction is signed and sent. */
    val fundingTxid: String? = null,
    val fundedAtMs: Long = 0L,
    /**
     * The on-chain balance is the wallet's own again: it synced past the funding, or it synced well
     * after it and still does not list it.
     */
    val walletSynced: Boolean = false,
    /** The wallet has a record of the funding, or the funding has a confirmation. */
    val fundingSeen: Boolean = false,
) {
    /** Whether a channel event for [eventUserChannelId] belongs to this open. */
    fun matches(eventUserChannelId: String): Boolean =
        userChannelId == null || userChannelId == eventUserChannelId

    fun toJson(): String =
        JSONObject()
            .put(KEY_STARTED_AT, startedAtMs)
            .put(KEY_AMOUNT, amountSats)
            .putOpt(KEY_USER_CHANNEL_ID, userChannelId)
            .putOpt(KEY_FUNDING_TXID, fundingTxid)
            .put(KEY_FUNDED_AT, fundedAtMs)
            .put(KEY_WALLET_SYNCED, walletSynced)
            .put(KEY_FUNDING_SEEN, fundingSeen)
            .toString()

    companion object {
        private const val KEY_STARTED_AT = "started_at_ms"
        private const val KEY_AMOUNT = "amount_sats"
        private const val KEY_USER_CHANNEL_ID = "user_channel_id"
        private const val KEY_FUNDING_TXID = "funding_txid"
        private const val KEY_FUNDED_AT = "funded_at_ms"
        private const val KEY_WALLET_SYNCED = "wallet_synced"
        private const val KEY_FUNDING_SEEN = "funding_seen"

        fun fromJson(json: String?): PendingChannelOpen? {
            if (json.isNullOrBlank()) return null
            return try {
                val o = JSONObject(json)
                PendingChannelOpen(
                    startedAtMs = o.getLong(KEY_STARTED_AT),
                    amountSats = o.getLong(KEY_AMOUNT),
                    userChannelId = o.optString(KEY_USER_CHANNEL_ID).ifEmpty { null },
                    fundingTxid = o.optString(KEY_FUNDING_TXID).ifEmpty { null },
                    fundedAtMs = o.optLong(KEY_FUNDED_AT, 0L),
                    walletSynced = o.optBoolean(KEY_WALLET_SYNCED, false),
                    fundingSeen = o.optBoolean(KEY_FUNDING_SEEN, false),
                )
            } catch (_: Exception) {
                null
            }
        }
    }
}

class PendingChannelOpenStore(private val prefs: SharedPreferences) {
    fun load(): PendingChannelOpen? = PendingChannelOpen.fromJson(prefs.getString(KEY, null))

    /** Written before returning, so an open is never sent without its record. */
    fun save(open: PendingChannelOpen): Boolean =
        prefs.edit().putString(KEY, open.toJson()).commit()

    fun clear() {
        prefs.edit().remove(KEY).commit()
    }

    /**
     * The last open that ended before any funding was sent. The node delivers an event again when
     * the app stops before the event is marked handled, and by then the open is no longer saved.
     */
    var endedUnfundedId: String?
        get() = prefs.getString(KEY_ENDED_UNFUNDED, null)
        set(value) {
            prefs.edit().putString(KEY_ENDED_UNFUNDED, value).commit()
        }

    /**
     * When the wallet last made a first-payment invoice, which a payment turns into a channel.
     * Written at once: the app can stop before a deferred write, and the invoice stays payable.
     */
    var firstPaymentInvoiceAtMs: Long
        get() = prefs.getLong(KEY_INVOICE_AT, 0L)
        set(value) {
            prefs.edit().putLong(KEY_INVOICE_AT, value).commit()
        }

    private companion object {
        const val KEY = "pending_channel_open"
        const val KEY_INVOICE_AT = "first_payment_invoice_at_ms"
        const val KEY_ENDED_UNFUNDED = "channel_open_ended_unfunded_id"
    }
}
