package com.stablechannels.app.services

import android.content.ContentValues
import android.database.sqlite.SQLiteDatabase
import androidx.core.database.getLongOrNull
import androidx.core.database.sqlite.transaction
import org.lightningdevkit.ldknode.ChannelDetails
import org.lightningdevkit.ldknode.Event
import org.lightningdevkit.ldknode.OutPoint

/**
 * A splice the LSP made into the channel: negotiated on it with no Move of the user's own claiming
 * it. Kept apart from the user's history, so it never shows as something received.
 */
data class LspSplice(
    val txid: String,
    val userChannelId: String,
    val channelId: String,
    /** "negotiated" until the channel is ready on the new funding, then "locked". */
    val status: String,
    val valueBeforeSats: Long?,
    val valueAfterSats: Long?,
    val createdAt: Long,
    val lockedAt: Long?,
) {
    /** What the LSP added, once the channel's value is known on both sides of the splice. */
    val addedSats: Long?
        get() =
            if (valueBeforeSats != null && valueAfterSats != null) valueAfterSats - valueBeforeSats
            else null
}

/** A channel's value as the node listed it, with the funding it was on at the time. */
data class ChannelValue(val fundingTxid: String?, val valueSats: Long)

/** The channel's value on the funding it is on now. */
internal fun ChannelDetails.channelValue(): ChannelValue =
    ChannelValue(fundingTxo?.txid, channelValueSats.toLong())

/** The value of the one listed channel with these IDs, if there is one. */
internal fun List<ChannelDetails>.channelValue(
    userChannelId: String,
    channelId: String,
): ChannelValue? = singleOrNull {
    it.userChannelId == userChannelId && it.channelId == channelId
}
    ?.channelValue()

/** The funding outpoint of the channel with the LSP, if there is one. */
internal fun List<ChannelDetails>.lspFunding(lspPubkey: String): OutPoint? = firstOrNull {
    it.counterparty.nodeId == lspPubkey
}
    ?.fundingTxo

/** Durable operation identity and event receipt, shared by the foreground and push service. */
object SpliceEventRecorder {
    /** A negotiated LSP splice older than this no longer holds the books repair back. */
    const val LSP_SPLICE_PENDING_MAX_AGE_SECS = 24 * 60 * 60L

    /** Even a candidate awaiting history assignment can survive a failed fee bump. */
    internal fun hasNegotiatedOperation(
        service: DatabaseService,
        userChannelId: String,
        channelId: String,
    ): Boolean =
        service.readableDatabase
            .rawQuery(
                "SELECT 1 FROM splice_events e JOIN payments p ON p.id = e.payment_row_id " +
                    "WHERE p.status = 'pending' AND e.user_channel_id = ? AND e.channel_id = ? " +
                    "AND e.event_type = 'negotiated' AND e.txid IS NOT NULL LIMIT 1",
                arrayOf(userChannelId, channelId),
            )
            .use { it.moveToFirst() }

    /** Persist before acknowledging a closure, including when the push service consumes it. */
    fun recordClosure(service: DatabaseService, event: Event.ChannelClosed) {
        service.writableDatabase
            .insertWithOnConflict(
                "splice_events",
                null,
                ContentValues().apply {
                    put("event_key", "closed:${event.userChannelId}:${event.channelId}")
                    put("event_type", "closed")
                    put("user_channel_id", event.userChannelId)
                    put("channel_id", event.channelId)
                },
                SQLiteDatabase.CONFLICT_IGNORE,
            )
            .also { result ->
                // A duplicate is harmless, but SQL/storage errors must propagate before the event
                // ack.
                if (result == -1L) {
                    check(
                        service.readableDatabase
                            .rawQuery(
                                "SELECT 1 FROM splice_events WHERE event_key = ?",
                                arrayOf("closed:${event.userChannelId}:${event.channelId}"),
                            )
                            .use { it.moveToFirst() }
                    ) {
                        "Could not persist the channel closure"
                    }
                }
            }
    }

