package com.stablechannels.app.util

import java.text.NumberFormat
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import java.util.TimeZone
import java.util.concurrent.TimeUnit

internal object AppFormatters {
    private val numberInstance: ThreadLocal<NumberFormat> = ThreadLocal.withInitial {
        NumberFormat.getNumberInstance(Locale.US)
    }

    private val currencyInstance: ThreadLocal<NumberFormat> = ThreadLocal.withInitial {
        NumberFormat.getCurrencyInstance(Locale.US)
    }

    private val percentInstance: ThreadLocal<NumberFormat> = ThreadLocal.withInitial {
        NumberFormat.getNumberInstance(Locale.US).apply {
            minimumFractionDigits = 2
            maximumFractionDigits = 2
        }
    }

    private val relativeDayMonth: ThreadLocal<SimpleDateFormat> = ThreadLocal.withInitial {
        SimpleDateFormat("MMM d", Locale.US)
    }

    private val shortDateTime: ThreadLocal<SimpleDateFormat> = ThreadLocal.withInitial {
        SimpleDateFormat("MMM d, h:mm a", Locale.US)
    }

    fun formatSats(amount: Long): String {
        return numberInstance.get()?.format(amount) ?: amount.toString()
    }

    fun formatUsd(amount: Double): String {
        return currencyInstance.get()?.format(amount) ?: "$0.00"
    }

    fun formatPercent(amount: Double): String {
        val sign = if (amount >= 0) "+" else "-"
        val formatted = percentInstance.get()?.format(kotlin.math.abs(amount)) ?: "0.00"
        return "$sign$formatted%"
    }

    fun formatRelativeDayMonth(date: Date): String {
        val formatter = relativeDayMonth.get() ?: return ""
        formatter.timeZone = TimeZone.getDefault()
        return formatter.format(date)
    }

    fun formatShortDateTime(date: Date): String {
        val formatter = shortDateTime.get() ?: return ""
        formatter.timeZone = TimeZone.getDefault()
        return formatter.format(date)
    }
}

fun Long.satsFormatted(): String {
    return AppFormatters.formatSats(this)
}

fun Long.btcFormatted(): String {
    val btc = this.toDouble() / Constants.SATS_IN_BTC
    return String.format(Locale.US, "%.8f BTC", btc)
}

/**
 * Format as BTC with spaced digit groups: "0.00 190 079" (matches iOS). Integer math, written right
 * to left into one char array: exact for every value.
 */
fun Long.btcSpacedFormatted(): String {
    val isNegative = this < 0L
    val absSats = if (isNegative) (-this).toULong() else this.toULong()
    val satsPerBtc = Constants.SATS_IN_BTC.toULong()
    var whole = absSats / satsPerBtc
    var fraction = (absSats % satsPerBtc).toInt()
    var wholeDigits = 1
    var rest = whole
    while (rest >= 10uL) {
        rest /= 10uL
        wholeDigits++
    }
    val signLen = if (isNegative) 1 else 0
    val length = signLen + wholeDigits + 11 // "." + 8 digits + two thin spaces
    val chars = CharArray(length)
    var index = length
    for (position in 0 until 8) {
        if (position == 3 || position == 6) chars[--index] = '\u2009'
        chars[--index] = ('0'.code + (fraction % 10)).toChar()
        fraction /= 10
    }
    chars[--index] = '.'
    do {
        chars[--index] = ('0'.code + (whole % 10uL).toInt()).toChar()
        whole /= 10uL
    } while (whole > 0uL)
    if (isNegative) chars[0] = '-'
    return String(chars)
}

fun String.abbreviatedID(): String = if (length > 16) take(8) + "\u2026" + takeLast(8) else this

fun Double.usdFormatted(): String {
    return AppFormatters.formatUsd(this)
}

/** Format a signed percentage with thousands separators, e.g. "+1,234.56%" or "-2.34%". */
fun Double.percentFormatted(): String {
    return AppFormatters.formatPercent(this)
}

fun Date.relativeString(): String {
    val now = System.currentTimeMillis()
    val diff = now - this.time
    return when {
        diff < TimeUnit.MINUTES.toMillis(1) -> "just now"
        diff < TimeUnit.HOURS.toMillis(1) -> "${TimeUnit.MILLISECONDS.toMinutes(diff)}m ago"
        diff < TimeUnit.DAYS.toMillis(1) -> "${TimeUnit.MILLISECONDS.toHours(diff)}h ago"
        diff < TimeUnit.DAYS.toMillis(7) -> "${TimeUnit.MILLISECONDS.toDays(diff)}d ago"
        else -> AppFormatters.formatRelativeDayMonth(this)
    }
}

fun Date.shortString(): String {
    return AppFormatters.formatShortDateTime(this)
}

fun Long.toDate(): Date = Date(this * 1000)

private val HEX_CHARS = "0123456789abcdef".toCharArray()

/** Lowercase hex, two digits per byte. */
fun ByteArray.toHex(): String {
    val chars = CharArray(size * 2)
    for (i in indices) {
        val v = this[i].toInt() and 0xFF
        chars[i * 2] = HEX_CHARS[v ushr 4]
        chars[i * 2 + 1] = HEX_CHARS[v and 0x0F]
    }
    return String(chars)
}
