package com.stablechannels.app.ui

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class ConfirmationLabelsTest {
    @Test
    fun `a count is shown out of its target`() {
        assertEquals("0/3", ConfirmationLabels.count(0, 3))
        assertEquals("2/3", ConfirmationLabels.count(2, 3))
        assertEquals("3/3", ConfirmationLabels.count(3, 3))
    }

    @Test
    fun `a count saved under an older, higher target is shown as the target`() {
        assertEquals("3/3", ConfirmationLabels.count(4, 3))
        assertEquals("3/3", ConfirmationLabels.count(6, 3))
    }

    @Test
    fun `an onchain payment is confirmed once it is completed at its target`() {
        assertTrue(ConfirmationLabels.isConfirmed("onchain", "completed", 3))
        assertFalse(ConfirmationLabels.isConfirmed("onchain", "pending", 2))
        assertFalse(ConfirmationLabels.isConfirmed("onchain", "completed", 2))
    }

    @Test
    fun `an onchain payment an older version left pending past the target is not confirmed yet`() {
        // That version counted to 6, so the row is still pending at 4 and Home shows it as
        // confirming. History and the details say the same until the poller completes it.
        assertFalse(ConfirmationLabels.isConfirmed("onchain", "pending", 4))
        assertEquals("3 of 3 confirmations", ConfirmationLabels.status("onchain", "pending", 4))
        assertEquals("3/3", ConfirmationLabels.details("onchain", "pending", 4))
    }

    @Test
    fun `an onchain payment an older version completed at 6 reads like a new one`() {
        assertEquals("Confirmed", ConfirmationLabels.status("onchain", "completed", 6))
        assertEquals("3 (confirmed)", ConfirmationLabels.details("onchain", "completed", 6))
        assertEquals("3 (confirmed)", ConfirmationLabels.details("onchain", "completed", 3))
    }

    @Test
    fun `an onchain payment below its target shows its progress`() {
        assertEquals("0 of 3 confirmations", ConfirmationLabels.status("onchain", "pending", 0))
        assertEquals("1 of 3 confirmations", ConfirmationLabels.status("onchain", "pending", 1))
        assertEquals("1/3", ConfirmationLabels.details("onchain", "pending", 1))
    }

    @Test
    fun `a channel close goes by its count, since it is completed before the count is full`() {
        assertFalse(ConfirmationLabels.isConfirmed("channel_close", "completed", 3))
        assertEquals(
            "3 of 6 confirmations",
            ConfirmationLabels.status("channel_close", "completed", 3),
        )
        assertEquals("3/6", ConfirmationLabels.details("channel_close", "completed", 3))
        assertTrue(ConfirmationLabels.isConfirmed("channel_close", "completed", 6))
        assertTrue(ConfirmationLabels.isConfirmed("channel_close", "pending", 6))
        assertEquals("6 (confirmed)", ConfirmationLabels.details("channel_close", "completed", 6))
    }

    @Test
    fun `a confirmed splice waits for channel lock and accounting`() {
        assertFalse(ConfirmationLabels.isConfirmed("splice_out", "pending", 0))
        assertFalse(ConfirmationLabels.isConfirmed("splice_out", "pending", 1))
        assertFalse(ConfirmationLabels.isConfirmed("splice_in", "pending", 6))
        assertEquals(
            "Waiting for channel lock",
            ConfirmationLabels.status("splice_in", "pending", 1),
        )
        assertTrue(ConfirmationLabels.isConfirmed("splice_out", "completed", 1))
        assertEquals("Confirmed", ConfirmationLabels.status("splice_in", "completed", 1))
    }
}
