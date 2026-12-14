package com.stablechannels.app.services

import com.stablechannels.app.util.Constants
import fr.acinq.bitcoin.Bitcoin
import fr.acinq.bitcoin.ByteVector
import fr.acinq.bitcoin.Chain
import fr.acinq.bitcoin.Script
import fr.acinq.bitcoin.Transaction
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.withContext
import kotlinx.serialization.Serializable
import kotlinx.serialization.encodeToString
import kotlinx.serialization.json.Json
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.RequestBody.Companion.toRequestBody
import org.json.JSONArray
import org.json.JSONObject

/**
 * Finds and moves to the wallet our side of a channel the LSP force-closed after the app lost its
 * channel data (#364, #347), which LDK no longer tracks. It does in the app what the force close
 * recovery script does by hand. It finds the close from a funding txid saved before the loss: what
 * spent the funding output is the close, and its outputs are matched against our keys (a few
 * requests). A restore on a new device has no saved funding txid; getting it from the LSP is a
 * follow-up. Scanning the scripts of all 1000 keys instead would take 1000 requests, more than the
 * public explorers allow an hour.
 *
 * The search repeats on a growing delay, then once a day after two weeks, until the LSP's close
 * shows up. A found output is swept once its close confirms. It is counted on the Home card until
 * the sweep is broadcast, as the wallet counts it from its next sync, and tracked until the sweep
 * confirms, so a sweep that drops out is broadcast again.
 */
