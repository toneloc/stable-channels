package com.stablechannels.app.ui.home

import com.stablechannels.app.models.PriceRecord
import java.text.SimpleDateFormat
import java.util.Locale
import java.util.TimeZone

/** Daily records encode a calendar date as UTC midnight; hourly records are actual instants. */
internal object PriceChartDateLabels {
    private val utc = TimeZone.getTimeZone("UTC")

    private fun PriceRecord.isDailyCandle(): Boolean = source == "daily"

    fun selected(
        record: PriceRecord,
        period: ChartPeriod,
        localZone: TimeZone = TimeZone.getDefault(),
    ): String {
        val pattern =
            if (!record.isDailyCandle() && period == ChartPeriod.DAY_1) "h:mm a" else "MMM d, yyyy"
        return format(record, pattern, localZone)
    }

    fun axis(
        record: PriceRecord,
        period: ChartPeriod,
        localZone: TimeZone = TimeZone.getDefault(),
    ): String {
        val pattern =
            when {
                period == ChartPeriod.DAY_1 -> if (record.isDailyCandle()) "MMM d" else "ha"
                period.effectiveDays() <= 90 -> "MMM d"
                period.effectiveDays() <= 365 -> "MMM"
                else -> "yyyy"
            }
        return format(record, pattern, localZone)
    }

    private fun format(record: PriceRecord, pattern: String, localZone: TimeZone): String =
        SimpleDateFormat(pattern, Locale.US)
            .apply { timeZone = if (record.isDailyCandle()) utc else localZone }
            .format(record.date)
}
