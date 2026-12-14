package com.stablechannels.app.services

import com.stablechannels.app.util.Constants
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class ChannelOpenPolicyTest {
    private val ready =
        ChannelOpenInputs(
            nodeRunning = true,
            channelCount = 0,
            openInProgress = false,
            totalOnchainSats = 100_000,
            spendableOnchainSats = 100_000,
            pendingOnchainSends = 0,
            isChannelClosing = false,
            hasClosedChannelFunds = false,
            isSpliceInFlight = false,
            openInvoiceSecsLeft = 0,
        )

    private fun blocked(reason: ChannelOpenOffer.Reason) = ChannelOpenOffer.Blocked(reason)

    @Test
    fun `a confirmed balance and no channel can open one with all of it`() {
        assertEquals(ChannelOpenOffer.Available(100_000), ChannelOpenPolicy.offer(ready))
    }

    @Test
    fun `any channel, ready or still opening, means no offer`() {
        assertEquals(ChannelOpenOffer.None, ChannelOpenPolicy.offer(ready.copy(channelCount = 1)))
        assertEquals(
            ChannelOpenOffer.None,
            ChannelOpenPolicy.offer(ready.copy(openInProgress = true)),
        )
    }

    @Test
    fun `nothing on-chain means no offer`() {
        assertEquals(
            ChannelOpenOffer.None,
            ChannelOpenPolicy.offer(ready.copy(totalOnchainSats = 0, spendableOnchainSats = 0)),
        )
    }

    @Test
    fun `an unconfirmed deposit blocks the open, since the funding would spend it`() {
        assertEquals(
            blocked(ChannelOpenOffer.Reason.DEPOSIT_CONFIRMING),
            ChannelOpenPolicy.offer(ready.copy(totalOnchainSats = 150_000)),
        )
    }

    @Test
    fun `a deposit with fewer than three confirmations blocks the open, three do not`() {
        for (confirmations in 0..2) {
            assertEquals(
                "$confirmations",
                blocked(ChannelOpenOffer.Reason.DEPOSIT_CONFIRMING),
                ChannelOpenPolicy.offer(ready.copy(newestDepositConfirmations = confirmations)),
            )
        }
        for (confirmations in listOf(3, 4, 6, 500)) {
            assertEquals(
                "$confirmations",
                ChannelOpenOffer.Available(100_000),
                ChannelOpenPolicy.offer(ready.copy(newestDepositConfirmations = confirmations)),
            )
        }
        // No deposit the node lists: the balance came another way, and its own rules decide.
        assertEquals(
            ChannelOpenOffer.Available(100_000),
            ChannelOpenPolicy.offer(ready.copy(newestDepositConfirmations = null)),
        )
    }

    @Test
    fun `a balance that is too small says so before its confirmations are counted`() {
        val small = Constants.MIN_CHANNEL_OPEN_SATS - 1
        assertEquals(
            blocked(ChannelOpenOffer.Reason.BELOW_MINIMUM),
            ChannelOpenPolicy.offer(
                ready.copy(
                    totalOnchainSats = small,
                    spendableOnchainSats = small,
                    newestDepositConfirmations = 1,
                )
            ),
        )
    }

    @Test
    fun `the newest confirmed deposit decides the confirmations`() {
        // Mined in the tip's own block is one confirmation.
        assertEquals(1, ChannelOpenPolicy.newestDepositConfirmations(listOf(100), 100))
        assertEquals(3, ChannelOpenPolicy.newestDepositConfirmations(listOf(98), 100))
        // An old deposit does not make a new one count for more.
        assertEquals(2, ChannelOpenPolicy.newestDepositConfirmations(listOf(40, 99, 60), 100))
        assertNull(ChannelOpenPolicy.newestDepositConfirmations(emptyList(), 100))
        // A tip the node has not caught up to yet counts as none.
        assertEquals(0, ChannelOpenPolicy.newestDepositConfirmations(listOf(105), 100))
    }

    @Test
    fun `a balance under the minimum is blocked, the minimum itself is not`() {
        val min = Constants.MIN_CHANNEL_OPEN_SATS
        assertEquals(
            blocked(ChannelOpenOffer.Reason.BELOW_MINIMUM),
            ChannelOpenPolicy.offer(
                ready.copy(totalOnchainSats = min - 1, spendableOnchainSats = min - 1)
            ),
        )
        assertEquals(
            ChannelOpenOffer.Available(min),
            ChannelOpenPolicy.offer(ready.copy(totalOnchainSats = min, spendableOnchainSats = min)),
        )
    }

    @Test
    fun `the minimum counts what is left after the network fee`() {
        val min = Constants.MIN_CHANNEL_OPEN_SATS
        val atMinimum = ChannelOpenQuote(amountSats = min + 200, feeSats = 200)
        assertEquals(min, atMinimum.channelSats)
        assertFalse(atMinimum.belowMinimum)
        assertTrue(ChannelOpenQuote(amountSats = min + 199, feeSats = 200).belowMinimum)
    }

    @Test
    fun `a close, a move, an on-chain send or a stopped node blocks the open`() {
        val busy = blocked(ChannelOpenOffer.Reason.BUSY)
        assertEquals(busy, ChannelOpenPolicy.offer(ready.copy(nodeRunning = false)))
        assertEquals(busy, ChannelOpenPolicy.offer(ready.copy(isChannelClosing = true)))
        assertEquals(busy, ChannelOpenPolicy.offer(ready.copy(hasClosedChannelFunds = true)))
        assertEquals(busy, ChannelOpenPolicy.offer(ready.copy(isSpliceInFlight = true)))
        assertEquals(busy, ChannelOpenPolicy.offer(ready.copy(pendingOnchainSends = 1)))
    }

    @Test
    fun `an unexpired first-payment invoice blocks the open`() {
        assertEquals(
            blocked(ChannelOpenOffer.Reason.INVOICE_OPEN),
            ChannelOpenPolicy.offer(ready.copy(openInvoiceSecsLeft = 1)),
        )
    }

    @Test
    fun `a first-payment invoice counts until it expires`() {
        val created = 1_000_000L
        val expiryMs = Constants.INVOICE_EXPIRY_SECS * 1000L
        assertEquals(0L, ChannelOpenPolicy.openInvoiceSecsLeft(0L, created))
        assertEquals(
            Constants.INVOICE_EXPIRY_SECS.toLong(),
            ChannelOpenPolicy.openInvoiceSecsLeft(created, created),
        )
        assertEquals(1L, ChannelOpenPolicy.openInvoiceSecsLeft(created, created + expiryMs - 1))
        assertEquals(0L, ChannelOpenPolicy.openInvoiceSecsLeft(created, created + expiryMs))
        // A clock set back must not block forever.
        assertEquals(0L, ChannelOpenPolicy.openInvoiceSecsLeft(created, created - 1))
    }

    @Test
    fun `the wallet's record of the funding ends the wait at once`() {
        val sent = 1_000_000L
        assertEquals(
            FundingSight.SEEN,
            ChannelOpenPolicy.fundingSight(true, 0, sent, lastWalletSyncAtMs = null),
        )
        assertEquals(
            FundingSight.SEEN,
            ChannelOpenPolicy.fundingSight(true, 6, sent, lastWalletSyncAtMs = null),
        )
    }

    @Test
    fun `a confirmation alone does not show the wallet has synced past the funding`() {
        val sent = 1_000_000L
        val grace = ChannelOpenPolicy.FUNDING_SIGHT_GRACE_MS
        fun sight(confirmations: Int, lastSync: Long?) =
            ChannelOpenPolicy.fundingSight(false, confirmations, sent, lastSync)
        // The wallet still counts the coins that went into the channel.
        assertEquals(FundingSight.CONFIRMED, sight(1, null))
        assertEquals(FundingSight.CONFIRMED, sight(6, sent - 1))
        assertEquals(FundingSight.CONFIRMED, sight(6, sent + grace - 1))
        // A sync that ended well after the funding was sent has seen the coins spent, even if the
        // wallet's record of the funding cannot be read.
        assertEquals(FundingSight.SEEN, sight(1, sent + grace))
        // A confirmed funding is never given up as not sent.
        assertEquals(FundingSight.SEEN, sight(6, sent + grace * 10))
    }

    @Test
    fun `the close of an open that sent no funding is that open's and not a channel close`() {
        val started = PendingChannelOpen(startedAtMs = 1, amountSats = 100_000)
        val named = started.copy(userChannelId = "42")
        // Before the node returned its id, and after a restart that lost it.
        assertEquals(
            ClosedOpen.UNFUNDED,
            ChannelOpenPolicy.closedOpen(started, null, OpenCandidate("42")),
        )
        assertEquals(
            ClosedOpen.UNFUNDED,
            ChannelOpenPolicy.closedOpen(named, null, OpenCandidate("42")),
        )
        assertEquals(
            ClosedOpen.OTHER,
            ChannelOpenPolicy.closedOpen(named, null, OpenCandidate("7")),
        )
        assertEquals(
            ClosedOpen.OTHER,
            ChannelOpenPolicy.closedOpen(null, null, OpenCandidate("42")),
        )
    }

    @Test
    fun `the close of an open whose funding was sent is a channel close`() {
        val funded =
            PendingChannelOpen(
                startedAtMs = 1,
                amountSats = 100_000,
                userChannelId = "42",
                fundingTxid = "ab".repeat(32),
                fundedAtMs = 2,
            )
        assertEquals(
            ClosedOpen.FUNDED,
            ChannelOpenPolicy.closedOpen(funded, null, OpenCandidate("42")),
        )
        // Also when an earlier open with another id ended unfunded.
        assertEquals(
            ClosedOpen.FUNDED,
            ChannelOpenPolicy.closedOpen(funded, "7", OpenCandidate("42")),
        )
        assertEquals(
            ClosedOpen.OTHER,
            ChannelOpenPolicy.closedOpen(funded, null, OpenCandidate("7")),
        )
    }

    @Test
    fun `the close of a channel that cannot be the open's is a channel close`() {
        val started = PendingChannelOpen(startedAtMs = 1, amountSats = 100_000)
        // A channel the LSP opened for a first payment, closing while the open has no id yet.
        val jit = OpenCandidate("9", outbound = false, toLsp = true)
        assertEquals(ClosedOpen.OTHER, ChannelOpenPolicy.closedOpen(started, null, jit))
        val elsewhere = OpenCandidate("9", toLsp = false)
        assertEquals(ClosedOpen.OTHER, ChannelOpenPolicy.closedOpen(started, null, elsewhere))
        // The refused open itself was never listed, so only its peer is known.
        val refused = OpenCandidate("9", toLsp = true)
        assertEquals(ClosedOpen.UNFUNDED, ChannelOpenPolicy.closedOpen(started, null, refused))
    }

    private val unseen =
        PendingChannelOpen(
            startedAtMs = 1,
            amountSats = 100_000,
            userChannelId = "42",
            fundingTxid = "ab".repeat(32),
            fundedAtMs = 2,
            walletSynced = true,
        )

    @Test
    fun `the close of a cancelled open whose funding never reached the network records no close`() {
        val cancelled = unseen.copy(cancelRequested = true)
        val own = OpenCandidate("42", outbound = true, toLsp = true)
        assertEquals(ClosedOpen.CANCELLED, ChannelOpenPolicy.closedOpen(cancelled, null, own))
        // Delivered again after the open was cleared.
        assertEquals(ClosedOpen.UNFUNDED_AGAIN, ChannelOpenPolicy.closedOpen(null, "42", own))
        // Not asked for by the user: a close like any other, also while the funding is unseen.
        assertEquals(ClosedOpen.FUNDED, ChannelOpenPolicy.closedOpen(unseen, null, own))
        // The funding showed up between the request and the close: a real close.
        val seen = cancelled.copy(fundingSeen = true)
        assertEquals(ClosedOpen.FUNDED, ChannelOpenPolicy.closedOpen(seen, null, own))
        // Another channel's close does not end it.
        assertEquals(
            ClosedOpen.OTHER,
            ChannelOpenPolicy.closedOpen(cancelled, null, OpenCandidate("7")),
        )
    }

    @Test
    fun `an unseen funding's channel is left out of the balance only on the wallet's own answer`() {
        assertTrue(ChannelOpenPolicy.leavesOutUnseen(unseen, false))
        // The wallet could not be asked: the funding may be there, so the figure stays.
        assertFalse(ChannelOpenPolicy.leavesOutUnseen(unseen, null))
        assertFalse(ChannelOpenPolicy.leavesOutUnseen(unseen, true))
        // Not before a late enough sync has looked for the funding, and not once it was seen.
        assertFalse(ChannelOpenPolicy.leavesOutUnseen(unseen.copy(walletSynced = false), false))
        assertFalse(ChannelOpenPolicy.leavesOutUnseen(unseen.copy(fundingSeen = true), false))
        assertFalse(ChannelOpenPolicy.leavesOutUnseen(null, false))
    }

    @Test
    fun `an open can be cancelled only while its funding is nowhere to be found`() {
        fun can(
            open: PendingChannelOpen?,
            confirmations: Int = 0,
            wallet: Boolean? = false,
            servers: Boolean? = false,
        ) = ChannelOpenPolicy.canCancel(open, confirmations, wallet, servers)
        assertTrue(can(unseen))
        // The wallet or a server could not be asked: no answer is not a no.
        assertFalse(can(unseen, wallet = null))
        assertFalse(can(unseen, servers = null))
        assertFalse(can(unseen, wallet = true))
        // The server the wallet syncs from can be behind another one.
        assertFalse(can(unseen, servers = true))
        assertFalse(can(unseen, confirmations = 1))
        // Not before a late enough sync has looked for the funding, and not once it was seen.
        assertFalse(can(unseen.copy(walletSynced = false)))
        assertFalse(can(unseen.copy(fundingSeen = true)))
        // An open that sent no funding ends by itself.
        assertFalse(can(PendingChannelOpen(startedAtMs = 1, amountSats = 100_000)))
        assertFalse(can(null))
    }

    @Test
    fun `Cancel is offered while the funding is unseen, and not again once this node was asked`() {
        val unseen = PendingChannelOpen(1, 100_000, "42", "ab".repeat(32), 2, walletSynced = true)
        assertTrue(ChannelOpenPolicy.offersCancel(unseen, cancelAsked = false))
        assertFalse(ChannelOpenPolicy.offersCancel(unseen, cancelAsked = true))
        // A cancel saved by a node that no longer runs does not hide it: the open can be given
        // up again after a restart.
        assertTrue(
            ChannelOpenPolicy.offersCancel(
                unseen.copy(cancelRequested = true, cancelChannelId = "cd".repeat(32)),
                cancelAsked = false,
            )
        )
        // Nothing to give up before the funding is sent, while it may still arrive, or once seen.
        assertFalse(ChannelOpenPolicy.offersCancel(PendingChannelOpen(1, 100_000, "42"), false))
        assertFalse(ChannelOpenPolicy.offersCancel(unseen.copy(walletSynced = false), false))
        assertFalse(ChannelOpenPolicy.offersCancel(unseen.copy(fundingSeen = true), false))
    }

    @Test
    fun `a failed start drops the saved open only while no funding was sent`() {
        val unsent = PendingChannelOpen(startedAtMs = 1, amountSats = 100_000)
        assertTrue(ChannelOpenPolicy.canDropAfterFailedStart(unsent))
        assertTrue(ChannelOpenPolicy.canDropAfterFailedStart(unsent.copy(userChannelId = "42")))
        assertTrue(ChannelOpenPolicy.canDropAfterFailedStart(null))
        val sent = unsent.copy(userChannelId = "42", fundingTxid = "ab".repeat(32), fundedAtMs = 2)
        assertFalse(ChannelOpenPolicy.canDropAfterFailedStart(sent))
    }

    @Test
    fun `an unfunded open's close that is delivered again is not a channel close either`() {
        // The open is no longer saved when the event comes a second time.
        assertEquals(
            ClosedOpen.UNFUNDED_AGAIN,
            ChannelOpenPolicy.closedOpen(null, "42", OpenCandidate("42")),
        )
        // Only that exact channel: any other close is handled as a close.
        assertEquals(ClosedOpen.OTHER, ChannelOpenPolicy.closedOpen(null, "42", OpenCandidate("7")))
        // It must not end an open that started after it.
        val next = PendingChannelOpen(startedAtMs = 9, amountSats = 50_000)
        assertEquals(
            ClosedOpen.UNFUNDED_AGAIN,
            ChannelOpenPolicy.closedOpen(next, "42", OpenCandidate("42")),
        )
        assertEquals(
            ClosedOpen.UNFUNDED,
            ChannelOpenPolicy.closedOpen(next, "42", OpenCandidate("43")),
        )
        // The same open's own event, still saved, is handled as the first delivery.
        val same = next.copy(userChannelId = "42")
        assertEquals(
            ClosedOpen.UNFUNDED,
            ChannelOpenPolicy.closedOpen(same, "42", OpenCandidate("42")),
        )
    }

    @Test
    fun `a funding the wallet does not list is given up only after a late enough sync`() {
        val sent = 1_000_000L
        val grace = ChannelOpenPolicy.FUNDING_SIGHT_GRACE_MS
        fun sight(lastSync: Long?) = ChannelOpenPolicy.fundingSight(false, 0, sent, lastSync)
        assertEquals(FundingSight.WAIT, sight(null))
        // A sync from before the funding, or right after it, proves nothing.
        assertEquals(FundingSight.WAIT, sight(sent - 1))
        assertEquals(FundingSight.WAIT, sight(sent + grace - 1))
        assertEquals(FundingSight.UNSEEN, sight(sent + grace))
    }

    @Test
    fun `the funding rate is the estimate for the largest target of at most 12 blocks`() {
        val estimates = mapOf(1 to 20.0, 6 to 8.0, 12 to 3.5, 25 to 2.0, 144 to 1.2)
        assertEquals(3.5, ChannelOpenFee.fundingRateSatVb(estimates)!!, 0.0)
        assertEquals(8.0, ChannelOpenFee.fundingRateSatVb(estimates - 12)!!, 0.0)
        assertNull(ChannelOpenFee.fundingRateSatVb(mapOf(25 to 2.0, 144 to 1.2)))
        assertNull(ChannelOpenFee.fundingRateSatVb(emptyMap()))
    }

    @Test
    fun `the funding rate is never under one sat per vbyte`() {
        assertEquals(1.0, ChannelOpenFee.fundingRateSatVb(mapOf(12 to 0.4))!!, 0.0)
        assertNull(ChannelOpenFee.fundingRateSatVb(mapOf(12 to Double.NaN)))
    }

    @Test
    fun `the fee grows by one input's size for each coin`() {
        assertEquals(122L, ChannelOpenFee.fundingVbytes(1))
        assertEquals(190L, ChannelOpenFee.fundingVbytes(2))
        assertEquals(122L, ChannelOpenFee.estimateSats(1.0, 1))
        assertEquals(427L, ChannelOpenFee.estimateSats(3.5, 1))
        assertEquals(475L, ChannelOpenFee.estimateSats(2.5, 2))
    }

    @Test
    fun `a fee that is not a whole number of sats is rounded up`() {
        // 1.1 sat/vB over 122 vbytes is 134.2 sats, and 1.01 over 190 is 191.9.
        assertEquals(135L, ChannelOpenFee.estimateSats(1.1, 1))
        assertEquals(192L, ChannelOpenFee.estimateSats(1.01, 2))
    }

    @Test
    fun `the newest deposits are counted until they cover the balance`() {
        assertEquals(1, ChannelOpenFee.estimateInputs(100_000, listOf(100_000)))
        assertEquals(2, ChannelOpenFee.estimateInputs(100_000, listOf(60_000, 40_000, 500_000)))
        // Older deposits that were spent long ago do not count.
        assertEquals(1, ChannelOpenFee.estimateInputs(50_000, listOf(50_000, 70_000, 90_000)))
        assertEquals(1, ChannelOpenFee.estimateInputs(100_000, emptyList()))
    }

    @Test
    fun `a fee above two percent of the amount counts as high`() {
        assertFalse(ChannelOpenFee.isHigh(feeSats = 1_000, amountSats = 50_000))
        assertTrue(ChannelOpenFee.isHigh(feeSats = 1_001, amountSats = 50_000))
        assertTrue(ChannelOpenFee.isHigh(feeSats = 1, amountSats = 0))
        // Exactly two percent of an amount that is not a multiple of 100 is not above it.
        assertFalse(ChannelOpenFee.isHigh(feeSats = 427, amountSats = 21_350))
        assertTrue(ChannelOpenFee.isHigh(feeSats = 428, amountSats = 21_350))
        assertTrue(ChannelOpenQuote(amountSats = 50_000, feeSats = 2_000).feeHigh)
        assertFalse(ChannelOpenQuote(amountSats = 100_000, feeSats = 427).feeHigh)
    }

    @Test
    fun `displayed fee rate is never under 1 sat per vbyte`() {
        assertEquals(1L, ChannelOpenFee.displayRateSatVb(0))
        assertEquals(1L, ChannelOpenFee.displayRateSatVb(1))
        assertEquals(7L, ChannelOpenFee.displayRateSatVb(7))
    }
}
