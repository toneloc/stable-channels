package com.stablechannels.app

import com.stablechannels.app.domain.stability.StabilityAllocation
import com.stablechannels.app.models.Bitcoin
import com.stablechannels.app.models.StableChannel
import com.stablechannels.app.models.USD
import com.stablechannels.app.services.BuyAmountPolicy
import com.stablechannels.app.services.PreparedTrade
import com.stablechannels.app.services.TradeProtocol
import com.stablechannels.app.services.TradeValidationException
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class TradeProtocolTest {
    private val identifier = "ab".repeat(32)

    private fun channel(expectedUsd: Double, backingSats: Long, receiverSats: Long = 100_000) =
        StableChannel(
            channelId = identifier,
            userChannelId = "7",
            expectedUSD = USD(expectedUsd),
            stableReceiverBTC = Bitcoin(receiverSats),
            backingSats = backingSats,
        )

    @Test
    fun requestHashUsesForwardLowercaseSha256OfExactBytes() {
        val payload = "{\"type\":\"TRADE_V1\",\"user_channel_id\":\"7\",\"expected_usd\":25.0}"
        assertEquals(
            "c07dcdff3aae2fc7ebd4fb19a7f1cd60b8e61c94a89acd35c5c600935d671602",
            TradeProtocol.requestHash(payload.toByteArray()),
        )
    }

    @Test
    fun feeVectorsMatchRustWholeSatTruncation() {
        assertEquals(500_000L, TradeProtocol.expectedTradeFeeMsat(50.0, 99.5, 100_000.0))
        assertEquals(500_000L, TradeProtocol.expectedTradeFeeMsat(100.0, 50.0, 100_000.0))
        assertEquals(1_000L, TradeProtocol.expectedTradeFeeMsat(1.0, 0.0, 1_000_000.0))
        assertEquals(1L, TradeProtocol.expectedTradeFeeMsat(1.0, 0.1, 1_000_000.0))
        assertEquals(0.0, StabilityAllocation.normalizeExpectedUsd(0.009), 0.0)
        assertEquals(1L, TradeProtocol.expectedTradeFeeMsat(0.0, 0.0, 100_000.0))
    }

    @Test
    fun preparedTradeContainsCorrelationQuoteTimestampAndStoredAllocation() {
        val sc = channel(expectedUsd = 50.0, backingSats = 55_000)
        val prepared =
            TradeProtocol.prepare(
                spendableSats = 100_000,
                sc = sc,
                action = "sell",
                amountUsd = 10.0,
                amountBtc = 0.000099,
                feeUsd = 0.1,
                newExpectedUsd = 59.9,
                quotePrice = 100_000.0,
                now = 1_786_310_000L,
                tradeId = identifier,
            )
        assertNotNull(prepared)
        prepared!!
        val payload = JSONObject(prepared.requestPayload)
        assertEquals("TRADE_V1", payload.getString("type"))
        assertEquals(identifier, payload.getString("channel_id"))
        assertEquals("7", payload.getString("user_channel_id"))
        assertEquals(identifier, payload.getString("trade_id"))
        assertEquals(100_000.0, payload.getDouble("quote_price"), 0.0)
        assertEquals(1_786_310_000L, payload.getLong("ts"))
        assertEquals(99_000L, prepared.feeMsat)
        assertEquals(64, prepared.requestHash.length)
        assertTrue(prepared.newBackingSats <= 100_000L - prepared.feeMsat / 1000L)
    }

    /** Buys back the most the Convert screen offers on an $81.026 position. */
    private fun buyMaximum(backingSats: Long): PreparedTrade? {
        val sc = channel(expectedUsd = 81.026, backingSats = backingSats)
        val amount = BuyAmountPolicy.maximumUsd(sc.expectedUSD.amount)
        return TradeProtocol.prepare(
            sc = sc,
            spendableSats = 100_000,
            action = "buy",
            amountUsd = amount,
            amountBtc = (amount - amount * 0.01) / 100_000.0,
            feeUsd = amount * 0.01,
            newExpectedUsd = sc.expectedUSD.amount - amount,
            quotePrice = 100_000.0,
        )
    }

    @Test
    fun flooredBuyMaximumStillExitsFractionalCentBalance() {
        val prepared = buyMaximum(backingSats = 81_026)
        assertNotNull(prepared)
        assertEquals(0.0, prepared!!.newExpectedUsd, 0.0)
        assertEquals(0L, prepared.newBackingSats)
    }

    @Test
    fun flooredBuyMaximumDoesNotBypassFullExitDriftCheck() {
        assertNull(buyMaximum(backingSats = 90_000))
    }

    @Test
    fun aFeeIsOnlyWorkedOutFromRealAmounts() {
        for (bad in listOf(-1.0, Double.NaN, Double.POSITIVE_INFINITY)) {
            assertNull("from $bad", TradeProtocol.expectedTradeFeeMsat(bad, 10.0, 100_000.0))
            assertNull("to $bad", TradeProtocol.expectedTradeFeeMsat(10.0, bad, 100_000.0))
            assertNull("price $bad", TradeProtocol.expectedTradeFeeMsat(10.0, 20.0, bad))
        }
        assertNull("price 0", TradeProtocol.expectedTradeFeeMsat(10.0, 20.0, 0.0))
        assertNull("too many msats", TradeProtocol.expectedTradeFeeMsat(0.0, 1.0, 1e-12))
    }

    /** $10 more on a $50 position backed by 50,000 of [receiver] sats. */
    private fun sell(receiver: Long = 100_000, spendable: Long = receiver, amount: Double = 10.0) =
        TradeProtocol.prepare(
            sc = channel(expectedUsd = 50.0, backingSats = 50_000, receiverSats = receiver),
            spendableSats = spendable,
            action = "sell",
            amountUsd = amount,
            amountBtc = amount * 0.99 / 100_000.0,
            feeUsd = amount * 0.01,
            newExpectedUsd = 50.0 + amount * 0.99,
            quotePrice = 100_000.0,
        )

    @Test
    fun aSaleThatLeavesNoReserveNamesTheMostThatFits() {
        assertEquals(59_900L, sell()!!.newBackingSats)
        val refused = listOf({ sell(spendable = 60_000) }, { sell(spendable = 50) })
        for (sale in refused) {
            val error = assertThrows(TradeValidationException::class.java) { sale() }
            assertTrue(error.message!!.startsWith("Maximum additional trade: $"))
        }
    }
}
