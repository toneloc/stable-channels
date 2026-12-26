package com.stablechannels.app.services

import com.stablechannels.app.domain.PriceCandlePolicy
import com.stablechannels.app.models.DailyPriceRecord
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import java.util.TimeZone
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import okhttp3.OkHttpClient
import okhttp3.Request
import org.json.JSONArray
import org.json.JSONObject

/** Service dedicated to fetching historical Bitcoin price chart data (Kraken OHLC). */
class PriceChartService(
    private val client: OkHttpClient =
        OkHttpClient.Builder()
            .connectTimeout(15, TimeUnit.SECONDS)
            .readTimeout(15, TimeUnit.SECONDS)
            .build()
) : PriceChartFetcher {

    /**
     * Fetch hourly OHLC candles from Kraken for the last ~30 days. Returns list of
     * Pair(unix_timestamp, close_price).
     */
    override suspend fun fetchKrakenHourlyOHLC(since: Long?): List<Pair<Long, Double>>? {
        val sinceTs = since ?: (System.currentTimeMillis() / 1000 - 30 * 24 * 3600)
        val rows = fetchKrakenCandles(intervalMinutes = 60, since = sinceTs) ?: return null
        val candles = mutableListOf<Pair<Long, Double>>()
        for (i in 0 until rows.length()) {
            val candle = rows.optJSONArray(i) ?: continue
            val ts = candle.optLong(0)
            val close = candle.optString(4).toDoubleOrNull() ?: continue
            if (PriceCandlePolicy.isStorable(ts) && close > 0) candles.add(ts to close)
        }
        return candles.sortedBy { it.first }
    }

    /**
     * Fetch daily OHLC candles from Kraken (up to 720 days). Returns list of DailyPriceRecord, or
     * null on network/API error.
     */
    override suspend fun fetchKrakenDailyOHLC(since: Long?): List<DailyPriceRecord>? {
        val sinceTs = since ?: (System.currentTimeMillis() / 1000 - 720 * 24 * 3600)
        val rows = fetchKrakenCandles(intervalMinutes = 1440, since = sinceTs) ?: return null
        val fmt =
            SimpleDateFormat("yyyy-MM-dd", Locale.US).apply {
                timeZone = TimeZone.getTimeZone("UTC")
            }
        val records = mutableListOf<DailyPriceRecord>()
        for (i in 0 until rows.length()) {
            val candle = rows.optJSONArray(i) ?: continue
            val ts = candle.optLong(0)
            val open = candle.optString(1).toDoubleOrNull() ?: continue
            val high = candle.optString(2).toDoubleOrNull() ?: continue
            val low = candle.optString(3).toDoubleOrNull() ?: continue
            val close = candle.optString(4).toDoubleOrNull() ?: continue
            if (!PriceCandlePolicy.isStorable(ts)) continue
            if (!PriceCandlePolicy.isConsistentDay(open, high, low, close)) continue
            records.add(
                DailyPriceRecord(
                    date = fmt.format(Date(ts * 1000)),
                    open = open,
                    high = high,
                    low = low,
                    close = close,
                    volume = candle.optString(6).toDoubleOrNull(),
                )
            )
        }
        return records.sortedBy { it.date }
    }

    /**
     * BTC/USD candles from Kraken. Null on a network or API error, empty when the pair is missing.
     */
    private suspend fun fetchKrakenCandles(intervalMinutes: Int, since: Long): JSONArray? {
        val url =
            "https://api.kraken.com/0/public/OHLC?pair=XXBTZUSD&interval=$intervalMinutes&since=$since"
        return try {
            val request = Request.Builder().url(url).build()
            val response = withContext(Dispatchers.IO) { client.newCall(request).execute() }
            val body =
                response.use { resp ->
                    if (!resp.isSuccessful) return null
                    resp.body?.string()
                } ?: return null
            val json = JSONObject(body)
            val errors = json.optJSONArray("error")
            if (errors != null && errors.length() > 0) return null
            val result = json.optJSONObject("result") ?: return null
            result.optJSONArray("XXBTZUSD") ?: result.optJSONArray("XBTUSD") ?: JSONArray()
        } catch (_: Exception) {
            null
        }
    }

    companion object {
        val shared = PriceChartService()
    }
}
