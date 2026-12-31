package com.stablechannels.app.ui.history

import android.content.Context
import android.content.Intent
import androidx.core.content.FileProvider
import com.stablechannels.app.AppState
import com.stablechannels.app.models.PaymentRecord
import com.stablechannels.app.models.TradeRecord
import com.stablechannels.app.services.DatabaseService
import com.stablechannels.app.util.Constants
import java.io.File
import java.time.Instant
import java.time.LocalDate
import java.time.ZoneId
import java.time.ZoneOffset
import java.time.format.DateTimeFormatter
import java.util.Locale
import kotlin.math.roundToLong
import kotlinx.serialization.Serializable
import kotlinx.serialization.encodeToString
import kotlinx.serialization.json.Json

enum class HistoryExportFormat(val label: String, val extension: String, val mimeType: String) {
    CSV("CSV", "csv", "text/csv"),
    JSON("JSON", "json", "application/json"),
}

enum class HistoryDateFilter(val label: String) {
    LAST_30_DAYS("Last 30 days"),
    YEAR_TO_DATE("Year to date"),
    CUSTOM("Custom"),
    ALL("All"),
}

@Serializable
data class HistoryExportEntry(
    val timestamp: String,
    val event_type: String,
    val status: String,
    val sats: String,
    val usd_value: String?,
    val btc_usd_price: String?,
    val fee_sats: String,
    val payment_hash_or_txid: String?,
)

object HistoryExporter {
    private const val CSV_HEADER =
        "timestamp,event_type,status,sats,usd_value,btc_usd_price,fee_sats,payment_hash_or_txid"

    private val prettyJson = Json {
        prettyPrint = true
        encodeDefaults = true
    }

    fun resolveDateBounds(
        filter: HistoryDateFilter,
        customStartDate: LocalDate? = null,
        customEndDate: LocalDate? = null,
        now: Instant = Instant.now(),
        zoneId: ZoneId = ZoneId.systemDefault(),
    ): Pair<Long?, Long?> {
        return when (filter) {
            HistoryDateFilter.ALL -> null to null
            HistoryDateFilter.LAST_30_DAYS -> (now.epochSecond - 30L * 86_400L) to now.epochSecond
            HistoryDateFilter.YEAR_TO_DATE -> {
                val today = now.atZone(zoneId).toLocalDate()
                val jan1 = LocalDate.of(today.year, 1, 1).atStartOfDay(zoneId).toEpochSecond()
                jan1 to now.epochSecond
            }
            HistoryDateFilter.CUSTOM -> {
                val startSec = customStartDate?.atStartOfDay(zoneId)?.toEpochSecond()
                val endSec =
                    customEndDate?.plusDays(1)?.atStartOfDay(zoneId)?.toEpochSecond()?.minus(1)
                startSec to endSec
            }
        }
    }

    fun loadEntries(
        db: DatabaseService,
        filter: HistoryDateFilter,
        customStartDate: LocalDate? = null,
        customEndDate: LocalDate? = null,
    ): List<HistoryExportEntry> {
        val (start, end) = resolveDateBounds(filter, customStartDate, customEndDate)
        val trades = db.getTradesInRange(start, end)
        val payments = db.getPaymentsInRange(start, end)
        return buildEntries(trades, payments)
    }

