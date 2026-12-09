package com.stablechannels.app.services

import org.junit.Assert.assertEquals
import org.junit.Assert.fail
import org.junit.Test
import org.lightningdevkit.ldknode.PaymentDetails
import org.lightningdevkit.ldknode.PaymentDirection
import org.lightningdevkit.ldknode.PaymentKind
import org.lightningdevkit.ldknode.PaymentStatus

class PendingStabilitySendRecoveryTest {
    private val amountMsat = 9_090_000L
    private val createdAt = 1_000_000L
    private val plannedId = "ef".repeat(32)
    private val otherId = "cd".repeat(32)

    private fun keysend(id: String, status: PaymentStatus) =
        PaymentDetails(
            id,
            PaymentKind.Spontaneous(id, null),
            amountMsat.toULong(),
            null,
            PaymentDirection.OUTBOUND,
            status,
            createdAt.toULong(),
        )

    private fun marker(planned: String?) =
        PendingStabilitySend(
            paymentId = "",
            amountMsat = amountMsat,
            price = 110_000.0,
            createdAt = createdAt,
            plannedPaymentId = planned,
        )

    private fun resolvePlanned(planned: PaymentDetails?, now: Long = createdAt + 5) =
        PendingStabilitySendRecovery.resolve(
            marker(plannedId),
            now,
            payment = { id -> planned?.takeIf { it.id == id } },
            payments = {
                fail("A planned id is never matched by amount")
                emptyList()
            },
            isRecorded = { false },
        )

    private fun resolveOlder(
        vararg payments: PaymentDetails,
        booked: Set<String> = emptySet(),
        now: Long = createdAt + 5,
    ) =
        PendingStabilitySendRecovery.resolve(
            marker(null),
            now,
            payment = { null },
            payments = { payments.toList() },
            isRecorded = { it in booked },
        )

    @Test
    fun plannedIdDecidesByItsOwnStatus() {
        assertEquals(
            UnconfirmedStabilitySend.Wait,
            resolvePlanned(keysend(plannedId, PaymentStatus.PENDING)),
        )
        assertEquals(
            UnconfirmedStabilitySend.Sent(plannedId),
            resolvePlanned(keysend(plannedId, PaymentStatus.SUCCEEDED)),
        )
        assertEquals(
            UnconfirmedStabilitySend.NotSent("send_failed", plannedId),
            resolvePlanned(keysend(plannedId, PaymentStatus.FAILED)),
        )
    }

    @Test
    fun plannedIdUnknownToTheNodeWaitsThenCountsAsNeverSent() {
        assertEquals(UnconfirmedStabilitySend.Wait, resolvePlanned(null, now = createdAt + 120))
        assertEquals(
            UnconfirmedStabilitySend.NotSent("send_never_left_device"),
            resolvePlanned(null, now = createdAt + 121),
        )
    }

    @Test
    fun aPlannedKeysendStillPendingAfterTheTimeoutKeepsBlocking() {
        assertEquals(
            UnconfirmedStabilitySend.Wait,
            resolvePlanned(keysend(plannedId, PaymentStatus.PENDING), now = createdAt + 121),
        )
    }

    @Test
    fun olderMarkerIsNotHeldByAPendingKeysendThatIsAlreadyBooked() {
        // A trade fee of the same amount still in flight does not hold up the settlement.
        assertEquals(
            UnconfirmedStabilitySend.Sent(plannedId),
            resolveOlder(
                keysend(otherId, PaymentStatus.PENDING),
                keysend(plannedId, PaymentStatus.SUCCEEDED),
                booked = setOf(otherId),
            ),
        )
        // Unbooked, the pending one could be the settlement: keep blocking.
        assertEquals(
            UnconfirmedStabilitySend.Wait,
            resolveOlder(
                keysend(otherId, PaymentStatus.PENDING),
                keysend(plannedId, PaymentStatus.SUCCEEDED),
            ),
        )
    }

    @Test
    fun olderMarkerWaitsWhileASameAmountKeysendIsPending() {
        // An ordinary keysend of the same amount, already booked, and the settlement in flight.
        val outcome =
            resolveOlder(
                keysend(otherId, PaymentStatus.SUCCEEDED),
                keysend(plannedId, PaymentStatus.PENDING),
                booked = setOf(otherId),
            )
        assertEquals(UnconfirmedStabilitySend.Wait, outcome)
    }

    @Test
    fun olderMarkerTakesOnlyTheOneUnbookedKeysend() {
        assertEquals(
            UnconfirmedStabilitySend.Sent(plannedId),
            resolveOlder(
                keysend(otherId, PaymentStatus.SUCCEEDED),
                keysend(plannedId, PaymentStatus.SUCCEEDED),
                booked = setOf(otherId),
            ),
        )
        assertEquals(
            UnconfirmedStabilitySend.Wait,
            resolveOlder(
                keysend(otherId, PaymentStatus.SUCCEEDED),
                keysend(plannedId, PaymentStatus.SUCCEEDED),
            ),
        )
        assertEquals(
            UnconfirmedStabilitySend.NotSent("send_never_left_device"),
            resolveOlder(
                keysend(otherId, PaymentStatus.SUCCEEDED),
                booked = setOf(otherId),
                now = createdAt + 121,
            ),
        )
    }
}