    internal fun createTables(db: SQLiteDatabase) {
        db.execSQL(
            """
            CREATE TABLE IF NOT EXISTS splice_operations (
                payment_row_id INTEGER PRIMARY KEY,
                user_channel_id TEXT NOT NULL,
                channel_id TEXT NOT NULL,
                previous_funding_txid TEXT
            )
        """
        )
        db.execSQL(
            """
            CREATE TABLE IF NOT EXISTS splice_events (
                event_key TEXT PRIMARY KEY,
                event_type TEXT NOT NULL,
                user_channel_id TEXT NOT NULL,
                channel_id TEXT NOT NULL,
                txid TEXT,
                vout INTEGER,
                payment_row_id INTEGER
            )
        """
        )
        db.execSQL(
            """
            CREATE TABLE IF NOT EXISTS lsp_splices (
                txid TEXT PRIMARY KEY,
                user_channel_id TEXT NOT NULL,
                channel_id TEXT NOT NULL,
                status TEXT NOT NULL,
                value_before_sats INTEGER,
                value_after_sats INTEGER,
                created_at INTEGER NOT NULL,
                locked_at INTEGER,
                move_row_id INTEGER
            )
        """
        )
    }

    /** Called in the same transaction that creates the pending history entry, before LDK. */
    internal fun track(
        db: SQLiteDatabase,
        rowId: Long,
        userChannelId: String,
        channelId: String,
        previousFundingTxid: String?,
    ) {
        require(userChannelId.isNotBlank() && channelId.isNotBlank())
        db.insertOrThrow(
            "splice_operations",
            null,
            ContentValues().apply {
                put("payment_row_id", rowId)
                put("user_channel_id", userChannelId)
                put("channel_id", channelId)
                put("previous_funding_txid", previousFundingTxid)
            },
        )
    }

