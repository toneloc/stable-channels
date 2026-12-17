package com.stablechannels.app.services

import com.stablechannels.app.AppState
import com.stablechannels.app.models.PaymentRecord
import com.stablechannels.app.util.Constants
import com.stablechannels.app.util.QRCodeUtils
import com.stablechannels.app.util.boundedConcurrentForEach
import kotlinx.coroutines.CancellationException
import okhttp3.OkHttpClient
import okhttp3.Request
import org.json.JSONObject

/**
 * One payment-confirmation pass: fetches the chain tip, then checks each payment awaiting
 * confirmation against the block explorer and stores the new confirmation state.
 *
 * Every HTTP request suspends and is cancelled with the calling coroutine, so a caller's deadline
 * (or the History screen going away) aborts an in-flight lookup and stops the remaining rows.
 */
class PaymentConfirmationPass(
    private val httpClient: OkHttpClient,
    private val chainUrls: () -> List<String>,
    private val database: () -> DatabaseService?,
    private val onReceiveTxidMismatch: (txid: String) -> Unit = {},
    /**
     * Called when rows changed. [syncInline] is true only for an automatic pass that finished: it
     * may block on the wallet sync. A manual (bounded) or cut-short pass must hand that work off.
     */
    private val onRowsUpdated: (syncInline: Boolean) -> Unit = {},
    private val maxConcurrentLookups: Int = Constants.ESPLORA_MAX_CONCURRENT_LOOKUPS,
) {
    private data class TxConfirmationStatus(val confirmed: Boolean, val blockHeight: Int?)

    /** [status] is the explorer's own status for the same transaction; null if it was missing. */
    private data class ReceiveTxLookup(
        val paysToAddress: Boolean,
        val status: TxConfirmationStatus?,
    )

    private sealed interface ResolvedPaymentLookup {
        data object NoTxid : ResolvedPaymentLookup

        data object NotFound : ResolvedPaymentLookup

        data object Unavailable : ResolvedPaymentLookup

        data class AddressMismatch(val txid: String, val expectedAddress: String) :
            ResolvedPaymentLookup

        data class Status(val txStatus: TxConfirmationStatus) : ResolvedPaymentLookup
    }

    /** Outcome of a per-transaction explorer lookup. */
    private sealed interface TxLookup<out T> {
        data class Found<T>(val value: T) : TxLookup<T>

        /** Every explorer answered 404: the transaction is unknown to them. */
        data object NotFound : TxLookup<Nothing>

        /** Outage, error response or unreadable body: says nothing about the transaction. */
        data object Unavailable : TxLookup<Nothing>
    }

    /** [manual] marks a user-initiated, deadline-bounded pass that must never block on sync. */
    suspend fun run(manual: Boolean = false): ConfirmationPollResult {
        val db = database() ?: return ConfirmationPollResult.DatabaseUnavailable
        val staleFailed = db.failStaleTxidlessOnchain() > 0
        val tipHeight =
            fetchChainTipHeight()
                ?: run {
                    if (staleFailed) onRowsUpdated(false)
                    return ConfirmationPollResult.ChainTipUnavailable
                }
        val pending = db.getPaymentsNeedingConfirmation(limit = 100)
        var anyUpdated = staleFailed
        var failedLookups = 0
        var finished = false

        // Absences seen in the concurrent lookups, rechecked one at a time before failing a row.
        val absent = mutableListOf<PaymentRecord>()

        fun apply(
            payment: PaymentRecord,
            resolved: ResolvedPaymentLookup,
            recheckAbsence: Boolean,
        ) {
            when (resolved) {
                ResolvedPaymentLookup.NoTxid -> Unit
                ResolvedPaymentLookup.NotFound ->
                    when {
                        recheckAbsence -> absent += payment
                        db.failStaleOnchainRow(payment.id) -> anyUpdated = true
                        else -> failedLookups++
                    }
                ResolvedPaymentLookup.Unavailable -> failedLookups++
                is ResolvedPaymentLookup.AddressMismatch -> {
                    val cleared = db.clearPaymentTxidForRow(payment.id)
                    anyUpdated = anyUpdated || cleared
                    onReceiveTxidMismatch(resolved.txid)
                    AuditService.log(
                        "ONCHAIN_TXID_ADDRESS_MISMATCH",
                        mapOf(
                            "payment_id" to payment.id,
                            "txid" to resolved.txid,
                            "address" to resolved.expectedAddress,
                        ),
                    )
                }
                is ResolvedPaymentLookup.Status -> {
                    if (applyConfirmedStatus(payment, resolved.txStatus, tipHeight, db)) {
                        anyUpdated = true
                    }
                }
            }
        }

        try {
            // Lookups finished before a deadline are still applied; cancelled ones never are.
            pending.boundedConcurrentForEach(
                maxConcurrentLookups,
                { payment -> lookupPaymentConfirmation(payment) },
            ) { payment, resolved ->
                apply(payment, resolved, recheckAbsence = true)
            }
            // An absence may have waited on an earlier, slower lookup while the transaction came
            // back, so failing a row takes a fresh lookup, applied before the next one starts.
            for (payment in absent) {
                apply(payment, lookupPaymentConfirmation(payment), recheckAbsence = false)
            }
            finished = true
        } finally {
            // Rows already written must still reach the UI and balances if the pass is cut short.
            if (anyUpdated) onRowsUpdated(finished && !manual)
        }
        return ConfirmationPollResult.Completed(failedLookups)
    }

    private suspend fun lookupPaymentConfirmation(payment: PaymentRecord): ResolvedPaymentLookup {
        val txid = payment.txid ?: return ResolvedPaymentLookup.NoTxid
        if (payment.paymentType == "onchain" && payment.direction == "received") {
            val expectedAddress = payment.address?.trim().orEmpty()
            if (expectedAddress.isNotEmpty()) {
                val lookup =
                    when (val result = fetchReceiveTx(txid, expectedAddress)) {
                        is TxLookup.Found -> result.value
                        TxLookup.NotFound -> return ResolvedPaymentLookup.NotFound
                        TxLookup.Unavailable -> return ResolvedPaymentLookup.Unavailable
                    }
                if (!lookup.paysToAddress) {
                    return ResolvedPaymentLookup.AddressMismatch(txid, expectedAddress)
                }
                lookup.status?.let {
                    return ResolvedPaymentLookup.Status(it)
                }
            }
        }
        return when (val result = fetchTxConfirmationStatus(txid)) {
            is TxLookup.Found -> ResolvedPaymentLookup.Status(result.value)
            // Only an authoritative "not found" may retire an old row; an outage
            // must leave it pollable so a later recovery can still confirm it.
            TxLookup.NotFound -> ResolvedPaymentLookup.NotFound
            TxLookup.Unavailable -> ResolvedPaymentLookup.Unavailable
        }
    }

    private fun applyConfirmedStatus(
        payment: PaymentRecord,
        txStatus: TxConfirmationStatus,
        tipHeight: Int,
        db: DatabaseService,
    ): Boolean {
        val required = AppState.requiredConfirmationsForType(payment.paymentType)
        val (newConfirmations, newStatus) =
            if (!txStatus.confirmed) {
                0 to "pending"
            } else {
                val blockHeight = txStatus.blockHeight
                val confs =
                    if (blockHeight != null) {
                        (tipHeight - blockHeight + 1).coerceAtLeast(0).coerceAtMost(required)
                    } else {
                        payment.confirmations.coerceAtLeast(1).coerceAtMost(required)
                    }
                confs to if (confs >= required) "completed" else "pending"
            }
        if (payment.confirmations == newConfirmations && payment.status == newStatus) return false
        return db.updatePaymentConfirmationState(
            paymentRowId = payment.id,
            confirmations = newConfirmations,
            status = newStatus,
        )
    }

    private suspend fun fetchChainTipHeight(): Int? {
        for (baseUrl in chainUrls()) {
            val body = fetchBody("${baseUrl.trimEnd('/')}/blocks/tip/height") ?: continue
            body.trim().toIntOrNull()?.let {
                return it
            }
        }
        return null
    }

    private suspend fun fetchTxConfirmationStatus(txid: String): TxLookup<TxConfirmationStatus> {
        val normalizedTxid = txid.substringBefore(":").trim()
        if (normalizedTxid.isEmpty()) return TxLookup.Unavailable

        return lookupAcrossExplorers("/tx/$normalizedTxid/status") { body ->
            parseStatus(JSONObject(body))
        }
    }

    /**
     * Whether [txid] pays [address], or null if that could not be established. Used to confirm a
     * transaction belongs to a pending receive row before attaching it.
     */
    suspend fun paysToAddress(txid: String, address: String): Boolean? =
        (fetchReceiveTx(txid, address) as? TxLookup.Found)?.value?.paysToAddress

    /**
     * One `/tx/:txid` request answers both "does it pay [address]" and its confirmation status (the
     * response embeds the same `status` object as `/tx/:txid/status`), so receives need no second
     * request.
     */
    private suspend fun fetchReceiveTx(txid: String, address: String): TxLookup<ReceiveTxLookup> {
        val normalizedTxid = txid.substringBefore(":").trim()
        val targetAddress = QRCodeUtils.normalizeAddress(address)
        if (normalizedTxid.isEmpty() || targetAddress.isBlank()) return TxLookup.Unavailable

        return lookupAcrossExplorers("/tx/$normalizedTxid") { body ->
            val tx = JSONObject(body)
            val vouts = tx.optJSONArray("vout") ?: return@lookupAcrossExplorers null
            var paysToAddress = false
            for (i in 0 until vouts.length()) {
                val vout = vouts.optJSONObject(i) ?: continue
                val voutAddress =
                    QRCodeUtils.normalizeAddress(vout.optString("scriptpubkey_address", ""))
                if (voutAddress == targetAddress) {
                    paysToAddress = true
                    break
                }
            }
            ReceiveTxLookup(paysToAddress, tx.optJSONObject("status")?.let(::parseStatus))
        }
    }

    /**
     * Tries each explorer in turn and returns the first body [parse] accepts. [TxLookup.NotFound]
     * only if every explorer answered 404; any other failure makes the result unavailable.
     */
    private suspend fun <T> lookupAcrossExplorers(
        path: String,
        parse: (String) -> T?,
    ): TxLookup<T> {
        var notFound = 0
        var otherFailure = false
        for (baseUrl in chainUrls()) {
            when (val response = fetchResponse("${baseUrl.trimEnd('/')}$path")) {
                is HttpBody.NotFound -> notFound++
                is HttpBody.Failed -> otherFailure = true
                is HttpBody.Ok -> {
                    val parsed =
                        try {
                            parse(response.body)
                        } catch (_: Exception) {
                            null
                        }
                    if (parsed != null) return TxLookup.Found(parsed)
                    otherFailure = true
                }
            }
        }
        return if (notFound > 0 && !otherFailure) TxLookup.NotFound else TxLookup.Unavailable
    }

    private fun parseStatus(json: JSONObject): TxConfirmationStatus {
        val blockHeight =
            if (json.has("block_height") && !json.isNull("block_height")) {
                json.optInt("block_height", 0).takeIf { it > 0 }
            } else {
                null
            }
        return TxConfirmationStatus(json.optBoolean("confirmed", false), blockHeight)
    }

    /** Body of a successful response, or null on any failure. Rethrows cancellation. */
    private suspend fun fetchBody(url: String): String? = (fetchResponse(url) as? HttpBody.Ok)?.body

    /** [manual] marks a user-initiated, deadline-bounded pass that must never block on sync. */
    private suspend fun fetchResponse(url: String): HttpBody =
        try {
            httpClient.awaitBody(Request.Builder().url(url).build())
        } catch (e: CancellationException) {
            throw e
        } catch (_: Exception) {
            HttpBody.Failed()
        }
}
