package com.stablechannels.app.domain.trade

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

/** At this price one dollar is 1,000 sats. */
private const val PRICE = 100_000.0

class TradeBackingTest {
    private val notReal = listOf(-1.0, Double.NaN, Double.POSITIVE_INFINITY)

    /** A trade that started from $100 / 100,000 sats and prepared [newBacking]. */
    private fun accepted(
        newBacking: Long,
        currentBacking: Long,
        oldBacking: Long? = 100_000,
        oldExpected: Double? = 100.0,
        currentExpected: Double = 100.0,
    ) =
        TradeBacking.acceptedTradeBacking(
            newBackingSats = newBacking,
            oldBackingSats = oldBacking,
            currentBackingSats = currentBacking,
            oldExpectedUsd = oldExpected,
            currentExpectedUsd = currentExpected,
        )

    private fun trade(
        receiver: Long,
        backing: Long,
        from: Double,
        to: Double,
        price: Double = PRICE,
    ) = TradeBacking.tradeBackingAfterDelta(receiver, backing, from, to, price)

    private fun sync(
        receiver: Long,
        backing: Long,
        from: Double,
        to: Double,
        price: Double = PRICE,
    ) = TradeBacking.syncBackingAfterDelta(receiver, backing, from, to, price)

    @Test
    fun acceptedTradeBackingAppliesTheTradeToTheCurrentBacking() {
        // Buy $10 of $100 at $100k: 100,000 -> 90,000 sats. A 20,000-sat stability payment
        // made while the result was in flight stays paid.
        assertEquals(70_000L, accepted(90_000, 80_000))
        // Nothing moved in flight: the prepared value.
        assertEquals(90_000L, accepted(90_000, 100_000))
        // A 22,500-sat credit from the LSP in flight stays credited.
        assertEquals(112_500L, accepted(90_000, 122_500))
    }

    @Test
    fun acceptedTradeBackingKeepsThePreparedValueWhereARebaseCannotApply() {
        // A full exit stays at 0, even if a credit landed in flight.
        assertEquals(0L, accepted(0, 105_000))
        // A trade recorded before old_backing_sats or old_expected_usd existed.
        assertEquals(90_000L, accepted(90_000, 80_000, oldBacking = null))
        assertEquals(90_000L, accepted(90_000, 80_000, oldExpected = null))
        // In-flight payments used up the whole new position: zero backing would stop stability.
        assertEquals(10_000L, accepted(10_000, 85_000))
        // ...including when the rebase lands exactly on 0.
        assertEquals(90_000L, accepted(90_000, 10_000))
    }

    @Test
    fun acceptedTradeBackingRebasesOnlyOntoTheTargetTheTradeStartedFrom() {
        // A send moved the target to $50 with the backing: the prepared value is kept.
        assertEquals(90_000L, accepted(90_000, 50_000, currentExpected = 50.0))
        // A difference within the tolerance is the same target.
        val tolerance = TradeBacking.EXPECTED_USD_TOLERANCE
        assertEquals(70_000L, accepted(90_000, 80_000, currentExpected = 100.0 + tolerance / 2))
        assertEquals(90_000L, accepted(90_000, 80_000, currentExpected = 100.0 + tolerance * 2))
    }

    @Test
    fun aTradeMovesTheBackingByTheChangeInTheTarget() {
        assertEquals(20_000L, trade(100_000, 10_000, 10.0, 20.0))
        assertEquals(5_000L, trade(100_000, 10_000, 10.0, 5.0))
        // Drift that has not settled yet stays with the position.
        assertEquals(20_500L, trade(100_000, 10_500, 10.0, 20.0))
        assertEquals(5_500L, trade(100_000, 10_500, 10.0, 5.0))
    }

    @Test
    fun aTradeIsRefusedWhenTheBalanceCannotHoldIt() {
        assertNull("target above the balance", trade(10_000, 0, 0.0, 10.01))
        assertNull("backing above the balance", trade(20_000, 15_000, 10.0, 20.0))
        assertNull("backing below zero", trade(100_000, 1_000, 10.0, 5.0))
        assertNull("no backing left for a target", trade(100_000, 5_000, 10.0, 5.0))
        assertNull("the sum wraps", trade(Long.MAX_VALUE, Long.MAX_VALUE, 0.0, 10.0))
        assertNull("more dollars than sats can hold", trade(100_000, 10_000, 1e30, 10.0))
    }

    @Test
    fun aFullExitNeedsASettledPosition() {
        assertEquals(0L, trade(100_000, 10_000, 10.0, 0.0))
        // Under a cent is no target at all.
        assertEquals(0L, trade(100_000, 10_000, 10.0, 0.009))
        assertNull("a dollar of drift is still owed", trade(100_000, 11_000, 10.0, 0.0))
        assertNull("the LSP still owes a dollar", trade(100_000, 9_000, 10.0, 0.0))
    }

    @Test
    fun aFirstPositionTakesTheLastPartOfACent() {
        // $10 of $10.005: the 5 sats left are worth less than a cent, so they back it too.
        assertEquals(10_005L, trade(10_005, 0, 0.0, 10.0))
        // Two cents of BTC stay BTC.
        assertEquals(10_000L, trade(10_020, 0, 0.0, 10.0))
        // An open position, or backing already there, never picks up the rest.
        assertEquals(10_000L, trade(10_005, 5_000, 5.0, 10.0))
        assertEquals(10_001L, trade(10_005, 1, 0.0, 10.0))
    }

    @Test
    fun aCorrectionThatFitsMovesTheBackingLikeATrade() {
        assertEquals(20_500L, sync(100_000, 10_500, 10.0, 20.0))
        assertEquals(5_500L, sync(100_000, 10_500, 10.0, 5.0))
    }

    @Test
    fun aCorrectionThatDoesNotFitStopsAtTheBalance() {
        assertEquals("raised past the balance", 15_000L, sync(15_000, 10_000, 10.0, 20.0))
        assertEquals("backing was above the balance", 8_000L, sync(8_000, 10_000, 10.0, 20.0))
        assertEquals("lowered, still above it", 8_000L, sync(8_000, 20_000, 20.0, 15.0))
        assertNull("nothing left to back the target", sync(100_000, 1_000, 10.0, 5.0))
    }

    @Test
    fun amountsThatAreNotRealAreRefused() {
        for (change in listOf(::trade, ::sync)) {
            assertNull(change(-1, 10_000, 10.0, 20.0, PRICE))
            assertNull(change(100_000, -1, 10.0, 20.0, PRICE))
            for (bad in notReal) {
                assertNull("from $bad", change(100_000, 10_000, bad, 20.0, PRICE))
                assertNull("to $bad", change(100_000, 10_000, 10.0, bad, PRICE))
                assertNull("price $bad", change(100_000, 10_000, 10.0, 20.0, bad))
            }
            assertNull("price 0", change(100_000, 10_000, 10.0, 20.0, 0.0))
        }
        assertNull("the caller settles a zero target", sync(100_000, 10_000, 10.0, 0.0))
        assertNull("current target too large", sync(100_000, 10_000, 1e30, 20.0))
        assertNull("new target too large", sync(100_000, 10_000, 10.0, 1e30))
    }
}
