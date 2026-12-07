package com.stablechannels.app.ui.home

import androidx.compose.ui.geometry.Offset
import com.stablechannels.app.models.PriceRecord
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
    fun testSplineKeepsFlatRunsFlatAcrossPriceJump() {
        val points =
            listOf(60_000f, 60_000f, 80_000f, 80_000f).mapIndexed { x, y ->
                Offset(x.toFloat(), y)
            }

        val flats = mutableListOf<Float>()
        PriceChartAlgorithms.forEachSplineSegment(points) { start, end, first, second ->
            if (start.y == end.y) {
                flats.add(start.y)
                assertEquals(start.y, first.y, 0f)
                assertEquals(end.y, second.y, 0f)
            }
        }
        assertEquals(listOf(60_000f, 80_000f), flats)
    }

    @Test
    fun testSplineControlPolygonFollowsEachInterval() {
        val series =
            listOf(
                listOf(50f, 90f, 55f, 75f, 72f, 35f),
                listOf(10f, 80f, 81f, 82f, 180f, 300f),
                listOf(300f, 180f, 82f, 81f, 80f, 10f),
            )
        val xs = listOf(0f, 1f, 1.25f, 4f, 10f, 11f)
        for (values in series) {
            val points = xs.zip(values, ::Offset)
            var segmentCount = 0
            PriceChartAlgorithms.forEachSplineSegment(points) { start, end, first, second ->
                assertEquals(points[segmentCount], start)
                assertEquals(points[segmentCount + 1], end)
                assertTrue(start.x < first.x && first.x <= second.x && second.x < end.x)
                val ys = listOf(start.y, first.y, second.y, end.y)
                assertTrue(
                    ys.zipWithNext().all { (a, b) -> if (start.y <= end.y) a <= b else a >= b }
                )
                segmentCount++
            }
            assertEquals(points.lastIndex, segmentCount)
        }
    }

    @Test
    fun testSplineSharesTangentAtInteriorKnotsAndIsFlatAtTurningPoints() {
        val points =
            listOf(
                Offset(0f, 0f),
                Offset(1f, 2f),
                Offset(3f, 6f),
                Offset(4f, 2f),
            )
        var previousSlope: Float? = null
        PriceChartAlgorithms.forEachSplineSegment(points) { start, end, first, second ->
            val outgoing = (first.y - start.y) / (first.x - start.x)
            previousSlope?.let { assertEquals(it, outgoing, 0.0001f) }
            val incoming = (end.y - second.y) / (end.x - second.x)
            if (end == points[1]) assertEquals(2f, incoming, 0.0001f)
            if (end == points[2]) assertEquals(0f, incoming, 0.0001f)
            previousSlope = incoming
        }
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
