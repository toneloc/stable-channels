package com.stablechannels.app.push

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import org.lightningdevkit.ldknode.BalanceSource
import org.lightningdevkit.ldknode.LightningBalance

class SettleWaitTest {
    private val lsp = "03" + "b".repeat(64)
    private val other = "02" + "c".repeat(64)

    private fun onClose(
        peer: String,
        outboundPayment: Long = 0,
        outboundForwarded: Long = 0,
        inboundClaiming: Long = 0,
        inboundPending: Long = 0,
    ) =
        LightningBalance.ClaimableOnChannelClose(
            "chan-$peer",
            peer,
            50_000uL,
            300uL,
            outboundPayment.toULong(),
            outboundForwarded.toULong(),
            inboundClaiming.toULong(),
            inboundPending.toULong(),
        )

    /** A fake clock: sleeping advances it, so waits finish instantly. */
    private class Clock {
        var now = 1_000_000L
        val sleeps = mutableListOf<Long>()

        fun sleep(ms: Long) {
            sleeps += ms
            now += ms
        }
    }

    @Test
    fun `sums every HTLC field on the LSP's channels only`() {
        val balances =
            listOf(
                onClose(lsp, outboundPayment = 541_000),
                onClose(lsp, inboundClaiming = 2_000, inboundPending = 3_000, outboundForwarded = 1),
                onClose(other, outboundPayment = 99_000),
                LightningBalance.ClaimableAwaitingConfirmations(
                    "closed",
                    lsp,
                    10_000uL,
                    900_000u,
                    BalanceSource.HOLDER_FORCE_CLOSED,
                ),
            )
        assertEquals(546_001L, SettleWait.unsettledMsat(balances, lsp))
        assertEquals(0L, SettleWait.unsettledMsat(listOf(onClose(lsp)), lsp))
    }

    @Test
    fun `already settled still holds the grace so our last message goes out`() {
        val clock = Clock()
        val outcome = SettleWait.await({ 0L }, clock::now, clock::sleep)
        assertEquals(SettleWait.Outcome.Settled(SettleWait.GRACE_MS), outcome)
        assertEquals(listOf(SettleWait.GRACE_MS), clock.sleeps)
    }

    @Test
    fun `waits for the HTLC to clear, then the grace`() {
        // The 2026-12-12 case: a 541-sat keysend still in the channel for the first few polls.
        val clock = Clock()
        val reads = ArrayDeque(listOf(541_000L, 541_000L, 541_000L, 0L))
        val outcome = SettleWait.await({ reads.removeFirst() }, clock::now, clock::sleep)
        assertEquals(
            SettleWait.Outcome.Settled(3 * SettleWait.POLL_MS + SettleWait.GRACE_MS),
            outcome,
        )
    }

    @Test
    fun `gives up at the cap and reports what is still unsettled`() {
        val clock = Clock()
        val outcome = SettleWait.await({ 541_000L }, clock::now, clock::sleep)
        assertEquals(SettleWait.Outcome.TimedOut(SettleWait.MAX_WAIT_MS, 541_000L), outcome)
        assertEquals(SettleWait.MAX_WAIT_MS, clock.sleeps.sum())
    }

    @Test
    fun `grace never runs past the cap`() {
        val clock = Clock()
        val reads = ArrayDeque(List(79) { 1L } + 0L) // clears at 19,750 ms
        val outcome = SettleWait.await({ reads.removeFirst() }, clock::now, clock::sleep)
        assertEquals(SettleWait.Outcome.Settled(SettleWait.MAX_WAIT_MS), outcome)
    }

    @Test
    fun `failed reads count as unsettled and keep the last good value`() {
        val clock = Clock()
        var calls = 0
        val outcome =
            SettleWait.await(
                {
                    calls++
                    if (calls == 1) 541_000L else throw IllegalStateException("node stopping")
                },
                clock::now,
                clock::sleep,
            )
        assertEquals(SettleWait.Outcome.TimedOut(SettleWait.MAX_WAIT_MS, 541_000L), outcome)

        val never = Clock()
        val unknown = SettleWait.await({ throw IllegalStateException() }, never::now, never::sleep)
        assertTrue(unknown is SettleWait.Outcome.TimedOut)
        assertEquals(null, (unknown as SettleWait.Outcome.TimedOut).unsettledMsat)
    }
}
