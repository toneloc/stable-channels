package com.stablechannels.app.services

import java.io.IOException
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
@Config(manifest = Config.NONE)
class PriceChartServiceTest {
    private val valid = 1_700_000_000L
    private var requestedInterval: String? = null

    /** Answers the hard-coded Kraken URL without a network. */
    private fun service(body: String, code: Int = 200) =
        PriceChartService(
            OkHttpClient.Builder()
                .addInterceptor { chain ->
                    requestedInterval = chain.request().url.queryParameter("interval")
                    Response.Builder()
                        .request(chain.request())
                        .protocol(Protocol.HTTP_1_1)
                        .code(code)
                        .message("")
                        .body(body.toResponseBody())
                        .build()
                }
                .build()
        )

    private fun candle(ts: String, close: String = "11") =
        """[$ts,"10","12","9","$close","10.5","3.5",7]"""

    private fun candles(vararg rows: String, pair: String = "XXBTZUSD") =
        """{"error":[],"result":{"$pair":[${rows.joinToString(",")}],"last":1}}"""

    @Test
    fun `hourly candles outside the storable range are dropped and the rest sorted`() =
        runBlocking {
            val body =
                candles(
                    candle("${valid + 3600}"),
                    candle("0"),
                    candle("9223372036854775807"),
                    candle("99999999999999999999"),
                    candle("$valid", close = "-1"),
                    candle("$valid"),
                )
            assertEquals(
                listOf(valid to 11.0, valid + 3600 to 11.0),
                service(body).fetchKrakenHourlyOHLC(1),
            )
            assertEquals("60", requestedInterval)
        }

    @Test
    fun `daily candles outside the storable range or their own range are dropped`() = runBlocking {
        val body =
            candles(
                candle("9223372036854775807"),
                candle("${valid + 86_400}", close = "13"),
                candle("$valid"),
            )
        val day = service(body).fetchKrakenDailyOHLC(1)!!.single()
        assertEquals("2023-11-14", day.date)
        assertEquals(listOf(10.0, 12.0, 9.0, 11.0), listOf(day.open, day.high, day.low, day.close))
        assertEquals(3.5, day.volume!!, 0.0)
        assertEquals("1440", requestedInterval)
    }

    @Test
    fun `the short pair name is read and a missing pair is empty`() = runBlocking {
        val short = candles(candle("$valid"), pair = "XBTUSD")
        assertEquals(listOf(valid to 11.0), service(short).fetchKrakenHourlyOHLC(1))
        assertEquals(emptyList<Any>(), service(candles(pair = "OTHER")).fetchKrakenDailyOHLC(1))
    }

    @Test
    fun `a failed request is null rather than empty`() = runBlocking {
        assertNull(service("", code = 500).fetchKrakenHourlyOHLC(1))
        assertNull(service("not json").fetchKrakenHourlyOHLC(1))
        assertNull(service("""{"error":["EGeneral"],"result":{}}""").fetchKrakenDailyOHLC(1))
        val offline =
            PriceChartService(
                OkHttpClient.Builder().addInterceptor { throw IOException("offline") }.build()
            )
        assertNull(offline.fetchKrakenDailyOHLC(1))
    }
}
