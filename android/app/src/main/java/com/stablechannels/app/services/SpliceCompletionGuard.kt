package com.stablechannels.app.services

import org.lightningdevkit.ldknode.OutPoint

internal enum class SpliceLockEvidence {
    WAIT,
    LOCKED,
    CLOSED,
}

/** A chain confirmation does not prove that both peers have locked the new channel funding. */
internal fun spliceLockEvidence(
    service: DatabaseService,
    paymentRowId: Long,
    txid: String,
    liveFunding: (String, String) -> OutPoint?,
): SpliceLockEvidence {
    val db = service.readableDatabase
    val operation =
        db.rawQuery(
                "SELECT user_channel_id, channel_id, previous_funding_txid FROM splice_operations WHERE payment_row_id = ?",
                arrayOf(paymentRowId.toString()),
            )
            .use { c ->
                if (c.moveToFirst()) Triple(c.getString(0), c.getString(1), c.getString(2))
                else null
            }
    if (txid == operation?.third) return SpliceLockEvidence.WAIT

    val closed = operation?.let { (userChannelId, channelId) ->
        db.rawQuery(
                """
                SELECT 1 FROM splice_events
                WHERE event_type = 'closed' AND user_channel_id = ? AND channel_id = ?
                UNION ALL SELECT 1 FROM payments
                WHERE payment_type = 'channel_close' AND payment_id = ? LIMIT 1
                """
                    .trimIndent(),
                arrayOf(userChannelId, channelId, channelId),
            )
            .use { it.moveToFirst() }
    }
    if (closed == true) return SpliceLockEvidence.CLOSED

    // A legacy payment may predate splice_operations. Its exact ready receipt still proves lock.
    val ready =
        db.rawQuery(
                """
                SELECT 1 FROM splice_events e LEFT JOIN splice_operations o ON o.payment_row_id = e.payment_row_id
                WHERE e.event_type = 'ready' AND e.payment_row_id = ? AND e.txid = ? AND e.vout IS NOT NULL
                AND (o.payment_row_id IS NULL OR
                    (e.user_channel_id = o.user_channel_id AND e.channel_id = o.channel_id)) LIMIT 1
                """
                    .trimIndent(),
                arrayOf(paymentRowId.toString(), txid),
            )
            .use { it.moveToFirst() }
    if (ready) return SpliceLockEvidence.LOCKED

    val (userChannelId, channelId) = operation ?: return SpliceLockEvidence.WAIT
    val outputs =
        db.rawQuery(
                """
                SELECT DISTINCT vout FROM splice_events WHERE payment_row_id = ?
                AND user_channel_id = ? AND channel_id = ? AND txid = ? AND vout IS NOT NULL
                AND event_type IN ('negotiated', 'ready')
                """
                    .trimIndent(),
                arrayOf(paymentRowId.toString(), userChannelId, channelId, txid),
            )
            .use { c -> buildList { while (c.moveToNext()) add(c.getLong(0).toUInt()) } }
    val vout = outputs.singleOrNull() ?: return SpliceLockEvidence.WAIT
    val current = liveFunding(userChannelId, channelId)
    return if (current?.txid == txid && current.vout == vout) SpliceLockEvidence.LOCKED
    else SpliceLockEvidence.WAIT
}
