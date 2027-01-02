package com.stablechannels.app.domain.history

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class PaymentValueTest {
    private val onchainTypes = listOf("onchain", "splice_in", "splice_out", "channel_close")
    private val badPrices =
        listOf(0.0, -1.0, Double.NaN, Double.POSITIVE_INFINITY, Double.NEGATIVE_INFINITY)

    @Test
    fun `the types that settle onchain`() {
        onchainTypes.forEach { assertTrue(it, payment(type = it).isOnchain) }
        listOf("lightning", "bolt12", "stability", "new", "").forEach {
            assertFalse(it, payment(type = it).isOnchain)
        }
    }

    @Test
    fun `a stored dollar value wins over every price even when it is zero`() {
        listOf("lightning", "onchain").forEach { type ->
            val zero = payment(type = type, sats = 100_000, amountUSD = 0.0, btcPrice = 50_000.0)
            assertEquals(0.0, zero.displayUsd(90_000.0)!!, 0.0)
        }
    }

    @Test
    fun `a payment without a dollar value uses its own price then the current one`() {
        (onchainTypes + listOf("lightning", "bolt12", "stability")).forEach { type ->
            val priced = payment(type = type, sats = 100_000, btcPrice = 50_000.0)
            val unpriced = payment(type = type, sats = 100_000)
            assertEquals(type, 50.0, priced.displayUsd(90_000.0)!!, 0.001)
            assertEquals(type, 90.0, unpriced.displayUsd(90_000.0)!!, 0.001)
        }
    }

    @Test
    fun `a price that cannot be real is not used`() {
        badPrices.forEach { bad ->
            val badlyPriced = payment(type = "onchain", sats = 100_000, btcPrice = bad)
            assertEquals("$bad", 90.0, badlyPriced.displayUsd(90_000.0)!!, 0.001)
            assertNull("$bad", badlyPriced.displayUsd(bad))
        }
    }

    @Test
    fun `a stored dollar value that is not a number is not shown`() {
        listOf(Double.NaN, Double.POSITIVE_INFINITY).forEach { bad ->
            val row = payment(type = "onchain", sats = 100_000, amountUSD = bad)
            assertEquals("$bad", 90.0, row.displayUsd(90_000.0)!!, 0.001)
        }
    }
}
