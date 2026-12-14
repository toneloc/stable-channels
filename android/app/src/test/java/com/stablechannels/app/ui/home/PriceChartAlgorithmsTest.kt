package com.stablechannels.app.ui.home

import com.stablechannels.app.models.PriceRecord
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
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
    fun testLttbKeepsPenultimatePeakAtProductionSampleSize() {
        for (count in 201..512) {
            val records =
                List(count) { i ->
                    makeRecord(
                        1_700_000_000L + i * 3600L,
                        if (i == count - 2) 90_000.0 else 60_000.0,
                    )
                }

            val sampled = PriceChartAlgorithms.lttbDownsample(records, 200)

            assertEquals("sample count for $count records", 200, sampled.size)
            assertEquals(records.first(), sampled.first())
            assertEquals("penultimate peak for $count records", records[count - 2], sampled[198])
            assertEquals(records.last(), sampled.last())
        }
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

    // Issue #579: rising history $100,000 -> $105,000 with no ticker quote loaded.
    private val risingHistory = listOf(makeRecord(100, 100000.0), makeRecord(200, 105000.0))

    @Test
    fun testPercentageChangeWithoutLiveQuoteIsNull() {
        assertNull(PriceChartAlgorithms.percentageChange(first = 100000.0, current = 0.0))
    }

    @Test
    fun testPercentageChangeWithoutFirstPriceIsNull() {
        assertNull(PriceChartAlgorithms.percentageChange(first = 0.0, current = 105000.0))
    }

    @Test
    fun testPercentageChangeWithNonFinitePriceIsNull() {
        for (bad in listOf(Double.NaN, Double.POSITIVE_INFINITY, Double.NEGATIVE_INFINITY)) {
            assertNull(PriceChartAlgorithms.percentageChange(first = bad, current = 105000.0))
            assertNull(PriceChartAlgorithms.percentageChange(first = 100000.0, current = bad))
        }
    }

    @Test
    fun testPercentageChangeForScrubbedOrLivePrice() {
        assertEquals(
            5.0,
            PriceChartAlgorithms.percentageChange(first = 100000.0, current = 105000.0)!!,
            0.0001,
        )
        assertEquals(
            -5.0,
            PriceChartAlgorithms.percentageChange(first = 100000.0, current = 95000.0)!!,
            0.0001,
        )
    }

    @Test
    fun testTrendFollowsHistoryWhenNoLiveQuote() {
        assertTrue(
            PriceChartAlgorithms.isTrendUp(risingHistory, selectedPrice = null, livePrice = 0.0)
        )
        val falling = listOf(makeRecord(100, 105000.0), makeRecord(200, 100000.0))
        assertFalse(PriceChartAlgorithms.isTrendUp(falling, selectedPrice = null, livePrice = 0.0))
    }

    @Test
    fun testTrendPrefersSelectedPointThenLiveQuote() {
        assertFalse(
            PriceChartAlgorithms.isTrendUp(risingHistory, selectedPrice = 99000.0, livePrice = 0.0)
        )
        assertFalse(
            PriceChartAlgorithms.isTrendUp(
                risingHistory,
                selectedPrice = null,
                livePrice = 99000.0,
            )
        )
        assertTrue(
            PriceChartAlgorithms.isTrendUp(
                risingHistory,
                selectedPrice = 101000.0,
                livePrice = 99000.0,
            )
        )
    }

    @Test
    fun testFindPlottedIndexMatchesLinearScanIncludingDuplicateTimestamps() {
        val records =
            listOf(
                PriceRecord(id = 10L, price = 50_000.0, source = "a", timestamp = 100L),
                PriceRecord(id = 20L, price = 51_000.0, source = "a", timestamp = 200L),
                PriceRecord(id = 21L, price = 51_500.0, source = "b", timestamp = 200L),
                PriceRecord(id = 22L, price = 51_800.0, source = "c", timestamp = 200L),
                PriceRecord(id = 30L, price = 52_000.0, source = "a", timestamp = 300L),
            )

        for (record in records) {
            val expected = records.indexOfFirst { it.id == record.id }.takeIf { it >= 0 }
            assertEquals(expected, PriceChartAlgorithms.findPlottedIndex(records, record))
        }

        val missing = PriceRecord(id = 99L, price = 51_000.0, source = "a", timestamp = 200L)
        assertNull(PriceChartAlgorithms.findPlottedIndex(records, missing))
        assertNull(PriceChartAlgorithms.findPlottedIndex(emptyList(), records.first()))
    }
}
