package com.stablechannels.app.ui.stan

import androidx.core.database.sqlite.transaction
import com.stablechannels.app.AppState
import com.stablechannels.app.domain.onboarding.BuildFeatures
import com.stablechannels.app.domain.send.OutboundPaymentStatus
import com.stablechannels.app.models.PaymentRecord
import com.stablechannels.app.models.TradeRecord
import com.stablechannels.app.services.StanStore
import com.stablechannels.app.services.TradeProtocol
import com.stablechannels.app.util.Constants
import java.time.Instant
import java.time.LocalDate
import java.time.ZoneId
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.job
import kotlinx.coroutines.withContext
import kotlinx.serialization.Serializable
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.encodeToJsonElement
import kotlinx.serialization.json.put
import kotlinx.serialization.json.putJsonArray
import uniffi.sc_force_close.stanReply

@Serializable
internal data class StanReview(
    val id: Long,
    val date: String,
    val label: String,
    val usd: Double?,
    val received: String = date,
)

@Serializable
internal data class StanReply(
    val text: String,
    val context: String = "",
    val action: String = "none",
    val amount: String = "",
    val destination: String = "",
    val csv: String = "",
    val review: List<StanReview> = emptyList(),
    val generated: Boolean = false,
)

private val replyFormat = Json { ignoreUnknownKeys = true }

internal suspend fun askStan(
    app: AppState,
    question: String,
    previous: String,
    store: StanStore,
): StanReply =
    withContext(Dispatchers.IO) {
        val data = store.load()
        val zone = ZoneId.systemDefault()
        val node = app.nodeService
        val readyChannels = node.channels.filter { it.isChannelReady }
        val capacity = readyChannels.sumOf { it.outboundCapacityMsat.toLong() } / 1000
        val syncAge = node.lightningSyncAgeSecs()
        val request = buildJsonObject {
            put("question", question)
            put("context", previous)
            put("today", LocalDate.now(zone).toString())
            put("stabilityEnabled", BuildFeatures.STABILITY)
            put("online", app.isOnline.value)
            put("ready", readyChannels.isNotEmpty())
            put(
                "synced",
                !app.isSyncing.value &&
                    syncAge != null &&
                    syncAge <= Constants.STABILITY_MAX_LIGHTNING_SYNC_AGE_SECS,
            )
            put(
                "price",
                app.priceService.currentAccountingPrice().takeIf { it.isFinite() && it > 0 } ?: 0.0,
            )
            put("balanceSats", app.totalBalanceSats.value)
            put("spendableSats", minOf(app.lightningBalanceSats.value, capacity))
            put("onchainSats", app.spendableOnchainSats.value)
            put(
                "stableUsd",
                if (BuildFeatures.STABILITY) app.stableChannel.value.expectedUSD.amount else 0.0,
            )
            put("contacts", Json.encodeToJsonElement(data.contacts))
            put("basis", Json.encodeToJsonElement(data.basis))
        }
        respond(
            request,
            engine = { input ->
                ensureActive()
                stanReply(input)
            },
            modelPath = { store.modelPath(coroutineContext.job) },
        ) {
            ensureActive()
            val database = checkNotNull(app.databaseService)
            // Read one snapshot across both tables. SQLite LIMIT -1 removes the page size.
            val (payments, trades) =
                database.readableDatabase.transaction(exclusive = false) {
                    database.getRecentPayments(limit = -1) to database.getRecentTrades(limit = -1)
                }
            val settledPayments = payments.map {
                it.withSettlementStatus(node::outboundPaymentStatus)
            }
            ledger(settledPayments, trades, app.onchainReceiveAddress.value, zone)
        }
    }

/** The first answer selects one local resource. Questions can never supply a model path. */
internal fun respond(
    request: JsonObject,
    engine: (String) -> String,
    modelPath: () -> String = { "" },
    loadLedger: () -> JsonObject,
): StanReply {
    fun run(input: JsonObject): StanReply {
        val reply = replyFormat.decodeFromString<StanReply>(engine(input.toString()))
        // Rust supplies the educational topic. Model text cannot open actions or export reports.
        return if (reply.generated)
            StanReply(text = reply.text, context = reply.context, generated = true)
        else reply
    }

    val first = run(request)
    val complete =
        when (first.action) {
            "ledger" -> JsonObject(request + loadLedger())
            "languageModel" -> JsonObject(request + ("modelPath" to JsonPrimitive(modelPath())))
            else -> return first
        }
    return run(complete)
}

// Stability debits can be booked as completed before the success or failure event arrives.
// Historical rows still use their recorded outcome when the node no longer has that payment.
internal fun PaymentRecord.withSettlementStatus(
    lookup: (String) -> OutboundPaymentStatus?
): PaymentRecord {
    if (paymentType != "stability" || direction != "sent" || status != "completed") return this
    val id = paymentId?.takeIf(TradeProtocol::isCanonicalIdentifier) ?: return this
    return when (lookup(id)) {
        OutboundPaymentStatus.PENDING -> copy(status = "pending")
        OutboundPaymentStatus.FAILED -> copy(status = "failed")
        else -> this
    }
}

internal fun ledger(
    payments: List<PaymentRecord>,
    trades: List<TradeRecord>,
    currentAddress: String?,
    zone: ZoneId,
): JsonObject {
    fun localDate(seconds: Long) =
        Instant.ofEpochSecond(seconds).atZone(zone).toLocalDate().toString()
    val ownAddresses = buildSet {
        currentAddress?.let { add(it) }
        payments
            .filter { it.isIncoming && it.paymentType == "onchain" }
            .mapNotNullTo(this) { it.address }
    }
    return buildJsonObject {
        putJsonArray("payments") {
            for (payment in payments) {
                add(
                    buildJsonObject {
                        put("id", payment.id)
                        put("date", localDate(payment.createdAt))
                        put("createdAt", payment.createdAt)
                        put("paymentType", payment.paymentType)
                        put("direction", payment.direction)
                        put("amountMsat", payment.amountMsat)
                        put("amountUSD", payment.amountUSD)
                        put("btcPrice", payment.btcPrice)
                        put("feeMsat", payment.feeMsat)
                        put("status", payment.status)
                        put("paymentId", payment.paymentId)
                        put("address", payment.address)
                        put("counterparty", payment.counterparty)
                        put(
                            "selfSend",
                            payment.direction == "sent" &&
                                !payment.address.isNullOrBlank() &&
                                payment.address in ownAddresses,
                        )
                    }
                )
            }
        }
        putJsonArray("trades") {
            for (trade in trades) {
                add(
                    buildJsonObject {
                        put("id", trade.id)
                        put("date", localDate(trade.createdAt))
                        put("createdAt", trade.createdAt)
                        put("amountUSD", trade.amountUSD)
                        put("btcPrice", trade.btcPrice)
                        put("feeUSD", trade.feeUSD)
                        put("feeMsat", trade.feeMsat)
                        put("status", trade.status)
                        put("paymentId", trade.paymentId)
                        put("action", trade.action)
                    }
                )
            }
        }
    }
}
