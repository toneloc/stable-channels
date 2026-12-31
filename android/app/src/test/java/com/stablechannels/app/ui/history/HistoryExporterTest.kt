package com.stablechannels.app.ui.history

import android.content.Context
import com.stablechannels.app.models.PaymentRecord
import com.stablechannels.app.models.TradeRecord
import com.stablechannels.app.services.DatabaseService
import com.stablechannels.app.util.Constants
import java.io.File
import java.time.Instant
import java.time.LocalDate
import java.time.ZoneOffset
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class HistoryExporterTest {
    private lateinit var context: Context
    private lateinit var dbFile: File

    @Before
    fun setUp() {
        context = RuntimeEnvironment.getApplication()
        dbFile = File(Constants.userDataDir(context), "stablechannels.db")
        deleteDatabaseFiles()
    }

    @After
    fun tearDown() {
        deleteDatabaseFiles()
    }

    @Test
    fun `preserves sub-sat fee precision matching #651`() {
        assertEquals("0", HistoryExporter.formatMsatAsSats(0))
        assertEquals("0.001", HistoryExporter.formatMsatAsSats(1))
        assertEquals("0.05", HistoryExporter.formatMsatAsSats(50))
        assertEquals("0.5", HistoryExporter.formatMsatAsSats(500))
        assertEquals("1.234", HistoryExporter.formatMsatAsSats(1234))
        assertEquals("2", HistoryExporter.formatMsatAsSats(2000))
    }

    @Test
    fun `csv and json leave usd blank or null when btc price quote is missing`() {
        val payment =
            PaymentRecord(
                id = 1,
                paymentId = "hash-1",
                paymentType = "lightning",
                direction = "sent",
                amountMsat = 100_000L,
                amountUSD = null,
                btcPrice = null,
                counterparty = null,
                status = "completed",
                createdAt = 1_700_000_000L,
                feeMsat = 12L,
                txid = null,
            )

        val entries = HistoryExporter.buildEntries(emptyList(), listOf(payment))
        val csv = HistoryExporter.format(entries, HistoryExportFormat.CSV)
        val lines = csv.trim().lines()
        assertEquals(2, lines.size)
        assertEquals(
            "2023-11-14T22:13:20Z,sent_lightning,completed,100,,,0.012,hash-1",
            lines[1],
        )

        val jsonText = HistoryExporter.format(entries, HistoryExportFormat.JSON)
        val arr = Json.parseToJsonElement(jsonText).jsonArray
        val obj = arr[0].jsonObject
        assertEquals("0.012", obj["fee_sats"]?.jsonPrimitive?.content)
        assertEquals("null", obj["usd_value"].toString())
        assertEquals("null", obj["btc_usd_price"].toString())
    }

    @Test
    fun `csv neutralizes formula injection prefixes`() {
        val trade =
            TradeRecord(
                id = 1,
                channelId = "ch-1",
                action = "buy",
                amountUSD = 50.0,
                amountBTC = 0.0005,
                btcPrice = 100_000.0,
                feeUSD = 0.0,
                paymentId = "=cmd|' /C calc'!A0",
                status = "completed",
                createdAt = 1_700_000_000L,
            )

        val entries = HistoryExporter.buildEntries(listOf(trade), emptyList())
        val csv = HistoryExporter.format(entries, HistoryExportFormat.CSV)
        assertTrue(csv.contains("'=cmd|' /C calc'!A0"))
    }

    @Test
    fun `database range query exports more than 50 rows and respects date window`() {
        val db = DatabaseService(context)
        val now = 1_760_000_000L
        for (i in 1..60) {
            db.recordPayment(
                paymentId = "p-$i",
                paymentType = "lightning",
                direction = "received",
                amountMsat = 10_000L,
                status = "completed",
            )
            db.writableDatabase.execSQL(
                "UPDATE payments SET created_at = ? WHERE payment_id = ?",
                arrayOf<Any>(now - i * 86_400L, "p-$i"),
            )
        }

        assertEquals(60, db.getPaymentsInRange().size)
        val lastTenDays = db.getPaymentsInRange(startTimestamp = now - 10 * 86_400L, endTimestamp = now)
        assertEquals(10, lastTenDays.size)
        db.close()
    }

    @Test
    fun `date bounds cover last 30 days ytd and custom`() {
        val now = Instant.parse("2026-06-15T12:00:00Z")
        val (_, customEnd) =
            HistoryExporter.resolveDateBounds(
                filter = HistoryDateFilter.CUSTOM,
                customStartDate = LocalDate.of(2026, 6, 1),
                customEndDate = LocalDate.of(2026, 6, 10),
                now = now,
                zoneId = ZoneOffset.UTC,
            )
        assertEquals(
            LocalDate.of(2026, 6, 11).atStartOfDay(ZoneOffset.UTC).toEpochSecond() - 1,
            customEnd,
        )
        val (ytdStart, _) =
            HistoryExporter.resolveDateBounds(
                filter = HistoryDateFilter.YEAR_TO_DATE,
                now = now,
                zoneId = ZoneOffset.UTC,
            )
        assertEquals(
            LocalDate.of(2026, 1, 1).atStartOfDay(ZoneOffset.UTC).toEpochSecond(),
            ytdStart,
        )
    }

    private fun deleteDatabaseFiles() {
        listOf(dbFile, File("${dbFile.path}-wal"), File("${dbFile.path}-shm")).forEach { file ->
            if (file.exists()) assertTrue(file.delete())
        }
        assertFalse(dbFile.exists())
    }
}
