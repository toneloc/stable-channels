package com.stablechannels.app.services

import org.lightningdevkit.ldknode.LightningBalance
import org.lightningdevkit.ldknode.OutPoint
import org.lightningdevkit.ldknode.PaymentDetails
import org.lightningdevkit.ldknode.PaymentKind
import org.lightningdevkit.ldknode.PaymentStatus
import org.lightningdevkit.ldknode.PendingSweepBalance
import org.lightningdevkit.ldknode.TransactionType

internal enum class SpliceLockEvidence {
    WAIT,
    LOCKED,
    CLOSED,
}

internal data class SpliceOperation(
    val userChannelId: String,
    val channelId: String,
    val previousTxid: String?,
)

internal fun spliceOperation(service: DatabaseService, paymentRowId: Long): SpliceOperation? =
    service.readableDatabase
        .rawQuery(
            "SELECT user_channel_id, channel_id, previous_funding_txid FROM splice_operations WHERE payment_row_id = ?",
            arrayOf(paymentRowId.toString()),
        )
        .use { c ->
            if (c.moveToFirst()) SpliceOperation(c.getString(0), c.getString(1), c.getString(2))
            else null
        }

/** Use only a previously recorded output or a cache entry tied to this exact channel and txid. */
internal fun previousSpliceFunding(
    service: DatabaseService,
    operation: SpliceOperation,
    cachedFunding: OutPoint?,
): OutPoint? {
    val previousTxid = operation.previousTxid ?: return null
    val outputs =
        service.readableDatabase
            .rawQuery(
                """
                SELECT DISTINCT vout FROM splice_events
                WHERE event_type = 'ready' AND user_channel_id = ? AND channel_id = ?
                AND txid = ? AND vout IS NOT NULL
                """,
                arrayOf(operation.userChannelId, operation.channelId, previousTxid),
            )
            .use { c -> buildList { while (c.moveToNext()) add(c.getLong(0).toUInt()) } }
    return if (outputs.isEmpty()) cachedFunding?.takeIf { it.txid == previousTxid }
    else outputs.singleOrNull()?.let { OutPoint(previousTxid, it) }
}

internal fun hasConfirmedClose(
    channelId: String,
    balances: List<LightningBalance>,
    sweeps: List<PendingSweepBalance>,
    payments: () -> List<PaymentDetails>,
): Boolean =
    balances.any {
        when (it) {
            is LightningBalance.ClaimableAwaitingConfirmations -> it.channelId == channelId
            is LightningBalance.ContentiousClaimable -> it.channelId == channelId
            else -> false
        }
    } ||
        sweeps.any {
            it is PendingSweepBalance.AwaitingThresholdConfirmations && it.channelId == channelId
        } ||
        payments().any { payment ->
            if (payment.status != PaymentStatus.SUCCEEDED) return@any false
            when (val type = (payment.kind as? PaymentKind.Onchain)?.txType) {
                is TransactionType.CooperativeClose -> type.channelId == channelId
                is TransactionType.UnilateralClose -> type.channelId == channelId
                else -> false
            }
        }

internal fun recordedSpliceFunding(
    service: DatabaseService,
    operation: SpliceOperation,
    paymentRowId: Long,
    txid: String,
): OutPoint? =
    service.readableDatabase
        .rawQuery(
            """
            SELECT DISTINCT vout FROM splice_events WHERE payment_row_id = ?
            AND user_channel_id = ? AND channel_id = ? AND txid = ? AND vout IS NOT NULL
            AND event_type IN ('negotiated', 'ready')
            """,
            arrayOf(paymentRowId.toString(), operation.userChannelId, operation.channelId, txid),
        )
        .use { c -> buildList { while (c.moveToNext()) add(c.getLong(0).toUInt()) } }
        .singleOrNull()
        ?.let { OutPoint(txid, it) }

/** A chain confirmation does not prove that both peers have locked the new channel funding. */
internal fun spliceLockEvidence(
    service: DatabaseService,
    paymentRowId: Long,
    txid: String,
    liveFunding: (String, String) -> OutPoint?,
): SpliceLockEvidence {
    val db = service.readableDatabase
    val operation = spliceOperation(service, paymentRowId)
    if (txid == operation?.previousTxid) return SpliceLockEvidence.WAIT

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

    if (operation == null) return SpliceLockEvidence.WAIT
    val funding =
        recordedSpliceFunding(service, operation, paymentRowId, txid)
            ?: return SpliceLockEvidence.WAIT
    val current = liveFunding(operation.userChannelId, operation.channelId)
    return if (current == funding) SpliceLockEvidence.LOCKED else SpliceLockEvidence.WAIT
}