class ToRemoteRecovery(
    private val http: OkHttpClient,
    private val chainUrls: () -> List<String>,
    private val loadState: () -> String?,
    private val saveState: (String) -> Unit,
    private val now: () -> Long = System::currentTimeMillis,
    private val log: (String, Map<String, Any?>) -> Unit = AuditService::log,
    /** A sweep was broadcast: its txid, the sats it pays the wallet and the address. */
    private val onSwept: (String, Long, String) -> Unit = { _, _, _ -> },
) {
    @Serializable
    data class Output(
        val txid: String,
        val vout: Int,
        val valueSats: Long,
        val keyIndex: Int,
        /** Its sweep is broadcast, so the wallet counts it from its next sync. */
        val swept: Boolean = false,
        /** The funding txid whose search found it; null when saved by an older build. */
        val fundingTxid: String? = null,
        /** The funding output its close spends; null when saved by an older build. */
        val fundingVout: Int? = null,
        /**
         * Its close was seen confirmed, so a later reply naming another spender of the funding
         * output (a reorg, or explorers that disagree) doesn't drop it.
         */
        val closeConfirmed: Boolean = false,
    ) {
        val outpoint: String
            get() = "$txid:$vout"
    }

    @Serializable
    data class State(
        val fundingTxid: String? = null,
        val fundingVout: Int? = null,
        /** After this time a one-time check ends, and a repeating search looks once a day. */
        val until: Long = 0,
        /** A one-time check, for a close that already happened. */
        val oneTime: Boolean = false,
        val attempts: Int = 0,
        val nextAt: Long = 0,
        /** Bumped by [start], so a search that began earlier doesn't undo it. */
        val generation: Int = 0,
        val found: List<Output> = emptyList(),
        /** Kept across attempts so a failing sweep doesn't use up wallet addresses. */
        val destination: String? = null,
        /** The last funding txid fully checked, so it is not looked up again. */
        val checkedFundingTxid: String? = null,
        /** Outputs dropped as dust, as txid:vout, so a search doesn't find them again. */
        val dust: Set<String> = emptySet(),
    ) {
        val active: Boolean
            get() = fundingTxid != null || found.isNotEmpty()
    }

    private val json = Json { ignoreUnknownKeys = true }
    private val running = Mutex()
    private var lastSettleAt = 0L

    @Volatile
    var state: State =
        loadState()?.let { runCatching { json.decodeFromString<State>(it) }.getOrNull() } ?: State()
        private set

    /** Sats found on chain and not swept yet: the wallet counts a sweep from its next sync. */
    val pendingSats: Long
        get() = state.found.filterNot { it.swept }.sumOf { it.valueSats }

    /** Whether a funding txid that LDK no longer knows still needs looking up. */
    fun needsCheck(fundingTxid: String): Boolean {
        val s = state
        return s.found.isEmpty() &&
            fundingTxid != s.fundingTxid &&
            fundingTxid != s.checkedFundingTxid
    }

    /**
     * Called on each balance refresh. A saved funding txid with no channel left in LDK means the
     * channel data was lost (#347), so that funding txid gets looked up. Returns whether recovery
     * may run now: never while LDK handles a close itself, so the two never race.
     */
    fun onRefresh(
        savedFundingTxid: String?,
        savedFundingVout: Int?,
        ldkHasChannels: Boolean,
        ldkHandlesClose: Boolean,
    ): Boolean {
        if (ldkHandlesClose) return false
        if (savedFundingTxid != null && !ldkHasChannels && needsCheck(savedFundingTxid)) {
            start(savedFundingTxid, savedFundingVout)
        }
        return state.active
    }

    /**
     * Starts looking for the close of the channel funded by [fundingTxid], which LDK doesn't track.
     * With [repeat] false it looks once, for a close that already happened.
     */
    fun start(fundingTxid: String, fundingVout: Int?, repeat: Boolean = true) {
        val until = if (repeat) now() + SEARCH_MS else now()
        update {
            it.copy(
                fundingTxid = fundingTxid,
                fundingVout = fundingVout,
                until = maxOf(until, it.until),
                oneTime = !repeat,
                attempts = 0,
                nextAt = 0,
                generation = it.generation + 1,
                // Once nothing is left to sweep, an earlier recovery's address is not reused.
                destination = if (it.found.isEmpty()) null else it.destination,
            )
        }
        log("TO_REMOTE_RECOVERY_START", mapOf("funding_txid" to fundingTxid, "repeat" to repeat))
    }

    /**
     * After a restore from seed: starts over, as found outputs and the sweep address may belong to
     * the wallet that was replaced, then looks for the close of [fundingTxid] when it is known.
     */
    fun startAfterRestore(fundingTxid: String?, fundingVout: Int?, repeat: Boolean) {
        update { State(generation = it.generation + 1) }
        if (fundingTxid != null) start(fundingTxid, fundingVout, repeat)
    }

    /** Does whatever is due. Cheap to call often; returns at once while another run is going. */
    suspend fun run(
        keys: () -> ToRemoteKeys?,
        destination: () -> String?,
        feeRateSatVb: () -> Long?,
    ) {
        if (!state.active || !running.tryLock()) return
        try {
            withContext(Dispatchers.IO) {
                // A restore can reset the state while this waits on the explorer. The keys and what
                // this run found then belong to the replaced wallet, so it stops before saving or
                // broadcasting anything.
                val generation = state.generation
                val k = keys() ?: return@withContext
                if (state.found.isNotEmpty()) settle(k, generation, destination, feeRateSatVb)
                if (state.fundingTxid != null) search(k, generation)
            }
        } catch (e: CancellationException) {
            throw e
        } catch (e: Throwable) {
            // A malformed explorer reply, or a native library that fails to load, must not crash
            // the app on every refresh.
            log("TO_REMOTE_ERROR", mapOf("error" to (e.message ?: e.javaClass.simpleName)))
        } finally {
            running.unlock()
        }
    }

    private fun search(keys: ToRemoteKeys, generation: Int) {
        val s = state
        val fundingTxid = s.fundingTxid ?: return
        if (s.generation != generation || now() < s.nextAt) return
        val result = findByFunding(fundingTxid, s.fundingVout, keys, s.found)
        val found = result?.found.orEmpty()
        val time = now()
        // An explorer that can't be reached is not an answer, so even a one-time check is retried.
        // Past until, a one-time check ends, and a repeating search goes on once a day, as the LSP
        // may close later still.
        val daily = !s.oneTime && time >= s.until
        val added = found.filter { o ->
            s.found.none { it.outpoint == o.outpoint } && o.outpoint !in s.dust
        }
        // An output whose close was replaced by another commitment will never confirm.
        fun kept(o: Output) = result == null || o.outpoint !in result.replaced
        // A one-time check doesn't end on a close still waiting to confirm, nor while an output
        // this search found is still tracked.
        val waits = (s.found.filter(::kept) + added).any { it.fundingTxid == fundingTxid }
        val ends =
            result != null &&
                (result.closed || s.oneTime && time >= s.until && !result.pending && !waits)
        update {
            if (it.generation != generation) return@update it
            val confirmed = result?.confirmedCloses.orEmpty()
            val left =
                it.found.filter(::kept).map { o ->
                    if (!o.closeConfirmed && o.txid in confirmed) o.copy(closeConfirmed = true)
                    else o
                } + added
            it.copy(
                found = left,
                fundingTxid = if (ends) null else it.fundingTxid,
                checkedFundingTxid = if (ends) fundingTxid else it.checkedFundingTxid,
                // Nothing left to sweep: the next recovery gets a fresh address.
                destination = if (ends && left.isEmpty()) null else it.destination,
                attempts = it.attempts + 1,
                nextAt = time + if (daily) MAX_BACKOFF_MS else backoffMs(it.attempts + 1),
            )
        }
        if (added.isNotEmpty()) {
            log(
                "TO_REMOTE_FOUND",
                mapOf(
                    "outpoints" to added.joinToString { "${it.txid}:${it.vout}" },
                    "sats" to added.sumOf { it.valueSats },
                ),
            )
        }
        if (!state.active) log("TO_REMOTE_RECOVERY_END", mapOf("found" to (result?.paid == true)))
    }

    /**
     * What spends the funding output now: the outputs paying our keys, which of the [tracked]
     * outputs were replaced, and whether our channel's close is confirmed. Only then does the
     * search end, as an unconfirmed close can still be replaced by another commitment. With no
     * saved vout our channel's output is one of the funding tx's P2WSH outputs, and there may be
     * others (another channel opened in the same tx, or an output added to end this search), so it
     * counts as closed once every one of them is. Null when the explorer can't be reached. Outputs
     * already swept and confirmed are left out.
     */
    private fun findByFunding(
        txid: String,
        vout: Int?,
        keys: ToRemoteKeys,
        tracked: List<Output>,
    ): FundingSpend? {
        // A funding tx no explorer knows is not spent. That is an answer, unlike no reply.
        val spends = getArray("/tx/$txid/outspends", emptyIfMissing = true) ?: return null
        val indices = vout?.let { listOf(it) } ?: (0 until spends.length()).toList()
        val spenders = mutableMapOf<Int, String>()
        val confirmedCloses = mutableSetOf<String>()
        val found = mutableListOf<Output>()
        var paid = false
        for (index in indices) {
            val spend = spends.optJSONObject(index) ?: continue
            // A spend without its txid is no answer for this output.
            val closeTxid = spentBy(spend) ?: continue
            spenders[index] = closeTxid
            val confirmed = isSpentAndConfirmed(spend)
            if (confirmed) confirmedCloses += closeTxid
            val close = getObject("/tx/$closeTxid") ?: return null
            val outputs = close.optJSONArray("vout") ?: JSONArray()
            val matched =
                (0 until outputs.length()).mapNotNull { n ->
                    val out = outputs.getJSONObject(n)
                    keys.match(ByteVector(out.getString("scriptpubkey")).toByteArray())?.let {
                        Output(
                            closeTxid,
                            n,
                            out.getLong("value"),
                            it.index,
                            fundingTxid = txid,
                            fundingVout = index,
                            closeConfirmed = confirmed,
                        )
                    }
                }
            if (matched.isEmpty()) continue
            paid = true
            val closeSpends = getArray("/tx/$closeTxid/outspends") ?: return null
            found += matched.filterNot { isSpentAndConfirmed(closeSpends.optJSONObject(it.vout)) }
        }
        // Looked up only once something spends the funding tx; null when no explorer replies.
        val channelOutputs =
            when {
                vout != null -> listOf(vout)
                spenders.isEmpty() -> emptyList()
                else -> p2wshOutputs(txid)
            }
        val channelSpends = channelOutputs.orEmpty().map { spends.optJSONObject(it) }
        val spent =
            channelSpends.isNotEmpty() && channelSpends.all { it != null && spentBy(it) != null }
        val closed = spent && channelSpends.all { isSpentAndConfirmed(it) }
        // Not knowing the channel outputs counts as pending too.
        val pending = channelOutputs == null || spent && !closed
        // A tracked output was replaced when a confirmed close of another txid spends its funding
        // output and its own close is no longer confirmed, or no longer known. One seen confirmed,
        // or swept, is kept: only a reorg or an explorer that disagrees could name another spender.
        val replaced =
            tracked
                .filter { o ->
                    val index = o.fundingVout ?: return@filter false
                    val spender = spenders[index] ?: return@filter false
                    o.fundingTxid == txid &&
                        !o.swept &&
                        !o.closeConfirmed &&
                        spender != o.txid &&
                        isSpentAndConfirmed(spends.optJSONObject(index)) &&
                        isConfirmed(o.txid) == false
                }
                .map { it.outpoint }
                .toSet()
        return FundingSpend(found, replaced, confirmedCloses, closed, pending, paid)
    }

    private class FundingSpend(
        val found: List<Output>,
        /** Tracked outputs, as txid:vout, whose close was replaced by another commitment. */
        val replaced: Set<String>,
        /** The closes looked at whose spend of the funding output is confirmed. */
        val confirmedCloses: Set<String>,
        /** Our channel's close is confirmed. */
        val closed: Boolean,
        /** Our channel's close may be in the mempool, so it could still be replaced. */
        val pending: Boolean,
        /** Some close paid one of our keys, even if that output is swept already. */
        val paid: Boolean,
    )

    /** False when [txid] is unconfirmed or no explorer knows it, null when none replies. */
    private fun isConfirmed(txid: String): Boolean? {
        val reply = get("/tx/$txid/status", emptyIfMissing = true) ?: return null
        return runCatching { JSONObject(reply) }.getOrNull()?.optBoolean("confirmed") ?: false
    }

    private fun spentBy(spend: JSONObject): String? =
        if (spend.optBoolean("spent")) spend.optString("txid").takeIf { it.isNotEmpty() } else null

    /**
     * The funding tx's P2WSH outputs, the kind a channel's is: empty when no explorer knows the tx,
     * null when none replies.
     */
    private fun p2wshOutputs(txid: String): List<Int>? {
        val reply = get("/tx/$txid", emptyIfMissing = true) ?: return null
        val outputs =
            runCatching { JSONObject(reply) }.getOrNull()?.optJSONArray("vout")
                ?: return emptyList()
        return (0 until outputs.length()).filter {
            val script = outputs.optJSONObject(it)?.optString("scriptpubkey").orEmpty()
            script.length == 68 && script.startsWith("0020")
        }
    }

    private fun settle(
        keys: ToRemoteKeys,
        generation: Int,
        destination: () -> String?,
        feeRateSatVb: () -> Long?,
    ) {
        if (now() - lastSettleAt < SETTLE_INTERVAL_MS) return
        lastSettleAt = now()
        val done = mutableListOf<Output>()
        val dust = mutableListOf<String>()
        // Outputs whose sweep is broadcast. They are kept until it confirms, so a sweep that
        // drops out is broadcast again.
        val swept = mutableListOf<Output>()
        for (output in state.found) {
            val spend = getObject("/tx/${output.txid}/outspend/${output.vout}") ?: continue
            if (spend.optBoolean("spent")) {
                if (isSpentAndConfirmed(spend)) done += output else swept += output
                continue
            }
            // The output is locked until one block after the close confirms (1 OP_CSV).
            val status = getObject("/tx/${output.txid}/status") ?: continue
            if (!status.optBoolean("confirmed")) continue
            if (state.generation != generation) return
            val address = state.destination ?: destination() ?: continue
            if (state.destination == null) {
                update { if (it.generation == generation) it.copy(destination = address) else it }
            }
            val script =
                Bitcoin.addressToPublicKeyScript(Chain.Mainnet.chainHash, address).right?.let {
                    Script.write(it)
                } ?: continue
            // The explorer's estimate can round to 0 and has no ceiling: the sweep pays at least
            // 1 sat/vB, and at most what a manual send may.
            val estimate =
                (feeRateSatVb() ?: continue).coerceIn(1, Constants.MAX_FEE_RATE_SAT_VB.toLong())
            val key = keys.keys[output.keyIndex]
            val atFloor =
                ToRemoteSweep.build(key, output.txid, output.vout, output.valueSats, script, 1)
            if (atFloor == null) {
                // Dropped only when even 1 sat/vB would leave dust.
                log(
                    "TO_REMOTE_DUST",
                    mapOf(
                        "outpoint" to "${output.txid}:${output.vout}",
                        "sats" to output.valueSats,
                    ),
                )
                done += output
                dust += output.outpoint
                continue
            }
            // Waiting for lower fees costs nothing, as only our key can spend the output, so it
            // waits while the fee is over a tenth of the output. When even 1 sat/vB is, waiting
            // would never end, so it pays 1 sat/vB.
            val maxFee = output.valueSats / 10
            val feeRate =
                if (output.valueSats - atFloor.txOut.single().amount.sat > maxFee) 1L else estimate
            val tx =
                if (feeRate == 1L) atFloor
                else
                    ToRemoteSweep.build(
                            key,
                            output.txid,
                            output.vout,
                            output.valueSats,
                            script,
                            feeRate,
                        )
                        ?.takeIf { output.valueSats - it.txOut.single().amount.sat <= maxFee }
                        ?: continue
            if (state.generation != generation) return
            val result = broadcast(ByteVector(Transaction.write(tx)).toHex())
            log(
                "TO_REMOTE_SWEEP_BROADCAST",
                mapOf(
                    "outpoint" to "${output.txid}:${output.vout}",
                    "result" to result,
                    "sats" to output.valueSats,
                    "fee_rate" to feeRate,
                ),
            )
            if (!result.startsWith("error:")) {
                swept += output
                onSwept(tx.txid.toString(), tx.txOut.single().amount.sat, address)
            }
        }
        if (done.isEmpty() && swept.all { it.swept }) return
        update { s ->
            if (s.generation != generation) return@update s
            val left = s.found.filterNot { it in done }
            s.copy(
                found = left.map { if (it in swept) it.copy(swept = true) else it },
                // Kept while the search goes on, as it may find more to sweep.
                destination = if (left.isEmpty() && s.fundingTxid == null) null else s.destination,
                dust = s.dust + dust,
            )
        }
        if (!state.active) log("TO_REMOTE_RECOVERY_END", mapOf("found" to true))
    }

    private fun isSpentAndConfirmed(spend: JSONObject?) =
        spend != null &&
            spend.optBoolean("spent") &&
            spend.optJSONObject("status")?.optBoolean("confirmed") == true

    @Synchronized
    private fun update(change: (State) -> State) {
        state = change(state)
        saveState(json.encodeToString(state))
    }

    /**
     * The reply, or with [emptyIfMissing] "[]" when an explorer has no such path and none replied.
     */
    private fun get(path: String, emptyIfMissing: Boolean = false): String? {
        var missing = false
        for (base in chainUrls()) {
            try {
                val request = Request.Builder().url(base.trimEnd('/') + path).build()
                http.newCall(request).execute().use { response ->
                    if (response.isSuccessful) return response.body?.string()
                    if (response.code == 404) missing = true
                }
            } catch (_: Exception) {
                /* try next */
            }
        }
        return if (missing && emptyIfMissing) "[]" else null
    }

    private fun getObject(path: String) =
        get(path)?.let { runCatching { JSONObject(it) }.getOrNull() }

    private fun getArray(path: String, emptyIfMissing: Boolean = false) =
        get(path, emptyIfMissing)?.let { runCatching { JSONArray(it) }.getOrNull() }

    /** Returns the txid, or the last error when no explorer accepted the transaction. */
    private fun broadcast(hex: String): String {
        var error = "unreachable"
        for (base in chainUrls()) {
            try {
                val body = hex.toRequestBody("text/plain".toMediaType())
                val request = Request.Builder().url(base.trimEnd('/') + "/tx").post(body).build()
                http.newCall(request).execute().use { response ->
                    val text = response.body?.string().orEmpty()
                    if (response.isSuccessful) return text.trim()
                    error = "${response.code} ${text.take(200)}"
                }
            } catch (e: Exception) {
                error = e.message ?: e.javaClass.simpleName
            }
        }
        return "error: $error"
    }

    companion object {
        /** After this long, a repeating search looks once a day until the LSP's close shows up. */
        const val SEARCH_MS = 14 * 24 * 60 * 60 * 1000L
        const val SETTLE_INTERVAL_MS = 60 * 1000L
        /** The longest delay between searches. */
        const val MAX_BACKOFF_MS = 24 * 60 * 60 * 1000L

        /**
         * 1 minute, as the LSP closes within seconds of a reconnect, then 10 minutes doubling up to
         * a day for an LSP that is slow or offline.
         */
        fun backoffMs(attempts: Int): Long =
            if (attempts <= 1) 60 * 1000L
            else minOf(MAX_BACKOFF_MS, (10 * 60 * 1000L) shl (attempts - 2).coerceIn(0, 10))
    }
}
