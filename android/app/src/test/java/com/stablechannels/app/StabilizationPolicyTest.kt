package com.stablechannels.app

import com.stablechannels.app.models.*
import com.stablechannels.app.services.*
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class StabilizationPolicyTest {
    @Test
    fun reserveExplanationIsOnlyInOverLimitFeedback() {
        assertEquals("Maximum additional trade: $1.23", StabilizationPolicy.maximumMessage(123))
        assertEquals(
            "Maximum additional trade: $1.23\nKeeps a small BTC reserve in the channel.",
            StabilizationPolicy.limitExceededMessage(123),
        )
    }

    // Mirrored verbatim from tests/fixtures/stabilization-limits.json (Rust and Swift share these).
    @Test
    fun canonicalVectors() {
        val vectors =
            listOf(
                StabilizationSnapshot(100000L, 100000L, 0L, 0.0, 100000.0) to 9896L,
                StabilizationSnapshot(200000L, 195000L, 50000L, 50.0, 100000.0) to 14301L,
                StabilizationSnapshot(1000001L, 1000001L, 500000L, 500.0, 100000.0) to 48999L,
                StabilizationSnapshot(200000L, 195000L, 50000L, 50.0, 80000.0) to 11000L,
                StabilizationSnapshot(2050L, 2050L, 0L, 0.0, 100000.0) to 198L,
                StabilizationSnapshot(5000L, 5000L, 0L, 0.0, 100000.0) to 490L,
                StabilizationSnapshot(51L, 51L, 0L, 0.0, 100000.0) to 0L,
                StabilizationSnapshot(100000L, 100000L, 99000L, 99.0, 100000.0) to 0L,
                StabilizationSnapshot(51984L, 51984L, 39810L, 25.407, 63304.4) to 734L,
                StabilizationSnapshot(51984L, 51984L, 39810L, 25.407, 63321.94) to 734L,
                StabilizationSnapshot(51984L, 51984L, 39810L, 25.407, 63425.91) to 736L,
                StabilizationSnapshot(150000L, 150000L, 100000L, 100.0, 100000.0) to 4845L,
            )
        for ((snapshot, maximum) in vectors) {
            assertEquals(snapshot.toString(), maximum, snapshot.maxOrderCents())
            if (maximum > 0) assertTrue(snapshot.accepts(maximum))
            assertFalse(snapshot.accepts(maximum + 1))
            fun prepare(cents: Long): PreparedTrade? {
                val amount = cents / 100.0
                val fee = amount * 0.01
                val sc =
                    StableChannel(
                        channelId = "ab".repeat(32),
                        userChannelId = "7",
                        expectedUSD = USD(snapshot.expectedUsd),
                        stableReceiverBTC = Bitcoin(snapshot.receiverSats),
                        backingSats = snapshot.backingSats,
                    )
                return TradeProtocol.prepare(
                    sc,
                    snapshot.spendableSats,
                    "sell",
                    amount,
                    (amount - fee) / snapshot.price,
                    fee,
                    snapshot.expectedUsd + (amount - fee),
                    snapshot.price,
                )
            }
            if (maximum > 0) assertNotNull(snapshot.toString(), prepare(maximum))
            val above =
                try {
                    prepare(maximum + 1)
                } catch (_: TradeValidationException) {
                    null
                }
            assertNull(snapshot.toString(), above)
        }
    }

    @Test
    fun integerBoundaryAndSmallBalances() {
        assertEquals(990_000L, StabilizationPolicy.backingCap(1_000_001))
        assertEquals(99_000L, StabilizationPolicy.backingCap(100_000))
        assertEquals(4_950L, StabilizationPolicy.backingCap(5_000))
        assertEquals(1_979L, StabilizationPolicy.backingCap(1_999))
        assertEquals(0L, StabilizationPolicy.backingCap(0))
        assertNull(StabilizationPolicy.backingCap(-1))
        assertNull(StabilizationPolicy.clientLimit(51))
        assertEquals(1L, StabilizationPolicy.clientLimit(52))
        assertTrue(StabilizationPolicy.backingCap(Long.MAX_VALUE)!! < Long.MAX_VALUE)
    }

    @Test
    fun lspSideMustBeTenPercentOfTheUsdBalance() {
        // $10.00 on the LSP's side at $100,000 backs a USD balance of $100.00 and no more.
        assertTrue(StabilizationPolicy.lspBacks(10_000, 100.0, 100_000.0))
        assertFalse(StabilizationPolicy.lspBacks(9_999, 100.0, 100_000.0))
        assertFalse(StabilizationPolicy.lspBacks(10_000, 100.01, 100_000.0))
        assertFalse(StabilizationPolicy.lspBacks(0, 0.01, 100_000.0))
    }

    @Test
    fun emptyLspSideAllowsNoStabilization() {
        // A channel the user funded: all 100,000 sats on the user's side, none on the LSP's.
        val snapshot = StabilizationSnapshot(100_000, 100_000, 0, 0.0, 100_000.0, lspSats = 0)
        val limit = snapshot.sellLimit()
        assertEquals(SellLimit(0, lspLimited = true), limit)
        assertTrue(limit.waitingForLsp)
        assertFalse(snapshot.accepts(100))
    }

    @Test
    fun lspSideCapsTheUsdBalanceTheTradeGives() {
        // $2.00 on the LSP's side allows a USD balance of $20.00.
        val snapshot = StabilizationSnapshot(100_000, 100_000, 0, 0.0, 100_000.0, lspSats = 2_000)
        val limit = snapshot.sellLimit()
        assertTrue(limit.lspLimited)
        assertFalse(limit.waitingForLsp)
        assertTrue("max ${limit.maxCents}", limit.maxCents in 2_000..2_030)
        assertTrue(snapshot.accepts(limit.maxCents))
        assertFalse(snapshot.accepts(limit.maxCents + 10))

        // USD already held counts toward the balance the LSP's side has to cover.
        val holding = snapshot.copy(backingSats = 15_000, expectedUsd = 15.0)
        assertTrue("max ${holding.maxOrderCents()}", holding.maxOrderCents() in 495..510)
    }

    @Test
    fun fundedLspSideLeavesTheUsualLimit() {
        val unchecked = StabilizationSnapshot(100_000, 100_000, 0, 0.0, 100_000.0)
        val funded = unchecked.copy(lspSats = 100_000)
        assertEquals(unchecked.maxOrderCents(), funded.maxOrderCents())
        assertEquals(SellLimit(unchecked.maxOrderCents(), lspLimited = false), funded.sellLimit())
        assertFalse(unchecked.sellLimit().lspLimited)
    }

    @Test
    fun overLimitFeedbackNamesWhatLimitsTheTrade() {
        assertEquals(
            "Maximum additional trade: $0.00\nLimited by the funds on the provider's side of your channel.",
            StabilizationPolicy.limitExceededMessage(0, lspLimited = true),
        )
        assertEquals(StabilizationPolicy.RESERVE_NOTE, StabilizationPolicy.limitNote(false))
    }

    @Test
    fun changedSnapshotRejectsOldMaximum() {
        val initial = StabilizationSnapshot(200_000, 195_000, 50_000, 50.0, 100_000.0)
        assertFalse(initial.copy(spendableSats = 180_000).accepts(initial.maxOrderCents()))
    }

    @Test
    fun directPrepareCannotBypassLimitAndReductionsStayAllowed() {
        val sc =
            StableChannel(
                channelId = "ab".repeat(32),
                userChannelId = "7",
                expectedUSD = USD(99.0),
                stableReceiverBTC = Bitcoin(100_000),
                backingSats = 99_000,
            )
        assertThrows(TradeValidationException::class.java) {
            TradeProtocol.prepare(sc, 100_000, "sell", 0.5, 0.00000495, 0.005, 99.495, 100_000.0)
        }
        assertNotNull(
            TradeProtocol.prepare(sc, 100_000, "buy", 1.0, 0.0000099, 0.01, 98.0, 100_000.0)
        )
        assertNotNull(
            TradeProtocol.prepare(sc, 100_000, "buy", 99.0, 0.0009801, 0.99, 0.0, 100_000.0)
        )
    }
}