    /**
     * Returns false for other event types; true means the event is committed and safe to
     * acknowledge. Unmatched events are kept but never reassigned to a later operation.
     *
     * A negotiation no operation claims is recorded as the LSP's splice, and the ready event on its
     * funding locks it. With [lspSplice] the caller expects the LSP's splice (the LSP pushed for it
     * and nothing of the user's is in flight), so a Move still waiting for its transaction is not
     * given this one; a replay of the user's own negotiation is still recognised by its
     * transaction. A splice-out waiting for its transaction is the one exception: the negotiation
     * names no size, so the ready event settles it by the channel's (see [settleWaitingSpliceOut]).
     * [channelValue] lists the channel as the node shows it now and [channelValueSeen] as it was
     * last listed before this event; the value before the splice comes from whichever still shows
     * another funding, the value after from the live listing on the new one, so the LSP's amount is
     * known.
     */
    fun record(
        service: DatabaseService,
        event: Event,
        lspSplice: Boolean = false,
        channelValue: (String, String) -> ChannelValue? = { _, _ -> null },
        channelValueSeen: (String, String) -> ChannelValue? = { _, _ -> null },
        nowEpochSecs: Long = System.currentTimeMillis() / 1000,
        fundingForReady: (Event.ChannelReady) -> OutPoint?,
    ): Boolean {
        val kind: String
        val channelId: String
        val userChannelId: String
        val funding: OutPoint?
        when (event) {
            is Event.SpliceNegotiated -> {
                kind = "negotiated"
                channelId = event.channelId
                userChannelId = event.userChannelId
                funding = event.newFundingTxo
            }
            is Event.ChannelReady -> {
                kind = "ready"
                channelId = event.channelId
                userChannelId = event.userChannelId
                // A stale or early ready event may lack a live funding lookup; keep its identity
                // and captured operation so foreground recovery can retry.
                funding = event.fundingTxo ?: fundingForReady(event)
            }
            else -> return false
        }
        val db = service.writableDatabase
        var lspChange: LspSplice? = null
        var movedTo: Long? = null
        db.transaction {
            // Deduplicate from the event itself, never a changing live snapshot, so an
            // outpoint-less legacy ready replay cannot capture a newer operation.
            val identityTxid =
                when (event) {
                    is Event.ChannelReady -> event.fundingTxo?.txid
                    is Event.SpliceNegotiated -> event.newFundingTxo.txid
                    else -> null
                }
            val key = "$kind:$userChannelId:$channelId:${identityTxid ?: "unknown"}"
            val seen =
                rawQuery("SELECT 1 FROM splice_events WHERE event_key = ?", arrayOf(key)).use {
                    it.moveToFirst()
                }
            if (!seen) {
                val valueAfter = funding?.let { newFunding ->
                    channelValue(userChannelId, channelId)
                        ?.takeIf { it.fundingTxid == newFunding.txid }
                        ?.valueSats
                }
                val settled =
                    if (kind == "ready" && funding != null)
                        settleWaitingSpliceOut(
                            db,
                            userChannelId,
                            channelId,
                            funding.txid,
                            valueAfter,
                        )
                    else null
                val rowId =
                    if (settled != null) settled.moveRowId
                    else
                        findOperation(
                            db,
                            kind,
                            userChannelId,
                            channelId,
                            funding?.txid,
                            matchPending = !lspSplice,
                            liveFundingTxid = channelValue(userChannelId, channelId)?.fundingTxid,
                        )
                insertOrThrow(
                    "splice_events",
                    null,
                    ContentValues().apply {
                        put("event_key", key)
                        put("event_type", kind)
                        put("user_channel_id", userChannelId)
                        put("channel_id", channelId)
                        put("payment_row_id", rowId)
                    },
                )
                if (kind == "negotiated" && rowId == null && funding != null) {
                    // Nothing of the user's claims the splice, so it is the LSP's.
                    insertWithOnConflict(
                        "lsp_splices",
                        null,
                        ContentValues().apply {
                            put("txid", funding.txid)
                            put("user_channel_id", userChannelId)
                            put("channel_id", channelId)
                            put("status", "negotiated")
                            put(
                                "value_before_sats",
                                valueBefore(
                                    channelValue(userChannelId, channelId),
                                    channelValueSeen(userChannelId, channelId),
                                    funding.txid,
                                ),
                            )
                            put("created_at", nowEpochSecs)
                            if (lspSplice) {
                                put(
                                    "move_row_id",
                                    waitingSpliceOut(db, userChannelId, channelId, funding.txid),
                                )
                            }
                        },
                        SQLiteDatabase.CONFLICT_IGNORE,
                    )
                    lspChange = lspSplice(this, funding.txid)
                }
                val moveRowId = settled?.moveRowId
                if (moveRowId != null && funding != null) {
                    // The channel shrank, so the splice was the user's splice-out, not the LSP's.
                    delete("lsp_splices", "txid = ?", arrayOf(funding.txid))
                    update(
                        "splice_events",
                        ContentValues().apply { put("payment_row_id", moveRowId) },
                        "event_type = 'negotiated' AND user_channel_id = ? AND channel_id = ? " +
                            "AND txid = ? AND payment_row_id IS NULL",
                        arrayOf(userChannelId, channelId, funding.txid),
                    )
                    movedTo = moveRowId
                }
            }
            if (funding != null) {
                update(
                    "splice_events",
                    ContentValues().apply {
                        put("txid", funding.txid)
                        put("vout", funding.vout.toLong())
                    },
                    "event_key = ? AND txid IS NULL",
                    arrayOf(key),
                )
            }
            if (kind == "ready" && funding != null) {
                val locked =
                    update(
                        "lsp_splices",
                        ContentValues().apply {
                            put("status", "locked")
                            put(
                                "value_after_sats",
                                channelValue(userChannelId, channelId)
                                    ?.takeIf { it.fundingTxid == funding.txid }
                                    ?.valueSats,
                            )
                            put("locked_at", nowEpochSecs)
                        },
                        "txid = ? AND status = 'negotiated'",
                        arrayOf(funding.txid),
                    )
                if (locked == 1) lspChange = lspSplice(this, funding.txid)
            }
            recoverAssignments(service)
        }
        movedTo?.let { rowId ->
            AuditService.log(
                "LSP_SPLICE_WAS_SPLICE_OUT",
                mapOf(
                    "channel_id" to channelId,
                    "user_channel_id" to userChannelId,
                    "txid" to funding?.txid,
                    "payment_row_id" to rowId,
                ),
            )
        }
        lspChange?.let { splice ->
            AuditService.log(
                if (splice.status == "locked") "LSP_SPLICE_LOCKED" else "LSP_SPLICE_NEGOTIATED",
                mapOf(
                    "channel_id" to splice.channelId,
                    "user_channel_id" to splice.userChannelId,
                    "txid" to splice.txid,
                    "value_before_sats" to splice.valueBeforeSats,
                    "value_after_sats" to splice.valueAfterSats,
                    "added_sats" to splice.addedSats,
                ),
            )
        }
        return true
    }

