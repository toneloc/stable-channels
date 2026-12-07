package com.stablechannels.app.ui.home

import com.stablechannels.app.models.PriceRecord
import java.time.Instant
import java.time.ZoneId
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class PriceChartAlgorithmsTest {

    private fun makeRecord(timestamp: Long, price: Double): PriceRecord {
        return PriceRecord(id = timestamp, price = price, source = "test", timestamp = timestamp)
    }

    @Test
    fun testLowerBound() {
        val records =
            listOf(
                makeRecord(100, 50000.0),
                makeRecord(200, 51000.0),
                makeRecord(300, 52000.0),
                makeRecord(400, 53000.0),
                makeRecord(500, 54000.0),
            )

        assertEquals(0, PriceChartAlgorithms.lowerBound(records, 50))
        assertEquals(0, PriceChartAlgorithms.lowerBound(records, 100))
        assertEquals(1, PriceChartAlgorithms.lowerBound(records, 150))
        assertEquals(2, PriceChartAlgorithms.lowerBound(records, 300))
        assertEquals(4, PriceChartAlgorithms.lowerBound(records, 450))
        assertEquals(4, PriceChartAlgorithms.lowerBound(records, 500))
        assertEquals(5, PriceChartAlgorithms.lowerBound(records, 550))
        assertEquals(0, PriceChartAlgorithms.lowerBound(emptyList(), 100))
    }

    @Test
    fun testMinMaxPrices() {
        val records =
            listOf(
                makeRecord(100, 10000.0),
                makeRecord(200, 20000.0),
                makeRecord(300, 15000.0),
            )

        val (minP, maxP) = PriceChartAlgorithms.minMaxPrices(records)
        assertEquals(9800.0, minP, 0.001)
        assertEquals(20400.0, maxP, 0.001)
    }

    @Test
    fun testLttbDownsample() {
        val records =
            (0..99).map { i ->
                val price = if (i == 50) 99999.0 else 50000.0 + i * 10
                makeRecord(i.toLong() * 100, price)
            }

        val targetCount = 20
        val sampled = PriceChartAlgorithms.lttbDownsample(records, targetCount)
        assertEquals(targetCount, sampled.size)
        // First and last points preserved
        assertEquals(records.first().timestamp, sampled.first().timestamp)
        assertEquals(records.last().timestamp, sampled.last().timestamp)
        // Extreme peak at 50 preserved
        assertTrue("Extreme peak should be preserved by LTTB", sampled.any { it.price == 99999.0 })
    }

    @Test
    fun testLttbEdgeCases() {
        val records =
            (0..9).map { i ->
                makeRecord(i.toLong() * 100, 50000.0 + i * 100)
            }

        // targetCount >= records.size returns original
        val sameCount = PriceChartAlgorithms.lttbDownsample(records, 10)
        assertEquals(10, sameCount.size)
        val largerCount = PriceChartAlgorithms.lttbDownsample(records, 20)
        assertEquals(10, largerCount.size)

        // targetCount <= 2 returns original records per LTTB boundary guard
        val twoPoints = PriceChartAlgorithms.lttbDownsample(records, 2)
        assertEquals(records.size, twoPoints.size)

        // Preserves local valley (negative extrema)
        val valleyRecords =
            (0..99).map { i ->
                val price = if (i == 50) 1000.0 else 50000.0 + i * 10
                makeRecord(i.toLong() * 100, price)
            }
        val valleySampled = PriceChartAlgorithms.lttbDownsample(valleyRecords, 20)
        assertEquals(20, valleySampled.size)
        assertTrue(valleySampled.any { it.price == 1000.0 })

        // Monotonically increasing data preserves chronological order
        val monotonicRecords = (0..49).map { i -> makeRecord(i.toLong() * 10, i.toDouble()) }
        val monotonicSampled = PriceChartAlgorithms.lttbDownsample(monotonicRecords, 10)
        assertEquals(10, monotonicSampled.size)
        assertTrue(monotonicSampled.zipWithNext().all { it.first.timestamp < it.second.timestamp })
    }

    @Test
    fun testYtdDoesNotIncludePreviousYearWhenFallingBackToHourly() {
        val now = Instant.parse("2027-01-01T12:00:00Z")
        val start = Instant.parse("2027-01-01T00:00:00Z").epochSecond
        val daily = listOf(makeRecord(start - 86_400, 50_000.0), makeRecord(start, 60_000.0))
        val hourly =
            listOf(
                makeRecord(start - 14_400, 55_000.0),
                makeRecord(start, 60_000.0),
                makeRecord(start + 39_600, 61_000.0),
            )
        val period = ChartPeriod.YTD
        assertEquals(
            hourly.drop(1),
            PriceChartAlgorithms.sliceHistory(
                period,
                hourly,
                daily,
                period.historyCutoff(now, ZoneId.of("UTC")),
            ),
        )
    }

    @Test
    fun testYtdUsesLocalNewYearAndRollingDayStillUsesElapsedTime() {
        val now = Instant.parse("2027-01-01T08:30:00Z")
        val zone = ZoneId.of("America/Los_Angeles")
        assertEquals(
            Instant.parse("2027-01-01T08:00:00Z").epochSecond,
            ChartPeriod.YTD.historyCutoff(now, zone),
        )
        assertEquals(now.epochSecond - 86_400, ChartPeriod.DAY_1.historyCutoff(now, zone))
    }

    @Test
    fun testFormatYAxis() {
        assertEquals("$65K", PriceChartAlgorithms.formatYAxis(65432.0))
        assertEquals("$100K", PriceChartAlgorithms.formatYAxis(100000.0))
        assertEquals("$999", PriceChartAlgorithms.formatYAxis(999.0))
    }

    @Test
    fun testSliceHistoryHourlyUsesHourlyWhenSufficient() {
        val hourly =
            listOf(
                makeRecord(100, 50000.0),
                makeRecord(200, 51000.0),
                makeRecord(300, 52000.0),
            )
        val daily =
            listOf(
                makeRecord(100, 49000.0),
                makeRecord(200, 49500.0),
            )
        val result =
            PriceChartAlgorithms.sliceHistory(ChartPeriod.DAY_1, hourly, daily, cutoffSec = 150)
        assertEquals(2, result.size)
        assertEquals(200L, result[0].timestamp)
        assertEquals(300L, result[1].timestamp)
        assertEquals(51000.0, result[0].price, 0.001)
    }

    @Test
    fun testSliceHistoryHourlyFallsBackToDailyWhenSparse() {
        val hourly = listOf(makeRecord(300, 52000.0))
        val daily =
            listOf(
                makeRecord(100, 49000.0),
                makeRecord(200, 49500.0),
                makeRecord(300, 50000.0),
            )
        val result =
            PriceChartAlgorithms.sliceHistory(ChartPeriod.DAY_1, hourly, daily, cutoffSec = 50)
        assertEquals(3, result.size)
        assertEquals(49000.0, result[0].price, 0.001)
    }

    @Test
    fun testSliceHistoryDailyUsesDailyWhenSufficient() {
        val hourly =
            listOf(
                makeRecord(100, 50000.0),
                makeRecord(200, 51000.0),
            )
        val daily =
            listOf(
                makeRecord(100, 60000.0),
                makeRecord(200, 61000.0),
                makeRecord(300, 62000.0),
            )
        val result =
            PriceChartAlgorithms.sliceHistory(ChartPeriod.MONTH_1, hourly, daily, cutoffSec = 150)
        assertEquals(2, result.size)
        assertEquals(200L, result[0].timestamp)
        assertEquals(61000.0, result[0].price, 0.001)
    }

    @Test
    fun testSliceHistoryDailyFallsBackToHourlyWhenSparse() {
        val hourly =
            listOf(
                makeRecord(100, 50000.0),
                makeRecord(200, 51000.0),
                makeRecord(300, 52000.0),
            )
        val daily = listOf(makeRecord(300, 62000.0))
        val result =
            PriceChartAlgorithms.sliceHistory(ChartPeriod.MONTH_1, hourly, daily, cutoffSec = 50)
        assertEquals(3, result.size)
        assertEquals(50000.0, result[0].price, 0.001)
    }
}