    fun buildEntries(
        trades: List<TradeRecord>,
        payments: List<PaymentRecord>,
    ): List<HistoryExportEntry> {
        val sortable = mutableListOf<Pair<Long, HistoryExportEntry>>()
        for (trade in trades) {
            val eventType = if (trade.action == "buy") "trade_buy" else "trade_sell"
            val satsMsat = (trade.amountBTC * Constants.SATS_IN_BTC * 1000.0).roundToLong()
            val feeMsat =
                if (trade.feeUSD > 0 && trade.btcPrice > 0) {
                    ((trade.feeUSD / trade.btcPrice) * Constants.SATS_IN_BTC * 1000.0).roundToLong()
                } else {
                    0L
                }
            val hasQuote = trade.btcPrice > 0.0
            sortable.add(
                trade.createdAt to
                    HistoryExportEntry(
                        timestamp = formatIsoTimestamp(trade.createdAt),
                        event_type = eventType,
                        status = trade.status,
                        sats = formatMsatAsSats(satsMsat),
                        usd_value = if (hasQuote) formatDecimalUsd(trade.amountUSD) else null,
                        btc_usd_price = if (hasQuote) formatDecimalUsd(trade.btcPrice) else null,
                        fee_sats = formatMsatAsSats(feeMsat),
                        payment_hash_or_txid = trade.paymentId?.takeIf { it.isNotBlank() },
                    )
            )
        }

        for (payment in payments) {
            val eventType =
                when (payment.paymentType) {
                    "splice_in",
                    "splice_out",
                    "channel_close" -> payment.paymentType
                    else -> "${payment.direction}_${payment.paymentType}"
                }
            val price = payment.btcPrice?.takeIf { it > 0.0 }
            val usd =
                payment.amountUSD?.takeIf { it.isFinite() }
                    ?: price?.let {
                        (payment.amountMsat.toDouble() / 1000.0 / Constants.SATS_IN_BTC) * it
                    }
            val hashOrTxid =
                payment.txid?.takeIf { it.isNotBlank() }
                    ?: payment.paymentId?.takeIf { it.isNotBlank() }
            sortable.add(
                payment.createdAt to
                    HistoryExportEntry(
                        timestamp = formatIsoTimestamp(payment.createdAt),
                        event_type = eventType,
                        status = payment.status,
                        sats = formatMsatAsSats(payment.amountMsat),
                        usd_value = usd?.let(::formatDecimalUsd),
                        btc_usd_price = price?.let(::formatDecimalUsd),
                        fee_sats = formatMsatAsSats(payment.feeMsat),
                        payment_hash_or_txid = hashOrTxid,
                    )
            )
        }

        return sortable
            .sortedWith(
                compareByDescending<Pair<Long, HistoryExportEntry>> { it.first }
                    .thenBy { it.second.event_type }
            )
            .map { it.second }
    }

    fun format(entries: List<HistoryExportEntry>, format: HistoryExportFormat): String {
        return when (format) {
            HistoryExportFormat.CSV -> formatCsv(entries)
            HistoryExportFormat.JSON -> prettyJson.encodeToString(entries)
        }
    }

    fun formatCsv(entries: List<HistoryExportEntry>): String {
        val sb = StringBuilder()
        sb.append(CSV_HEADER).append('\n')
        for (entry in entries) {
            val row =
                listOf(
                    csvCell(entry.timestamp),
                    csvCell(entry.event_type),
                    csvCell(entry.status),
                    csvCell(entry.sats),
                    csvCell(entry.usd_value ?: ""),
                    csvCell(entry.btc_usd_price ?: ""),
                    csvCell(entry.fee_sats),
                    csvCell(entry.payment_hash_or_txid ?: ""),
                )
            sb.append(row.joinToString(",")).append('\n')
        }
        return sb.toString()
    }

    /** Formats millisatoshis as satoshis preserving up to 3 decimals of sub-sat precision. */
    fun formatMsatAsSats(msat: Long): String {
        if (msat <= 0L) return "0"
        val whole = msat / 1000L
        val rem = (msat % 1000L).toInt()
        if (rem == 0) return whole.toString()
        val frac = rem.toString().padStart(3, '0').trimEnd('0')
        return "$whole.$frac"
    }

    fun formatIsoTimestamp(epochSeconds: Long): String {
        return DateTimeFormatter.ISO_INSTANT.format(
            Instant.ofEpochSecond(epochSeconds).atOffset(ZoneOffset.UTC)
        )
    }

    fun shareExport(
        context: Context,
        content: String,
        format: HistoryExportFormat,
    ): Boolean {
        return try {
            val exportDir = File(context.cacheDir, "logs")
            exportDir.mkdirs()
            val outFile = File(exportDir, "stable-channels-history.${format.extension}")
            outFile.writeText(content, Charsets.UTF_8)

            val uri =
                FileProvider.getUriForFile(
                    context,
                    "${context.packageName}.fileprovider",
                    outFile,
                )
            val intent =
                Intent(Intent.ACTION_SEND).apply {
                    type = format.mimeType
                    putExtra(Intent.EXTRA_STREAM, uri)
                    addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
                }
            AppState.suppressNextBackgroundCycle = true
            context.startActivity(Intent.createChooser(intent, "Export History"))
            true
        } catch (_: Exception) {
            false
        }
    }

    private fun formatDecimalUsd(value: Double): String {
        return String.format(Locale.US, "%.2f", value)
    }

    private fun csvCell(raw: String): String {
        val safe =
            if (
                raw.isNotEmpty() &&
                    (raw[0] == '=' ||
                        raw[0] == '+' ||
                        raw[0] == '-' ||
                        raw[0] == '@' ||
                        raw[0] == '\t' ||
                        raw[0] == '\r')
            ) {
                "'$raw"
            } else {
                raw
            }
        return if (safe.any { it == ',' || it == '"' || it == '\n' || it == '\r' }) {
            "\"${safe.replace("\"", "\"\"")}\""
        } else {
            safe
        }
    }
}
