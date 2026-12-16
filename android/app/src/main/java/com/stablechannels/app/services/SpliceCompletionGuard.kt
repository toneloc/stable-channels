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
                if (!c.moveToFirst()) return SpliceLockEvidence.WAIT
                Triple(c.getString(0), c.getString(1), c.getString(2))
            }
    val (userChannelId, channelId, previousTxid) = operation
    if (txid == previousTxid) return SpliceLockEvidence.WAIT

    val closed =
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
    if (closed) return SpliceLockEvidence.CLOSED

    val ready =
        db.rawQuery(
                """
                SELECT 1 FROM splice_events WHERE event_type = 'ready' AND payment_row_id = ?
                AND user_channel_id = ? AND channel_id = ? AND txid = ? AND vout IS NOT NULL LIMIT 1
                """
                    .trimIndent(),
                arrayOf(paymentRowId.toString(), userChannelId, channelId, txid),
            )
            .use { it.moveToFirst() }
    if (ready) return SpliceLockEvidence.LOCKED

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
