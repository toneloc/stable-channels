package com.stablechannels.app.services

import org.lightningdevkit.ldknode.PaymentDetails
import org.lightningdevkit.ldknode.PaymentDirection
import org.lightningdevkit.ldknode.PaymentKind
import org.lightningdevkit.ldknode.PaymentStatus

/** What became of a stability keysend whose sender stopped before saving that it was sent. */
sealed interface UnconfirmedStabilitySend {
    /** The keysend went out under this id: book it. */
    data class Sent(val paymentId: String) : UnconfirmedStabilitySend

    /** It may still be in flight, or the match is not certain: keep blocking new sends. */
    data object Wait : UnconfirmedStabilitySend

    /** It failed or never left: drop the marker with no debit. */
    data class NotSent(val reason: String, val paymentId: String? = null) : UnconfirmedStabilitySend
}

/** Shared by the foreground and the background sender, which both own a stability send marker. */
object PendingStabilitySendRecovery {
    /** A younger marker may belong to a sender that is still sending. */
    const val NEVER_LEFT_AFTER_SECS = 120L

    fun resolve(
        pending: PendingStabilitySend,
        now: Long,
        payment: (String) -> PaymentDetails?,
        payments: () -> List<PaymentDetails>,
        isRecorded: (String) -> Boolean,
    ): UnconfirmedStabilitySend {
        val plannedId = pending.plannedPaymentId
        if (!plannedId.isNullOrEmpty()) {
            return when (payment(plannedId)?.status) {
                PaymentStatus.SUCCEEDED -> UnconfirmedStabilitySend.Sent(plannedId)
                PaymentStatus.PENDING -> UnconfirmedStabilitySend.Wait
                PaymentStatus.FAILED -> UnconfirmedStabilitySend.NotSent("send_failed", plannedId)
                null -> neverLeftOrWait(pending, now)
            }
        }

        // A marker saved by an older build, before the id was picked up front: only the amount
        // is known. Keysends already booked are other payments; of the rest, take a match only
        // when exactly one fits.
        val candidates =
            payments().filter {
                it.direction == PaymentDirection.OUTBOUND &&
                    it.kind is PaymentKind.Spontaneous &&
                    it.amountMsat?.toLong() == pending.amountMsat &&
                    it.latestUpdateTimestamp.toLong() >= pending.createdAt - 10 &&
                    !isRecorded(it.id)
            }
        if (candidates.any { it.status == PaymentStatus.PENDING })
            return UnconfirmedStabilitySend.Wait
        val succeeded = candidates.filter { it.status == PaymentStatus.SUCCEEDED }
        if (succeeded.size == 1) return UnconfirmedStabilitySend.Sent(succeeded.single().id)
        if (succeeded.size > 1) return UnconfirmedStabilitySend.Wait
        candidates
            .firstOrNull { it.status == PaymentStatus.FAILED }
            ?.let {
                return UnconfirmedStabilitySend.NotSent("send_failed", it.id)
            }
        return neverLeftOrWait(pending, now)
    }

    private fun neverLeftOrWait(
        pending: PendingStabilitySend,
        now: Long,
    ): UnconfirmedStabilitySend =
        if (now - pending.createdAt > NEVER_LEFT_AFTER_SECS)
            UnconfirmedStabilitySend.NotSent("send_never_left_device")
        else UnconfirmedStabilitySend.Wait
}
