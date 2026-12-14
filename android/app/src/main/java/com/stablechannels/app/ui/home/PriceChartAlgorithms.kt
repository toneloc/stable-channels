package com.stablechannels.app.ui.home

import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Path
import com.stablechannels.app.models.PriceRecord
import com.stablechannels.app.util.lowerBound
import kotlin.math.abs
import kotlin.math.max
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

    /**
     * Binary search for [selected] in chronologically sorted [records], checking all adjacent
     * entries sharing the same timestamp so duplicate timestamps still match by [PriceRecord.id].
     */
    fun findPlottedIndex(records: List<PriceRecord>, selected: PriceRecord): Int? {
        var idx = lowerBound(records, selected.timestamp)
        while (idx < records.size && records[idx].timestamp == selected.timestamp) {
            if (records[idx].id == selected.id) return idx
            idx++
        }
        return null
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

    /** Build cubic Bezier line path through projected coordinates. */
    fun buildSplinePath(points: List<Offset>): Path {
        val path = Path()
        if (points.isEmpty()) return path
        path.moveTo(points[0].x, points[0].y)

        if (points.size >= 4) {
            for (i in 0 until points.size - 1) {
                val p0 = points[max(i - 1, 0)]
                val p1 = points[i]
                val p2 = points[min(i + 1, points.size - 1)]
                val p3 = points[min(i + 2, points.size - 1)]

                val cp1x = p1.x + (p2.x - p0.x) / 4f
                val cp1y = p1.y + (p2.y - p0.y) / 4f
                val cp2x = p2.x - (p3.x - p1.x) / 4f
                val cp2y = p2.y - (p3.y - p1.y) / 4f

                path.cubicTo(cp1x, cp1y, cp2x, cp2y, p2.x, p2.y)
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
