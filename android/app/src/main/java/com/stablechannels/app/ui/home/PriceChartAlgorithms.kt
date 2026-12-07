package com.stablechannels.app.ui.home

import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Path
import com.stablechannels.app.models.PriceRecord
import com.stablechannels.app.util.lowerBound
import kotlin.math.abs
import kotlin.math.floor
import kotlin.math.min

/** Mathematical and sampling helpers for price chart rendering. */
object PriceChartAlgorithms {

    /**
     * Binary search for the first index where record.timestamp >= cutoffSec. Assumes records are
     * chronologically sorted.
     */
    fun lowerBound(records: List<PriceRecord>, cutoffSec: Long): Int {
        return records.lowerBound(cutoffSec) { it.timestamp }
    }

    /** Single-pass calculation of minimum and maximum prices with 2% margin padding. */
    fun minMaxPrices(records: List<PriceRecord>): Pair<Double, Double> {
        if (records.isEmpty()) return 0.0 to 100.0
        var lo = Double.POSITIVE_INFINITY
        var hi = Double.NEGATIVE_INFINITY
        for (r in records) {
            if (r.price < lo) lo = r.price
            if (r.price > hi) hi = r.price
        }
        val minP = lo * 0.98
        val maxP = hi * 1.02
        return minP to maxP
    }

    /**
     * Largest Triangle Three Buckets (LTTB) downsampling. Preserves local visual extrema (peaks and
     * valleys).
     */
    fun lttbDownsample(records: List<PriceRecord>, targetCount: Int): List<PriceRecord> {
        if (records.size <= targetCount || targetCount <= 2) {
            return records
        }

        val sampled = ArrayList<PriceRecord>(targetCount)
        sampled.add(records[0])

        val bucketSize = (records.size - 2).toDouble() / (targetCount - 2).toDouble()
        var a = 0

        for (i in 0 until (targetCount - 2)) {
            // Bucket C average
            var avgX = 0.0
            var avgY = 0.0
            val nextBucketStart = (floor((i + 1) * bucketSize) + 1).toInt()
            val nextBucketEnd = min((floor((i + 2) * bucketSize) + 1).toInt(), records.size)
            val nextBucketCount = (nextBucketEnd - nextBucketStart).toDouble()

            if (nextBucketCount > 0) {
                for (j in nextBucketStart until nextBucketEnd) {
                    avgX += records[j].timestamp.toDouble()
                    avgY += records[j].price
                }
                avgX /= nextBucketCount
                avgY /= nextBucketCount
            } else if (nextBucketStart < records.size) {
                avgX = records[nextBucketStart].timestamp.toDouble()
                avgY = records[nextBucketStart].price
            }

            // Bucket B
            val currentBucketStart = (floor(i * bucketSize) + 1).toInt()
            val currentBucketEnd = min((floor((i + 1) * bucketSize) + 1).toInt(), records.size)

            val pointA = records[a]
            val pointAX = pointA.timestamp.toDouble()
            val pointAY = pointA.price

            var maxArea = -1.0
            var maxAreaIndex = currentBucketStart

            for (j in currentBucketStart until currentBucketEnd) {
                val currentX = records[j].timestamp.toDouble()
                val currentY = records[j].price

                val area =
                    abs(
                        (pointAX - avgX) * (currentY - pointAY) -
                            (pointAX - currentX) * (avgY - pointAY)
                    ) * 0.5

                if (area > maxArea) {
                    maxArea = area
                    maxAreaIndex = j
                }
            }

            sampled.add(records[maxAreaIndex])
            a = maxAreaIndex
        }

        sampled.add(records[records.size - 1])
        return sampled
    }

    /** Build cubic Bezier line path through projected coordinates. */
    fun buildSplinePath(points: List<Offset>): Path {
        val path = Path()
        if (points.isEmpty()) return path
        path.moveTo(points[0].x, points[0].y)

        if (points.size >= 4) {
            forEachSplineSegment(points) { _, end, control1, control2 ->
                path.cubicTo(control1.x, control1.y, control2.x, control2.y, end.x, end.y)
            }
        } else {
            for (i in 1 until points.size) {
                path.lineTo(points[i].x, points[i].y)
            }
        }
        return path
    }

    /**
     * Give neighboring segments the same slope at each sample. At a plateau or turning point the
     * slope is zero. Otherwise limit its magnitude to the smaller adjacent secant, so both Bezier
     * controls stay ordered between the segment endpoints.
     */
    internal fun forEachSplineSegment(
        points: List<Offset>,
        draw: (Offset, Offset, Offset, Offset) -> Unit,
    ) {
        if (points.size < 2) return
        var secant = segmentSlope(points[0], points[1])
        var startSlope = secant
        for (i in 0 until points.lastIndex) {
            val start = points[i]
            val end = points[i + 1]
            val nextSecant =
                if (i + 2 <= points.lastIndex) segmentSlope(end, points[i + 2]) else secant
            val endSlope =
                when {
                    secant > 0f && nextSecant > 0f -> min(secant, nextSecant)
                    secant < 0f && nextSecant < 0f -> maxOf(secant, nextSecant)
                    else -> 0f
                }

            val third = (end.x - start.x) / 3f
            val control1 = Offset(start.x + third, start.y + third * startSlope)
            val control2 = Offset(end.x - third, end.y - third * endSlope)
            draw(start, end, control1, control2)

            startSlope = endSlope
            secant = nextSecant
        }
    }

    private fun segmentSlope(start: Offset, end: Offset): Float {
        val dx = end.x - start.x
        return if (dx > 0f) (end.y - start.y) / dx else 0f
    }

    /** Build closed area path below the spline line for gradient fill. */
    fun buildAreaPath(linePath: Path, width: Float, height: Float): Path {
        return Path().apply {
            addPath(linePath)
            lineTo(width, height)
            lineTo(0f, height)
            close()
        }
    }

    fun formatYAxis(price: Double): String {
        return if (price >= 1000) "$${(price / 1000).toInt()}K" else "$${price.toInt()}"
    }

    /** Slices price history based on timeframe and data availability. */
    fun sliceHistory(
        chartPeriod: ChartPeriod,
        hourlyPrices: List<PriceRecord>,
        allDailyPrices: List<PriceRecord>,
        cutoffSec: Long,
    ): List<PriceRecord> {
        return if (chartPeriod.usesHourly) {
            val startIdx = lowerBound(hourlyPrices, cutoffSec)
            val hourlySlice = hourlyPrices.subList(startIdx, hourlyPrices.size)
            if (hourlySlice.size >= 2) {
                hourlySlice
            } else {
                val dailyStartIdx = lowerBound(allDailyPrices, cutoffSec)
                val dailySlice = allDailyPrices.subList(dailyStartIdx, allDailyPrices.size)
                if (dailySlice.size >= 2) dailySlice else hourlySlice
            }
        } else {
            val startIdx = lowerBound(allDailyPrices, cutoffSec)
            val dailySlice = allDailyPrices.subList(startIdx, allDailyPrices.size)
            if (dailySlice.size >= 2) {
                dailySlice
            } else {
                val hourlyStartIdx = lowerBound(hourlyPrices, cutoffSec)
                val hourlySlice = hourlyPrices.subList(hourlyStartIdx, hourlyPrices.size)
                if (hourlySlice.size >= 2) hourlySlice else dailySlice
            }
        }
    }
}
