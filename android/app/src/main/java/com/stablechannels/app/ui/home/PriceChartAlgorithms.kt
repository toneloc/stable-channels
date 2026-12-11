package com.stablechannels.app.ui.home

import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Path
import com.stablechannels.app.models.PriceRecord
import com.stablechannels.app.util.lowerBound
import kotlin.math.abs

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

        val interiorCount = records.size - 2
        val bucketCount = targetCount - 2
        // Exact floor(i * interiorCount / bucketCount); the last bucket after
        // the interior points contains only the final endpoint.
        fun boundary(i: Int): Int =
            if (i > bucketCount) records.size
            else 1 + (i.toLong() * interiorCount / bucketCount).toInt()

        var a = 0

        for (i in 0 until bucketCount) {
            // Bucket C average
            var avgX = 0.0
            var avgY = 0.0
            val nextBucketStart = boundary(i + 1)
            val nextBucketEnd = boundary(i + 2)
            for (j in nextBucketStart until nextBucketEnd) {
                avgX += records[j].timestamp.toDouble()
                avgY += records[j].price
            }
            val nextBucketCount = (nextBucketEnd - nextBucketStart).toDouble()
            avgX /= nextBucketCount
            avgY /= nextBucketCount

            // Bucket B
            val currentBucketStart = boundary(i)
            val currentBucketEnd = nextBucketStart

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

    /** One cubic Bezier segment of the chart line: two control points and its end point. */
    data class CubicSegment(val control1: Offset, val control2: Offset, val end: Offset)

    /**
     * Monotone cubic segments through [points] (Fritsch–Butland tangents). Flat runs stay flat and
     * each segment stays between the y values of its two samples, so the line never draws a high or
     * low that is not in the data. Points must be sorted by x.
     */
    fun monotoneCubicSegments(points: List<Offset>): List<CubicSegment> {
        if (points.size < 2) return emptyList()
        val n = points.size
        val h = FloatArray(n - 1) { points[it + 1].x - points[it].x }
        val slope =
            FloatArray(n - 1) {
                if (h[it] > 0f) (points[it + 1].y - points[it].y) / h[it] else 0f
            }
        val tangent = FloatArray(n)
        tangent[0] = slope[0]
        tangent[n - 1] = slope[n - 2]
        for (i in 1 until n - 1) {
            val d0 = slope[i - 1]
            val d1 = slope[i]
            tangent[i] =
                if (d0 * d1 <= 0f) {
                    // A local high, low or flat run: a level tangent keeps the curve from
                    // overshooting the sample.
                    0f
                } else {
                    val h0 = h[i - 1]
                    val h1 = h[i]
                    3f * (h0 + h1) / ((2f * h1 + h0) / d0 + (h1 + 2f * h0) / d1)
                }
        }
        return List(n - 1) { i ->
            val p1 = points[i]
            val p2 = points[i + 1]
            val third = h[i] / 3f
            CubicSegment(
                control1 = Offset(p1.x + third, p1.y + tangent[i] * third),
                control2 = Offset(p2.x - third, p2.y - tangent[i + 1] * third),
                end = p2,
            )
        }
    }

    /** Build cubic Bezier line path through projected coordinates. */
    fun buildSplinePath(points: List<Offset>): Path {
        val path = Path()
        if (points.isEmpty()) return path
        path.moveTo(points[0].x, points[0].y)

        if (points.size >= 4) {
            for (segment in monotoneCubicSegments(points)) {
                path.cubicTo(
                    segment.control1.x,
                    segment.control1.y,
                    segment.control2.x,
                    segment.control2.y,
                    segment.end.x,
                    segment.end.y,
                )
            }
        } else {
            for (i in 1 until points.size) {
                path.lineTo(points[i].x, points[i].y)
            }
        }
        return path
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

    /**
     * Percent change from [first] to [current], or null when either price is missing (zero or less)
     * or not finite, as on iOS. A missing live quote has no return, so it must not show as -100%,
     * and a NaN or infinite price must not show as "NaN%".
     */
    fun percentageChange(first: Double, current: Double): Double? {
        if (!first.isFinite() || !current.isFinite() || first <= 0 || current <= 0) return null
        return ((current - first) / first) * 100.0
    }

    /**
     * Whether the chart trends up: the selected point, else the live quote, else the last
     * historical price, compared with the first. Matches iOS when no quote has loaded.
     */
    fun isTrendUp(
        priceHistory: List<PriceRecord>,
        selectedPrice: Double?,
        livePrice: Double,
    ): Boolean {
        val first = priceHistory.firstOrNull()?.price ?: return true
        val current = selectedPrice ?: livePrice.takeIf { it > 0 } ?: priceHistory.last().price
        return current >= first
    }
}