    /**
     * The channel's value before the splice on [newTxid]. A 0-conf splice can lock before the app
     * handles its negotiation, so a listing counts only while it shows another funding: the live
     * one first, else the last one seen before the event. Null when neither does, rather than the
     * new size as the old.
     */
    internal fun valueBefore(live: ChannelValue?, seen: ChannelValue?, newTxid: String): Long? =
        listOf(live, seen).firstNotNullOfOrNull { value ->
            value?.takeIf { it.fundingTxid != newTxid }?.valueSats
        }

    /** The LSP splice on [txid], if one was recorded. */
    fun lspSplice(service: DatabaseService, txid: String): LspSplice? =
        lspSplice(service.readableDatabase, txid)

    private fun lspSplice(db: SQLiteDatabase, txid: String): LspSplice? =
        db.rawQuery(
                """
            SELECT txid, user_channel_id, channel_id, status, value_before_sats, value_after_sats,
                   created_at, locked_at
            FROM lsp_splices WHERE txid = ?
        """,
                arrayOf(txid),
            )
            .use { c ->
                if (!c.moveToFirst()) null
                else
                    LspSplice(
                        txid = c.getString(0),
                        userChannelId = c.getString(1),
                        channelId = c.getString(2),
                        status = c.getString(3),
                        valueBeforeSats = c.getLongOrNull(4),
                        valueAfterSats = c.getLongOrNull(5),
                        createdAt = c.getLong(6),
                        lockedAt = c.getLongOrNull(7),
                    )
            }

    /**
     * Whether the LSP negotiated a splice in the last [maxAgeSecs] that has not locked: the channel
     * is changing under the books, which must not be repaired against it meanwhile.
     */
    fun hasPendingLspSplice(
        service: DatabaseService,
        nowEpochSecs: Long,
        maxAgeSecs: Long = LSP_SPLICE_PENDING_MAX_AGE_SECS,
    ): Boolean =
        service.readableDatabase
            .rawQuery(
                "SELECT 1 FROM lsp_splices WHERE status = 'negotiated' AND created_at > ? LIMIT 1",
                arrayOf((nowEpochSecs - maxAgeSecs).toString()),
            )
            .use { it.moveToFirst() }

    /** How the ready event settled a splice recorded as the LSP's while a splice-out waited. */
    private data class Settled(
        /** The splice-out's row when the splice was its own; null when it was the LSP's. */
        val moveRowId: Long?
    )

    /**
     * The one Move waiting for its transaction on the channel, when it is a splice-out. A splice
     * negotiated inside the window of the LSP's push could be either, since the negotiation names
     * no size: the LSP's splice-in only adds to the channel, and a splice-out takes from it. Null
     * for a splice-in (which the LSP's splice is never given), or when none or several wait.
     */
    private fun waitingSpliceOut(
        db: SQLiteDatabase,
        userChannelId: String,
        channelId: String,
        txid: String,
    ): Long? =
        db.rawQuery(
                """
            SELECT p.id, p.payment_type FROM payments p JOIN splice_operations s ON s.payment_row_id = p.id
            WHERE p.status = 'pending' AND p.txid IS NULL
              AND s.user_channel_id = ? AND s.channel_id = ?
              AND (s.previous_funding_txid IS NULL OR s.previous_funding_txid != ?)
            LIMIT 2
        """,
                arrayOf(userChannelId, channelId, txid),
            )
            .use { c -> buildList { while (c.moveToNext()) add(c.getLong(0) to c.getString(1)) } }
            .singleOrNull()
            ?.takeIf { it.second == "splice_out" }
            ?.first

