package com.stablechannels.app.ui.home

import com.stablechannels.app.models.PriceRecord
import java.time.Instant
import java.util.TimeZone
import org.junit.Assert.assertEquals
import org.junit.Test

class PriceChartDateLabelsTest {
    private val losAngeles = TimeZone.getTimeZone("America/Los_Angeles")
    private val auckland = TimeZone.getTimeZone("Pacific/Auckland")
    private val midnight = Instant.parse("2026-01-01T00:00:00Z").epochSecond
    private val daily =
        PriceRecord(id = 1, price = 100_000.0, source = "daily", timestamp = midnight)
    private val hourly = daily.copy(source = "oracle")

    @Test
    fun dailyCloseKeepsTheCandleDateInEitherHemisphere() {
        assertEquals(
            "Jan 1, 2026",
            PriceChartDateLabels.selected(daily, ChartPeriod.MONTH_3, losAngeles),
        )
        assertEquals(
            "Jan 1, 2026",
            PriceChartDateLabels.selected(daily, ChartPeriod.MONTH_3, auckland),
        )
        assertEquals("Jan 1", PriceChartDateLabels.axis(daily, ChartPeriod.MONTH_3, losAngeles))
        assertEquals("2026", PriceChartDateLabels.axis(daily, ChartPeriod.YEAR_5, losAngeles))
    }

    @Test
    fun dailyFallbackUsesTheCandleDateEvenOnAnHourlyPeriod() {
        assertEquals(
            "Jan 1, 2026",
            PriceChartDateLabels.selected(daily, ChartPeriod.DAY_1, losAngeles),
        )
        assertEquals("Jan 1", PriceChartDateLabels.axis(daily, ChartPeriod.DAY_1, losAngeles))
    }

    @Test
    fun hourlyObservationsKeepLocalTimeAndDate() {
        assertEquals(
            "4:00 PM",
            PriceChartDateLabels.selected(hourly, ChartPeriod.DAY_1, losAngeles),
        )
        assertEquals("4PM", PriceChartDateLabels.axis(hourly, ChartPeriod.DAY_1, losAngeles))
        assertEquals(
            "Dec 31, 2025",
            PriceChartDateLabels.selected(hourly, ChartPeriod.MONTH_3, losAngeles),
        )
        assertEquals("Dec 31", PriceChartDateLabels.axis(hourly, ChartPeriod.MONTH_3, losAngeles))
    }
}
