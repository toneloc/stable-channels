package com.stablechannels.app.ui.home

import androidx.compose.ui.geometry.Offset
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

    // Issue #567: the curve must not draw highs or lows outside its samples.

    private fun bezierY(p0: Float, c1: Float, c2: Float, p3: Float, t: Float): Float {
        val u = 1f - t
        return u * u * u * p0 + 3f * u * u * t * c1 + 3f * u * t * t * c2 + t * t * t * p3
    }

    /** Lowest and highest y of every segment, sampled along the curve. */
    private fun segmentRanges(points: List<Offset>): List<Pair<Float, Float>> =
        PriceChartAlgorithms.monotoneCubicSegments(points).mapIndexed { i, seg ->
            val start = points[i].y
            val ys =
                (0..200).map { step ->
                    bezierY(start, seg.control1.y, seg.control2.y, seg.end.y, step / 200f)
                }
            ys.min() to ys.max()
        }

    @Test
    fun testSplineStaysWithinIssueFixture() {
        // Equally spaced $60,000, $60,000, $80,000, $80,000. Before the fix the curve dipped to
        // about $57,778 and peaked at about $82,222.
        val points =
            listOf(
                Offset(0f, 60000f),
                Offset(100f, 60000f),
                Offset(200f, 80000f),
                Offset(300f, 80000f),
            )
        // Float precision at these prices is about $0.01, so allow $0.10.
        val ranges = segmentRanges(points)
        assertEquals(60000f, ranges[0].first, 0.1f)
        assertEquals(60000f, ranges[0].second, 0.1f)
        assertTrue(ranges[1].first >= 60000f - 0.1f)
        assertTrue(ranges[1].second <= 80000f + 0.1f)
        assertEquals(80000f, ranges[2].first, 0.1f)
        assertEquals(80000f, ranges[2].second, 0.1f)
    }

    @Test
    fun testSplineSegmentsStayBetweenTheirSamples() {
        val prices = listOf(50f, 52f, 49f, 49f, 60f, 61f, 40f, 45f, 45.5f, 30f, 70f, 69f)
        val xs = listOf(0f, 10f, 25f, 30f, 50f, 55f, 80f, 90f, 95f, 120f, 130f, 150f)
        val points = xs.zip(prices) { x, y -> Offset(x, y) }
        segmentRanges(points).forEachIndexed { i, (lo, hi) ->
            val a = points[i].y
            val b = points[i + 1].y
            assertTrue("segment $i dips to $lo", lo >= minOf(a, b) - 0.001f)
            assertTrue("segment $i peaks at $hi", hi <= maxOf(a, b) + 0.001f)
        }
    }

    @Test
    fun testSplinePassesThroughEverySample() {
        val points = listOf(Offset(0f, 5f), Offset(10f, 8f), Offset(20f, 3f), Offset(30f, 9f))
        val segments = PriceChartAlgorithms.monotoneCubicSegments(points)
        assertEquals(3, segments.size)
        segments.forEachIndexed { i, seg -> assertEquals(points[i + 1], seg.end) }
        assertTrue(PriceChartAlgorithms.monotoneCubicSegments(points.take(1)).isEmpty())
    }
}
