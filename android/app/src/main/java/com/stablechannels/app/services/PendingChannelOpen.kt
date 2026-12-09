package com.stablechannels.app.services

import android.content.SharedPreferences
import org.json.JSONObject

/**
 * A channel as far as the node tells of it. [outbound] and [toLsp] are null when it does not say: a
 * channel that closed before it was ever listed has no direction to look up.
 */
data class OpenCandidate(
    val userChannelId: String,
    val outbound: Boolean? = null,
    val toLsp: Boolean? = null,
)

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
    /** The user gave the open up. Saved before the node is asked to close its channel. */
    val cancelRequested: Boolean = false,
    /**
     * The channel the node was asked to close for the cancel. Saved with [cancelRequested], so the
     * open can still be booked as cancelled when its close never reaches the app as an event.
     */
    val cancelChannelId: String? = null,
) {
    /**
     * The funding was sent, and a wallet sync well after it found neither it nor a confirmation: it
     * has not reached the network, and the coins are still the wallet's.
     */
    val fundingUnseen: Boolean
        get() = fundingTxid != null && walletSynced && !fundingSeen

    /**
     * The cancel still stands: it was asked for and the funding is still unseen, so nothing moved
     * when the channel goes. A funding that showed up since makes that a channel close.
     */
    val cancelStands: Boolean
        get() = cancelRequested && fundingUnseen

    /**
     * Whether [channel] is this open's. With its id saved, only that channel. Saved without one
     * (the app stopped during the call, or the call failed after the node made the channel) it is a
     * channel this wallet opened to the LSP, never one the LSP opened for a first payment. What the
     * node does not tell counts as possible, so the close of a refused open, which was never
     * listed, still ends it.
     */
    fun matches(channel: OpenCandidate): Boolean =
        when (userChannelId) {
            null -> channel.outbound != false && channel.toLsp != false
            else -> userChannelId == channel.userChannelId
        }

    fun toJson(): String =
        JSONObject()
            .put(KEY_STARTED_AT, startedAtMs)
            .put(KEY_AMOUNT, amountSats)
            .putOpt(KEY_USER_CHANNEL_ID, userChannelId)
            .putOpt(KEY_FUNDING_TXID, fundingTxid)
            .put(KEY_FUNDED_AT, fundedAtMs)
            .put(KEY_WALLET_SYNCED, walletSynced)
            .put(KEY_FUNDING_SEEN, fundingSeen)
            .put(KEY_CANCEL_REQUESTED, cancelRequested)
            .putOpt(KEY_CANCEL_CHANNEL_ID, cancelChannelId)
            .toString()

    companion object {
        private const val KEY_STARTED_AT = "started_at_ms"
        private const val KEY_AMOUNT = "amount_sats"
        private const val KEY_USER_CHANNEL_ID = "user_channel_id"
        private const val KEY_FUNDING_TXID = "funding_txid"
        private const val KEY_FUNDED_AT = "funded_at_ms"
        private const val KEY_WALLET_SYNCED = "wallet_synced"
        private const val KEY_FUNDING_SEEN = "funding_seen"
        private const val KEY_CANCEL_REQUESTED = "cancel_requested"
        private const val KEY_CANCEL_CHANNEL_ID = "cancel_channel_id"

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
                    cancelRequested = o.optBoolean(KEY_CANCEL_REQUESTED, false),
                    cancelChannelId = o.optString(KEY_CANCEL_CHANNEL_ID).ifEmpty { null },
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
     * Channels of opens the user cancelled because their funding never reached the network, each
     * with that funding's txid. The node keeps counting such a channel's amount as a Lightning
     * balance, and the app leaves it out for as long as the wallet has no record of the funding.
     */
    fun cancelledOpens(): Map<String, String> =
        try {
            val o = JSONObject(prefs.getString(KEY_CANCELLED, null) ?: "{}")
            o.keys().asSequence().associateWith { o.getString(it) }
        } catch (_: Exception) {
            emptyMap()
        }

    /** Written before returning, so the open is never cleared without its channel being kept. */
    fun addCancelledOpen(channelId: String, fundingTxid: String): Boolean =
        saveCancelledOpens(cancelledOpens() + (channelId to fundingTxid))

    fun removeCancelledOpen(channelId: String) {
        saveCancelledOpens(cancelledOpens() - channelId)
    }

    fun clearCancelledOpens() {
        prefs.edit().remove(KEY_CANCELLED).commit()
    }

    private fun saveCancelledOpens(opens: Map<String, String>): Boolean =
        prefs.edit().putString(KEY_CANCELLED, JSONObject(opens).toString()).commit()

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
        const val KEY_CANCELLED = "channel_open_cancelled"
    }
}
