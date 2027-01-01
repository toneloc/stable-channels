package com.stablechannels.app.services

import org.junit.Assert.assertEquals
import org.junit.Test

/** The backing a SYNC leaves, with the same numbers as the iOS tests. */
class SyncBackingTest {
    private fun backing(
        target: Double,
        held: Long,
        newTarget: Double,
        lspBacking: Long,
        receiver: Long = 100_000,
        price: Double = 100_000.0,
        waitingSend: Boolean = false,
    ): Long? {
        val sync = TradeControlMessage.Sync("chan", "7", newTarget, lspBacking, 1, null)
        return SyncBacking.afterUncorrelatedSync(receiver, held, target, sync, price, waitingSend)
    }

    /**
     * The LSP booked 50,000 sats that left at $100,000. At today's price alone the wallet would
     * keep 54,545 after a rise and 44,444 after a fall.
     */
    @Test
    fun aSyncForAWaitingSendKeepsTheLspsBacking() {
        fun afterRise(target: Double, held: Long, waitingSend: Boolean) =
            backing(target, held, 50.0, 50_000, 110_000, 110_000.0, waitingSend)
        assertEquals(50_000L, afterRise(100.0, 100_000, true))
        assertEquals(54_545L, afterRise(100.0, 100_000, false))
        // After a repair at $110,000 the SYNC raises the target: still the LSP's backing.
        assertEquals(50_000L, afterRise(45.0, 50_000, true))
        assertEquals(54_545L, afterRise(45.0, 50_000, false))

        fun afterFall(waitingSend: Boolean) =
            backing(100.0, 100_000, 50.0, 50_000, 50_000, 90_000.0, waitingSend)
        assertEquals(50_000L, afterFall(true))
        assertEquals(44_444L, afterFall(false))
    }

    /** $50 is 50,000 sats at this price. Backing above that is owed to the LSP. */
    @Test
    fun aZeroTargetSyncKeepsOnlyWhatWasAlreadyOwed() {
        fun left(target: Double, held: Long, lspBacking: Long, receiver: Long = 100_000) =
            backing(target, held, 0.0, lspBacking, receiver)
        assertEquals(0L, left(50.0, 50_000, 50_000))
        assertEquals(0L, left(50.0, 45_000, 45_000))
        // What was owed stays owed, up to what the LSP books and the channel holds (#322).
        assertEquals(5_000L, left(50.0, 55_000, 55_000))
        assertEquals(2_000L, left(50.0, 55_000, 2_000))
        assertEquals(3_000L, left(50.0, 55_000, 55_000, receiver = 3_000))
        assertEquals(0L, left(50.0, 55_000, 0))
        // The target was already zero: the leftover still settles.
        assertEquals(5_000L, left(0.0, 5_000, 5_000))
        assertEquals(0L, left(0.0, 0, 5_000))
    }

    @Test
    fun aSyncForAWaitingSendCannotAddADebt() {
        fun left(newTarget: Double, held: Long) =
            backing(50.0, held, newTarget, held, receiver = 99_000, waitingSend = true)
        assertEquals(1_000L, left(1.0, 50_000))
        assertEquals(0L, left(0.0, 50_000))
        // The 5,000 sats owed before the send stay owed after it.
        assertEquals(6_000L, left(1.0, 55_000))
    }
}
