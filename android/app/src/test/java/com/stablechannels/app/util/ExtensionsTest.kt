package com.stablechannels.app.util

import com.stablechannels.app.models.Bitcoin
import java.security.MessageDigest
import java.text.NumberFormat
import java.util.Date
import java.util.Locale
import kotlin.random.Random
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class ExtensionsTest {

    @Test
    fun `satsFormatted formats with commas`() {
        val sats = 1_234_567L
        assertEquals("1,234,567", sats.satsFormatted())
    }

    @Test
    fun `usdFormatted formats currency`() {
        val usd = 1234.56
        assertEquals("$1,234.56", usd.usdFormatted())
    }

    @Test
    fun `btcSpacedFormatted groups decimals with thin spaces`() {
        val sats = 19_0079L
        assertEquals("0.00\u2009190\u2009079", sats.btcSpacedFormatted())
        assertEquals("0.00\u2009000\u2009000", 0L.btcSpacedFormatted())
        assertEquals("0.00\u2009000\u2009001", 1L.btcSpacedFormatted())
        assertEquals("0.00\u2009000\u2009010", 10L.btcSpacedFormatted())
        assertEquals("0.00\u2009000\u2009100", 100L.btcSpacedFormatted())
        assertEquals("0.00\u2009001\u2009000", 1_000L.btcSpacedFormatted())
        assertEquals("1.00\u2009000\u2009000", 100_000_000L.btcSpacedFormatted())
        assertEquals("1.23\u2009456\u2009789", 123_456_789L.btcSpacedFormatted())
        assertEquals("21000000.00\u2009000\u2009000", 2_100_000_000_000_000L.btcSpacedFormatted())
    }

    @Test
    fun `Bitcoin formatted uses spaced BTC format`() {
        assertEquals("1.23\u2009456\u2009789 BTC", Bitcoin(123_456_789L).formatted)
        assertEquals("0.00\u2009190\u2009079 BTC", Bitcoin.fromBTC(0.00190079).formatted)
    }

    @Test
    fun `satsFormatted edge cases`() {
        assertEquals("0", 0L.satsFormatted())
        assertEquals("1", 1L.satsFormatted())
        assertEquals("999", 999L.satsFormatted())
        assertEquals("1,000", 1_000L.satsFormatted())
        assertEquals("100,000,000", 100_000_000L.satsFormatted())
        assertEquals("2,100,000,000,000,000", 2_100_000_000_000_000L.satsFormatted())
    }

    @Test
    fun `usdFormatted edge cases`() {
        assertEquals("$0.00", 0.0.usdFormatted())
        assertEquals("$0.05", 0.05.usdFormatted())
        assertEquals("$10.50", 10.5.usdFormatted())
        assertEquals("$1,000,000.00", 1_000_000.0.usdFormatted())
    }

    @Test
    fun `date formatters return non-empty strings`() {
        val now = Date()
        assertTrue(now.relativeString().isNotEmpty())
        assertTrue(now.shortString().isNotEmpty())
    }

    @Test
    fun `AppFormatters direct methods format accurately`() {
        assertEquals("50,000", AppFormatters.formatSats(50_000L))
        assertEquals("$50.50", AppFormatters.formatUsd(50.5))
        assertEquals("+12.35%", AppFormatters.formatPercent(12.345))
        assertTrue(AppFormatters.formatShortDateTime(Date()).isNotEmpty())
    }

    @Test
    fun `btcSpacedFormatted matches legacy double formatter on exact range and handles extremes`() {
        fun legacyBtcSpaced(sats: Long): String {
            val raw = String.format(Locale.US, "%.8f", sats.toDouble() / Constants.SATS_IN_BTC)
            val dotIndex = raw.indexOf('.')
            val whole = raw.substring(0, dotIndex)
            val decimals = raw.substring(dotIndex + 1)
            return "$whole.${decimals.substring(0, 2)}\u2009${decimals.substring(2, 5)}\u2009${decimals.substring(5, 8)}"
        }

        val rng = Random(42)
        val cases =
            listOf(
                0L,
                1L,
                -1L,
                -100_000_000L,
                -123_456_789L,
                99_999_999L,
                100_000_000L,
                2_100_000_000_000_000L,
                -2_100_000_000_000_000L,
                3_355_443_199_999_999L,
            ) + List(1_000) { rng.nextLong(-3_355_443_199_999_999L, 3_355_443_200_000_000L) }

        for (value in cases) {
            assertEquals("sats=$value", legacyBtcSpaced(value), value.btcSpacedFormatted())
        }

        assertEquals("92233720368.54\u2009775\u2009807", Long.MAX_VALUE.btcSpacedFormatted())
        assertEquals("-92233720368.54\u2009775\u2009808", Long.MIN_VALUE.btcSpacedFormatted())
    }

    @Test
    fun `percentFormatted matches fresh US NumberFormat across edge values and non-US default locale`() {
        fun legacyPercent(value: Double): String {
            val nf = NumberFormat.getNumberInstance(Locale.US)
            nf.minimumFractionDigits = 2
            nf.maximumFractionDigits = 2
            val sign = if (value >= 0) "+" else "-"
            return "$sign${nf.format(kotlin.math.abs(value))}%"
        }

        val values =
            listOf(0.0, -0.0, 0.004, -0.004, 1.5, -2.345, 1234.567, -1234.567, 9_876_543.21)
        val originalLocale = Locale.getDefault()
        try {
            for (locale in listOf(Locale.US, Locale.GERMANY, Locale.JAPAN)) {
                Locale.setDefault(locale)
                for (value in values) {
                    assertEquals(legacyPercent(value), value.percentFormatted())
                }
                assertEquals("1,234,567", 1_234_567L.satsFormatted())
                assertEquals("$1,234.56", 1234.56.usdFormatted())
                assertEquals("0.00\u2009190\u2009079", 190_079L.btcSpacedFormatted())
            }
        } finally {
            Locale.setDefault(originalLocale)
        }
    }

    @Test
    fun `toHex matches format per byte on edge and full byte range`() {
        fun legacyHex(bytes: ByteArray): String = bytes.joinToString("") { "%02x".format(it) }

        assertEquals("", ByteArray(0).toHex())
        assertEquals("00", byteArrayOf(0x00).toHex())
        assertEquals("ff", byteArrayOf(0xFF.toByte()).toHex())
        assertEquals("00ff", byteArrayOf(0x00, 0xFF.toByte()).toHex())

        val allBytes = ByteArray(256) { it.toByte() }
        assertEquals(legacyHex(allBytes), allBytes.toHex())
        val reversed = allBytes.reversedArray()
        assertEquals(legacyHex(reversed), reversed.toHex())

        val digest = MessageDigest.getInstance("SHA-256").digest(allBytes)
        assertEquals(legacyHex(digest), digest.toHex())
    }
}
