package com.stablechannels.app.ui.home

import kotlin.math.abs
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class PriceChartScrubberTest {
    @Test
    fun pointsJustLeftOfInteriorAndFinalSamplesSelectTheNearerSample() {
        assertEquals(1, nearestPriceChartSample(99f, 300f, 4))
        assertEquals(3, nearestPriceChartSample(299f, 300f, 4))
    }

    @Test
    fun selectionSwitchesAtTheMidpointAndClampsToTheChart() {
        assertEquals(0, nearestPriceChartSample(-8f, 300f, 4))
        assertEquals(0, nearestPriceChartSample(49f, 300f, 4))
        assertEquals(1, nearestPriceChartSample(50f, 300f, 4))
        assertEquals(1, nearestPriceChartSample(51f, 300f, 4))
        assertEquals(3, nearestPriceChartSample(308f, 300f, 4))
    }

    @Test
    fun oneSampleIsAlwaysSelectedButInvalidGeometrySelectsNothing() {
        assertEquals(0, nearestPriceChartSample(250f, 300f, 1))
        assertNull(nearestPriceChartSample(0f, 300f, 0))
        assertNull(nearestPriceChartSample(0f, 0f, 4))
        assertNull(nearestPriceChartSample(0f, Float.POSITIVE_INFINITY, 4))
        assertNull(nearestPriceChartSample(Float.NaN, 300f, 4))
    }

    @Test
    fun agreesWithBruteForceNearestSampleOnIntegerPixelGrid() {
        val width = 384
        for (count in 2..65) {
            for (x in -1..width + 1) {
                // Compare distances in units of 1 / (count - 1) pixels, without rounding.
                val expected = (count - 1 downTo 0).minBy { i -> abs(x * (count - 1) - i * width) }
                assertEquals(expected, nearestPriceChartSample(x.toFloat(), width.toFloat(), count))
            }
        }
    }
}
