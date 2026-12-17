package com.stablechannels.app.services

import android.util.Log
import okhttp3.OkHttpClient
import okhttp3.Request
import org.json.JSONObject
import org.lightningdevkit.ldknode.OutPoint

/** Outcome of asking esplora whether it has ever heard of a txid. */
enum class TxBroadcastStatus {
    EXISTS,
    NOT_FOUND,
    INCONCLUSIVE,
}

/**
 * Checks whether esplora has ever heard of a txid (broadcast, mempool, or confirmed) — used to tell
 * a genuinely abandoned/never-broadcast splice tx apart from a stale failure event for a splice
 * that did make it on-chain.
 *
 * The result is deliberately tri-state rather than a boolean:
 * - EXISTS: any endpoint returned a successful (2xx) response for the tx.
 * - NOT_FOUND: every reachable endpoint returned an explicit 404 across [retries] consecutive
 *   rounds. A single round of 404s isn't proof — the tx may still be propagating right after
 *   negotiation — so this is only concluded once the same negative result is confirmed on retry.
 * - INCONCLUSIVE: anything else (timeouts, exceptions, 429/5xx, or a mix of endpoint results). We
 *   cannot prove the tx doesn't exist here, so callers must never treat this as a real failure —
 *   the safer failure mode is treating a real failure as a stale replay (recoverable manually)
 *   rather than mislabeling a possibly-real splice as failed.
 */
class SpliceBroadcastChecker(
    private val httpClient: OkHttpClient,
    private val retries: Int = 3,
    private val retryDelayMs: Long = 2_000L,
    private val sleep: (Long) -> Unit = { Thread.sleep(it) },
    private val logWarning: (String) -> Unit = { Log.w("SpliceBroadcastChecker", it) },
) {
    /**
     * A confirmed spend of the old funding that cannot create another LDK funding output. LDK
     * splices create a native P2WSH funding output. A spend that could be a splice stays ambiguous
     * here, including a replacement the app has not recorded yet.
     */
    internal fun confirmedFundingClose(funding: OutPoint, endpointUrls: List<String>): String? {
        if (!TXID.matches(funding.txid)) return null
        return endpointUrls
            .filter { it.isNotBlank() }
            .distinct()
            .firstNotNullOfOrNull { baseUrl ->
                try {
                    val request =
                        Request.Builder()
                            .url(
                                "${baseUrl.trimEnd('/')}/tx/${funding.txid}/outspend/${funding.vout}"
                            )
                            .build()
                    httpClient
                        .newCall(request)
                        .execute()
                        .use { response ->
                            if (!response.isSuccessful) return@use null
                            val spend = JSONObject(response.body?.string() ?: return@use null)
                            if (
                                !spend.optBoolean("spent") ||
                                    spend.optJSONObject("status")?.optBoolean("confirmed") != true
                            )
                                return@use null
                            spend.optString("txid").takeIf { TXID.matches(it) }?.lowercase()
                        }
                        ?.takeIf { closesFunding(baseUrl, it, funding) }
                } catch (e: Exception) {
                    logWarning("Funding spend check failed: ${e.message}")
                    null
                }
            }
    }

    private fun closesFunding(baseUrl: String, txid: String, funding: OutPoint): Boolean {
        val request = Request.Builder().url("${baseUrl.trimEnd('/')}/tx/$txid").build()
        return httpClient.newCall(request).execute().use { response ->
            if (!response.isSuccessful) return@use false
            val tx = JSONObject(response.body?.string() ?: return@use false)
            val inputs = tx.optJSONArray("vin") ?: return@use false
            val outputs = tx.optJSONArray("vout") ?: return@use false
            if (
                !tx.optString("txid").equals(txid, ignoreCase = true) ||
                    tx.optJSONObject("status")?.optBoolean("confirmed") != true ||
                    (0 until inputs.length()).none { index ->
                        val input = inputs.optJSONObject(index)
                        input?.optString("txid")?.equals(funding.txid, ignoreCase = true) == true &&
                            input.optLong("vout", -1) == funding.vout.toLong()
                    }
            )
                return@use false
            outputs.length() > 0 &&
                (0 until outputs.length()).all { index ->
                    val script = outputs.optJSONObject(index)?.optString("scriptpubkey").orEmpty()
                    SCRIPT.matches(script) && !P2WSH.matches(script)
                }
        }
    }

    private companion object {
        val TXID = Regex("[0-9a-fA-F]{64}")
        val SCRIPT = Regex("(?:[0-9a-fA-F]{2})+")
        val P2WSH = Regex("0020[0-9a-fA-F]{64}")
    }

    fun checkStatus(txid: String, endpointUrls: List<String>): TxBroadcastStatus {
        val normalizedTxid = txid.substringBefore(":")
        val urls = endpointUrls.filter { it.isNotBlank() }.distinct()
        if (urls.isEmpty()) return TxBroadcastStatus.INCONCLUSIVE

        repeat(retries) { attempt ->
            var allNotFound = true
            var anyReached = false
            for (baseUrl in urls) {
                try {
                    // Not /status: esplora answers it with 200 even for a txid it has never seen
                    // (#467).
                    val request =
                        Request.Builder()
                            .url("${baseUrl.trimEnd('/')}/tx/$normalizedTxid/hex")
                            .build()
                    httpClient.newCall(request).execute().use { response ->
                        anyReached = true
                        if (response.isSuccessful) return TxBroadcastStatus.EXISTS
                        if (response.code != 404) allNotFound = false
                    }
                } catch (e: Exception) {
                    logWarning("Existence check failed: ${e.message}")
                    allNotFound = false
                }
            }
            if (!anyReached || !allNotFound) return TxBroadcastStatus.INCONCLUSIVE
            if (attempt < retries - 1) sleep(retryDelayMs)
        }
        return TxBroadcastStatus.NOT_FOUND
    }
}
