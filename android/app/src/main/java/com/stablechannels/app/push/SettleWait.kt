package com.stablechannels.app.push

import org.lightningdevkit.ldknode.LightningBalance

/**
 * Before a background run stops its node, wait for the run's payments to be settled off the LSP
 * channel.
 *
 * A payment is not finished when LDK reports it sent or received: the HTLC stays in the channel
 * until both sides exchange one more round of commitment updates. Stopping the node before that
 * leaves the HTLC unsettled until the phone next connects, and if that is past the HTLC's expiry
 * (about a day) the LSP force-closes the channel to claim it on-chain. On 2026-12-12 that closed a
 * channel over a 541-sat stability payment: the service sent the keysend and stopped its node a
 * second later.
 */
object SettleWait {
    /** Longest wait for HTLCs to clear. Kept well inside the run's CPU hold. */
    const val MAX_WAIT_MS = 20_000L
    const val POLL_MS = 250L
    /**
     * After the HTLCs clear on our side, time for our last revoke_and_ack to reach the LSP: our
     * balances clear when we receive the LSP's commitment, one message before the LSP has ours.
     */
    const val GRACE_MS = 2_000L

    sealed class Outcome {
        abstract val waitedMs: Long

        data class Settled(override val waitedMs: Long) : Outcome()

        /** [unsettledMsat] is the last successful read, or null if no read succeeded. */
        data class TimedOut(override val waitedMs: Long, val unsettledMsat: Long?) : Outcome()
    }

    /** Msat still held in HTLCs on open channels with [peer], in either direction. */
    fun unsettledMsat(balances: List<LightningBalance>, peer: String): Long =
        balances
            .filterIsInstance<LightningBalance.ClaimableOnChannelClose>()
            .filter { it.counterpartyNodeId == peer }
            .sumOf {
                (it.outboundPaymentHtlcRoundedMsat +
                        it.outboundForwardedHtlcRoundedMsat +
                        it.inboundClaimingHtlcRoundedMsat +
                        it.inboundHtlcRoundedMsat)
                    .toLong()
            }

    /**
     * Poll [unsettled] until it reads 0, then hold for [graceMs]; give up after [maxWaitMs]. A
     * failed read counts as unsettled. Never waits past [maxWaitMs] in total.
     */
    fun await(
        unsettled: () -> Long,
        nowMs: () -> Long = System::currentTimeMillis,
        sleep: (Long) -> Unit = Thread::sleep,
        maxWaitMs: Long = MAX_WAIT_MS,
        pollMs: Long = POLL_MS,
        graceMs: Long = GRACE_MS,
    ): Outcome {
        val start = nowMs()
        val deadline = start + maxWaitMs
        var lastRead: Long? = null
        while (true) {
            val read =
                try {
                    unsettled()
                } catch (e: Exception) {
                    null
                }
            if (read != null) lastRead = read
            if (read == 0L) {
                val graceLeft = minOf(graceMs, deadline - nowMs())
                if (graceLeft > 0) sleep(graceLeft)
                return Outcome.Settled(nowMs() - start)
            }
            val left = deadline - nowMs()
            if (left <= 0) return Outcome.TimedOut(nowMs() - start, lastRead)
            sleep(minOf(pollMs, left))
        }
    }
}
