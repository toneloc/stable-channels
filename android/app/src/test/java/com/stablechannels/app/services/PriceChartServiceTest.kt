package com.stablechannels.app.services

import kotlinx.coroutines.runBlocking
import okhttp3.OkHttpClient
import okhttp3.Protocol
import okhttp3.Response
import okhttp3.ResponseBody.Companion.toResponseBody
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], manifest = Config.NONE)
class PriceChartServiceTest {
    private val firstHour = 1_800_000_000L
    private val nextHour = firstHour + 3600

    private fun service(vararg responses: String): PriceChartService {
        val bodies = responses.iterator()
        val client =
            OkHttpClient.Builder()
                .addInterceptor { chain ->
                    Response.Builder()
                        .request(chain.request())
                        .protocol(Protocol.HTTP_1_1)
                        .code(200)
                        .message("OK")
                        .body(bodies.next().toResponseBody())
                        .build()
                }
                .build()
        return PriceChartService(client)
    }

    private fun row(timestamp: Long, close: Long): String =
        """[$timestamp,"100000","110000","90000","$close","100000","1",1]"""

    private fun reply(vararg candles: String, pair: String = "XXBTZUSD"): String =
        """{"error":[],"result":{"$pair":[${candles.joinToString(",")}],"last":$nextHour}}"""

    @Test
    fun doesNotBackfillAnHourlyCloseUntilItIsCommitted() = runBlocking {
        val prices =
            service(
                reply(row(firstHour, 100_000), row(nextHour, 102_000)),
                reply(row(nextHour, 104_000), row(nextHour + 3600, 105_000)),
            )
        assertEquals(listOf(firstHour to 100_000.0), prices.fetchKrakenHourlyOHLC())
        assertEquals(listOf(nextHour to 104_000.0), prices.fetchKrakenHourlyOHLC(nextHour))
    }

    @Test
    fun currentOnlyResponseIsAnEmptySuccessEvenWithSince() = runBlocking {
        val prices = service(reply(row(nextHour, 102_000), pair = "XBTUSD"))
        assertEquals(emptyList<Pair<Long, Double>>(), prices.fetchKrakenHourlyOHLC(nextHour))
    }

    @Test
    fun malformedCurrentRowDoesNotDiscardTheLastCommittedCandle() = runBlocking {
        val prices = service(reply(row(firstHour, 100_000), "null"))
        assertEquals(listOf(firstHour to 100_000.0), prices.fetchKrakenHourlyOHLC())
    }

    @Test
    fun distinguishesEmptyHistoryFromAnApiError() = runBlocking {
        val prices = service(reply(), """{"error":["EGeneral:temporary"]}""")
        assertEquals(emptyList<Pair<Long, Double>>(), prices.fetchKrakenHourlyOHLC())
        assertNull(prices.fetchKrakenHourlyOHLC())
    }
}