    /**
     * Settles a splice on [txid] that was recorded as the LSP's while a splice-out waited for its
     * transaction ([waitingSpliceOut]), now that the channel is ready on it: it was the splice-out
     * when the channel shrank and the splice-out is still waiting, else the LSP's. Null when no
     * such splice is open on the channel, so the ready event is matched as any other.
     */
    private fun settleWaitingSpliceOut(
        db: SQLiteDatabase,
        userChannelId: String,
        channelId: String,
        txid: String,
        valueAfter: Long?,
    ): Settled? {
        val (moveRowId, valueBefore) =
            db.rawQuery(
                    """
                SELECT move_row_id, value_before_sats FROM lsp_splices
                WHERE txid = ? AND user_channel_id = ? AND channel_id = ?
                  AND status = 'negotiated' AND move_row_id IS NOT NULL
            """,
                    arrayOf(txid, userChannelId, channelId),
                )
                .use { c ->
                    if (!c.moveToFirst()) return null
                    c.getLong(0) to c.getLongOrNull(1)
                }
        val shrank = valueBefore != null && valueAfter != null && valueAfter < valueBefore
        val waiting =
            db.rawQuery(
                    "SELECT 1 FROM payments WHERE id = ? AND payment_type = 'splice_out' " +
                        "AND status = 'pending' AND txid IS NULL",
                    arrayOf(moveRowId.toString()),
                )
                .use { it.moveToFirst() }
        return Settled(moveRowId.takeIf { shrank && waiting })
    }

