package com.stablechannels.app.domain.history

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class HistoryStatusTest {
    @Test
    fun `every stored conversion status has its words and tone`() {
        val completed = HistoryStatus("Completed", HistoryStatus.Tone.DONE)
        val pending = HistoryStatus("Pending", HistoryStatus.Tone.WAITING)
        val failed = HistoryStatus("Failed", HistoryStatus.Tone.FAILED)
        val expected =
            mapOf(
                "accepted" to completed,
                "completed" to completed,
                "pending" to pending,
                "prepared" to pending,
                "sent" to pending,
                "fee_paid" to HistoryStatus("Awaiting result", HistoryStatus.Tone.WAITING),
                "uncertain" to HistoryStatus("Result delayed", HistoryStatus.Tone.WAITING),
                "failed" to failed,
                "rejected" to failed,
                "send_failed" to failed,
            )
        expected.forEach { (stored, status) ->
            assertEquals(stored, status, trade(status = stored).historyStatus)
        }
    }

    @Test
    fun `every stored payment status has its words and tone`() {
        assertEquals(HistoryStatus.COMPLETED, payment(status = "completed").historyStatus(null))
        assertEquals(HistoryStatus.PENDING, payment(status = "pending").historyStatus(null))
        assertEquals(HistoryStatus.FAILED, payment(status = "failed").historyStatus(null))
    }

    @Test
    fun `an unknown status shows as stored`() {
        val unknown = HistoryStatus("New", HistoryStatus.Tone.UNKNOWN)
        assertEquals(unknown, payment(status = "new").historyStatus(null))
        assertEquals(unknown, trade(status = "new").historyStatus)
        assertEquals("", payment(status = "").historyStatus(null).label)
    }

    @Test
    fun `a payment that counts its confirmations shows the count`() {
        val row = payment(type = "onchain", status = "pending")
        val waiting = ConfirmationProgress(2, isComplete = false, label = "2 of 3 confirmations")
        val done = ConfirmationProgress(3, isComplete = true, label = "Confirmed")

        assertEquals(
            HistoryStatus("2 of 3 confirmations", HistoryStatus.Tone.CONFIRMING),
            row.historyStatus(waiting),
        )
        assertEquals(
            HistoryStatus("Confirmed", HistoryStatus.Tone.DONE),
            row.historyStatus(done),
        )
    }

    @Test
    fun `a deposit without a confirmation yet is waiting`() {
        val none = ConfirmationProgress(0, isComplete = false, label = "0 of 3 confirmations")
        assertEquals(
            HistoryStatus.Tone.WAITING,
            payment(type = "onchain", status = "pending").historyStatus(none).tone,
        )
    }

    @Test
    fun `only an onchain payment with something to count shows confirmations`() {
        assertTrue(payment(type = "onchain", status = "pending").showsConfirmations)
        assertTrue(payment(type = "splice_in", confirmations = 1).showsConfirmations)
        assertFalse(payment(type = "onchain").showsConfirmations)
        assertFalse(payment(type = "splice_out", status = "failed").showsConfirmations)
        assertFalse(payment(type = "lightning", status = "pending").showsConfirmations)
        assertFalse(payment(type = "lightning", confirmations = 1).showsConfirmations)
    }
}