    /**
     * With [matchPending] false, or for an LSP splice already recorded, only an operation already
     * carrying the transaction is found: a Move still waiting for its own is not given the LSP's.
     */
    private fun findOperation(
        db: SQLiteDatabase,
        kind: String,
        userChannelId: String,
        channelId: String,
        txid: String?,
        matchPending: Boolean = true,
        liveFundingTxid: String? = null,
    ): Long? {
        // Exact txid matches also recognize terminal replays, without reviving their rows.
        val exact =
            db.rawQuery(
                    """
            SELECT p.id FROM payments p LEFT JOIN splice_operations s ON s.payment_row_id = p.id
            WHERE p.txid = ? AND p.payment_type IN ('splice_in','splice_out')
              AND (s.user_channel_id IS NULL OR (s.user_channel_id = ? AND s.channel_id = ?))
            LIMIT 2
        """,
                    arrayOf(txid.orEmpty(), userChannelId, channelId),
                )
                .use { c ->
                    buildList { while (c.moveToNext()) add(c.getLong(0)) }
                }
        if (exact.isNotEmpty()) return exact.singleOrNull()
        // A ready event may select an older RBF candidate that actually won. Negotiation replays
        // retain this identity too, but cannot move the current txid backwards: their receipt is
        // already present and recovery uses the newest captured negotiation (or a ready receipt).
        val aliases =
            db.rawQuery(
                    "SELECT DISTINCT payment_row_id FROM splice_events WHERE txid = ? " +
                        "AND user_channel_id = ? AND channel_id = ? AND payment_row_id IS NOT NULL LIMIT 2",
                    arrayOf(txid.orEmpty(), userChannelId, channelId),
                )
                .use { c -> buildList { while (c.moveToNext()) add(c.getLong(0)) } }
        if (aliases.isNotEmpty()) return aliases.singleOrNull()
        if (!matchPending || txid != null && lspSplice(db, txid) != null) return null

        if (kind == "negotiated" && txid != null && liveFundingTxid != null) {
            // LDK has no operation ID in this event. An existing negotiated operation on these
            // exact channel IDs and its saved base funding are the evidence for a replacement.
            // Never infer a replacement from the latest history row or an unavailable snapshot.
            val replacements =
                db.rawQuery(
                        """
                SELECT p.id FROM payments p JOIN splice_operations s ON s.payment_row_id = p.id
                WHERE p.status = 'pending' AND p.txid IS NOT NULL
                  AND s.user_channel_id = ? AND s.channel_id = ?
                  AND s.previous_funding_txid IS NOT NULL AND s.previous_funding_txid != ?
                  AND (s.previous_funding_txid = ? OR ? = ?)
                  AND EXISTS (SELECT 1 FROM splice_events e WHERE e.payment_row_id = p.id
                      AND e.event_type = 'negotiated' AND e.txid = p.txid)
                  AND NOT EXISTS (SELECT 1 FROM payments other JOIN splice_operations os
                      ON os.payment_row_id = other.id WHERE other.status = 'pending'
                      AND other.id != p.id AND os.user_channel_id = s.user_channel_id
                      AND os.channel_id = s.channel_id)
                  AND NOT EXISTS (SELECT 1 FROM splice_events e WHERE e.payment_row_id = p.id
                      AND e.event_type = 'ready' AND e.txid IS NOT NULL)
                  AND NOT EXISTS (SELECT 1 FROM splice_events e WHERE e.event_type = 'closed'
                      AND e.user_channel_id = s.user_channel_id AND e.channel_id = s.channel_id)
                LIMIT 2
                """,
                        arrayOf(
                            userChannelId,
                            channelId,
                            txid,
                            liveFundingTxid,
                            liveFundingTxid,
                            txid,
                        ),
                    )
                    .use { c -> buildList { while (c.moveToNext()) add(c.getLong(0)) } }
            if (replacements.isNotEmpty()) return replacements.singleOrNull()
        }

        // LDK keeps the channel ID across a splice, so a ready event must also prove funding
        // changed from the saved outpoint, or an initial channel-ready replay would look like a
        // splice.
        val readyClause =
            if (kind == "ready")
                "AND s.previous_funding_txid IS NOT NULL AND (? = '' OR s.previous_funding_txid != ?)"
            else "AND (s.previous_funding_txid IS NULL OR s.previous_funding_txid != ?)"
        val trackedArgs = buildList {
            add(userChannelId)
            add(channelId)
            if (kind == "ready") add(txid.orEmpty())
            add(txid.orEmpty())
        }
            .toTypedArray()
        val tracked =
            db.rawQuery(
                    """
            SELECT p.id FROM payments p JOIN splice_operations s ON s.payment_row_id = p.id
            WHERE p.status = 'pending' AND p.txid IS NULL
              AND s.user_channel_id = ? AND s.channel_id = ? $readyClause
            LIMIT 2
        """,
                    trackedArgs,
                )
                .use { c ->
                    buildList { while (c.moveToNext()) add(c.getLong(0)) }
                }
        if (tracked.isNotEmpty()) return tracked.singleOrNull()

        if (kind != "negotiated") return null

        // Upgrade path for rows created before operation identity was persisted: keep the
        // conservative single-recent-candidate rule, scoped to the saved channel.
        val legacy =
            db.rawQuery(
                    """
            SELECT p.id FROM payments p
            WHERE p.payment_type IN ('splice_in','splice_out') AND p.status = 'pending'
              AND p.txid IS NULL AND p.created_at >= ?
              AND NOT EXISTS (SELECT 1 FROM splice_operations s WHERE s.payment_row_id = p.id)
              AND EXISTS (SELECT 1 FROM channels c WHERE c.user_channel_id = ?
                          AND c.channel_id = ?)
            LIMIT 2
        """,
                    arrayOf(
                        (System.currentTimeMillis() / 1000 -
                                DatabaseService.PENDING_SPLICE_WITHOUT_TXID_TIMEOUT_SECS)
                            .toString(),
                        userChannelId,
                        channelId,
                    ),
                )
                .use { c -> buildList { while (c.moveToNext()) add(c.getLong(0)) } }
        return legacy.singleOrNull()
    }

    /** Resolve saved ChannelReady events against the same channel after node startup. */
    fun recoverReadyEvents(service: DatabaseService, funding: (String, String) -> OutPoint?) {
        service.writableDatabase.transaction {
            val events =
                rawQuery(
                        """
                SELECT event_key, user_channel_id, channel_id FROM splice_events
                WHERE event_type = 'ready' AND txid IS NULL
            """,
                        null,
                    )
                    .use { c ->
                        buildList {
                            while (c.moveToNext()) add(
                                Triple(c.getString(0), c.getString(1), c.getString(2))
                            )
                        }
                    }
            for ((key, userChannelId, channelId) in events) {
                val txo = funding(userChannelId, channelId) ?: continue
                update(
                    "splice_events",
                    ContentValues().apply {
                        put("txid", txo.txid)
                        put("vout", txo.vout.toLong())
                    },
                    "event_key = ? AND txid IS NULL",
                    arrayOf(key),
                )
            }
            execSQL(
                """
                UPDATE splice_events SET payment_row_id = NULL
                WHERE event_type = 'ready' AND EXISTS (
                    SELECT 1 FROM splice_operations s WHERE s.payment_row_id = splice_events.payment_row_id
                      AND s.previous_funding_txid = splice_events.txid
                )
            """
            )
            // A ready event may have been consumed by an older app. The node's live funding is
            // equally authoritative, including when an older RBF candidate won. Only a known
            // outpoint captured for this exact pending operation can supply the missing receipt.
            val operations =
                rawQuery(
                        "SELECT s.payment_row_id, s.user_channel_id, s.channel_id, s.previous_funding_txid " +
                            "FROM splice_operations s JOIN payments p ON p.id = s.payment_row_id WHERE p.status = 'pending'",
                        null,
                    )
                    .use { c ->
                        buildList {
                            while (c.moveToNext()) add(
                                LiveOperation(
                                    c.getLong(0),
                                    c.getString(1),
                                    c.getString(2),
                                    c.getString(3),
                                )
                            )
                        }
                    }
            for ((rowId, userChannelId, channelId, previousTxid) in operations) {
                val txo = funding(userChannelId, channelId) ?: continue
                if (txo.txid == previousTxid) continue
                val known =
                    rawQuery(
                            "SELECT 1 FROM splice_events WHERE payment_row_id = ? AND user_channel_id = ? " +
                                "AND channel_id = ? AND txid = ? AND vout = ? LIMIT 1",
                            arrayOf(
                                rowId.toString(),
                                userChannelId,
                                channelId,
                                txo.txid,
                                txo.vout.toString(),
                            ),
                        )
                        .use { it.moveToFirst() }
                if (!known) continue
                insertWithOnConflict(
                    "splice_events",
                    null,
                    ContentValues().apply {
                        put("event_key", "ready:$userChannelId:$channelId:${txo.txid}")
                        put("event_type", "ready")
                        put("user_channel_id", userChannelId)
                        put("channel_id", channelId)
                        put("payment_row_id", rowId)
                        put("txid", txo.txid)
                        put("vout", txo.vout.toLong())
                    },
                    SQLiteDatabase.CONFLICT_IGNORE,
                )
            }
            recoverAssignments(service)
        }
    }

    private data class LiveOperation(
        val rowId: Long,
        val userChannelId: String,
        val channelId: String,
        val previousTxid: String?,
    )

    /**
     * Retries only captured identities (after a restart or txid collision); the payment's creation
     * time bypasses the pre-negotiation timeout once an event proved negotiation. Failed rows stay
     * terminal.
     */
    fun recoverAssignments(service: DatabaseService) {
        service.writableDatabase.transaction {
            val pending =
                rawQuery(
                        """
                SELECT e.txid, p.id, p.created_at, p.txid FROM splice_events e
                JOIN payments p ON p.id = e.payment_row_id
                LEFT JOIN splice_operations s ON s.payment_row_id = p.id
                WHERE p.status = 'pending' AND e.txid IS NOT NULL
                  AND (e.event_type != 'ready' OR s.previous_funding_txid != e.txid)
                ORDER BY (e.event_type = 'ready') DESC, e.rowid DESC
            """,
                        null,
                    )
                    .use { c ->
                        buildList {
                            while (c.moveToNext()) add(
                                Assignment(
                                    c.getString(0),
                                    c.getLong(1),
                                    c.getLong(2),
                                    c.getString(3),
                                )
                            )
                        }
                    }
            for ((txid, rowId, createdAt, previousTxid) in pending.distinctBy { it.rowId }) {
                service.assignPendingSpliceTxid(txid, rowId, createdAt, previousTxid)
            }
        }
    }

    private data class Assignment(
        val txid: String,
        val rowId: Long,
        val createdAt: Long,
        val previousTxid: String?,
    )
}
