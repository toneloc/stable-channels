package com.stablechannels.app

import android.content.Context
import android.content.SharedPreferences
import android.util.Log
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import com.google.firebase.messaging.FirebaseMessaging
import com.stablechannels.app.domain.balance.BalanceLaunchCache
import com.stablechannels.app.models.*
import com.stablechannels.app.push.CpuHold
import com.stablechannels.app.push.FCMService
import com.stablechannels.app.push.LspSpliceExpectation
import com.stablechannels.app.push.LspSpliceHoldBridge
import com.stablechannels.app.push.StabilityProcessingService
import com.stablechannels.app.push.lspSpliceLocked
import com.stablechannels.app.services.*
import com.stablechannels.app.services.CloseTxidResolver
import com.stablechannels.app.services.fees.FeeRateService
import com.stablechannels.app.services.websocket.MempoolWebSocketClient
import com.stablechannels.app.services.websocket.MempoolWebSocketService
import com.stablechannels.app.services.websocket.WebSocketEvent
import com.stablechannels.app.util.AppFormatters
import com.stablechannels.app.util.Constants
import com.stablechannels.app.util.LspPreferencesManager
import com.stablechannels.app.util.NetworkReachabilityEvaluator
import com.stablechannels.app.util.OfflineMessages
import com.stablechannels.app.util.QRCodeUtils
import com.stablechannels.app.util.isOnline
import com.stablechannels.app.util.observeOnline
import com.stablechannels.app.util.satsFormatted
import com.stablechannels.app.util.usdFormatted
import java.io.File
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong
import kotlin.math.abs
import kotlin.math.min
import kotlin.math.pow
import kotlin.math.roundToLong
import kotlinx.coroutines.*
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.getAndUpdate
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.RequestBody.Companion.toRequestBody
import org.json.JSONObject
import org.lightningdevkit.ldknode.*
import uniffi.sc_force_close.ForceCloseTransactions

enum class Phase {
    LOADING,
    ONBOARDING,
    SYNCING,
    WALLET,
    OFFLINE,
    ERROR,
}

private class RetryableSyncException(message: String) : Exception(message)

class AppState(private val context: Context) : ViewModel() {

    companion object {
        private const val COOP_CLOSED_IDS = "ids"

        /**
         * Whether resuming a pending splice confirmation on this call should skip bumping
         * [spliceGeneration]. True only when this process is already actively monitoring the exact
         * txid being resumed — in that case bumping would advance the counter past the value the
         * still-running monitor captured, and since [startSpliceConfirmationMonitor] early-returns
         * without re-arming a same-txid/active-job monitor, nothing would ever hold the new
         * generation, wedging `isSweeping` forever once that monitor confirms. A pure function (no
         * AppState/Android dependency) so it's directly unit-testable.
         */
        fun shouldSkipGenerationBumpOnResume(
            monitorActive: Boolean,
            monitoredTxid: String?,
            resumedTxid: String?,
        ): Boolean {
            val normalizedResumed = resumedTxid?.trim()
            return monitorActive && monitoredTxid != null && monitoredTxid == normalizedResumed
        }

        /**
         * Whether Move can splice into a channel: it must be ready, with its funding confirmed. A
         * zero-conf channel is ready before its funding reaches the chain, and a splice of it could
         * then never be broadcast (#467).
         */
        fun isMoveTarget(isChannelReady: Boolean, confirmations: UInt?): Boolean =
            isChannelReady && (confirmations ?: 0u) > 0u

        /**
         * Set to true right before launching an in-app activity that backgrounds the app (e.g. the
         * log share sheet). [MainActivity] honors this only for a short grace window (see
         * `SHARE_SUPPRESS_WINDOW_MS`): if the app resumes within that window the node stop/restart
         * is skipped so returning doesn't visibly refresh the UI, but if the user continues into
         * another app past the window, [MainActivity] falls back to the normal background stop so
         * the node doesn't stay active indefinitely and the eventual foreground resync still
         * happens. Always cleared by [MainActivity] on the next pause/resume.
         */
        @Volatile var suppressNextBackgroundCycle = false

        // The LSP's job waits up to 60 s for the channel and sends splice_init a few seconds
        // after its push; the lock follows within seconds.
        private const val LSP_SPLICE_HOLD_MS = 60_000L
        // Stablecoin swap status refresh; the LSP's own provider poll runs every 30s.
        private const val ONBOARDING_SWAP_POLL_MS = 10_000L

        data class ChannelState(
            val hasReady: Boolean,
            val hasAnyChannel: Boolean = false,
            val isChannelClosing: Boolean = false,
            val isOpeningChannel: Boolean = false,
            val isSweeping: Boolean = false,
        )

        fun calculateTotalBalance(
            lightning: Long,
            onchain: Long,
            pendingSweep: Long = 0L,
            channelState: ChannelState,
        ): Long {
            return when {
                channelState.isChannelClosing -> onchain
                channelState.isOpeningChannel -> if (lightning > 0) lightning else onchain
                channelState.isSweeping -> lightning
                !channelState.hasReady && !channelState.hasAnyChannel -> onchain + pendingSweep
                else -> lightning + onchain
            }
        }

        /**
         * The funds of closed channels that [calculateTotalBalance] leaves out, for the Home card,
         * so no amount shows twice. LDK's lightning balance includes them, and the total counts the
         * sweeps LDK has not broadcast when there is no channel.
         */
        fun closedChannelFundsLeftOut(
            funds: ClosedChannelFunds?,
            lightning: Long,
            channelState: ChannelState,
        ): ClosedChannelFunds? =
            when {
                funds == null -> null
                channelState.isChannelClosing -> funds
                channelState.isOpeningChannel -> if (lightning > 0) funds.sweepsOnly() else funds
                channelState.isSweeping -> funds.sweepsOnly()
                !channelState.hasReady && !channelState.hasAnyChannel -> funds.withoutSweeps()
                else -> funds.sweepsOnly()
            }

        fun calculateTotalBalance(
            lightning: Long,
            onchain: Long,
            hasReady: Boolean,
            isChannelClosing: Boolean = false,
            isSweeping: Boolean = false,
            pendingSweep: Long = 0L,
            isOpeningChannel: Boolean = false,
            hasAnyChannel: Boolean = false,
        ): Long =
            calculateTotalBalance(
                lightning = lightning,
                onchain = onchain,
                pendingSweep = pendingSweep,
                channelState =
                    ChannelState(
                        hasReady = hasReady,
                        hasAnyChannel = hasAnyChannel,
                        isChannelClosing = isChannelClosing,
                        isOpeningChannel = isOpeningChannel,
                        isSweeping = isSweeping,
                    ),
            )

        fun requiredConfirmationsForType(paymentType: String): Int {
            return when (paymentType) {
                "splice_in",
                "splice_out" -> 1
                "onchain" -> Constants.ONCHAIN_PAYMENT_CONFIRMATIONS
                else -> Constants.CHANNEL_CLOSE_CONFIRMATIONS
            }
        }

        /**
         * True once the close's own funds hit [required] confirmations, so lastCloseTxid can be
         * cleared. [confirmations] is null if the close row isn't resolved yet — must not clear.
         */
        fun shouldClearLastCloseTxid(confirmations: Int?, required: Int): Boolean {
            return confirmations != null && confirmations >= required
        }

        /**
         * New baseline for the balance-delta deposit detector once a splice-out completes. A
         * splice-out paying one of our own addresses (a self-send) raises the on-chain balance by
         * its own settled amount — advancing the baseline by exactly that amount (not to
         * [currentSats]) absorbs the splice's own effect without absorbing a genuinely separate
         * deposit that happened to land in the same window, which stays visible as whatever balance
         * remains above the new baseline. Coerced to never exceed [currentSats] (an
         * external-address splice-out doesn't raise on-chain balance at all, and network fees can
         * make the actual rise slightly less than [spliceAmountSats]).
         */
        fun advanceOnchainBaselineForCompletedSpliceOut(
            prevOnchainSats: Long,
            currentSats: Long,
            spliceAmountSats: Long,
        ): Long {
            return (prevOnchainSats + spliceAmountSats).coerceAtMost(currentSats)
        }

        object BalanceCacheKey {
            const val PREFS_NAME = "balance_cache"
            const val LIGHTNING = "cached_lightning_sats"
            const val ONCHAIN = "cached_onchain_sats"
            const val SPENDABLE = "cached_spendable_sats"
            const val HAS_READY_CHANNEL = "cached_has_ready_channel"
            const val NODE_ID = "node_id"
            const val PENDING_AMOUNT = "pending_outbound_onchain_sats"
            const val PENDING_IS_SEND_ALL = "pending_outbound_is_send_all"
            const val PENDING_BASELINE = "pending_outbound_baseline_sats"
            const val PENDING_TIMESTAMP = "pending_outbound_timestamp_secs"
            const val RECEIVE_ADDRESS = "onchain_receive_address"
            const val LAST_RECEIVE_TXID = "last_receive_txid"
            const val LAST_RECEIVE_TXID_ADDRESS = "last_receive_txid_address"
            const val LAST_CLOSE_TXID = "last_close_txid"
            const val LAST_CLOSE_TXID_AT = "last_close_txid_at"
            const val FUNDING_TXID = "funding_txid"
            const val CLOSING_FUNDING_TXID = "closing_funding_txid"
            const val CACHED_CHANNEL_ID = BalanceLaunchCache.KEY_CHANNEL_ID
            const val CACHED_USER_CHANNEL_ID = BalanceLaunchCache.KEY_USER_CHANNEL_ID
            const val CACHED_EXPECTED_USD = BalanceLaunchCache.KEY_EXPECTED_USD
            const val CACHED_BACKING_SATS = BalanceLaunchCache.KEY_BACKING_SATS
            /** Payment id of the last trade failure already shown in the status capsule. */
            const val LAST_SHOWN_TRADE_FAILURE = "last_shown_trade_failure"
            const val PENDING_TXIDS = "pending_outbound_txids"

            fun clearPendingOutbound(context: Context) {
                context
                    .getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
                    .edit()
                    .remove(PENDING_AMOUNT)
                    .remove(PENDING_IS_SEND_ALL)
                    .remove(PENDING_BASELINE)
                    .remove(PENDING_TIMESTAMP)
                    .remove(PENDING_TXIDS)
                    .apply()
            }

            fun clearAll(context: Context) {
                context
                    .getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
                    .edit()
                    .clear()
                    .apply()
            }
        }

        /**
         * A single pending broadcast entry pairing a transaction id with its sent amount. Enables
         * per-transaction resolution so mixed succeeded/failed batches release only the resolved
         * portion instead of blocking the entire aggregate.
         */
        data class TxEntry(val txid: String, val amountSats: Long)

        data class PendingOutboundSend(
            val isSendAll: Boolean = false,
            val baselineOnchainSats: Long = 0L,
            val timestampSecs: Long = System.currentTimeMillis() / 1000L,
            val entries: List<TxEntry> = emptyList(),
        ) {
            /** Backward-compatible constructor accepting aggregate amount and flat txid list. */
            constructor(
                amountSats: Long,
                isSendAll: Boolean = false,
                baselineOnchainSats: Long = 0L,
                timestampSecs: Long = System.currentTimeMillis() / 1000L,
                txids: List<String> = emptyList(),
            ) : this(
                isSendAll = isSendAll,
                baselineOnchainSats = baselineOnchainSats,
                timestampSecs = timestampSecs,
                entries =
                    if (txids.isNotEmpty() && amountSats > 0L) {
                        val perTx = amountSats / txids.size
                        val remainder = amountSats % txids.size
                        txids.mapIndexed { i, tid ->
                            TxEntry(tid, perTx + if (i.toLong() < remainder) 1L else 0L)
                        }
                    } else if (amountSats > 0L) {
                        listOf(TxEntry("", amountSats))
                    } else {
                        emptyList()
                    },
            )

            /** Aggregate pending amount across all unresolved entries. */
            val amountSats: Long
                get() = entries.sumOf { it.amountSats }

            /** All pending txids for predicate checks. */
            val txids: List<String>
                get() = entries.map { it.txid }

            /** First broadcast txid, if any. */
            val txid: String?
                get() = entries.firstOrNull()?.txid

            companion object {
                /** Backward-compatible factory: delegates to legacy constructor. */
                fun fromLegacy(
                    amountSats: Long,
                    isSendAll: Boolean,
                    baselineOnchainSats: Long,
                    timestampSecs: Long,
                    txids: List<String>,
                ): PendingOutboundSend =
                    PendingOutboundSend(
                        amountSats = amountSats,
                        isSendAll = isSendAll,
                        baselineOnchainSats = baselineOnchainSats,
                        timestampSecs = timestampSecs,
                        txids = txids,
                    )
            }
        }

        /**
         * Derives user-facing on-chain and spendable balances by subtracting any pending outbound
         * send that has not yet been incorporated into LDK/BDK's raw wallet view.
         */
        fun calculateEffectiveBalances(
            rawOnchain: Long,
            rawSpendable: Long,
            pending: PendingOutboundSend,
        ): Pair<Long, Long> {
            if (pending.isSendAll) {
                return Pair(0L, 0L)
            }
            val amount = pending.amountSats
            if (amount > 0L) {
                val rawDrop =
                    if (rawOnchain < pending.baselineOnchainSats) {
                        pending.baselineOnchainSats - rawOnchain
                    } else {
                        0L
                    }
                val pendingToDeduct =
                    if (amount > rawDrop) {
                        amount - rawDrop
                    } else {
                        0L
                    }
                val onchain = (rawOnchain - pendingToDeduct).coerceAtLeast(0L)
                val spendable = (rawSpendable - pendingToDeduct).coerceAtLeast(0L)
                return Pair(onchain, spendable)
            }
            return Pair(rawOnchain, rawSpendable)
        }

        /**
         * Resolves pending outbound send state against a fresh raw on-chain balance observation.
         * Performs per-txid resolution: transactions whose authoritative status is known
         * (incorporated or failed) are removed individually, allowing partial clearing of
         * mixed-status batches instead of all-or-nothing. Fails closed during extended indexer/node
         * outages to prevent re-exposing spent funds.
         */
        fun resolvePendingOutboundSend(
            rawOnchain: Long,
            pending: PendingOutboundSend,
            currentTimestampSecs: Long = System.currentTimeMillis() / 1000L,
            ttlSecs: Long = 600L,
            isTxIncorporated: ((String) -> Boolean)? = null,
            isTxFailed: ((String) -> Boolean)? = null,
            isTxConfirmed: ((String) -> Boolean)? = null,
        ): PendingOutboundSend {
            val incorporated = isTxIncorporated ?: isTxConfirmed
            if (pending.amountSats == 0L && !pending.isSendAll) {
                return pending
            }

            // 1. Per-txid resolution: remove entries whose txid has a terminal or incorporated
            // status.
            var unresolvedEntries = pending.entries
            if (unresolvedEntries.isNotEmpty()) {
                unresolvedEntries = unresolvedEntries.filter { entry ->
                    if (entry.txid.isBlank()) return@filter true
                    // Failed transactions: release the deduction (funds were never spent).
                    if (isTxFailed != null && isTxFailed(entry.txid)) return@filter false
                    // Incorporated transactions: wallet already reflects the spend.
                    if (incorporated != null && incorporated(entry.txid)) return@filter false
                    true
                }
                // If all entries resolved, clear the entire record.
                if (unresolvedEntries.isEmpty()) {
                    return PendingOutboundSend()
                }
                // If some entries resolved, re-check raw balance drop against the reduced
                // aggregate.
                if (unresolvedEntries.size < pending.entries.size) {
                    val resolved =
                        PendingOutboundSend(
                            isSendAll = pending.isSendAll,
                            baselineOnchainSats = pending.baselineOnchainSats,
                            timestampSecs = pending.timestampSecs,
                            entries = unresolvedEntries,
                        )
                    return resolveByBalanceDrop(rawOnchain, resolved)
                }
            }

            // 2. No per-txid resolution occurred; check raw balance drop.
            return resolveByBalanceDrop(rawOnchain, pending)
        }

        /**
         * Checks whether the raw on-chain balance has dropped enough to account for the remaining
         * pending deduction. Pure helper for resolvePendingOutboundSend.
         */
        private fun resolveByBalanceDrop(
            rawOnchain: Long,
            pending: PendingOutboundSend,
        ): PendingOutboundSend {
            if (pending.isSendAll) {
                if (rawOnchain == 0L) return PendingOutboundSend()
                return pending
            }
            val amount = pending.amountSats
            if (amount > 0L) {
                val expectedRemaining = (pending.baselineOnchainSats - amount).coerceAtLeast(0L)
                if (rawOnchain <= expectedRemaining) return PendingOutboundSend()
                // Fail closed: retain deduction until authoritative reconciliation.
                return pending
            }
            return pending
        }

        /**
         * Pure helper to evaluate if a background wallet sync completion owns the active send
         * generation and succeeded, preventing older out-of-order syncs from clearing newer pending
         * broadcasts.
         */
        fun shouldClearPendingOnSyncCompletion(
            expectedGeneration: Long,
            currentGeneration: Long,
            syncSuccess: Boolean,
        ): Boolean {
            return syncSuccess && expectedGeneration == currentGeneration
        }

        /**
         * Records an immediate outbound send broadcast and returns the updated pending state. Pure
         * helper ensuring architectural parity with iOS BalanceCalculator.recordBroadcast.
         */
        fun recordBroadcast(
            currentPending: PendingOutboundSend,
            amountSats: Long,
            isSendAll: Boolean,
            currentOnchain: Long,
            timestampSecs: Long = System.currentTimeMillis() / 1000L,
            txid: String? = null,
        ): PendingOutboundSend {
            val baseline =
                if (currentPending.baselineOnchainSats == 0L) {
                    currentOnchain
                } else {
                    currentPending.baselineOnchainSats
                }
            val sendAmount = if (isSendAll) currentOnchain else amountSats
            val updatedEntries = currentPending.entries.toMutableList()
            if (!txid.isNullOrBlank()) {
                if (updatedEntries.none { it.txid == txid }) {
                    updatedEntries.add(TxEntry(txid, sendAmount))
                }
            } else {
                // No txid available yet; append an anonymous entry.
                updatedEntries.add(TxEntry("", sendAmount))
            }

            return PendingOutboundSend(
                isSendAll = isSendAll || currentPending.isSendAll,
                baselineOnchainSats = baseline,
                timestampSecs = timestampSecs,
                entries = updatedEntries,
            )
        }

        /**
         * Deserializes cached pending outbound send state from SharedPreferences. Supports per-txid
         * colon-delimited format as well as legacy flat comma-delimited txid lists.
         */
        fun loadCachedPendingOutboundSend(prefs: SharedPreferences): PendingOutboundSend {
            val pendingAmount = prefs.getLong(BalanceCacheKey.PENDING_AMOUNT, 0L)
            val pendingIsSendAll = prefs.getBoolean(BalanceCacheKey.PENDING_IS_SEND_ALL, false)
            val pendingBaseline = prefs.getLong(BalanceCacheKey.PENDING_BASELINE, 0L)
            val pendingTimestamp = prefs.getLong(BalanceCacheKey.PENDING_TIMESTAMP, 0L)
            val pendingTxidsStr = prefs.getString(BalanceCacheKey.PENDING_TXIDS, "") ?: ""

            if (pendingAmount == 0L && !pendingIsSendAll) {
                return PendingOutboundSend(
                    isSendAll = false,
                    baselineOnchainSats = 0L,
                    timestampSecs = 0L,
                    entries = emptyList(),
                )
            }

            val parts =
                if (pendingTxidsStr.isNotBlank()) {
                    pendingTxidsStr.split(",").filter { it.isNotBlank() }
                } else {
                    emptyList()
                }
            val hasEntryFormat = parts.any { it.contains(":") }

            val entries: List<TxEntry> =
                if (hasEntryFormat) {
                    parts.mapNotNull { part ->
                        val components = part.split(":", limit = 2)
                        if (components.size == 2) {
                            val amt = components[1].toLongOrNull() ?: return@mapNotNull null
                            TxEntry(components[0], amt)
                        } else null
                    }
                } else {
                    // Legacy path: distribute stored aggregate across txids.
                    if (parts.isNotEmpty() && pendingAmount > 0L) {
                        val perTx = pendingAmount / parts.size
                        val remainder = pendingAmount % parts.size
                        parts.mapIndexed { i, tid ->
                            TxEntry(tid, perTx + if (i.toLong() < remainder) 1L else 0L)
                        }
                    } else if (pendingAmount > 0L) {
                        listOf(TxEntry("", pendingAmount))
                    } else {
                        emptyList()
                    }
                }

            return PendingOutboundSend(
                isSendAll = pendingIsSendAll,
                baselineOnchainSats = pendingBaseline,
                timestampSecs =
                    if (pendingTimestamp > 0L) pendingTimestamp
                    else (System.currentTimeMillis() / 1000L),
                entries = entries,
            )
        }

        /** Serializes pending outbound send state to SharedPreferences. */
        fun persistPendingOutboundSend(
            editor: SharedPreferences.Editor,
            pending: PendingOutboundSend,
        ) {
            editor
                .putLong(BalanceCacheKey.PENDING_AMOUNT, pending.amountSats)
                .putBoolean(BalanceCacheKey.PENDING_IS_SEND_ALL, pending.isSendAll)
                .putLong(BalanceCacheKey.PENDING_BASELINE, pending.baselineOnchainSats)
                .putLong(BalanceCacheKey.PENDING_TIMESTAMP, pending.timestampSecs)
                .putString(
                    BalanceCacheKey.PENDING_TXIDS,
                    pending.entries.joinToString(",") { "${it.txid}:${it.amountSats}" },
                )
        }
    }

    val nodeService = NodeService(context)
    val priceService = PriceService(context)
    val priceChartService: PriceChartFetcher = PriceChartService.shared
    private val isBackfillingHourly = java.util.concurrent.atomic.AtomicBoolean(false)
    private val isBackfillingDaily = java.util.concurrent.atomic.AtomicBoolean(false)
    var databaseService: DatabaseService? = null
        private set

    var tradeService: TradeService? = null
        private set

    // Bounds how long a stuck signed trade-sync message can keep retrying before we give up on
    // it, since NodeService's event queue is strictly sequential and won't process the next LDK
    // event (e.g. Event.ChannelClosed) until this one is acknowledged. Backed by SharedPreferences
    // (not just in-memory) because LDK persists an un-acked event and redelivers it after the app
    // process restarts — which Android can do well before 5 continuous minutes of foreground time
    // ever accumulate, so an in-memory-only clock would reset every restart and never give up.
    private val syncRetryTracker =
        SyncRetryTracker(
            loadFirstAttempt = { key ->
                context
                    .getSharedPreferences("sync_retry_tracker", Context.MODE_PRIVATE)
                    .getLong("first_attempt_$key", -1L)
                    .takeIf { it >= 0 }
            },
            saveFirstAttempt = { key, ts ->
                // commit() (synchronous, blocks until written) instead of apply() (async):
                // apply()'s
                // write can still be pending when Android SIGKILLs the process (background limits,
                // low memory), which has no graceful-shutdown hook to flush it — losing the very
                // timestamp this mechanism exists to survive process death for.
                context
                    .getSharedPreferences("sync_retry_tracker", Context.MODE_PRIVATE)
                    .edit()
                    .putLong("first_attempt_$key", ts)
                    .commit()
            },
            clearFirstAttempt = { key ->
                context
                    .getSharedPreferences("sync_retry_tracker", Context.MODE_PRIVATE)
                    .edit()
                    .remove("first_attempt_$key")
                    .commit()
            },
        )
    private val mempoolWebSocketService: MempoolWebSocketClient = MempoolWebSocketService()

    /** Recommended on-chain fee rates; the mempool websocket keeps it current between fetches. */
    val feeRateService = FeeRateService()

    private val _phase = MutableStateFlow(Phase.LOADING)
    val phase: StateFlow<Phase> = _phase

    private val _isSyncing = MutableStateFlow(false)
    val isSyncing: StateFlow<Boolean> = _isSyncing

    private var isInitialized = false
    private var backgroundStopJob: Job? = null

    private val _isOnline = MutableStateFlow(context.isOnline())
    val isOnline: StateFlow<Boolean> = _isOnline
    private var connectivityJob: Job? = null
    private val nodeStartDeferredForOffline = AtomicBoolean(false)

    @Volatile private var coldStartPending = true
    @Volatile private var isInBackground = false

    @Volatile var isWaitingForPayment = false

    // Set while an in-app system picker (e.g. photo picker) is open, so the transient onPause
    // it triggers doesn't tear down and resync the LDK node.
    @Volatile var isPickingMedia = false

    /**
     * Until when the node is held for an LSP splice-in the LSP announced by push (#473); 0 when it
     * is not. The app gets no LDK event before splice_init, so the push is its only warning.
     */
    @Volatile private var lspSpliceHoldUntilMs = 0L

    /** The LSP channel's funding txid when the hold began, so only its splice locking ends it. */
    @Volatile private var lspSpliceFundingBeforeTxid: String? = null
    private val isHoldingForLspSplice: Boolean
        get() = lspSpliceHoldUntilMs > System.currentTimeMillis()

    /** Keeps the phone from suspending while it holds the node for the LSP's splice. */
    private val lspSpliceCpuHold by lazy { CpuHold(context, "stablechannels:lsp-splice") }

    private val _errorMessage = MutableStateFlow("")
    val errorMessage: StateFlow<String> = _errorMessage

    private val _stableChannel = MutableStateFlow(StableChannel.defaultWithLsp(context))
    val stableChannel: StateFlow<StableChannel> = _stableChannel

    private val _statusMessage = MutableStateFlow("")
    val statusMessage: StateFlow<String> = _statusMessage

    // Sync/retry status text set while the node is starting/reconnecting. These are only
    // transient progress indicators, not user-facing payment results, so once the underlying
    // operation finishes we clear them here rather than leaving them stuck on screen. Guarded
    // by checking the current value first so we never clobber an unrelated message (e.g. a
    // payment result) that may have landed in the meantime.
    private val syncStatusMessages =
        setOf(
            "Syncing wallet...",
            "Network unstable. Retrying wallet sync...",
            "Finishing background sync...",
        )

    private fun clearSyncStatusMessage() {
        _statusMessage.update { current -> if (current in syncStatusMessages) "" else current }
    }

    private val _paymentOutcomes = MutableStateFlow<Map<String, PaymentOutcome>>(emptyMap())
    val paymentOutcomes: StateFlow<Map<String, PaymentOutcome>> = _paymentOutcomes

    /** Background consumers may have acknowledged the event; LDK retains terminal status. */
    fun refreshPaymentOutcome(paymentId: String, attemptStartedAtNanos: Long) {
        viewModelScope.launch(Dispatchers.IO) {
            if (_paymentOutcomes.value[paymentId]?.belongsToAttempt(attemptStartedAtNanos) == true)
                return@launch
            val status =
                try {
                    nodeService.node?.payment(paymentId)?.status
                } catch (_: Exception) {
                    null
                }
            val outcome =
                when (status) {
                    PaymentStatus.SUCCEEDED -> PaymentOutcome(true, "Payment confirmed")
                    PaymentStatus.FAILED ->
                        PaymentOutcome(
                            false,
                            "Payment failed: ${WalletErrorMessages.paymentFailure(null)}",
                        )
                    else -> return@launch
                }
            // Never replace a more specific event reason that arrived during the lookup.
            _paymentOutcomes.update { outcomes ->
                if (outcomes[paymentId]?.belongsToAttempt(attemptStartedAtNanos) == true) outcomes
                else outcomes + (paymentId to outcome)
            }
        }
    }

    /** Records a broadcast on-chain send as pending and refreshes history. */
    fun recordPendingOnchainSend(txid: String, amountMsat: Long, price: Double, address: String) {
        databaseService?.recordPayment(
            paymentId = null,
            paymentType = "onchain",
            direction = "sent",
            amountMsat = amountMsat,
            amountUSD =
                (amountMsat.toDouble() / 1000 / Constants.SATS_IN_BTC * price).takeIf { price > 0 },
            btcPrice = price.takeIf { it > 0 },
            status = "pending",
            txid = txid,
            address = address,
        )
        notifyPaymentRecorded()
    }

    fun recordOutgoingLightningPayment(
        paymentId: String,
        paymentType: String,
        amountMsat: Long,
        price: Double,
    ) {
        val db =
            databaseService
                ?: throw IllegalStateException(
                    "Payment sent; history is unavailable. Check its status before retrying."
                )
        db.recordPendingLightningPayment(paymentId, paymentType, amountMsat, price)
        // A terminal event may beat the history insert. Read the node after writing pending;
        // any later event will update the now-existing row through the normal event handler.
        val payment = nodeService.node?.payment(paymentId)
        when (payment?.status) {
            PaymentStatus.SUCCEEDED ->
                db.updatePaymentStatus(paymentId, "completed", payment.feePaidMsat?.toLong() ?: 0)
            PaymentStatus.FAILED -> db.updatePaymentStatus(paymentId, "failed")
            else -> {}
        }
    }

    /** Repair outbound Lightning rows for events acknowledged while the app was backgrounded. */
    private fun reconcilePendingLightningPayments() {
        val db = databaseService ?: return
        val repaired =
            LightningPaymentRecovery.reconcilePending(db) { paymentId ->
                try {
                    nodeService.node?.payment(paymentId)?.let { payment ->
                        when (payment.status) {
                            PaymentStatus.SUCCEEDED ->
                                LightningPaymentResolution(
                                    true,
                                    payment.feePaidMsat?.toLong() ?: 0L,
                                )
                            PaymentStatus.FAILED -> LightningPaymentResolution(false)
                            else -> null
                        }
                    }
                } catch (_: Exception) {
                    null
                }
            }
        if (repaired > 0) {
            AuditService.log("PENDING_LIGHTNING_RECONCILED", mapOf("count" to repaired))
        }
    }

    private val _lightningBalanceSats: MutableStateFlow<Long>
    val lightningBalanceSats: StateFlow<Long>
        get() = _lightningBalanceSats

    private val _onchainBalanceSats: MutableStateFlow<Long>
    val onchainBalanceSats: StateFlow<Long>
        get() = _onchainBalanceSats

    private val _totalBalanceSats: MutableStateFlow<Long>
    val totalBalanceSats: StateFlow<Long>
        get() = _totalBalanceSats

    // Seeded from cache so an offline launch still shows the account as active.
    private val _hasReadyChannel =
        MutableStateFlow(
            context
                .getSharedPreferences(BalanceCacheKey.PREFS_NAME, Context.MODE_PRIVATE)
                .getBoolean(BalanceCacheKey.HAS_READY_CHANNEL, false)
        )
    val hasReadyChannel: StateFlow<Boolean>
        get() = _hasReadyChannel

    /** A ready channel with confirmed funding, which Move can splice into ([isMoveTarget]). */
    private val _canMoveToChannel = MutableStateFlow(false)
    val canMoveToChannel: StateFlow<Boolean>
        get() = _canMoveToChannel

    private val _pendingSweepBalanceSats = MutableStateFlow(0L)
    val pendingSweepBalanceSats: StateFlow<Long>
        get() = _pendingSweepBalanceSats

    private val _onchainReceiveAddress = MutableStateFlow<String?>(null)
    val onchainReceiveAddress: StateFlow<String?>
        get() = _onchainReceiveAddress

    private val _lastReceiveTxid = MutableStateFlow<String?>(null)
    val lastReceiveTxid: StateFlow<String?>
        get() = _lastReceiveTxid

    private var lastReceiveTxidAddress: String? = null

    private val _lastCloseTxid = MutableStateFlow<String?>(null)
    val lastCloseTxid: StateFlow<String?>
        get() = _lastCloseTxid

    fun setLastCloseTxid(txid: String?) {
        _lastCloseTxid.value = txid
        val editor =
            context.getSharedPreferences(BalanceCacheKey.PREFS_NAME, Context.MODE_PRIVATE).edit()
        if (txid != null) {
            editor.putString(BalanceCacheKey.LAST_CLOSE_TXID, txid)
            editor.putLong(BalanceCacheKey.LAST_CLOSE_TXID_AT, System.currentTimeMillis())
        } else {
            editor.remove(BalanceCacheKey.LAST_CLOSE_TXID)
            editor.remove(BalanceCacheKey.LAST_CLOSE_TXID_AT)
        }
        editor.apply()
    }

    private fun setLastReceiveTxid(txid: String?, address: String?) {
        _lastReceiveTxid.value = txid
        lastReceiveTxidAddress = address

        val editor =
            context.getSharedPreferences(BalanceCacheKey.PREFS_NAME, Context.MODE_PRIVATE).edit()
        if (txid.isNullOrBlank()) {
            editor.remove(BalanceCacheKey.LAST_RECEIVE_TXID)
            editor.remove(BalanceCacheKey.LAST_RECEIVE_TXID_ADDRESS)
        } else {
            editor.putString(BalanceCacheKey.LAST_RECEIVE_TXID, txid)
            if (!address.isNullOrBlank()) {
                editor.putString(BalanceCacheKey.LAST_RECEIVE_TXID_ADDRESS, address)
            } else {
                editor.remove(BalanceCacheKey.LAST_RECEIVE_TXID_ADDRESS)
            }
        }
        editor.apply()
    }

    fun resetInMemoryWalletState() {
        synchronized(pendingLock) {
            sendGeneration++
            pendingOutboundSend = PendingOutboundSend()
        }
        _closedChannelFunds.value = null
        BalanceCacheKey.clearAll(context)
    }

    private val _spendableOnchainSats =
        MutableStateFlow(
            context
                .getSharedPreferences(BalanceCacheKey.PREFS_NAME, Context.MODE_PRIVATE)
                .getLong(BalanceCacheKey.SPENDABLE, 0L)
        )
    val spendableOnchainSats: StateFlow<Long> = _spendableOnchainSats

    /** See [ChannelOpenInputs.newestDepositConfirmations]; set on each balance refresh. */
    private val _newestDepositConfirmations = MutableStateFlow<Int?>(null)
    val newestDepositConfirmations: StateFlow<Int?> = _newestDepositConfirmations

    private val _closedChannelFunds = MutableStateFlow<ClosedChannelFunds?>(null)
    val closedChannelFunds: StateFlow<ClosedChannelFunds?> = _closedChannelFunds
    @Volatile private var ldkClosedChannelFunds: ClosedChannelFunds? = null
    // The part of it the total leaves out, which the card shows.
    @Volatile private var ldkFundsLeftOut: ClosedChannelFunds? = null

    /** Channels closed cooperatively, which the closed channel card leaves out (#358). */
    private val coopClosedChannels
        get() = context.getSharedPreferences("coop_closed_channels", Context.MODE_PRIVATE)

    private val pendingLock = Any()

    /**
     * Serializes "commit a stable-books mutation, then publish the row to _stableChannel" across
     * the four payment paths that change expected_usd/stable_sats: runStabilityCheck() (decision
     * re-validation and post-send debit), reconcilePendingOutgoingStabilityPayment(),
     * handlePaymentReceived() and handlePaymentSuccessful()'s ordinary-send reconcile. Without it,
     * path A can commit+publish between path B's commit and B's publish, and B's publish (built
     * from B's own transaction result or an earlier snapshot) then overwrites A's newer books in
     * memory — which is what the stability check reads (#299 review).
     *
     * Signed SYNC/trade results, splice reconciliation, and channel saves/reloads share this lock
     * too, so a committed correction cannot be overwritten by an older snapshot.
     */
    private val booksLock = Any()
    private var sendGeneration: Long = 0L

    @Volatile
    var pendingOutboundSend: PendingOutboundSend = PendingOutboundSend()
        private set

    private val _hasAuthoritativeBacking = MutableStateFlow(true)
    val hasAuthoritativeBacking: StateFlow<Boolean>
        get() = _hasAuthoritativeBacking

    init {
        // Before any start: the restore guard logs before an intro restore sets up the services.
        AuditService.setLogPath(File(Constants.userDataDir(context), "audit_log.txt").absolutePath)
        val prefs = context.getSharedPreferences(BalanceCacheKey.PREFS_NAME, Context.MODE_PRIVATE)
        val cachedLightning = prefs.getLong(BalanceCacheKey.LIGHTNING, 0L)
        val cachedOnchain = prefs.getLong(BalanceCacheKey.ONCHAIN, 0L)
        pendingOutboundSend = loadCachedPendingOutboundSend(prefs)
        _lightningBalanceSats = MutableStateFlow(cachedLightning)
        _onchainBalanceSats = MutableStateFlow(cachedOnchain)
        _totalBalanceSats = MutableStateFlow(cachedLightning + cachedOnchain)
        _onchainReceiveAddress.value =
            prefs.getString(BalanceCacheKey.RECEIVE_ADDRESS, null)?.let {
                QRCodeUtils.normalizeAddress(it)
            }
        _lastReceiveTxid.value = prefs.getString(BalanceCacheKey.LAST_RECEIVE_TXID, null)
        lastReceiveTxidAddress = prefs.getString(BalanceCacheKey.LAST_RECEIVE_TXID_ADDRESS, null)

        val closeAt = prefs.getLong(BalanceCacheKey.LAST_CLOSE_TXID_AT, 0L)
        if (System.currentTimeMillis() - closeAt < 7 * 86400 * 1000L) {
            _lastCloseTxid.value = prefs.getString(BalanceCacheKey.LAST_CLOSE_TXID, null)
        } else {
            prefs
                .edit()
                .remove(BalanceCacheKey.LAST_CLOSE_TXID)
                .remove(BalanceCacheKey.LAST_CLOSE_TXID_AT)
                .apply()
        }

        // Restore cached channel state so UI shows correct slider position immediately
        val cachedChannel = BalanceLaunchCache.restore(prefs)
        if (cachedChannel != null) {
            _stableChannel.value =
                StableChannel.defaultWithLsp(context)
                    .copy(
                        channelId = cachedChannel.channelId,
                        userChannelId = cachedChannel.userChannelId,
                        expectedUSD = USD(cachedChannel.expectedUsd),
                        backingSats = cachedChannel.backingSats,
                    )
            _hasAuthoritativeBacking.value = cachedChannel.hasBackingSats
        }

        configureMempoolWebSocket()
    }

    private fun configureMempoolWebSocket() {
        mempoolWebSocketService.onBlockHeader = {
            viewModelScope.launch(Dispatchers.IO) {
                refreshBalances()
                pollPaymentConfirmations(force = true)
            }
        }
        mempoolWebSocketService.onFeesUpdated = { fees ->
            viewModelScope.launch { feeRateService.update(fees) }
        }
        mempoolWebSocketService.onTransactionDetected = { event ->
            viewModelScope.launch(Dispatchers.IO) {
                handleWebSocketTransactionDetected(event)
            }
        }
    }

    private fun connectMempoolWebSocket() {
        mempoolWebSocketService.connect()
        _onchainReceiveAddress.value
            ?.takeIf { it.isNotBlank() }
            ?.let {
                mempoolWebSocketService.trackAddress(it)
            }
    }

    private val _pendingTradePayments =
        MutableStateFlow<Map<String, PendingTradePayment>>(emptyMap())
    val pendingTradePayments: StateFlow<Map<String, PendingTradePayment>> = _pendingTradePayments

    /** Signed results and definitive fee failures, keyed by the trade's fee payment id. */
    private val _tradeOutcomes = MutableStateFlow<Map<String, TradeOutcome>>(emptyMap())
    val tradeOutcomes: StateFlow<Map<String, TradeOutcome>> = _tradeOutcomes

    /**
     * Rehydrate a trade's terminal outcome from SQLite. Background services commit
     * accepted/rejected results directly to the database without touching the in-memory map, so the
     * sheets poll this while pending and it runs for every known payment id on startup/foreground.
     */
    fun refreshTradeOutcome(paymentId: String) {
        if (_tradeOutcomes.value.containsKey(paymentId)) return
        viewModelScope.launch(Dispatchers.IO) {
            val terminal =
                try {
                    databaseService?.terminalTradeOutcome(paymentId)
                } catch (_: Exception) {
                    null
                } ?: return@launch
            // update {} — this runs on an IO thread while the handler path writes from
            // the event loop, and a read-modify-write on .value could drop an entry.
            _tradeOutcomes.update { outcomes ->
                outcomes + (paymentId to terminal)
            }
            _pendingTradePayments.update { it - paymentId }
        }
    }

    private fun refreshAllTradeOutcomes(paymentIds: Collection<String>) {
        paymentIds.forEach { refreshTradeOutcome(it) }
    }

    @Volatile var pendingSplice: PendingSplice? = null

    // An open of a channel from the wallet's own on-chain funds (#283), from the tap until the
    // channel is ready. Saved, so a restart neither forgets it nor starts a second one.
    private val channelOpenStore =
        PendingChannelOpenStore(
            context.getSharedPreferences(BalanceCacheKey.PREFS_NAME, Context.MODE_PRIVATE)
        )
    private val channelOpenLock = Any()
    private val _pendingChannelOpen = MutableStateFlow(channelOpenStore.load())
    private val _isOpeningChannel = MutableStateFlow(_pendingChannelOpen.value != null)
    val isOpeningChannelFlow: StateFlow<Boolean> = _isOpeningChannel
    val isOpeningChannel: Boolean
        get() = _isOpeningChannel.value

    private val _channelOpenProgress = MutableStateFlow<ChannelOpenProgress?>(null)
    val channelOpenProgress: StateFlow<ChannelOpenProgress?> = _channelOpenProgress
    // When the wallet last showed a first-payment invoice; a payment to it opens a channel.
    private val _firstPaymentInvoiceAtMs =
        MutableStateFlow(channelOpenStore.firstPaymentInvoiceAtMs)
    val firstPaymentInvoiceAtMs: StateFlow<Long> = _firstPaymentInvoiceAtMs
    // The node that was asked to open. An open with no funding yet dies with its node, so it
    // counts as starting only while that node still runs.
    @Volatile private var channelOpenStartNode: Node? = null
    private val isStartingChannelOpen: Boolean
        get() = channelOpenStartNode.let { it != null && it === nodeService.node }

    // The node that was asked to close the open's channel for a cancel. The close is in that
    // node's hands, so Cancel is not offered a second time while it runs.
    @Volatile private var channelOpenCancelNode: Node? = null
    private val isChannelOpenCancelAsked: Boolean
        get() = channelOpenCancelNode.let { it != null && it === nodeService.node }

    private var channelOpenSyncJob: Job? = null

    /**
     * The funding transaction is sent and the wallet has not synced past it, so the wallet still
     * lists coins that are now in the channel.
     */
    private val channelOpenHoldsOnchain: Boolean
        get() = _pendingChannelOpen.value.let { it?.fundingTxid != null && !it.walletSynced }

    /**
     * The wallet has no record of the funding yet. Until it has, the Lightning figure and the
     * on-chain figure can both hold the same coins, so the total counts one of them.
     */
    private val channelOpenCountsOneSide: Boolean
        get() = _pendingChannelOpen.value.let { it?.fundingTxid != null && !it.fundingSeen }

    private val _isChannelClosing = MutableStateFlow(false)
    val isChannelClosingFlow: StateFlow<Boolean> = _isChannelClosing
    var isChannelClosing: Boolean
        get() = _isChannelClosing.value
        set(value) {
            _isChannelClosing.value = value
            if (value) {
                channelCloseJob?.cancel()
                channelCloseJob =
                    viewModelScope.launch(Dispatchers.IO) {
                        while (isActive && _isChannelClosing.value) {
                            delay(10_000)
                            refreshBalances()
                        }
                    }
            } else {
                channelCloseJob?.cancel()
            }
        }

    var pendingClosePaymentId: String? = null
    private var trackedClosingFundingTxid: String? = null
    // Identifies the current splice operation, independent of pendingSplice/spliceTxid's own
    // lifecycle (both can be null across a process restart). Bumped once per operation at the
    // earliest point it exists — row creation (beginSpliceOut/sweepToChannel) or resumption after
    // restart — NOT on every SpliceNegotiated, so a replayed/duplicate negotiation event for the
    // same operation is never mistaken for a newer one. A handler captures this at entry; if it
    // no longer matches when an async check resolves, a genuinely newer operation has since
    // started and none of this handler's in-memory cleanup may run against it.
    private val spliceGeneration = AtomicLong(0L)
    @Volatile var spliceTxid: String? = null
    var fundingTxid: String? = null
        set(value) {
            field = value
            context
                .getSharedPreferences("balance_cache", Context.MODE_PRIVATE)
                .edit()
                .putString("funding_txid", value)
                .apply()
        }

    // Mirrors fundingTxid: the real output index of the channel's funding transaction, needed
    // so CloseTxidResolver polls the correct /tx/{txid}/outspend/{vout} endpoint instead of
    // assuming vout 0 (a funding output isn't always at index 0 — see #264).
    var fundingVout: Int? = null
        set(value) {
            field = value
            context
                .getSharedPreferences("balance_cache", Context.MODE_PRIVATE)
                .edit()
                .putInt("funding_vout", value ?: -1)
                .apply()
        }

    private val _paymentFlash = MutableStateFlow(false)
    val paymentFlash: StateFlow<Boolean> = _paymentFlash

    /** A stablecoin onboarding swap in progress (#391); [attempt] is null until status loads. */
    data class OnboardingSwapSession(
        val pending: PendingOnboardingSwap,
        val attempt: SwapAttempt?,
        /** The chosen rail and its USD range label as shown when the invoice was generated. */
        val rail: SwapRail? = null,
        val generatedRange: String? = null,
    )

    private val _onboardingSwap = MutableStateFlow<OnboardingSwapSession?>(null)
    val onboardingSwap: StateFlow<OnboardingSwapSession?> = _onboardingSwap

    private val _confirmationUpdateEpoch = MutableStateFlow(0)
    val confirmationUpdateEpoch: StateFlow<Int> = _confirmationUpdateEpoch
    private val _confirmationPollUpdate = MutableStateFlow<ConfirmationPollUpdate?>(null)
    val confirmationPollUpdate: StateFlow<ConfirmationPollUpdate?> = _confirmationPollUpdate

    private val _isSpliceInFlight = MutableStateFlow(false)
    val isSpliceInFlightFlow: StateFlow<Boolean>
        get() = _isSpliceInFlight

    /** True when any splice (in or out) is in flight — prevents concurrent splices. */
    val isSpliceInFlight: Boolean
        get() = _isSpliceInFlight.value

    private var isSweeping: Boolean
        get() = _isSpliceInFlight.value
        set(value) {
            _isSpliceInFlight.value = value
        }

    private var sweepOnchainStart: Long = 0
    // Persisted so a deposit deferred during a splice/close is still detected after a restart.
    // The balance cache can't serve as the baseline: it is refreshed while detection is deferred.
    private var prevOnchainSats: Long =
        context.getSharedPreferences("balance_cache", Context.MODE_PRIVATE).let {
            if (!it.contains("deposit_baseline_sats")) {
                it.edit()
                    .putLong("deposit_baseline_sats", it.getLong("cached_onchain_sats", 0L))
                    .apply()
            }
            it.getLong("deposit_baseline_sats", 0L)
        }
        set(value) {
            if (field != value) {
                context
                    .getSharedPreferences("balance_cache", Context.MODE_PRIVATE)
                    .edit()
                    .putLong("deposit_baseline_sats", value)
                    .apply()
            }
            field = value
        }

    private var lastMissedReceiveCheckSecs = 0L
    private var stabilityJob: Job? = null
    private var heartbeatJob: Job? = null
    private var pendingDepositJob: Job? = null
    private var channelCloseJob: Job? = null
    private var nodeStartRetryJob: Job? = null
    private var nodeStartRetryAttempts: Int = 0
    private var spliceConfirmationJob: Job? = null
    private var monitoredSpliceTxid: String? = null
    private val confirmationRefreshCoordinator =
        ConfirmationRefreshCoordinator(
            onResult = { result ->
                _confirmationPollUpdate.update { previous ->
                    ConfirmationPollUpdate((previous?.sequence ?: 0L) + 1, result)
                }
            }
        ) { manual ->
            paymentConfirmationPass.run(manual)
        }
    /** Resolved esplora URL — Blockstream primary, mempool.space fallback. */
    var chainUrl: String = Constants.PRIMARY_CHAIN_URL
        private set

    /** Cached chart data — survives tab switches since AppState is a ViewModel. */
    var cachedChartHourly: List<com.stablechannels.app.models.PriceRecord> = emptyList()
    var cachedChartDaily: List<com.stablechannels.app.models.PriceRecord> = emptyList()
    var chartDataLoaded = false
    private val _chartUpdateTrigger = MutableStateFlow(0L)
    val chartUpdateTrigger: StateFlow<Long> = _chartUpdateTrigger

    private val httpClient =
        OkHttpClient.Builder()
            .connectTimeout(4, TimeUnit.SECONDS)
            .readTimeout(4, TimeUnit.SECONDS)
            .callTimeout(6, TimeUnit.SECONDS)
            .build()
    private val spliceBroadcastChecker = SpliceBroadcastChecker(httpClient)

    // Funds of a channel the LSP force-closed after this app lost its channel data (#364).
    private val toRemoteRecovery =
        ToRemoteRecovery(
            http = httpClient,
            chainUrls = {
                listOf(chainUrl, Constants.PRIMARY_CHAIN_URL, Constants.FALLBACK_CHAIN_URL)
                    .distinct()
            },
            loadState = {
                context
                    .getSharedPreferences("to_remote_recovery", Context.MODE_PRIVATE)
                    .getString("state", null)
            },
            saveState = {
                context
                    .getSharedPreferences("to_remote_recovery", Context.MODE_PRIVATE)
                    .edit()
                    .putString("state", it)
                    .apply()
            },
            // LDK never saw this channel close, so no ChannelClosed event records it. Pending, so
            // detectOnchainDeposit() takes the sweep as the close's funds, not a new deposit.
            onSwept = { txid, sats, address ->
                val price = priceService.currentPrice.value
                databaseService?.recordPayment(
                    paymentId = txid,
                    paymentType = "channel_close",
                    direction = "received",
                    amountMsat = sats * 1000,
                    amountUSD =
                        if (price > 0) (sats.toDouble() / Constants.SATS_IN_BTC) * price else null,
                    btcPrice = if (price > 0) price else null,
                    status = "pending",
                    txid = txid,
                    address = address,
                )
                notifyPaymentRecorded()
            },
        )
    private var toRemoteKeys: Pair<String, ToRemoteKeys>? = null

    // The app's own close of a channel the user force closed (#456).
    private val ownForceClose =
        OwnForceClose(
            http = httpClient,
            chainUrls = { listOf(Constants.PRIMARY_CHAIN_URL, Constants.FALLBACK_CHAIN_URL) },
            loadState = {
                context
                    .getSharedPreferences("own_force_close", Context.MODE_PRIVATE)
                    .getString("state", null)
            },
            saveState = {
                context
                    .getSharedPreferences("own_force_close", Context.MODE_PRIVATE)
                    .edit()
                    .putString("state", it)
                    .apply()
            },
        )
    val ownForceCloseState: StateFlow<OwnForceClose.State?> = ownForceClose.state
    /** Held while [buildOwnForceClose] has the node stopped, until it has started it again. */
    private val ownForceCloseBuild = Mutex()
    private val paymentConfirmationPass =
        PaymentConfirmationPass(
            httpClient = httpClient,
            chainUrls = {
                listOf(chainUrl, Constants.PRIMARY_CHAIN_URL, Constants.FALLBACK_CHAIN_URL)
                    .distinct()
            },
            database = { databaseService },
            onReceiveTxidMismatch = { txid ->
                if (_lastReceiveTxid.value == txid) {
                    setLastReceiveTxid(null, null)
                }
            },
            onRowsUpdated = { syncInline ->
                _confirmationUpdateEpoch.value = _confirmationUpdateEpoch.value + 1
                if (syncInline) {
                    syncWalletsAndRefreshBalances()
                } else {
                    // The native wallet sync can outlast a manual refresh's deadline, so a manual
                    // or cancelled pass returns its result without waiting for it.
                    viewModelScope.launch(Dispatchers.IO) { syncWalletsAndRefreshBalances() }
                }
            },
        )

    private val servicesInitialized = AtomicBoolean(false)

    /** The services every start needs, set up once: by the first start, or an intro restore. */
    private fun ensureInitialized() {
        if (!servicesInitialized.compareAndSet(false, true)) return
        // A setup that throws must run again on the next start, or no one would consume LDK events.
        try {
            val db = DatabaseService(context).also { databaseService = it }
            viewModelScope.launch(Dispatchers.IO) {
                databaseService?.seedHistoricalPrices()
                _chartUpdateTrigger.value = System.currentTimeMillis()
            }
            viewModelScope.launch(Dispatchers.IO) {
                backfillHourlyPrices()
                backfillDailyPrices()
            }
            tradeService = TradeService(nodeService, db)
            db.markExpiredTradesUncertain()
            _pendingTradePayments.value = db.unresolvedTradePayments()
            refreshAllTradeOutcomes(_tradeOutcomes.value.keys + _pendingTradePayments.value.keys)
            surfaceUnseenTradeFailure()

            loadChannelFromDB()
        } catch (t: Throwable) {
            servicesInitialized.set(false)
            throw t
        }
        priceService.startAutoRefresh()
        observeConnectivity()

        // Consume LDK events. Each event carries a CompletableDeferred; completing it
        // unblocks NodeService so it can call n.eventHandled() and fetch the next event.
        viewModelScope.launch(Dispatchers.IO) {
            for ((event, ack) in nodeService.eventChannel) {
                var succeeded = false
                try {
                    handleEvent(event)
                    succeeded = true
                } catch (e: Exception) {
                    Log.e("AppState", "Event handler threw — not acknowledging", e)
                } finally {
                    ack.complete(succeeded)
                }
            }
        }
    }

    fun start(): Job {
        isInitialized = true
        nodeService.onchainSpendLocked = _pendingChannelOpen.value?.walletSynced == false
        return viewModelScope.launch(Dispatchers.IO) {
            try {
                ensureInitialized()
                if (WalletFiles.existInAppWallet(context)) {
                    if (!_isOnline.value) {
                        AuditService.log("STARTUP_ALREADY_OFFLINE", emptyMap())
                        deferNodeStartUntilOnline()
                        return@launch
                    }
                    chainUrl = resolveChainUrl()
                    val hasCachedChannel = _stableChannel.value.userChannelId.isNotEmpty()
                    if (hasCachedChannel) {
                        _phase.value = Phase.WALLET
                        _isSyncing.value = true
                    } else {
                        _phase.value = Phase.SYNCING
                    }
                    if (!waitForBackgroundService()) {
                        _isSyncing.value = false
                        scheduleNodeStartRetry()
                        return@launch
                    }
                    loadChannelFromDB() // reload — SPS may have incremented backingSats while we
                    // waited
                    nodeService.start(Network.BITCOIN, chainUrl, null)
                    cacheNodeId()
                    resetNodeStartRetryState()
                    nodeStartRetryJob?.cancel()
                    nodeStartRetryJob = null
                    _phase.value = Phase.WALLET
                    _isSyncing.value = false
                    reconcilePendingLightningPayments()
                    // Restore the known funding txid before the first live balance refresh so
                    // an ordinary cold start is not mistaken for a funding transition.
                    restoreFundingOutpoint()
                    refreshBalances()
                    pollPaymentConfirmations(force = true)
                    // Off the critical startup path: it makes blocking LDK/DB calls, and the
                    // first frames must not wait on a repair that almost never has work to do.
                    launch {
                        updateStableBalances()
                        repairBooksAboveLiveBalance()
                    }
                    connectMempoolWebSocket()
                    resumePendingSpliceConfirmation()
                    restorePendingChannelClose()
                    detectOnchainDeposit()

                    // Resume pending deposit polling if an unconfirmed deposit exists from a
                    // previous session
                    if (_onchainBalanceSats.value > 0L && _spendableOnchainSats.value == 0L) {
                        startPendingDepositPolling()
                    }

                    reregisterPushTokenIfNeeded()
                    resumePendingOnboardingSwap()
                    processPendingPushPayment()
                    startStabilityTimer()
                    coldStartPending = false
                    // Ensure LSP connection after startup settles
                    viewModelScope.launch(Dispatchers.IO) {
                        delay(3000)
                        ensureLSPConnected()
                    }
                } else {
                    // New wallet — auto-create
                    if (!_isOnline.value) {
                        AuditService.log("WALLET_CREATE_ALREADY_OFFLINE", emptyMap())
                        _phase.value = Phase.OFFLINE
                        return@launch
                    }
                    chainUrl = resolveChainUrl()
                    _phase.value = Phase.SYNCING
                    nodeService.start(Network.BITCOIN, chainUrl, null)
                    onNewNodeStarted()
                }
            } catch (e: Exception) {
                handleNodeStartFailure(e, "Unknown error")
            }
        }
    }

    /** After a node with no saved state starts: a new wallet, or one restored from its phrase. */
    private suspend fun onNewNodeStarted() {
        cacheNodeId()
        resetNodeStartRetryState()
        _phase.value = Phase.WALLET
        reconcilePendingLightningPayments()
        refreshBalances()
        pollPaymentConfirmations(force = true)
        connectMempoolWebSocket()
        reregisterPushTokenIfNeeded()
        resumePendingOnboardingSwap()
        startStabilityTimer()
        coldStartPending = false
        viewModelScope.launch(Dispatchers.IO) {
            delay(3000)
            ensureLSPConnected()
        }
    }

    private fun restoreFundingOutpoint() {
        val prefs = context.getSharedPreferences("balance_cache", Context.MODE_PRIVATE)
        fundingTxid = prefs.getString("funding_txid", null)
        fundingVout = prefs.getInt("funding_vout", -1).takeIf { it >= 0 }
    }

    /** Restores channel-closing state if a close is still pending on-chain. */
    private fun restorePendingChannelClose() {
        val pendingCloseId = databaseService?.getPendingChannelClosePaymentId()
        if (pendingCloseId != null) {
            pendingClosePaymentId = pendingCloseId
            isChannelClosing = true
            if (_lastCloseTxid.value == null) {
                val dbTxid = databaseService?.getPaymentTxid(pendingCloseId)
                if (!dbTxid.isNullOrEmpty()) {
                    setLastCloseTxid(dbTxid)
                } else {
                    // Resume background resolver if it hasn't found the TX yet.
                    // An unknown vout must NOT default to 0 — that's a real, possibly
                    // different output of the same funding tx, and CloseTxidResolver
                    // would accept whatever spent it as the close txid (see #264).
                    // Leave the row unresolved instead of guessing; it will resolve
                    // once fundingVout is known (e.g. after refreshBalances() backfills
                    // it on the next tick, if the channel is still visible to LDK).
                    val closeFundingTxid = fundingTxid
                    val closeVout = fundingVout
                    if (closeFundingTxid != null && closeVout != null && databaseService != null) {
                        trackedClosingFundingTxid = closeFundingTxid
                        mempoolWebSocketService.trackTx(closeFundingTxid)
                        val resolver =
                            CloseTxidResolver(
                                chainURLs =
                                    listOf(
                                        Constants.PRIMARY_CHAIN_URL,
                                        Constants.FALLBACK_CHAIN_URL,
                                    ),
                                onResolved = { _, txid ->
                                    Log.d(
                                        "AppState",
                                        "Close TX resolved on restart: $txid",
                                    )
                                    setLastCloseTxid(txid)
                                    mempoolWebSocketService.untrackTx(closeFundingTxid)
                                    trackedClosingFundingTxid = null
                                },
                            )
                        viewModelScope.launch(Dispatchers.IO) {
                            resolver.resolve(
                                paymentId = pendingCloseId,
                                fundingTxid = closeFundingTxid,
                                vout = closeVout,
                                databaseService = databaseService!!,
                            )
                        }
                    } else if (closeFundingTxid != null && closeVout == null) {
                        AuditService.log(
                            "CLOSE_TXID_RESOLVE_SKIPPED_UNKNOWN_VOUT",
                            mapOf("payment_id" to pendingCloseId),
                        )
                    }
                }
            }
        }
    }

    fun createWallet(mnemonic: String?) {
        viewModelScope.launch(Dispatchers.IO) {
            try {
                _phase.value = Phase.SYNCING
                nodeService.start(Network.BITCOIN, chainUrl, mnemonic)
                resetNodeStartRetryState()
                _phase.value = Phase.WALLET
                reconcilePendingLightningPayments()
                _chartUpdateTrigger.value = System.currentTimeMillis()
                refreshBalances()
                pollPaymentConfirmations(force = true)
                connectMempoolWebSocket()
                reregisterPushTokenIfNeeded()
                resumePendingOnboardingSwap()
                startStabilityTimer()
            } catch (e: Exception) {
                handleNodeStartFailure(e, "Failed to create wallet")
            }
        }
    }

    fun stop() {
        LspSpliceHoldBridge.holder = null
        lspSpliceHoldUntilMs = 0L
        lspSpliceCpuHold.release()
        // A push in the seconds after this would otherwise be left to an app with no node.
        FCMService.clearHeartbeat(context)
        cancelBackgroundStop()
        stabilityJob?.cancel()
        heartbeatJob?.cancel()
        pendingDepositJob?.cancel()
        nodeStartRetryJob?.cancel()
        nodeStartRetryJob = null
        spliceConfirmationJob?.cancel()
        spliceConfirmationJob = null
        monitoredSpliceTxid = null
        priceService.stopAutoRefresh()
        mempoolWebSocketService.disconnect()
        nodeService.stop()
    }

    /**
     * A move whose transaction is not yet negotiated dies with the node; once it has a txid,
     * confirmation survives a stop.
     */
    private val isNegotiatingSplice: Boolean
        get() = pendingSplice != null && spliceTxid == null

    fun stopNodeForBackground() {
        isInBackground = true
        val plan =
            backgroundStopPlan(
                isWaitingForPayment = isWaitingForPayment,
                isPickingMedia = isPickingMedia,
                negotiatingSplice = isNegotiatingSplice,
                holdingForLspSplice = isHoldingForLspSplice,
                startingChannelOpen = isStartingChannelOpen,
            )
        val reason = plan.foregroundServiceReason
        if (reason == null) {
            // Defer the stop so a quick app-switch reconnects instantly instead of forcing a
            // full LDK restart + chain resync on every return. If the user stays away past the
            // window, the deferred stop below runs and the node is torn down as normal.
            Log.d("AppState", "Scheduling node stop after quick-switch grace period")
            launchBackgroundStop(delayMs = plan.delayMs)
            return
        }

        // A payment wait, an open in-app picker, a negotiating splice, or an LSP splice the push
        // announced all route through the existing bounded 60s grace path rather than skipping
        // the stop outright — so a stuck-true isPickingMedia (e.g. launch() threw, or the
        // composition was disposed) degrades to "stop after 60s" instead of "never stop the node
        // again".
        Log.d("AppState", "Scheduling node stop after 60s grace period ($reason)")
        backgroundStopJob?.cancel()

        // Start Foreground Service to keep CPU and network active
        try {
            LdkBackgroundService.start(context, reason)
        } catch (e: Exception) {
            Log.e("AppState", "Failed to start LdkBackgroundService", e)
        }

        launchBackgroundStop(delayMs = plan.delayMs)
    }

    /**
     * The LSP is about to splice funds into the channel and needs this node online for the whole
     * negotiation. Keep it for [LSP_SPLICE_HOLD_MS]: in the background, replace the quick-switch
     * stop with the long grace behind the foreground service; in the foreground, remember the hold
     * so a background switch inside the window keeps the node too. Runs on the main thread like the
     * other background hooks, since the push arrives on a Firebase thread.
     */
    fun holdNodeForLspSplice() {
        viewModelScope.launch {
            // The push may land while a background stop is already letting go of the node.
            if (LspSpliceHoldBridge.holder == null || !nodeService.isRunning) {
                FCMService.flagPendingPayment(context)
                return@launch
            }
            lspSpliceFundingBeforeTxid = lspChannelFundingTxid()
            lspSpliceHoldUntilMs = System.currentTimeMillis() + LSP_SPLICE_HOLD_MS
            lspSpliceCpuHold.hold(LSP_SPLICE_HOLD_MS)
            AuditService.log(
                "LSP_SPLICE_HOLD",
                mapOf("in_background" to isInBackground, "hold_ms" to LSP_SPLICE_HOLD_MS),
            )
            if (isInBackground) {
                backgroundStopJob?.cancel()
                try {
                    LdkBackgroundService.start(context, LdkBackgroundService.REASON_LSP_SPLICE)
                } catch (e: Exception) {
                    Log.e("AppState", "Failed to start LdkBackgroundService", e)
                }
                launchBackgroundStop(delayMs = LSP_SPLICE_HOLD_MS)
            }
            withContext(Dispatchers.IO) { ensureLSPConnected() }
        }
    }

    private fun lspChannelFundingTxid(): String? {
        val lspPubkey = LspPreferencesManager.getLspPubkey(context)
        return nodeService.node?.listChannels()?.lspFunding(lspPubkey)?.txid
    }

    /**
     * The splice locked, so the node is no longer needed for it. In the background, the stop is
     * brought forward to the quick-switch grace unless something else still holds the node for the
     * long one.
     */
    private fun releaseLspSpliceHold(reason: String) {
        if (lspSpliceHoldUntilMs == 0L) return
        // Node events arrive on the IO thread; the stop job is only ever replaced on main, like
        // the hold and the background hooks do, or two writers could leave a stop untracked.
        viewModelScope.launch {
            if (lspSpliceHoldUntilMs == 0L) return@launch
            lspSpliceHoldUntilMs = 0L
            lspSpliceCpuHold.release()
            AuditService.log("LSP_SPLICE_HOLD_RELEASED", mapOf("reason" to reason))
            if (isInBackground && !isWaitingForPayment && !isPickingMedia && !isNegotiatingSplice) {
                launchBackgroundStop(delayMs = QUICK_SWITCH_GRACE_MS)
            }
        }
    }

    private fun launchBackgroundStop(delayMs: Long = 0L) {
        backgroundStopJob?.cancel()
        val job =
            viewModelScope.launch(Dispatchers.IO) {
                try {
                    if (delayMs > 0L) {
                        delay(delayMs)
                    }
                    performBackgroundStop()
                } finally {
                    if (backgroundStopJob === coroutineContext[Job]) {
                        backgroundStopJob = null
                    }
                }
            }
        backgroundStopJob = job
    }

    fun cancelBackgroundStop() {
        isInBackground = false
        if (backgroundStopJob != null) {
            backgroundStopJob?.cancel()
            Log.d("AppState", "Cancelled pending background stop")
        }
        try {
            LdkBackgroundService.stop(context)
        } catch (e: Exception) {
            Log.e("AppState", "Failed to stop LdkBackgroundService", e)
        }
    }

    /**
     * Cancels any pending background-stop job and *waits* for it to actually finish — including an
     * in-flight, non-cancellable performBackgroundStop() blocked on the native node.stop() call —
     * before returning. Callers can then trust nodeService.isRunning immediately after. Plain
     * cancel() alone doesn't suffice: it can't interrupt the blocking native call, so a caller
     * checking isRunning right after cancel() can race the stop finishing moments later.
     */
    private suspend fun cancelBackgroundStopAndAwait() {
        val job = backgroundStopJob
        job?.cancelAndJoin()
        // Only clear the job that was joined: a stop scheduled while this waited is a newer one.
        if (backgroundStopJob === job) backgroundStopJob = null
        Log.d("AppState", "Cancelled pending background stop")
        try {
            LdkBackgroundService.stop(context)
        } catch (e: Exception) {
            Log.e("AppState", "Failed to stop LdkBackgroundService", e)
        }
    }

    private fun performBackgroundStop() {
        // A stop job that outlived a return to the foreground must not take the node down.
        if (!isInBackground) return
        // Unregister before anything else, so a push landing during the stop is flagged for the
        // next start instead of asking an app that is letting go of its node to hold it.
        LspSpliceHoldBridge.holder = null
        try {
            LdkBackgroundService.stop(context)
        } catch (e: Exception) {
            Log.e("AppState", "Failed to stop LdkBackgroundService", e)
        }
        lspSpliceHoldUntilMs = 0L
        lspSpliceCpuHold.release()
        heartbeatJob?.cancel()
        heartbeatJob = null
        // Without this a push in the seconds after the stop would be left to an app that no
        // longer owns the node.
        FCMService.clearHeartbeat(context)
        stabilityJob?.cancel()
        stabilityJob = null
        pendingDepositJob?.cancel()
        pendingDepositJob = null
        nodeStartRetryJob?.cancel()
        nodeStartRetryJob = null
        spliceConfirmationJob?.cancel()
        spliceConfirmationJob = null
        monitoredSpliceTxid = null
        mempoolWebSocketService.disconnect()
        // Held across the check and the stop: a start that was running meanwhile has finished, and
        // one that follows sees the stopped node. A return to the foreground after the teardown
        // above
        // still stops here: the timers are gone, and the resume's full start puts them back.
        synchronized(nodeService) {
            if (!nodeService.isRunning) return
            Log.d("AppState", "Stopping node for background")
            nodeService.stop()
        }
    }

    /**
     * @param keepWalletVisible keep showing the cached wallet (with the syncing indicator) instead
     *   of switching to the full-screen sync view while the node starts.
     */
    fun restartNodeFromForeground(keepWalletVisible: Boolean = false): Job {
        isWaitingForPayment = false
        return viewModelScope.launch(Dispatchers.IO) {
            // LDK may only start with a foreground activity or the background service holding
            // it. onResume clears isInBackground before calling this, so it restarts the node.
            if (isInBackground) {
                Log.d("AppState", "Skipping node start while backgrounded; resume will restart it")
                return@launch
            }
            if (!isInitialized) {
                isInitialized = true
                start()
                return@launch
            }
            cancelBackgroundStopAndAwait()
            // The wait may have outlasted a new switch to the background (a stop in flight takes
            // seconds); the next resume restarts the node, and it must not start behind that stop.
            if (isInBackground) {
                Log.d(
                    "AppState",
                    "Skipping node start; backgrounded again while waiting for a stop",
                )
                return@launch
            }
            // A build of our own close has the node stopped and starts it again (#456).
            ownForceCloseBuild.withLock {}
            if (nodeService.isRunning) {
                Log.d("AppState", "Node still running (grace period), reconnecting")
                loadChannelFromDB()
                ensureLSPConnected()
                reconcilePendingLightningPayments()
                refreshBalances()
                pollPaymentConfirmations(force = true)
                connectMempoolWebSocket()
                updateStableBalances()
                resumePendingSpliceConfirmation()
                clearSyncStatusMessage()
                return@launch
            }
            if (!_isOnline.value) {
                deferNodeStartUntilOnline()
                return@launch
            }
            nodeStartDeferredForOffline.set(false)
            Log.d("AppState", "Restarting node from foreground")
            if (!waitForBackgroundService()) {
                scheduleNodeStartRetry()
                return@launch
            }
            try {
                loadChannelFromDB()
                if (keepWalletVisible) {
                    _isSyncing.value = true
                } else {
                    _phase.value = Phase.SYNCING
                }
                nodeService.start(Network.BITCOIN, chainUrl, null)
                cacheNodeId()
                resetNodeStartRetryState()
                nodeStartRetryJob?.cancel()
                nodeStartRetryJob = null
                _phase.value = Phase.WALLET
                _isSyncing.value = false
                val finishingColdStart = coldStartPending
                if (finishingColdStart) restoreFundingOutpoint()
                launch { priceService.fetchPrice() }
                refreshBalances()
                reconcilePendingLightningPayments()
                pollPaymentConfirmations(force = true)
                connectMempoolWebSocket()
                updateStableBalances()
                _stableChannel.update { StabilityService.reconcileIncoming(it) }
                saveChannelToDB()
                resumePendingSpliceConfirmation()
                reregisterPushTokenIfNeeded()
                resumePendingOnboardingSwap()
                startStabilityTimer()
                if (finishingColdStart) {
                    restorePendingChannelClose()
                    launch { repairBooksAboveLiveBalance() }
                    detectOnchainDeposit()
                    if (_onchainBalanceSats.value > 0L && _spendableOnchainSats.value == 0L) {
                        startPendingDepositPolling()
                    }
                    processPendingPushPayment()
                    coldStartPending = false
                    launch {
                        delay(3000)
                        ensureLSPConnected()
                    }
                }
                clearSyncStatusMessage()
            } catch (e: Exception) {
                Log.e("AppState", "Node restart failed", e)
                handleNodeStartFailure(e, "Restart failed")
            }
        }
    }

    internal fun handleNodeStartFailure(e: Exception, fallbackMessage: String) {
        if (e is NodeService.AlreadyRunningException && nodeService.isRunning) {
            Log.w("AppState", "Ignoring duplicate node start after another start succeeded", e)
            _phase.value = Phase.WALLET
            _isSyncing.value = false
            _errorMessage.value = ""
            clearSyncStatusMessage()
            AuditService.log(
                "NODE_START_DUPLICATE",
                mapOf("error" to (e.message ?: fallbackMessage)),
            )
            return
        }

        refreshOnlineStatus()
        if (!_isOnline.value) {
            AuditService.log("NODE_START_FAILED_OFFLINE", mapOf("error" to (e.message ?: "")))
            deferNodeStartUntilOnline()
            return
        }

        // The device is online, so a network-shaped failure is a chain-source or LSP outage, not
        // lost connectivity. Keep retrying with backoff; no connectivity event will fire to
        // recover from the offline page, and its "No Internet Connection" copy would be false.
        if (isRetryableNodeStartFailure(e) || NetworkReachabilityEvaluator.isNetworkError(e)) {
            _phase.value = Phase.SYNCING
            _errorMessage.value = ""
            _statusMessage.value = "Network unstable. Retrying wallet sync..."
            scheduleNodeStartRetry()
            return
        }

        _errorMessage.value = e.message ?: fallbackMessage
        _phase.value = Phase.ERROR
    }

    private val isRetryingConnection = MutableStateFlow(false)
    val isRetrying: StateFlow<Boolean> = isRetryingConnection.asStateFlow()

    fun setPhaseWallet() {
        _phase.value = Phase.WALLET
    }

    private fun cacheNodeId() {
        val nodeId = nodeService.nodeId
        if (nodeId.isNotEmpty()) {
            context
                .getSharedPreferences(BalanceCacheKey.PREFS_NAME, Context.MODE_PRIVATE)
                .edit()
                .putString(BalanceCacheKey.NODE_ID, nodeId)
                .apply()
        }
    }

    fun getCachedNodeId(): String {
        if (nodeService.nodeId.isNotEmpty()) return nodeService.nodeId
        return context
            .getSharedPreferences(BalanceCacheKey.PREFS_NAME, Context.MODE_PRIVATE)
            .getString(BalanceCacheKey.NODE_ID, "") ?: ""
    }

    private fun observeConnectivity() {
        if (connectivityJob != null) return
        connectivityJob = viewModelScope.launch {
            context.observeOnline().collect { setOnline(it) }
        }
    }

    /** Re-reads connectivity now, e.g. from the offline dialog's "Try again". */
    fun refreshOnlineStatus() {
        setOnline(context.isOnline())
    }

    internal fun setOnline(online: Boolean) {
        if (_isOnline.getAndUpdate { online } == online) return
        AuditService.log(if (online) "NETWORK_ONLINE" else "NETWORK_OFFLINE", emptyMap())
        if (online) {
            if (_phase.value != Phase.OFFLINE) {
                onConnectivityRestored()
            } else if (!isInBackground) {
                retryConnection()
            }
            // Backgrounded on the offline screen: onResume's restartNodeFromForeground() starts
            // the node, so a reconnect never starts it without a foreground activity.
        }
    }

    internal fun deferNodeStartUntilOnline() {
        nodeStartDeferredForOffline.set(true)
        if (coldStartPending) restoreFundingOutpoint()
        nodeStartRetryJob?.cancel()
        nodeStartRetryJob = null
        _isSyncing.value = false
        _errorMessage.value = ""
        clearSyncStatusMessage()
        _phase.value = Phase.OFFLINE
        AuditService.log("NODE_START_DEFERRED_OFFLINE", emptyMap())
    }

    /** Retries connection to the network and node services after an offline condition. */
    fun retryConnection() {
        if (isRetryingConnection.value) return
        isRetryingConnection.value = true
        viewModelScope.launch(Dispatchers.IO) {
            try {
                refreshOnlineStatus()
                if (!_isOnline.value) {
                    AuditService.log("RETRY_CONNECTION_STILL_OFFLINE", emptyMap())
                    return@launch
                }
                val previousPhase = _phase.value
                if (!nodeService.isRunning) {
                    if (previousPhase == Phase.OFFLINE) {
                        _isSyncing.value = true
                    }
                    try {
                        chainUrl = resolveChainUrl()
                        nodeStartDeferredForOffline.set(false)
                        val job =
                            restartNodeFromForeground(
                                keepWalletVisible = (previousPhase == Phase.WALLET)
                            )
                        job.join()
                    } catch (e: Exception) {
                        handleNodeStartFailure(e, "Retry connection failed")
                    } finally {
                        _isSyncing.value = false
                    }
                } else {
                    onConnectivityRestored()
                    if (previousPhase == Phase.OFFLINE) {
                        _phase.value = Phase.WALLET
                    }
                }
            } finally {
                isRetryingConnection.value = false
            }
        }
    }

    /** Catches the node, LSP link, price and balances up once the network is back. */
    private fun onConnectivityRestored() {
        viewModelScope.launch(Dispatchers.IO) {
            if (!isInBackground && nodeStartDeferredForOffline.compareAndSet(true, false)) {
                chainUrl = resolveChainUrl()
                restartNodeFromForeground(keepWalletVisible = true)
                return@launch
            }
            if (!nodeService.isRunning) return@launch
            ensureLSPConnected()
            refreshBalances()
            pollPaymentConfirmations(force = true)
            updateStableBalances()
            connectMempoolWebSocket()
            val lastPriceUpdate = priceService.lastUpdate.value
            priceService.fetchPrice()
            if (priceService.lastUpdate.value.after(lastPriceUpdate)) recordCurrentPrice()
        }
    }

    // Matched by exception type (not message text) since LDK's Display strings aren't a stable
    // contract across ldk-node versions — only these variants indicate a transient chain-source
    // issue that a retry can plausibly fix.
    private fun isRetryableNodeStartFailure(e: Exception): Boolean {
        if (e is NodeException) {
            return e is NodeException.FeerateEstimationUpdateFailed ||
                e is NodeException.FeerateEstimationUpdateTimeout ||
                e is NodeException.TxSyncFailed ||
                e is NodeException.TxSyncTimeout ||
                e is NodeException.GossipUpdateFailed ||
                e is NodeException.GossipUpdateTimeout ||
                e is NodeException.WalletOperationFailed ||
                e is NodeException.WalletOperationTimeout ||
                e is NodeException.LiquiditySourceUnavailable ||
                e is NodeException.ConnectionFailed
        }
        val msg = e.message?.lowercase() ?: return false
        return msg.contains("fee rate estimates") ||
            msg.contains("timed out") ||
            msg.contains("network is unreachable") ||
            msg.contains("dns") ||
            msg.contains("connection refused")
    }

    /**
     * Validates and saves a custom LSP pubkey/address, then performs an in-process soft restart of
     * the LDK node so the new config takes effect immediately.
     *
     * A full node rebuild (not just a reconnect) is required because the LSP pubkey/address is
     * baked into LDK's `Config`, `AnchorChannelsConfig`, and LSPS2 liquidity source at build time.
     * This is only ever attempted with no open channels (re-checked here even though the UI already
     * gates it), which makes an in-process [NodeService.stop] + [NodeService.start] the safest
     * option: it reuses the already-hardened node lifecycle (including [LdkNodeOwner]
     * release/reacquire) without tearing down the Activity, ViewModel, or other background jobs the
     * way a full app-process restart via Intent would.
     *
     * @param onComplete called with `null` on success, or a human-readable error message.
     */
    fun switchLsp(pubkey: String, address: String, onComplete: (String?) -> Unit) {
        viewModelScope.launch(Dispatchers.IO) {
            lspChangeBlockedReason()?.let {
                onComplete(it)
                return@launch
            }
            // Check this *before* touching prefs — if the background stability service currently
            // owns the LDK node, nodeService.start() would throw for a reason unrelated to the new
            // LSP being invalid, and we don't want to misattribute that as a bad config and roll
            // back.
            if (!waitForBackgroundService()) {
                onComplete("Background sync is in progress — try again in a moment.")
                return@launch
            }
            // Capture the currently-working config so a bad new LSP can be rolled back to it —
            // LDK validates the pubkey/address at node-build time, which happens *after* we've
            // already persisted the new values, so a failure here must not leave the node
            // permanently stopped on unusable config.
            val hadCustomLsp = LspPreferencesManager.hasCustomLsp(context)
            val previousPubkey = LspPreferencesManager.getLspPubkey(context)
            val previousAddress = LspPreferencesManager.getLspAddress(context)

            val validationError = LspPreferencesManager.saveCustomLsp(context, pubkey, address)
            if (validationError != null) {
                onComplete(validationError)
                return@launch
            }
            try {
                performLspNodeRestart()
                onComplete(null)
            } catch (e: Exception) {
                Log.e("AppState", "Failed to restart node after LSP switch — rolling back", e)
                AuditService.log("LSP_SWITCH_FAILED", mapOf("error" to (e.message ?: "")))
                if (hadCustomLsp) {
                    LspPreferencesManager.saveCustomLsp(context, previousPubkey, previousAddress)
                } else {
                    LspPreferencesManager.resetToDefault(context)
                }
                try {
                    performLspNodeRestart()
                } catch (rollbackError: Exception) {
                    Log.e("AppState", "Rollback restart also failed", rollbackError)
                    if (!nodeService.isRunning) scheduleNodeStartRetry()
                }
                onComplete("Invalid LSP — reverted to previous settings. (${e.message})")
            }
        }
    }

    /**
     * Clears any custom LSP override and restarts the node against the default
     * (stablechannels.com).
     */
    fun resetLspToDefault(onComplete: (String?) -> Unit) {
        viewModelScope.launch(Dispatchers.IO) {
            lspChangeBlockedReason()?.let {
                onComplete(it)
                return@launch
            }
            if (!waitForBackgroundService()) {
                onComplete("Background sync is in progress — try again in a moment.")
                return@launch
            }
            // Capture the previous custom config so a restart failure doesn't leave the user
            // stuck on default with their working custom LSP already erased (same rationale as
            // the rollback in switchLsp()).
            val hadCustomLsp = LspPreferencesManager.hasCustomLsp(context)
            val previousPubkey = LspPreferencesManager.getLspPubkey(context)
            val previousAddress = LspPreferencesManager.getLspAddress(context)

            LspPreferencesManager.resetToDefault(context)
            try {
                performLspNodeRestart()
                onComplete(null)
            } catch (e: Exception) {
                Log.e("AppState", "Failed to restart node after LSP reset — rolling back", e)
                AuditService.log("LSP_SWITCH_FAILED", mapOf("error" to (e.message ?: "")))
                if (hadCustomLsp) {
                    LspPreferencesManager.saveCustomLsp(context, previousPubkey, previousAddress)
                    try {
                        performLspNodeRestart()
                    } catch (rollbackError: Exception) {
                        Log.e("AppState", "Rollback restart also failed", rollbackError)
                    }
                }
                if (!nodeService.isRunning) scheduleNodeStartRetry()
                onComplete("Failed to reset LSP — reverted to previous settings. (${e.message})")
            }
        }
    }

    /**
     * Gate for changing the LSP. A stopped/mid-restart node reports an empty channel list, so
     * require the node running (making listChannels authoritative). Returns a user-facing reason to
     * block, or null if the change is allowed.
     */
    private fun lspChangeBlockedReason(): String? {
        if (!_isOnline.value) return OfflineMessages.LSP_INFO
        if (!nodeService.isRunning) return "Start the wallet before changing the LSP."
        nodeService.refreshChannels()
        val hasChannel = nodeService.channels.isNotEmpty()
        if (hasChannel) return "Close all channels before switching LSPs."
        return null
    }

    /**
     * Stops and rebuilds the LDK node in-place so it picks up the current LSP prefs. Callers must
     * confirm there are no open channels before invoking this.
     */
    private suspend fun performLspNodeRestart() {
        // cancelAndJoin (not cancel) — coroutine cancellation is cooperative, so if the periodic
        // stabilityJob tick is already inside a native LDK call (e.g. ensureLSPConnected ->
        // node.connect) when we ask it to cancel, it keeps running until it hits a suspension
        // point. Joining guarantees it has actually stopped before we touch nodeService.node below.
        stabilityJob?.cancelAndJoin()
        heartbeatJob?.cancelAndJoin()
        if (nodeService.isRunning) {
            nodeService.stop()
        }
        nodeService.start(Network.BITCOIN, chainUrl, null, strictLspConnect = true)
        // Refresh the in-memory counterparty from the new LSP pubkey. Only safe to overwrite when
        // there's no channel yet (which switchLsp/resetLspToDefault already require); an open
        // channel's counterparty is derived from the live channel in refreshBalances() instead.
        val sc = _stableChannel.value
        if (sc.channelId.isEmpty() && sc.userChannelId.isEmpty()) {
            _stableChannel.value =
                sc.copy(counterparty = LspPreferencesManager.getLspPubkey(context))
        }
        refreshBalances()
        ensureLSPConnected()
        reregisterPushTokenIfNeeded()
        resumePendingOnboardingSwap()
        startStabilityTimer()
        AuditService.log(
            "LSP_SWITCHED",
            mapOf(
                "pubkey" to LspPreferencesManager.getLspPubkey(context),
                "address" to LspPreferencesManager.getLspAddress(context),
            ),
        )
    }

    /**
     * Whether the emergency close waits for a move: from its start until LDK reports the splice's
     * funding output, when the splice locks, after it confirms. Until then the app's own close
     * would follow an output the splice spends (#456). Read from LDK and the splice rows each time,
     * so a move that fails or expires stops counting. A database error leaves the close available.
     */
    fun emergencyCloseWaitsForMove(userChannelId: String, fundingTxid: String?): Boolean {
        if (isSpliceInFlight || pendingSplice != null) return true
        if (fundingTxid == null) return false
        return try {
            databaseService?.moveSpends(userChannelId, fundingTxid) == true
        } catch (e: Exception) {
            AuditService.log(
                "MOVE_CHECK_FAILED",
                mapOf("error" to (e.message ?: e.javaClass.simpleName)),
            )
            false
        }
    }

    fun emergencyCloseWaitsForMove(channel: ChannelDetails): Boolean =
        emergencyCloseWaitsForMove(channel.userChannelId, channel.fundingTxo?.txid)

    /**
     * The emergency close (#363), as [EmergencyClose] decides. [closeStarted] is a normal close
     * this session started. The app broadcasts a force close itself (#456): ldk-node leaves the
     * close of a channel with the trusted LSP to the LSP.
     */
    suspend fun emergencyCloseChannel(channel: ChannelDetails, closeStarted: Boolean) {
        // The screen checks this before it tracks the close; checked again before LDK closes.
        check(!emergencyCloseWaitsForMove(channel)) { EmergencyClose.MOVE_PENDING }
        val node = nodeService.node
        val lspOnline =
            node?.listPeers()?.any { it.nodeId == channel.counterpartyNodeId && it.isConnected } ==
                true
        // LDK knows of a close under way also after a restart, or when the LSP started it.
        val shutdownState =
            node
                ?.listChannels()
                ?.firstOrNull { it.userChannelId == channel.userChannelId }
                ?.channelShutdownState
        val force = EmergencyClose.forcesAtOnce(closeStarted, lspOnline, shutdownState)
        AuditService.log(
            "CHANNEL_CLOSE_REQUESTED",
            mapOf(
                "user_channel_id" to channel.userChannelId,
                "force" to force,
                "lsp_online" to lspOnline,
                "shutdown_state" to shutdownState?.name,
            ),
        )
        val forced =
            EmergencyClose.closeChannel(
                force,
                close = {
                    setStatus("Closing channel...")
                    nodeService.closeChannel(channel.userChannelId, channel.counterpartyNodeId)
                },
                forceClose = {
                    setStatus("Force closing channel...")
                    nodeService.forceCloseChannel(channel.userChannelId, channel.counterpartyNodeId)
                },
                onRefused = { e ->
                    AuditService.log(
                        "CHANNEL_CLOSE_REQUEST_FAILED",
                        mapOf(
                            "user_channel_id" to channel.userChannelId,
                            "error" to (e.message ?: e.javaClass.simpleName),
                        ),
                    )
                },
            )
        if (!forced) return
        val funding = channel.fundingTxo
        if (funding == null) {
            AuditService.log(
                "OWN_FORCE_CLOSE_NO_OUTPOINT",
                mapOf("user_channel_id" to channel.userChannelId),
            )
            return
        }
        ownForceClose.start(channel.channelId, funding.txid, funding.vout.toInt())
        runOwnForceClose()
    }

    private suspend fun runOwnForceClose() {
        if (isInBackground || !nodeService.isRunning) return
        ownForceClose.step(::buildOwnForceClose, ::ownCloseConfirmed)?.let { setStatus(it) }
    }

    /** The close row may hold our close while the LSP's replaced it and confirmed. */
    private fun ownCloseConfirmed(channelId: String, closeTxid: String) {
        val db = databaseService ?: return
        val recorded = db.getPaymentTxid(channelId)
        if (db.replaceChannelCloseTxid(channelId, closeTxid)) {
            if (_lastCloseTxid.value == recorded) setLastCloseTxid(closeTxid)
            notifyPaymentRecorded()
        }
    }

    /**
     * Builds the app's own close from the node's data while the node is stopped, then starts the
     * node again as after an LSP switch. The heartbeat keeps going, so a stability push meanwhile
     * leaves the node to the app instead of starting the stability service on it.
     */
    private suspend fun buildOwnForceClose(channelId: String): ForceCloseTransactions =
        ownForceCloseBuild.withLock {
            stabilityJob?.cancelAndJoin()
            val seed = nodeService.walletSeed()
            nodeService.stop()
            try {
                if (!LdkNodeOwner.tryAcquire(LdkNodeOwner.MAIN_APP)) {
                    throw OwnForceClose.NodeBusy(
                        "node data owned by ${LdkNodeOwner.currentOwner()}"
                    )
                }
                try {
                    OwnForceClose.build(Constants.userDataDir(context), channelId, seed)
                } finally {
                    LdkNodeOwner.release(LdkNodeOwner.MAIN_APP)
                }
            } finally {
                try {
                    nodeService.start(Network.BITCOIN, chainUrl, null)
                    refreshBalances()
                    ensureLSPConnected()
                    startStabilityTimer()
                } catch (e: Exception) {
                    Log.e("AppState", "Node restart after building the close failed", e)
                    handleNodeStartFailure(e, "Restart failed")
                }
                // A background stop that came meanwhile found the node stopped.
                if (isInBackground && nodeService.isRunning) launchBackgroundStop()
            }
        }

    private fun handleEvent(event: Event) {
        when (event) {
            is Event.ChannelPending -> {
                _stableChannel.update { it.copy(userChannelId = event.userChannelId) }
                fundingTxid = event.fundingTxo.txid
                fundingVout = event.fundingTxo.vout.toInt()
                // The node's list first: it says who opened the channel, which the event does not.
                nodeService.refreshChannels()
                onChannelOpenFunded(
                    openCandidate(event.userChannelId, event.counterpartyNodeId),
                    event.fundingTxo.txid,
                )
                refreshBalances()
                AuditService.log(
                    "CHANNEL_PENDING",
                    mapOf(
                        "channel_id" to event.channelId,
                        "user_channel_id" to event.userChannelId,
                        "funding_txid" to event.fundingTxo.txid,
                    ),
                )
            }
            is Event.ChannelReady -> {
                nodeService.refreshChannels()
                val db =
                    databaseService ?: throw IllegalStateException("Splice history unavailable")
                // As at its negotiation, the LSP's splice locking within the window of its push is
                // not given to a Move the app lost track of.
                SpliceEventRecorder.record(
                    db,
                    event,
                    lspSplice =
                        LspSpliceExpectation.expectsLspSplice(
                            context,
                            moveInFlight = pendingSplice != null,
                        ),
                    channelValue = ::liveChannelValue,
                ) { ready ->
                    nodeService.channels
                        .singleOrNull {
                            it.userChannelId == ready.userChannelId &&
                                it.channelId == ready.channelId
                        }
                        ?.fundingTxo
                }
                if (_stableChannel.value.userChannelId == event.userChannelId) {
                    _stableChannel.update { it.copy(channelId = event.channelId) }
                }
                refreshBalances()
                // A splice-in is spendable once locked, before it confirms. Persist the post-splice
                // receiver balance now, or a trade sized against it cannot commit (#419).
                updateStableBalances()
                saveChannelToDB(preserveBacking = true)
                // ChannelReady can precede confirmation: resume only the operation whose txid was
                // durably attached, never a funding fallback.
                resumePendingSpliceConfirmation()
                AuditService.log("CHANNEL_READY", mapOf("channel_id" to event.channelId))
                // Another channel opening or a replayed event leaves the LSP channel's funding as
                // it was. The user's own Move moves it too, to a txid the app recorded as its own.
                if (
                    isHoldingForLspSplice &&
                        lspSpliceLocked(lspSpliceFundingBeforeTxid, lspChannelFundingTxid()) {
                            db.paymentExistsForTxid(it)
                        }
                ) {
                    releaseLspSpliceHold("locked")
                }
            }
            is Event.PaymentReceived -> {
                // Off the event path and best effort: onboarding completes through the existing
                // flow below whether or not the LSP hears about the stablecoin swap.
                settleOnboardingSwap(event.paymentHash, event.paymentId)
                handlePaymentReceived(
                    event.paymentId,
                    event.amountMsat.toLong(),
                    event.paymentHash,
                    event.customRecords,
                )
            }
            is Event.PaymentSuccessful -> {
                handlePaymentSuccessful(
                    event.paymentId,
                    event.paymentHash,
                    event.feePaidMsat?.toLong(),
                )
            }
            is Event.PaymentFailed -> {
                val pid = event.paymentId
                val recorded = pid?.let {
                    val db =
                        databaseService ?: throw IllegalStateException("Trade database unavailable")
                    PaymentFailureRecorder.record(db, it, event.reason?.name) {
                        nodeService.node
                            ?.payment(it)
                            ?.takeIf { payment ->
                                payment.kind is PaymentKind.Spontaneous &&
                                    payment.direction == PaymentDirection.OUTBOUND
                            }
                            ?.amountMsat
                            ?.toLong()
                    }
                }
                when {
                    recorded?.isTrade == true ->
                        recorded.tradeOutcome?.let { outcome ->
                            _pendingTradePayments.update { it - pid!! }
                            _tradeOutcomes.update { it + (pid!! to outcome) }
                            if (outcome.sendFailed) _statusMessage.value = outcome.message
                        }
                    recorded?.isStability == true -> {
                        // A booked debit may have been put back.
                        synchronized(booksLock) { publishBooksFromDB() }
                        _statusMessage.value =
                            "Stability payment failed. The wallet will retry when ready."
                    }
                    else -> {
                        val message =
                            "Payment failed: ${WalletErrorMessages.paymentFailure(event.reason)}"
                        _statusMessage.value = message
                        if (pid != null)
                            _paymentOutcomes.update { it + (pid to PaymentOutcome(false, message)) }
                    }
                }
                AuditService.log(
                    "PAYMENT_FAILED",
                    mapOf(
                        "payment_id" to (pid ?: ""),
                        "payment_hash" to (event.paymentHash ?: ""),
                        "reason" to (event.reason?.name ?: "unknown"),
                        "is_trade" to (recorded?.isTrade == true),
                        "is_stability" to (recorded?.isStability == true),
                    ),
                )
            }
            is Event.SpliceNegotiated -> {
                val db =
                    databaseService ?: throw IllegalStateException("Splice history unavailable")
                // A 0-conf splice may have locked already, so the value before it is the last
                // listing that still showed the old funding.
                val seen = liveChannelValue(event.userChannelId, event.channelId)
                nodeService.refreshChannels()
                // With no Move of its own in flight, a splice negotiated within the window of the
                // LSP's push is the LSP's; a Move the app lost track of is not given it.
                SpliceEventRecorder.record(
                    db,
                    event,
                    lspSplice =
                        LspSpliceExpectation.expectsLspSplice(
                            context,
                            moveInFlight = pendingSplice != null,
                        ),
                    channelValue = ::liveChannelValue,
                    channelValueSeen = { _, _ -> seen },
                ) {
                    null
                }
                handleSplicePending(
                    event.channelId,
                    event.userChannelId,
                    "${event.newFundingTxo.txid}:${event.newFundingTxo.vout}",
                )
            }
            is Event.SpliceNegotiationFailed -> {
                // The hold is not released here: the event names no funding, so it may be the
                // user's own Move failing, with the LSP's splice still to come. The hold ends at
                // the lock or after LSP_SPLICE_HOLD_MS.
                // Snapshot to local vals: spliceTxid/pendingSplice/spliceGeneration can all be
                // mutated concurrently by the IO-thread confirmation monitor or by a brand-new
                // splice starting, so re-reading them after the async check below would be a
                // TOCTOU race that could apply this branch's rollback to a different, newer
                // splice — including the pre-negotiation (capturedTxid == null) branch below,
                // which can otherwise fire for a stale/duplicate replay after a newer operation
                // has already taken pendingSplice's place.
                // With no in-memory operation, the failed one may exist only in the database (left
                // by the background).
                val restoredTxid =
                    if (pendingSplice == null) databaseService?.getPendingSpliceTxid() else null
                val capturedTxid = spliceTxid ?: restoredTxid
                val capturedGeneration = spliceGeneration.get()
                val capturedPaymentRowId =
                    pendingSplice?.paymentRowId
                        ?: restoredTxid?.let { databaseService?.getSplice(it)?.id }
                if (capturedTxid != null) {
                    // A signed splice tx exists. It may already be broadcast/confirmed (even by
                    // the counterparty), in which case this failed event is a stale/duplicate
                    // replay — rolling back would mark a real splice "failed" and desync Stable
                    // USD from the node's actual balance. But the tx could also have been
                    // genuinely abandoned before broadcast (or this could be a real failure on a
                    // later attempt), so verify against esplora rather than assuming: if the tx
                    // was never broadcast, this is a real failure, and it must be handled or the
                    // confirmation monitor + "Move" lock (isSweeping) hang forever.
                    failSpliceIfNeverBroadcast(
                        event.channelId,
                        capturedTxid,
                        capturedGeneration,
                        capturedPaymentRowId,
                    )
                } else if (
                    capturedPaymentRowId == null &&
                        (LspSpliceExpectation.expectsLspSplice(context) ||
                            databaseService?.lspSpliceHoldsAMove() == true)
                ) {
                    // No Move of the app's own is negotiating. Inside the LSP's push window the
                    // splice that failed is taken to be the LSP's, and a Move an LSP splice named
                    // waits for that splice: neither is failed for it, and its lock stays. A Move
                    // left over from an earlier run expires on its own. Outside the window, after
                    // a relaunch, the leftover is failed below, as before.
                    AuditService.log("LSP_SPLICE_FAILED", mapOf("channel_id" to event.channelId))
                } else {
                    // Pre-negotiation failure. The row still failed regardless of what's current
                    // now. The generation guard here is defensive rather than closing a real race:
                    // capture and compare happen back-to-back on the same event-loop thread with
                    // no async work in between, so in practice it can only ever match — but it
                    // keeps this branch structurally consistent with the one above and costs
                    // nothing if some future change adds a suspend point here.
                    databaseService?.failPendingSplice(capturedPaymentRowId)
                    if (spliceGeneration.get() == capturedGeneration) {
                        isSweeping = false
                        spliceConfirmationJob?.cancel()
                        spliceConfirmationJob = null
                        monitoredSpliceTxid = null
                        pendingSplice = null
                        AuditService.log("SPLICE_FAILED", mapOf("channel_id" to event.channelId))
                    } else {
                        AuditService.log(
                            "SPLICE_FAILED_STALE_GENERATION",
                            mapOf("channel_id" to event.channelId),
                        )
                    }
                }
            }
            is Event.ChannelClosed -> {
                // An open the LSP did not take never held funds: there is no close to record.
                val endedOpen =
                    onChannelOpenClosed(
                        event.channelId,
                        event.userChannelId,
                        event.counterpartyNodeId,
                        event.reason,
                    )
                if (!endedOpen) {
                    handleChannelClosed(
                        event.channelId,
                        event.userChannelId,
                        event.counterpartyNodeId,
                        event.reason,
                    )
                }
            }
            else -> {}
        }
    }

    private fun handlePaymentReceived(
        paymentId: String?,
        amountMsat: Long,
        paymentHash: String,
        customRecords: List<CustomTlvRecord>,
    ) {
        isWaitingForPayment = false
        // Check for sync message
        if (handleSyncMessage(customRecords, paymentHash, amountMsat)) {
            // The sync message itself is already resolved (applied/invalid/duplicate/given-up).
            // A failure refreshing UI-facing balances afterward must not cause the whole event
            // to be redelivered — NodeService can't tell "sync failed" from "balance refresh
            // failed" once it retries the raw event, so that would silently restart a fresh
            // 5-minute syncRetryTracker window for a message that already gave up.
            try {
                refreshBalances()
                updateStableBalances()
            } catch (e: Exception) {
                Log.e("AppState", "Post-sync balance refresh failed", e)
            }
            return
        }

        val price = priceService.currentPrice.value
        val signedRecord = customRecords.firstOrNull {
            it.typeNum == Constants.SIGNED_STABILITY_TLV_TYPE.toULong()
        }
        var isStabilityPayment = false
        val hasStableControlMessage = customRecords.any {
            it.typeNum == Constants.STABLE_CHANNEL_TLV_TYPE.toULong() &&
                !it.value.contentEquals(byteArrayOf(1))
        }
        if (hasStableControlMessage || amountMsat < 1000L) {
            AuditService.log(
                "PAYMENT_RECEIVED_IGNORED",
                mapOf(
                    "payment_id" to (paymentId ?: ""),
                    "payment_hash" to paymentHash,
                    "amount_msat" to amountMsat,
                    "reason" to
                        if (hasStableControlMessage) "unhandled_stable_control"
                        else "sub_sat_amount",
                ),
            )
            return
        }
        var sc0 = _stableChannel.value
        // Always use paymentHash as fallback so dedup check runs even when paymentId is null.
        val effectiveId = paymentId ?: paymentHash
        if (signedRecord != null && (sc0.userChannelId.isEmpty() || sc0.channelId.isEmpty())) {
            // Inline discovery from the node's channel list (mirrors
            // StabilityService.updateBalances)
            // before giving up on the backing update.
            nodeService.refreshChannels()
            val discovered = nodeService.channels.firstOrNull()
            if (discovered != null) {
                val recovered = sc0.copy()
                recovered.userChannelId = discovered.userChannelId
                recovered.channelId = discovered.channelId
                _stableChannel.value = recovered
                sc0 = recovered
                AuditService.log(
                    "CHANNEL_ID_DISCOVERED",
                    mapOf(
                        "user_channel_id" to discovered.userChannelId,
                        "channel_id" to discovered.channelId,
                    ),
                )
            }
        }
        // A valid signed STABILITY_PAYMENT_V1 record is the only stability classifier —
        // the legacy [0x01] marker is gone (#270); without one this is ordinary Lightning.
        var settlementId: String? = null
        if (signedRecord != null) {
            if (sc0.channelId.isEmpty() || sc0.userChannelId.isEmpty()) {
                // Discovery above could not recover local state. This is a retryable local
                // condition, not a bad envelope: demoting it to a Lightning receipt would dedupe
                // the payment id and make the backing credit unrecoverable. Nack instead.
                AuditService.log(
                    "STABILITY_PAYMENT_STATE_UNAVAILABLE",
                    mapOf(
                        "payment_id" to (paymentId ?: ""),
                        "payment_hash" to paymentHash,
                        "amount_msat" to amountMsat,
                    ),
                )
                throw Exception(
                    "Channel state unavailable for signed settlement — not acknowledging, will retry"
                )
            }
            when (
                val validation =
                    StabilityPaymentProtocol.validateInbound(
                        signedRecord.value,
                        sc0.counterparty,
                        sc0.channelId,
                        amountMsat,
                    ) { msg, sig, pk ->
                        nodeService.verifySignature(msg, sig, pk)
                    }
            ) {
                is SignedSettlementValidation.Valid -> {
                    isStabilityPayment = true
                    settlementId = validation.payment.settlementId
                }
                is SignedSettlementValidation.Invalid -> {
                    // An invalid signed record must not credit backing — record the keysend as
                    // an ordinary Lightning receipt instead (mirrors desktop user.rs).
                    AuditService.log(
                        "STABILITY_PAYMENT_INVALID",
                        mapOf(
                            "payment_id" to (paymentId ?: ""),
                            "payment_hash" to paymentHash,
                            "amount_msat" to amountMsat,
                            "reason" to validation.reason,
                        ),
                    )
                    isStabilityPayment = false
                }
            }
        }
        val paymentType = if (isStabilityPayment) "stability" else "lightning"
        val userChannelId = if (isStabilityPayment) sc0.userChannelId.ifEmpty { null } else null
        if (isStabilityPayment && userChannelId == null) {
            throw Exception(
                "Stability payment received but userChannelId is empty — cannot update backing, not acknowledging"
            )
        }
        val backingDelta: Long? = if (isStabilityPayment) amountMsat / 1000 else null
        // Atomically record the full payment and credit only the local backing shortfall.
        // Throws on DB failure — propagates to the collector which gates ack on success.
        val record = {
            val receiptPrice =
                if (isStabilityPayment) priceService.currentAccountingPrice() else price
            databaseService?.recordPaymentAndMaybeUpdateBacking(
                paymentId = effectiveId,
                paymentType = paymentType,
                direction = "received",
                amountMsat = amountMsat,
                amountUSD = (amountMsat.toDouble() / 1000 / Constants.SATS_IN_BTC) * receiptPrice,
                btcPrice = receiptPrice,
                counterparty = sc0.counterparty,
                userChannelId = userChannelId,
                backingDeltaSats = backingDelta,
                settlementId = settlementId,
            ) ?: throw Exception("DB service unavailable")
        }
        val persistence =
            synchronized(booksLock) {
                val p =
                    try {
                        record()
                    } catch (e: MissingChannelRowException) {
                        // The channels row vanished (e.g. DB recreated) — rebuild it from in-memory
                        // state
                        // via the full save, then retry once. If it still fails, rethrow to nack.
                        Log.w(
                            "AppState",
                            "Channel row missing during payment persist — recreating and retrying: ${e.message}",
                        )
                        AuditService.log(
                            "CHANNEL_ROW_RECREATED",
                            mapOf("user_channel_id" to (userChannelId ?: "")),
                        )
                        saveChannelToDB()
                        record()
                    }
                if (isStabilityPayment) {
                    p.backingSats
                        ?: throw Exception("DB did not return backing after stability payment")
                    // Publish the credited backing from the row, under booksLock, for the same
                    // reason
                    // as the outgoing paths: an absolute taken from this transaction can overwrite
                    // a
                    // newer value another path committed and published in the meantime.
                    publishBooksFromDB()
                }
                // The balance refresh, native recompute and save below are a read-modify-write of
                // the books too — the save writes expected_usd from memory — so they stay inside
                // the lock. Released early, an ordinary-send reconcile could commit and publish in
                // between and this save would write the pre-reconcile target back (#299 review).
                refreshBalances()
                updateStableBalances()
                _stableChannel.update { StabilityService.reconcileIncoming(it) }
                saveChannelToDB(preserveBacking = isStabilityPayment)
                p
            }
        if (settlementId != null && !persistence.isNewPayment) {
            AuditService.log(
                "STABILITY_PAYMENT_REPLAY_IGNORED",
                mapOf(
                    "settlement_id" to settlementId,
                    "payment_hash" to paymentHash,
                ),
            )
        }
        if (persistence.isNewPayment) {
            val usdVal = (amountMsat.toDouble() / 1000.0 / Constants.SATS_IN_BTC) * price
            _statusMessage.value = "Payment received: ${usdVal.usdFormatted()}"
            triggerPaymentFlash()
        }
    }

    // Retries the current LDK event (by throwing RetryableSyncException, which NodeService
    // catches and re-delivers the same un-acked event) up to syncRetryTracker's time bound.
    // Past that bound we give up and ack the event instead, so a message that can never commit
    // (e.g. a stale/unreachable channel row) doesn't block every subsequent LDK event forever —
    // including Event.ChannelClosed, which is required to resolve a channel-close receive's txid.
    // A post-apply channel reload can fail because the channel closed. If it's gone from both
    // the local DB and the node's own live channel list, it will never come back — this sync
    // message can never be applied, so drop it permanently instead of waiting out the retry
    // bound. Only fall back to the timed retry when the reload might just be a transient race
    // (e.g. the local row hasn't caught up with a channel that's still actually open).
    private fun deferOrDropForMissingChannel(paymentHash: String, reason: String): Boolean {
        nodeService.refreshChannels()
        val stillLive =
            nodeService.channels.any { it.userChannelId == _stableChannel.value.userChannelId }
        if (!stillLive) {
            AuditService.log(
                "TRADE_RESULT_CHANNEL_GONE",
                mapOf("payment_hash" to paymentHash, "reason" to reason),
            )
            syncRetryTracker.clear(paymentHash)
            // Note: calling node.removePayment() here was tried and confirmed ineffective —
            // ldk-node's own replay of an un-acked PaymentClaimable event on restart is driven
            // by its internal channel-manager/HTLC-claim bookkeeping, not by the payment store
            // removePayment() clears. The event can still resurface once per restart even after
            // this drop; each occurrence is now instant (no 5-minute wait) so the residual
            // impact is negligible. A durable fix for the resurfacing itself would need to land
            // in ldk-node, not here.
            return true
        }
        return deferSyncOrGiveUp(paymentHash, reason)
    }

    /**
     * A sync without a trusted price waits in the database, not in LDK's event queue: the queue
     * would hold every later event and give up after 5 minutes, losing the LSP's books for a send
     * whose own deduction is also waiting for a price. The stability check applies it later.
     */
    private fun keepSyncUntilTrustedPrice(
        db: DatabaseService,
        paymentHash: String,
        sync: TradeControlMessage.Sync,
    ): Boolean {
        try {
            db.deferSyncMessage(paymentHash, sync)
        } catch (e: Exception) {
            return deferSyncOrGiveUp(
                paymentHash,
                "Cannot apply SYNC_V1 without a trusted BTC price",
            )
        }
        syncRetryTracker.clear(paymentHash)
        AuditService.log(
            "SYNC_KEPT_FOR_TRUSTED_PRICE",
            mapOf("payment_hash" to paymentHash),
        )
        return true
    }

    /**
     * Applies the syncs kept by [keepSyncUntilTrustedPrice] once a trusted price exists: at each
     * accepted price and at every stability check. The saved balance is refreshed first, as iOS
     * does, so a sync's backing is measured against what the channel holds now.
     */
    private fun applyKeptSyncs() {
        val db = databaseService ?: return
        val price = priceService.currentAccountingPrice()
        if (price <= 0.0) return
        try {
            if (db.deferredSyncMessages().isEmpty()) return
            synchronized(booksLock) {
                refreshBalances()
                updateStableBalances()
                val sc = _stableChannel.value
                if (
                    nodeService.channels.any { it.channelId == sc.channelId && it.isChannelReady }
                ) {
                    db.updateReceiverSats(sc.channelId, sc.stableReceiverBTC.sats)
                }
                if (db.applyKeptSyncs(price)) {
                    publishBooksFromDB(recomputeNative = true)
                    // As after a live sync: the screen's BTC balance follows the new target.
                    refreshBalances()
                    updateStableBalances()
                    cacheBalanceForLaunch()
                }
            }
        } catch (e: Exception) {
            AuditService.log("SYNC_KEPT_APPLY_FAILED", mapOf("error" to (e.message ?: "")))
        }
    }

    /**
     * True while a send's stable deduction waits for the LSP's books (see handlePaymentSuccessful).
     * The LSP priced that send itself, so paying it before its books land would pay the gap between
     * the two prices. Unreadable counts as waiting. Only the payment to the LSP waits.
     */
    private fun deductionAwaitsLspBooks(): Boolean {
        val waiting =
            try {
                databaseService?.awaitsLspBooks() ?: false
            } catch (_: Exception) {
                true
            }
        if (waiting) {
            AuditService.log("STABILITY_SKIP", mapOf("reason" to "awaiting_lsp_books"))
        }
        return waiting
    }

    private fun deferSyncOrGiveUp(paymentHash: String, reason: String): Boolean {
        if (syncRetryTracker.recordAttemptAndShouldGiveUp(paymentHash)) {
            AuditService.log(
                "TRADE_RESULT_GIVEN_UP",
                mapOf("payment_hash" to paymentHash, "reason" to reason),
            )
            return true
        }
        AuditService.log(
            "TRADE_RESULT_DEFERRED",
            mapOf("payment_hash" to paymentHash, "reason" to reason),
        )
        throw RetryableSyncException(reason)
    }

    private fun handleSyncMessage(
        customRecords: List<CustomTlvRecord>,
        paymentHash: String,
        amountMsat: Long,
    ): Boolean {
        val tlv =
            customRecords.find { it.typeNum == Constants.STABLE_CHANNEL_TLV_TYPE.toULong() }
                ?: return false
        val data = tlv.value
        if (data.contentEquals(byteArrayOf(1))) return false
        if (amountMsat != TradeProtocol.RESULT_CONTROL_AMOUNT_MSAT) {
            AuditService.log(
                "TRADE_RESULT_AMOUNT_INVALID",
                mapOf("payment_hash" to paymentHash, "amount_msat" to amountMsat),
            )
            return true
        }
        val message =
            TradeProtocol.parseSignedControl(data, _stableChannel.value.counterparty) { msg, sig, pk
                ->
                nodeService.verifySignature(msg, sig, pk)
            }
                ?: run {
                    AuditService.log("TRADE_RESULT_INVALID", mapOf("payment_hash" to paymentHash))
                    return true
                }
        // Bound the ENTIRE remaining processing, not just the anticipated RETRY paths. An
        // unanticipated exception from the apply calls below (a bug, a transient SQL error,
        // etc.) must still go through the same bounded give-up accounting as an explicit RETRY —
        // otherwise it bypasses syncRetryTracker entirely, and NodeService's outer catch retries
        // the raw event with unbounded backoff forever, blocking every later LDK event forever.
        return try {
            processSignedSyncMessage(message, paymentHash, amountMsat)
        } catch (e: RetryableSyncException) {
            throw e
        } catch (e: Exception) {
            Log.e("AppState", "Unexpected error processing signed sync message", e)
            deferSyncOrGiveUp(paymentHash, "Unexpected error: ${e.message}")
        }
    }

    private fun processSignedSyncMessage(
        message: TradeControlMessage,
        paymentHash: String,
        amountMsat: Long,
    ): Boolean =
        synchronized(booksLock) {
            processSignedSyncMessageLocked(message, paymentHash, amountMsat)
        }

    private fun processSignedSyncMessageLocked(
        message: TradeControlMessage,
        paymentHash: String,
        amountMsat: Long,
    ): Boolean {
        val db =
            databaseService ?: return deferSyncOrGiveUp(paymentHash, "Trade database unavailable")
        val result =
            when (message) {
                is TradeControlMessage.Rejected -> {
                    if (amountMsat != TradeProtocol.RESULT_CONTROL_AMOUNT_MSAT) {
                        AuditService.log(
                            "TRADE_REJECTED_V1_CONTEXT_INVALID",
                            mapOf("amount_msat" to amountMsat),
                        )
                        return true
                    }
                    db.applyTradeRejection(message)
                }
                is TradeControlMessage.Sync -> {
                    if (amountMsat != TradeProtocol.RESULT_CONTROL_AMOUNT_MSAT) {
                        AuditService.log(
                            "SYNC_V1_CONTROL_AMOUNT_INVALID",
                            mapOf("amount_msat" to amountMsat),
                        )
                        return true
                    }
                    if (message.correlation != null) {
                        db.applyCorrelatedTradeAcceptance(message)
                    } else {
                        val price = priceService.currentAccountingPrice()
                        if (!price.isFinite() || price <= 0.0) {
                            return keepSyncUntilTrustedPrice(db, paymentHash, message)
                        }
                        db.applyUncorrelatedSyncIfNewer(message, price)
                    }
                }
            }
        // Only clear the retry tracker once we're actually done retrying this payment_hash (i.e.
        // we won't immediately call deferSyncOrGiveUp again below). Clearing unconditionally here
        // for DUPLICATE/APPLIED wiped the persisted first-attempt right before the loadChannel
        // fallback below could re-defer, so a permanently stuck message never accumulated any
        // retry time at all — each retry looked like a brand-new first attempt.
        if (result.status == TradeControlApplyStatus.INVALID) {
            syncRetryTracker.clear(paymentHash)
        }
        when (result.status) {
            TradeControlApplyStatus.RETRY -> {
                try {
                    if (db.markTradeResponseNotCommittable(message)) {
                        // Merge, not replace: a trade whose payment id was never stored is
                        // not in the query, and its fee is recognised by this entry.
                        val unresolved = db.unresolvedTradePayments()
                        _pendingTradePayments.update { it + unresolved }
                    }
                } catch (_: Exception) {}
                return deferSyncOrGiveUp(paymentHash, "Signed trade result could not be committed")
            }
            TradeControlApplyStatus.INVALID -> {
                AuditService.log("TRADE_RESULT_INVALID", mapOf("payment_hash" to paymentHash))
                return true
            }
            TradeControlApplyStatus.DUPLICATE -> {
                result.paymentId?.let { paymentId ->
                    db.terminalTradeOutcome(paymentId)?.let { outcome ->
                        _pendingTradePayments.update { it - paymentId }
                        _tradeOutcomes.update { it + (paymentId to outcome) }
                    }
                }
                if (message is TradeControlMessage.Rejected) {
                    syncRetryTracker.clear(paymentHash)
                    return true
                }
                val channel =
                    db.loadChannel(_stableChannel.value.userChannelId)
                        ?: return deferOrDropForMissingChannel(
                            paymentHash,
                            "Duplicate result channel could not be reloaded",
                        )
                syncRetryTracker.clear(paymentHash)
                _stableChannel.update {
                    it.copy(
                            channelId = channel.channelId,
                            expectedUSD = USD(channel.expectedUSD),
                            backingSats = channel.backingSats,
                            latestPrice = channel.latestPrice,
                        )
                        .also(StabilityService::recomputeNative)
                }
                cacheBalanceForLaunch()
                return true
            }
            TradeControlApplyStatus.APPLIED -> {
                result.paymentId?.let { paymentId ->
                    db.terminalTradeOutcome(paymentId)?.let { outcome ->
                        _pendingTradePayments.update { it - paymentId }
                        _tradeOutcomes.update { it + (paymentId to outcome) }
                    }
                }
                if (message is TradeControlMessage.Rejected) {
                    syncRetryTracker.clear(paymentHash)
                    _statusMessage.value = TradeProtocol.rejectionMessage(message.reasonCode)
                    // Shown now, so the next launch must not repeat it.
                    markTradeFailureSeen(message.correlation.tradePaymentId)
                    AuditService.log(
                        "TRADE_REJECTED_BY_LSP",
                        mapOf(
                            "payment_id" to message.correlation.tradePaymentId,
                            "reason_code" to message.reasonCode,
                        ),
                    )
                    return true
                }
                val channel =
                    db.loadChannel(_stableChannel.value.userChannelId)
                        ?: return deferOrDropForMissingChannel(
                            paymentHash,
                            "Applied result channel could not be reloaded",
                        )
                syncRetryTracker.clear(paymentHash)
                _stableChannel.update {
                    it.copy(
                            channelId = channel.channelId,
                            expectedUSD = USD(channel.expectedUSD),
                            backingSats = channel.backingSats,
                            latestPrice = channel.latestPrice,
                        )
                        .also(StabilityService::recomputeNative)
                }
                cacheBalanceForLaunch()
                val divergence =
                    result.localBackingSats != null &&
                        result.peerBackingSats != null &&
                        result.localBackingSats != result.peerBackingSats
                AuditService.log(
                    "TRADE_RESULT_APPLIED",
                    mapOf(
                        "payment_hash" to paymentHash,
                        "local_backing_sats" to (result.localBackingSats ?: -1L),
                        "peer_backing_sats" to (result.peerBackingSats ?: -1L),
                        "allocation_diverged" to divergence,
                        "allocation_applied" to result.allocationApplied,
                    ),
                )
                if (result.paymentId != null) {
                    val verb = if (result.action == "buy") "Buy" else "Sell"
                    _statusMessage.value = "$verb confirmed"
                    triggerPaymentFlash()
                }
                return true
            }
        }
    }

    fun setStatus(message: String) {
        _statusMessage.value = message
    }

    fun addPendingTradePayment(paymentId: String, payment: PendingTradePayment): Boolean {
        _pendingTradePayments.value = _pendingTradePayments.value + (paymentId to payment)
        val unresolved =
            try {
                databaseService?.tradeIsUnresolved(payment.tradeDbId) == true
            } catch (_: Exception) {
                true
            }
        if (!unresolved) {
            _pendingTradePayments.value = _pendingTradePayments.value - paymentId
            refreshTradeOutcome(paymentId)
        }
        return unresolved
    }

    fun triggerPaymentFlash() {
        _paymentFlash.value = true
        viewModelScope.launch {
            delay(1500)
            _paymentFlash.value = false
        }
    }

    private fun handlePaymentSuccessful(
        paymentId: String?,
        paymentHash: String,
        feePaidMsat: Long?,
    ) {
        val currentPending = _pendingTradePayments.value
        if (paymentId != null) {
            val db = databaseService
            var pending = currentPending[paymentId]
            var recognizedTrade = pending != null
            if (db != null) {
                val marked =
                    try {
                        if (pending != null) {
                            db.markKnownTradeFeePaid(pending.tradeDbId, paymentId)
                        } else {
                            db.markTradeFeePaid(paymentId)
                        }
                    } catch (_: Exception) {
                        false
                    }
                recognizedTrade = recognizedTrade || marked
                if (marked && pending == null) {
                    // The row was saved with this fee id but the send never returned (the app
                    // stopped), so it is not in the in-memory map yet.
                    pending =
                        try {
                            db.unresolvedTradePayments()[paymentId]
                        } catch (_: Exception) {
                            null
                        }
                }

                var eventAmountMsat: Long? = null
                if (!recognizedTrade) {
                    val details =
                        try {
                            nodeService.node?.payment(paymentId)
                        } catch (_: Exception) {
                            null
                        }
                    eventAmountMsat = details?.amountMsat?.toLong()
                    // Only a trade row from an older build can lack its fee id, and that fee was
                    // an outgoing keysend.
                    if (
                        eventAmountMsat != null &&
                            details?.kind is PaymentKind.Spontaneous &&
                            details.direction == PaymentDirection.OUTBOUND
                    ) {
                        pending =
                            try {
                                db.adoptUnattachedPreparedTrade(paymentId, eventAmountMsat)
                            } catch (_: Exception) {
                                null
                            }
                        recognizedTrade = pending != null
                    }
                }
                if (!recognizedTrade) {
                    recognizedTrade =
                        try {
                            db.tradePaymentExists(paymentId)
                        } catch (_: Exception) {
                            false
                        }
                }
                if (
                    !recognizedTrade &&
                        eventAmountMsat == null &&
                        try {
                            db.hasUnattachedPreparedTrade()
                        } catch (_: Exception) {
                            false
                        }
                ) {
                    _statusMessage.value = "Payment confirmed; awaiting signed trade result"
                    AuditService.log("TRADE_FEE_ID_UNRESOLVED", mapOf("payment_id" to paymentId))
                    return
                }
            }
            if (recognizedTrade) {
                if (pending != null) {
                    _pendingTradePayments.value =
                        currentPending + (paymentId to pending.copy(status = "fee_paid"))
                }
                val verb = if (pending?.action == "buy") "Buy" else "Sell"
                _statusMessage.value = "$verb fee paid; awaiting signed result"
                AuditService.log(
                    "TRADE_FEE_PAID",
                    mapOf(
                        "payment_id" to paymentId,
                        "action" to (pending?.action ?: "unknown"),
                        "fee_paid_msat" to (feePaidMsat ?: 0L),
                    ),
                )
                return
            }
        }

        if (handleStabilityPaymentSuccessful(paymentId, feePaidMsat)) return

        // Ordinary (non-trade, non-stability) outgoing payment. Mirrors iOS's
        // handlePaymentSuccessful: reconcile expectedUSD and backingSats together when this
        // send dipped into the stable backing — otherwise the on-screen Stable USD never
        // reflects the send and the balances stop adding up to the total. The original bug
        // (#296) was persisting only the expectedUSD half of that result via
        // saveChannelToDB(preserveBacking = true), permanently desyncing the two fields.
        //
        // The reconcile math itself has to run inside the DB transaction that persists it, not
        // be precomputed against an in-memory snapshot: the stability timer (runStabilityCheck(),
        // a separate in-process coroutine) can commit its own backing debit straight to this row
        // via recordPaymentAndMaybeUpdateBacking() at any time. reconcileOutgoing()'s result is a
        // function of the backing value it's given, so computing it against a snapshot taken
        // before that debit — then applying the result as a delta on top of the DB's
        // already-debited row — double-counts the difference. reconcileOutgoingBacking() instead
        // re-reads expected_usd/stable_sats fresh and does the whole computation inside one
        // BEGIN IMMEDIATE transaction, composing correctly with whatever the timer already wrote.
        refreshBalances()
        updateStableBalances()
        val price = priceService.currentPrice.value
        // The deduction is priced only at a trusted price. Without one it waits: the books stay
        // above the live balance until the LSP's sync for this send, or the stability check's
        // repair at the next trusted price, books it.
        val accountingPrice = priceService.currentAccountingPrice()
        val channelId = _stableChannel.value.channelId
        val userChannelId = _stableChannel.value.userChannelId
        val note = _stableChannel.value.note
        val latestPrice = _stableChannel.value.latestPrice
        // stableReceiverBTC is refreshed from live channel state just above, not from the
        // racy in-memory backingSats copy — safe to use directly as the reconcile input.
        val receiverSats = _stableChannel.value.stableReceiverBTC.sats
        if (accountingPrice <= 0.0 && _stableChannel.value.backingSats > receiverSats) {
            AuditService.log(
                "OUTGOING_RECONCILE_DEFERRED",
                mapOf("payment_id" to (paymentId ?: ""), "reason" to "untrusted_price"),
            )
            // The LSP prices this send itself. Until its books land, a payment to it would pay the
            // gap between its price and the one the deduction gets here.
            if (userChannelId.isNotEmpty()) {
                try {
                    databaseService?.markAwaitingLspBooks(paymentId ?: paymentHash, userChannelId)
                } catch (e: Exception) {
                    AuditService.log(
                        "LSP_BOOKS_WAIT_MARK_FAILED",
                        mapOf("payment_id" to (paymentId ?: ""), "error" to (e.message ?: "")),
                    )
                }
            }
        }
        // The transaction that mutates the books and the in-memory publish of its result run
        // under booksLock, and the publish re-reads the row rather than trusting the
        // transaction's return value. Every other path that mutates expected_usd/stable_sats
        // takes the same lock, so none of them can commit-and-publish between this commit and
        // this publish — the interleaving that let an older absolute backing overwrite a newer
        // one in memory and trigger a phantom stability payment (#299 review).
        val reconcileResult =
            synchronized(booksLock) {
                val result =
                    if (userChannelId.isEmpty() || accountingPrice <= 0.0) null
                    else
                        try {
                            databaseService?.reconcileOutgoingBacking(
                                channelId = channelId,
                                userChannelId = userChannelId,
                                note = note,
                                receiverSats = receiverSats,
                                latestPrice = latestPrice,
                                price = accountingPrice,
                            )
                        } catch (e: MissingChannelRowException) {
                            // Structural: there is no row to reconcile against and a retry can't
                            // create one.
                            // Treat as nothing-to-reconcile, but leave a trace in the audit log.
                            AuditService.log(
                                "OUTGOING_RECONCILE_SKIPPED",
                                mapOf(
                                    "payment_id" to (paymentId ?: ""),
                                    "reason" to "missing_channel_row",
                                    "user_channel_id" to userChannelId,
                                ),
                            )
                            null
                        } catch (e: Exception) {
                            // Anything else (SQLite I/O error, disk full, lock timeout) is
                            // transient. The
                            // transaction rolled back, so the deduction has NOT been recorded —
                            // rethrow so
                            // the event loop leaves this PaymentSuccessful un-acked and LDK
                            // redelivers it
                            // with backoff. reconcileOutgoingBacking() is idempotent on retry
                            // because it
                            // measures overflow against live channel state. Swallowing the error
                            // here acked
                            // the payment with the books still wrong (#299 review, P2).
                            AuditService.log(
                                "OUTGOING_RECONCILE_FAILED",
                                mapOf(
                                    "payment_id" to (paymentId ?: ""),
                                    "error" to (e.message ?: e.javaClass.simpleName),
                                    "will_retry" to true,
                                ),
                            )
                            throw e
                        }
                if (result != null) {
                    // receiverSats above is live post-send channel state, so native is safe to
                    // recompute against it here.
                    publishBooksFromDB(
                        lastStabilityPayment = System.currentTimeMillis() / 1000,
                        recomputeNative = true,
                    )
                    // reconcileOutgoingBacking() bypasses saveChannelToDB(), the usual writer of
                    // the
                    // SharedPreferences launch cache — refresh it so the next cold start doesn't
                    // briefly show the pre-send Stable USD.
                    cacheBalanceForLaunch()
                }
                result
            }
        var displayVal: String? = null
        if (paymentId != null) {
            databaseService?.updatePaymentStatus(paymentId, "completed", feePaidMsat ?: 0)
            try {
                val db = databaseService?.readableDatabase
                val cursor =
                    db?.rawQuery(
                        "SELECT amount_msat, amount_usd FROM payments WHERE payment_id = ?",
                        arrayOf(paymentId),
                    )
                cursor?.use {
                    if (it.moveToFirst()) {
                        val amountMsat = it.getLong(0)
                        val amountUsd = if (!it.isNull(1)) it.getDouble(1) else 0.0
                        val usdVal =
                            if (amountUsd > 0.0) amountUsd
                            else ((amountMsat.toDouble() / 1000.0 / Constants.SATS_IN_BTC) * price)
                        displayVal = usdVal.usdFormatted()
                    }
                }
            } catch (e: Exception) {
                Log.w("AppState", "Failed to retrieve amount for status message: ${e.message}")
            }
        }
        if (reconcileResult != null) {
            AuditService.log(
                "OUTGOING_STABLE_DEDUCTED",
                mapOf(
                    "payment_id" to (paymentId ?: ""),
                    "usd_deducted" to reconcileResult.usdDeducted,
                    "old_expected_usd" to reconcileResult.oldExpectedUSD,
                    "new_expected_usd" to reconcileResult.newExpectedUSD,
                    "btc_price" to accountingPrice,
                ),
            )
        } else {
            // Nothing to reconcile (or the reconcile attempt failed) — only
            // expectedUSD-independent metadata (status, note, price) may have changed.
            // preserveBacking keeps this call from ever touching stable_sats, so it's always
            // safe regardless of any concurrent stability write.
            saveChannelToDB(preserveBacking = true)
        }
        val feeSuffix = feePaidMsat?.let { " (fee: ${(it / 1000).satsFormatted()} sats)" } ?: ""
        val successMsg =
            if (displayVal != null) "Payment sent: $displayVal$feeSuffix"
            else "Payment sent$feeSuffix"
        _statusMessage.value = successMsg
        if (paymentId != null)
            _paymentOutcomes.update { it + (paymentId to PaymentOutcome(true, successMsg)) }
    }

    private fun handleStabilityPaymentSuccessful(paymentId: String?, feePaidMsat: Long?): Boolean {
        var pending =
            try {
                databaseService?.loadPendingSend()
            } catch (_: Exception) {
                null
            }
        if (
            pending != null &&
                pending.paymentId.isEmpty() &&
                !paymentId.isNullOrEmpty() &&
                pending.plannedPaymentId == paymentId
        ) {
            // The sender stopped before saving that the keysend left. This event is that keysend:
            // its id is the one saved before sending. Reconcile through the normal replay path.
            try {
                // Only the marker read above: a newer send may have claimed a new one since.
                if (databaseService?.setPendingSendPaymentIdIfSame(pending, paymentId) == true) {
                    pending = pending.copy(paymentId = paymentId)
                    AuditService.log(
                        "STABILITY_PAYMENT_MARKER_ADOPTED",
                        mapOf(
                            "payment_id" to paymentId,
                            "amount_msat" to pending.amountMsat,
                        ),
                    )
                }
            } catch (e: Exception) {
                Log.w(
                    "AppState",
                    "Could not adopt payment id for pending send marker: ${e.message}",
                )
            }
        }
        if (pending != null) {
            if (pending.paymentId.isEmpty()) {
                // Still unresolved — the reconcile path will resolve it against LDK's payment
                // store later. Avoid flushing in-memory backing through the normal
                // outgoing-payment path in the meantime.
                FCMService.flagPendingPayment(context)
                if (!paymentId.isNullOrEmpty()) {
                    databaseService?.updatePaymentStatus(paymentId, "completed", feePaidMsat ?: 0)
                }
                saveChannelToDB(preserveBacking = true)
                _statusMessage.value = "Payment confirmed; syncing stability payment"
                return true
            }

            val matchesPendingStabilityPayment =
                !paymentId.isNullOrEmpty() && pending.paymentId == paymentId
            val reconciled = reconcilePendingOutgoingStabilityPayment()
            if (matchesPendingStabilityPayment) {
                if (reconciled) {
                    databaseService?.updatePaymentStatus(paymentId!!, "completed", feePaidMsat ?: 0)
                    refreshBalances()
                    updateStableBalances()
                    _statusMessage.value = "Payment confirmed"
                } else {
                    FCMService.flagPendingPayment(context)
                    saveChannelToDB(preserveBacking = true)
                    _statusMessage.value = "Payment confirmed; syncing stability payment"
                }
                return true
            }

            if (!reconciled) {
                if (!paymentId.isNullOrEmpty()) {
                    databaseService?.updatePaymentStatus(paymentId, "completed", feePaidMsat ?: 0)
                }
                saveChannelToDB(preserveBacking = true)
                _statusMessage.value = "Payment confirmed; syncing stability payment"
                return true
            }
        }

        val isRecordedStabilityPayment =
            !paymentId.isNullOrEmpty() &&
                (databaseService?.isOutgoingStabilityPayment(paymentId) == true)
        if (!isRecordedStabilityPayment) return false

        databaseService?.updatePaymentStatus(paymentId!!, "completed", feePaidMsat ?: 0)
        refreshBalances()
        updateStableBalances()
        saveChannelToDB(preserveBacking = true)
        _statusMessage.value = "Payment confirmed"
        return true
    }

    /** The channel's value as last listed, for the size of an LSP splice. */
    private fun liveChannelValue(userChannelId: String, channelId: String): ChannelValue? =
        nodeService.channels.channelValue(userChannelId, channelId)

    private fun handleSplicePending(
        channelId: String,
        userChannelId: String,
        newFundingTxo: String,
    ) {
        val txid = newFundingTxo.split(":").firstOrNull() ?: newFundingTxo
        val row = databaseService?.getSplice(txid)?.takeIf { it.status == "pending" }
        if (row == null) {
            if (databaseService?.getLspSplice(txid) != null) {
                // The LSP's splice, recorded on its own; nothing of the user's moves, and the
                // books follow the channel once it is ready on the new funding.
                refreshBalances()
                return
            }
            AuditService.log(
                "SPLICE_TXID_UNMATCHED",
                mapOf(
                    "channel_id" to channelId,
                    "user_channel_id" to userChannelId,
                    "txid" to txid,
                ),
            )
            return
        }
        // The recorder already committed this operation; a replayed event must not replace a newer
        // operation's monitor or reset its generation.
        resumePendingSpliceConfirmation()
    }

    /**
     * Blocks a spend that would consume sats owed to the LSP (#322). When the position is above par
     * the backing sats beyond the target belong to the LSP until a stability payment settles them.
     * Spends covered by the native balance or by the stable target itself always pass — only a
     * spend that exhausts the target eats the surplus. Fails open when no trusted price is
     * available — the same "never block money movement on a missing price" rule the stability timer
     * follows.
     */
    fun ensureNoUnsettledSurplus(amountMsat: Long) {
        val sc = _stableChannel.value
        if (!sc.isStableReceiver || sc.userChannelId.isEmpty()) return
        val price = priceService.currentAccountingPrice()
        if (price <= 0.0) return
        if (StabilityService.spendConsumesLspSurplus(sc, price, amountMsat)) {
            val owedUsd =
                sc.backingSats.toDouble() / Constants.SATS_IN_BTC * price - sc.expectedUSD.amount
            throw IllegalStateException(
                "A stability payment of ${AppFormatters.formatUsd(owedUsd)} to the LSP is still " +
                    "settling — retry this payment shortly."
            )
        }
    }

    /**
     * Starts a splice-out from the channel [userChannelId]/[channelId], the stable one by default.
     */
    fun beginSpliceOut(
        amountSats: Long,
        address: String,
        accountingPrice: Double,
        userChannelId: String = _stableChannel.value.userChannelId,
        channelId: String = _stableChannel.value.channelId,
    ) {
        releaseStaleSpliceLock()
        if (isSweeping) {
            throw IllegalStateException("A splice is already in progress — try again shortly")
        }
        ensureNoUnsettledSurplus(amountSats * 1000)
        val db =
            databaseService
                ?: throw IllegalStateException(
                    "Payment history is unavailable — splice not started"
                )
        // Persist before the native call so the operation survives a process restart.
        val paymentRowId =
            db.recordPendingSplice(
                paymentType = "splice_out",
                userChannelId = userChannelId,
                channelId = channelId,
                // The persisted fundingTxid belongs to the stable channel, so only it may fall
                // back.
                previousFundingTxid =
                    nodeService.channels
                        .singleOrNull { it.userChannelId == userChannelId }
                        ?.fundingTxo
                        ?.txid
                        ?: fundingTxid.takeIf {
                            userChannelId == _stableChannel.value.userChannelId
                        },
                amountMsat = amountSats * 1000,
                amountUSD =
                    if (accountingPrice > 0) {
                        (amountSats.toDouble() / Constants.SATS_IN_BTC) * accountingPrice
                    } else null,
                btcPrice = accountingPrice.takeIf { it > 0 },
                address = address,
            )
        if (paymentRowId <= 0) {
            throw IllegalStateException("Could not save pending splice — splice not started")
        }
        spliceGeneration.incrementAndGet()
        isSweeping = true
        pendingSplice = PendingSplice("out", amountSats, address, paymentRowId)
        _statusMessage.value = "Move pending..."
    }

    fun cancelPendingSpliceStart() {
        if (spliceTxid == null) {
            val paymentRowId = pendingSplice?.paymentRowId
            isSweeping = false
            pendingSplice = null
            databaseService?.failPendingSplice(paymentRowId)
            _statusMessage.value = ""
        }
    }

    private fun startSpliceConfirmationMonitor(txid: String) {
        val normalizedTxid = txid.trim()
        if (normalizedTxid.isEmpty()) return
        if (spliceConfirmationJob?.isActive == true && monitoredSpliceTxid == normalizedTxid) return

        val monitorPaymentRowId =
            databaseService?.getSplice(normalizedTxid)?.takeIf { it.status == "pending" }?.id
                ?: return
        spliceConfirmationJob?.cancel()
        monitoredSpliceTxid = normalizedTxid
        // Captured once here, not re-read later: completeConfirmedSplice must finalize the row
        // that belonged to THIS operation, never whatever pendingSplice happens to hold by the
        // time confirmation is observed (which could by then belong to a newer operation).
        val monitorGeneration = spliceGeneration.get()
        spliceConfirmationJob =
            viewModelScope.launch(Dispatchers.IO) {
                // Sync once per confirmed txid, not every retry — completion can stay DEFERRED for
                // reasons unrelated to wallet freshness (e.g. no trusted price yet).
                var walletSyncedForThisTxid = false
                while (isActive) {
                    if (isTxConfirmed(normalizedTxid)) {
                        // Sync on-chain wallet before accounting for completion, or the enlarged
                        // Lightning balance can be read alongside a stale on-chain balance and
                        // briefly double-count the spliced amount.
                        if (!walletSyncedForThisTxid) {
                            walletSyncedForThisTxid =
                                try {
                                    nodeService.syncWallets()
                                    true
                                } catch (_: Exception) {
                                    false
                                }
                        }
                        if (walletSyncedForThisTxid) {
                            // DEFERRED means the books could not be valued yet (no trusted price).
                            // Keep monitoring and retry on the next tick rather than declaring the
                            // move done: the row stays 'pending', which also blocks the periodic
                            // repair, so nothing else would pick it up until the app restarted.
                            if (
                                completeConfirmedSplice(
                                    normalizedTxid,
                                    monitorGeneration,
                                    monitorPaymentRowId,
                                ) == SpliceCompletion.COMPLETED
                            ) {
                                break
                            }
                        }
                    }
                    delay(30_000)
                }
            }
    }

    /**
     * A lock restored for a pre-negotiation row outlives that row's expiry only in memory; drop it
     * once the row is gone.
     */
    private fun releaseStaleSpliceLock() {
        if (!isSweeping || spliceTxid != null || spliceConfirmationJob?.isActive == true) return
        // The stability tick has no exception handler, and a failed check must read as "still
        // pending".
        val pending =
            try {
                databaseService?.hasPendingSplice()
            } catch (e: Exception) {
                Log.w("AppState", "Stale splice check failed: ${e.message}")
                return
            }
        if (pending != false) return
        isSweeping = false
        pendingSplice = null
    }

    private fun resumePendingSpliceConfirmation() {
        val db = databaseService ?: return
        SpliceEventRecorder.recoverReadyEvents(db) { userChannelId, channelId ->
            nodeService.channels
                .singleOrNull {
                    it.userChannelId == userChannelId && it.channelId == channelId
                }
                ?.fundingTxo
        }
        if (!db.hasPendingSplice()) {
            releaseStaleSpliceLock()
            return
        }
        // A saved pre-negotiation operation still blocks a second splice after restart, even before
        // its txid has arrived.
        isSweeping = true
        val txid = db.getPendingSpliceTxid() ?: return
        val row = db.getSplice(txid)?.takeIf { it.status == "pending" } ?: return
        // In-process resumption (foreground grace-period reconnect, or startup racing a replayed
        // SpliceNegotiated) of an operation this instance is already actively monitoring is not a
        // new operation — bumping here would advance the counter past the value the still-running
        // monitor captured, and since startSpliceConfirmationMonitor below early-returns without
        // re-arming (same txid, active job), nothing would ever hold the new generation. That
        // wedges isSweeping forever once the untouched monitor eventually confirms.
        val alreadyMonitoring =
            shouldSkipGenerationBumpOnResume(
                monitorActive = spliceConfirmationJob?.isActive == true,
                monitoredTxid = monitoredSpliceTxid,
                resumedTxid = txid,
            )
        if (!alreadyMonitoring) {
            spliceGeneration.incrementAndGet()
        }
        pendingSplice =
            PendingSplice(
                if (row.paymentType == "splice_out") "out" else "in",
                row.amountMsat / 1000,
                row.address,
                row.id,
            )
        spliceTxid = txid
        _statusMessage.value = "Move pending confirmation"
        startSpliceConfirmationMonitor(txid)
        // No channel is left: the splice's channel closed, maybe while the app was not running.
        if (nodeService.isRunning && nodeService.channels.isEmpty()) {
            val generation = spliceGeneration.get()
            viewModelScope.launch(Dispatchers.IO) {
                failSpliceIfNeverBroadcast("", txid, generation, row.id)
            }
        }
    }

    /**
     * Whether esplora has ever heard of this txid (broadcast, mempool, or confirmed) — distinct
     * from isTxConfirmed(), which only reports confirmation depth. Used to tell a genuinely
     * abandoned/never-broadcast splice tx (404 everywhere) apart from a stale failure event for a
     * splice that did make it on-chain. If every endpoint errors out or times out (no connectivity,
     * 429/5xx, mixed results), we can't prove non-existence, so this returns INCONCLUSIVE rather
     * than a boolean — the caller treats that the same as "exists" (preserve the splice) since the
     * safer failure mode is treating a real failure as a stale replay (recoverable manually) rather
     * than mislabeling a possibly real splice as failed.
     */
    private fun doesTxExist(txid: String): TxBroadcastStatus {
        val urls =
            listOf(chainUrl, Constants.PRIMARY_CHAIN_URL, Constants.FALLBACK_CHAIN_URL).distinct()
        return spliceBroadcastChecker.checkStatus(txid, urls)
    }

    /**
     * Fails the splice [txid] when esplora has never heard of it: it can't confirm, and it would
     * otherwise hold the confirmation monitor and the "Move" lock (isSweeping) forever (#467). Its
     * in-memory state is torn down unless a newer splice started after [generation] was read.
     */
    private fun failSpliceIfNeverBroadcast(
        channelId: String,
        txid: String,
        generation: Long,
        paymentRowId: Long?,
    ) {
        when (doesTxExist(txid)) {
            TxBroadcastStatus.EXISTS -> {
                AuditService.log(
                    "SPLICE_FAILED_IGNORED_STALE",
                    mapOf("channel_id" to channelId, "splice_txid" to txid),
                )
            }
            TxBroadcastStatus.INCONCLUSIVE -> {
                // Can't prove the tx doesn't exist (timeouts/429/5xx/no connectivity) — preserve
                // the splice rather than risk a false failure.
                AuditService.log(
                    "SPLICE_FAILED_CHECK_INCONCLUSIVE",
                    mapOf("channel_id" to channelId, "splice_txid" to txid),
                )
            }
            TxBroadcastStatus.NOT_FOUND -> {
                // The DB row genuinely failed regardless of what's current now — this uses the
                // captured row id, never a live re-read, so it can only ever touch the row that
                // belonged to this specific splice.
                databaseService?.failNegotiatedSplice(txid, paymentRowId)
                if (spliceGeneration.get() != generation) {
                    // A newer splice has started while the check was in flight — none of its
                    // in-memory state belongs to this stale handler.
                    AuditService.log(
                        "SPLICE_FAILED_STALE_GENERATION",
                        mapOf("channel_id" to channelId, "splice_txid" to txid),
                    )
                } else {
                    isSweeping = false
                    spliceConfirmationJob?.cancel()
                    spliceConfirmationJob = null
                    monitoredSpliceTxid = null
                    pendingSplice = null
                    if (spliceTxid == txid) spliceTxid = null
                    AuditService.log(
                        "SPLICE_FAILED",
                        mapOf(
                            "channel_id" to channelId,
                            "splice_txid" to txid,
                            "reason" to "txid_never_broadcast",
                        ),
                    )
                }
            }
        }
    }

    private fun isTxConfirmed(txid: String): Boolean {
        val urls =
            listOf(chainUrl, Constants.PRIMARY_CHAIN_URL, Constants.FALLBACK_CHAIN_URL).distinct()
        for (baseUrl in urls) {
            try {
                val normalizedTxid = txid.substringBefore(":")
                val request =
                    Request.Builder()
                        .url("${baseUrl.trimEnd('/')}/tx/$normalizedTxid/status")
                        .build()
                httpClient.newCall(request).execute().use { response ->
                    if (!response.isSuccessful) return@use
                    val body = response.body?.string() ?: return@use
                    if (JSONObject(body).optBoolean("confirmed", false)) return true
                }
            } catch (e: Exception) {
                Log.w("AppState", "Splice confirmation check failed: ${e.message}")
            }
        }
        return false
    }

    /** Whether a confirmed splice was fully accounted for, or must be retried. */
    private enum class SpliceCompletion {
        COMPLETED,
        DEFERRED,
    }

    /**
     * Whether `address` is one this wallet has itself generated for receiving — either the
     * currently displayed receive address, or an older one it has received to before. Used to gate
     * the splice-completion baseline advance to genuine self-sends only: an *external* splice-out
     * destination never raises our own on-chain balance, so treating it as one would misattribute a
     * concurrent, unrelated deposit's sats into the baseline instead of surfacing them (#316 review
     * round 3).
     */
    private fun isOwnAddress(address: String?): Boolean {
        if (address.isNullOrBlank()) return false
        if (address == _onchainReceiveAddress.value) return true
        return databaseService?.isKnownReceiveAddress(address) == true
    }

    private fun completeConfirmedSplice(
        txid: String,
        expectedGeneration: Long,
        capturedPaymentRowId: Long?,
    ): SpliceCompletion {
        // Confirmation is evidence about a transaction, not permission to attach it to whichever
        // NULL-txid row exists; only the recorded operation can finish.
        val row =
            try {
                databaseService?.getSplice(txid)?.takeIf {
                    capturedPaymentRowId == null || it.id == capturedPaymentRowId
                }
            } catch (e: Exception) {
                Log.w("AppState", "Could not read the splice operation: ${e.message}")
                null
            }
        if (row == null || row.status !in listOf("pending", "completed")) {
            AuditService.log(
                "SPLICE_RECONCILE_DEFERRED",
                mapOf("txid" to txid, "reason" to "unmatched_operation"),
            )
            return SpliceCompletion.DEFERRED
        }
        val matchesPendingRow = row.status == "pending"
        if (matchesPendingRow) {
            // Books first, history second: a crash or failed history write leaves the row pending
            // so restart can retry the idempotent reconciliation (#311).
            // One price read decides everything below. Reading it again to gate the row update
            // would let a price that arrived in between complete the row with the books
            // untouched — the exact #311 shape this ordering exists to prevent.
            val accounted =
                try {
                    synchronized(booksLock) {
                        refreshBalances()
                        updateStableBalances()
                        val price = priceService.currentAccountingPrice()
                        if (!price.isFinite() || price <= 0.0) {
                            AuditService.log(
                                "SPLICE_RECONCILE_DEFERRED",
                                mapOf(
                                    "txid" to txid,
                                    "reason" to "untrusted_price",
                                ),
                            )
                            false
                        } else {
                            val db = databaseService ?: return SpliceCompletion.DEFERRED
                            val sc = _stableChannel.value
                            // The channel closed while this splice was confirming, so there are no
                            // stable books left to reconcile. Retrying would fail forever and leave
                            // the splice in flight, which also blocks new deposits from being
                            // recorded.
                            if (sc.userChannelId.isEmpty() && nodeService.channels.isEmpty()) {
                                AuditService.log(
                                    "SPLICE_RECONCILE_SKIPPED",
                                    mapOf("txid" to txid, "reason" to "channel_closed"),
                                )
                                return@synchronized true
                            }
                            // Reconcile against the current row, not a snapshot that may predate a
                            // signed correction or a background settlement. A retry removes no more
                            // backing once the row fits the confirmed channel balance.
                            val result =
                                db.reconcileOutgoingBacking(
                                    channelId = sc.channelId,
                                    userChannelId = sc.userChannelId,
                                    note = sc.note,
                                    receiverSats = sc.stableReceiverBTC.sats,
                                    latestPrice = sc.latestPrice,
                                    price = price,
                                )
                            publishBooksFromDB(
                                lastStabilityPayment =
                                    if (result != null) System.currentTimeMillis() / 1000 else null,
                                recomputeNative = true,
                            )
                            saveChannelToDB(preserveBacking = true)
                            true
                        }
                    }
                } catch (e: Exception) {
                    AuditService.log(
                        "SPLICE_RECONCILE_DEFERRED",
                        mapOf(
                            "txid" to txid,
                            "reason" to "persistence_failed",
                            "error" to (e.message ?: ""),
                        ),
                    )
                    false
                }
            // Nothing is finalized on the deferred path: the row stays pending, the monitor and
            // the in-memory splice state stay alive, and no "Move confirmed" is shown for a move
            // whose accounting has not happened.
            if (!accounted) return SpliceCompletion.DEFERRED
            val completed =
                try {
                    databaseService?.completeSplice(txid) == true
                } catch (e: Exception) {
                    Log.w("AppState", "Could not complete splice history: ${e.message}")
                    false
                }
            if (completed) {
                // History only reloads when this epoch moves, and the confirmation poller no
                // longer touches splice rows at all, so without this bump an open History
                // screen keeps showing "0/1 confirmed" until it is reopened (#304).
                _confirmationUpdateEpoch.value = _confirmationUpdateEpoch.value + 1
            } else {
                // A failed/no-op history write must keep the monitor alive for retry.
                return SpliceCompletion.DEFERRED
            }
        }

        // Only clear the shared in-memory splice state if a newer splice hasn't since replaced
        // it — otherwise this stale monitor tears down the newer operation's state instead.
        if (spliceGeneration.get() == expectedGeneration) {
            // Republish total balance now, with the wallet already synced above, instead of
            // waiting on some unrelated later refresh (which briefly showed a stale total).
            refreshBalances()
            // A splice-out paying one of our own addresses (a self-send) raises the on-chain
            // balance by its own settled amount. Without this, the deposit detector's frozen
            // baseline would see that rise on its next tick and treat it as an unrelated new
            // deposit — for a self-send to an address we aren't currently tracking via websocket,
            // that phantom row can never resolve a txid and lingers permanently (#316 review).
            // Gated on isOwnAddress(): an *external* splice-out never raises our own balance, so
            // advancing the baseline for one anyway would misattribute a concurrent, unrelated
            // deposit's sats into the baseline instead of surfacing them (#316 review round 3).
            // Query the row directly rather than relying on live pendingSplice/generation state,
            // which may already belong to a newer operation by the time this runs. Done before
            // clearing isSweeping/pendingSplice below, closing the window where the stability
            // tick's detectOnchainDeposit() could otherwise see both flags cleared but the
            // baseline not yet advanced, and insert a phantom deposit (#316 review round 3).
            capturedPaymentRowId?.let { rowId ->
                databaseService?.getPaymentTypeDirectionAmountMsat(rowId)?.let { info ->
                    if (
                        info.paymentType == "splice_out" &&
                            info.direction == "sent" &&
                            isOwnAddress(info.address)
                    ) {
                        prevOnchainSats =
                            advanceOnchainBaselineForCompletedSpliceOut(
                                prevOnchainSats,
                                _onchainBalanceSats.value,
                                info.amountMsat / 1000,
                            )
                    }
                }
            }
            isSweeping = false
            pendingSplice = null
            sweepOnchainStart = 0
            if (spliceTxid == txid) spliceTxid = null
            monitoredSpliceTxid = null
            spliceConfirmationJob = null
            _statusMessage.value = "Move confirmed"
            // Unlike "Move pending confirmation" (which the user can dismiss by tapping, or
            // which naturally gets replaced by a later status), "Move confirmed" is terminal —
            // nothing else ever overwrites or clears it, so without this it would sit in the
            // status capsule forever. Auto-clear it a few seconds later, but only if some other
            // event hasn't already replaced it with a newer message in the meantime.
            viewModelScope.launch {
                delay(4_000)
                if (_statusMessage.value == "Move confirmed") {
                    _statusMessage.value = ""
                }
            }
        } else {
            AuditService.log("SPLICE_CONFIRM_STALE_GENERATION", mapOf("txid" to txid))
        }

        AuditService.log(
            "SPLICE_CONFIRMED",
            mapOf(
                "txid" to txid,
                "accounted" to matchesPendingRow,
            ),
        )
        return SpliceCompletion.COMPLETED
    }

    private fun closureReasonData(reason: ClosureReason?): JSONObject {
        val obj = JSONObject()
        if (reason == null) {
            obj.put("kind", "UNKNOWN")
            return obj
        }
        obj.put("kind", reason::class.simpleName ?: "UNKNOWN")
        when (reason) {
            is ClosureReason.CounterpartyForceClosed -> obj.put("peer_msg", reason.peerMsg)
            is ClosureReason.HolderForceClosed -> {
                obj.put("message", reason.message)
                reason.broadcastedLatestTxn?.let { obj.put("broadcasted_latest_txn", it) }
            }
            is ClosureReason.ProcessingError -> obj.put("err", reason.err)
            else -> {}
        }
        return obj
    }

    private fun handleChannelClosed(
        channelId: String,
        userChannelId: String,
        counterpartyNodeId: String?,
        reason: ClosureReason?,
    ) {
        if (ClosedChannelFunds.isCooperative(reason)) {
            val ids = coopClosedChannels.getStringSet(COOP_CLOSED_IDS, null).orEmpty()
            coopClosedChannels.edit().putStringSet(COOP_CLOSED_IDS, ids + channelId).apply()
        }
        val sc = _stableChannel.value
        if (
            sc.channelId == channelId ||
                sc.userChannelId == userChannelId ||
                nodeService.channels.isEmpty()
        ) {
            val balanceSats =
                if (sc.channelId == channelId || sc.userChannelId == userChannelId) {
                    sc.stableReceiverBTC.sats
                } else {
                    context
                        .getSharedPreferences("balance_cache", android.content.Context.MODE_PRIVATE)
                        .getLong("closing_receiver_sats", 0L)
                }
            val price = priceService.currentPrice.value.let { if (it > 0) it else sc.latestPrice }
            val balanceUSD =
                if (price > 0) (balanceSats.toDouble() / Constants.SATS_IN_BTC) * price else null

            AuditService.log(
                "CHANNEL_CLOSED",
                mapOf(
                    "channel_id" to channelId,
                    "counterparty_node_id" to counterpartyNodeId,
                    "reason" to closureReasonData(reason),
                    "balance_sats" to balanceSats,
                ),
            )

            // Record in payment history before clearing state
            // If user initiated close, mark pending until on-chain confirms.
            // If force-closed by counterparty, mark completed immediately.
            // Use channelId as paymentId to avoid collision with splice txids.
            // Set txid to null — the close txid is not available from LDK event.
            val paymentId = channelId
            val initialStatus =
                if (isChannelClosing) {
                    pendingClosePaymentId = paymentId
                    "pending"
                } else {
                    "completed"
                }
            databaseService?.recordPayment(
                paymentId = paymentId,
                paymentType = "channel_close",
                direction = "received",
                amountMsat = balanceSats * 1000,
                amountUSD = balanceUSD,
                btcPrice = if (price > 0) price else null,
                counterparty = sc.counterparty.ifEmpty { null },
                status = initialStatus,
                txid = null,
            )

            // Start background resolver to find the close TX
            // Fall back to the prefs-persisted value in case in-memory fundingTxid raced to null
            val closeFundingTxid =
                fundingTxid
                    ?: context
                        .getSharedPreferences("balance_cache", android.content.Context.MODE_PRIVATE)
                        .getString("closing_funding_txid", null)
            val closeFundingVout =
                fundingVout
                    ?: context
                        .getSharedPreferences("balance_cache", android.content.Context.MODE_PRIVATE)
                        .getInt("funding_vout", -1)
                        .takeIf { it >= 0 }
            if (closeFundingTxid != null && closeFundingVout != null && databaseService != null) {
                trackedClosingFundingTxid = closeFundingTxid
                mempoolWebSocketService.trackTx(closeFundingTxid)
                // Clear the pref now that we've consumed it
                context
                    .getSharedPreferences("balance_cache", android.content.Context.MODE_PRIVATE)
                    .edit()
                    .remove("closing_funding_txid")
                    .apply()
                val resolver =
                    CloseTxidResolver(
                        chainURLs =
                            listOf(Constants.PRIMARY_CHAIN_URL, Constants.FALLBACK_CHAIN_URL),
                        onResolved = { _, txid ->
                            Log.d("AppState", "Close TX resolved: $txid")
                            setLastCloseTxid(txid)
                            mempoolWebSocketService.untrackTx(closeFundingTxid)
                            trackedClosingFundingTxid = null
                        },
                    )
                viewModelScope.launch(Dispatchers.IO) {
                    resolver.resolve(
                        paymentId = paymentId,
                        fundingTxid = closeFundingTxid,
                        vout = closeFundingVout,
                        databaseService = databaseService!!,
                    )
                }
            } else if (closeFundingTxid != null && closeFundingVout == null) {
                // Unknown vout must not default to 0 — that could be a different, unrelated
                // output of the same funding tx, and CloseTxidResolver would accept whatever
                // spent it as the close txid (this was #264's exact bug). Leave the row
                // unresolved rather than risk attaching the wrong transaction.
                AuditService.log(
                    "CLOSE_TXID_RESOLVE_SKIPPED_UNKNOWN_VOUT",
                    mapOf("payment_id" to paymentId),
                )
            }

            databaseService?.deleteChannel(userChannelId)
            _stableChannel.value = StableChannel.defaultWithLsp(context)
            _hasAuthoritativeBacking.value = true
            // Clear cached channel state
            BalanceLaunchCache.clear(
                    context
                        .getSharedPreferences(BalanceCacheKey.PREFS_NAME, Context.MODE_PRIVATE)
                        .edit()
                )
                .apply()
        }

        // Keep isChannelClosing = true until lightning balance actually drains to 0
        // to avoid double-counting with on-chain. refreshBalances() clears it when ready.
        refreshBalances()
        _statusMessage.value = if (isChannelClosing) "Channel closing…" else "Channel closed"

        // A splice can't complete once its channel has closed.
        databaseService?.getPendingSpliceTxid(userChannelId, channelId)?.let { txid ->
            failSpliceIfNeverBroadcast(
                channelId,
                txid,
                spliceGeneration.get(),
                databaseService?.getSplice(txid)?.id,
            )
        }
    }

    private fun startStabilityTimer() {
        LspSpliceHoldBridge.holder = { holdNodeForLspSplice() }
        heartbeatJob?.cancel()
        stabilityJob?.cancel()
        FCMService.updateHeartbeat(context)
        heartbeatJob =
            viewModelScope.launch(Dispatchers.IO) {
                while (isActive) {
                    delay(5_000)
                    FCMService.updateHeartbeat(context)
                }
            }

        stabilityJob =
            viewModelScope.launch(Dispatchers.IO) {
                // A kept sync applies as soon as a trusted price is accepted, not at the first
                // tick a minute later.
                launch { priceService.lastUpdate.collect { applyKeptSyncs() } }
                while (isActive) {
                    delay(Constants.STABILITY_CHECK_INTERVAL_SECS * 1000)
                    ensureLSPConnected()
                    recordCurrentPrice()
                    refreshTradeUncertainty()
                    runStabilityCheck()
                    detectOnchainDeposit()
                    pollPaymentConfirmations()
                }
            }
    }

    private fun refreshTradeUncertainty() {
        val db = databaseService ?: return
        val changed =
            try {
                db.markExpiredTradesUncertain()
            } catch (_: Exception) {
                0
            }
        if (changed > 0) {
            _pendingTradePayments.value =
                try {
                    db.unresolvedTradePayments()
                } catch (_: Exception) {
                    _pendingTradePayments.value
                }
            _statusMessage.value =
                "Trade result delayed; waiting for the provider's decision. Do not place the order again."
            AuditService.log(
                "TRADE_RESULT_UNCERTAIN",
                mapOf(
                    "reason" to "no_response",
                    "count" to changed,
                ),
            )
        }
    }

    fun triggerConfirmationRefresh() {
        viewModelScope.launch(Dispatchers.IO) {
            pollPaymentConfirmations(force = true)
        }
    }

    /**
     * Manual (pull-to-refresh) confirmation check. Waits for any in-flight pass, then runs a fresh
     * one and suspends until it completes, returning whether the chain lookups succeeded. Bounded
     * by [ConfirmationRefreshCoordinator.MANUAL_REFRESH_DEADLINE_MS] end to end, after which it
     * returns [ConfirmationPollResult.TimedOut].
     */
    suspend fun refreshPaymentConfirmations(): ConfirmationPollResult =
        withContext(Dispatchers.IO) { confirmationRefreshCoordinator.refresh() }

    private suspend fun pollPaymentConfirmations(force: Boolean = false) {
        confirmationRefreshCoordinator.pollIfIdle(force)
    }

    private fun syncWalletsAndRefreshBalances() {
        try {
            nodeService.syncWallets()
        } catch (_: Exception) {}
        refreshBalances()
    }

    private fun runStabilityCheck() {
        // An abandoned move's lock must heal while the app stays open, not only at the next
        // restart.
        releaseStaleSpliceLock()
        if (!reconcilePendingOutgoingStabilityPayment()) return

        refreshBalances()
        updateStableBalances()
        // The LSP's books first: a kept sync may already cover what the repair below would fix.
        applyKeptSyncs()
        // Retry a repair that startup deferred (no trusted price yet, or an operation still in
        // flight). The guard is a free in-memory comparison, so this costs nothing on the tick
        // where the books are already consistent — which is every tick but the broken ones.
        if (_stableChannel.value.backingSats > _stableChannel.value.stableReceiverBTC.sats) {
            repairBooksAboveLiveBalance()
        }
        val sc = _stableChannel.value
        val price = priceService.currentAccountingPrice()

        if (price <= 0.0) {
            AuditService.log(
                "STABILITY_SKIP",
                mapOf(
                    "reason" to "untrusted_price",
                    "price_age_ms" to
                        (System.currentTimeMillis() - priceService.lastUpdate.value.time),
                ),
            )
            return
        }

        // Do NOT recalculate backingSats here — it's set at trade time and stays fixed.
        // As price moves, the stability check detects drift and sends payments to rebalance.

        val result = StabilityService.checkStabilityAction(sc, price)

        if (result.action == StabilityService.StabilityAction.PAY) {
            if (deductionAwaitsLspBooks()) return
            val now = System.currentTimeMillis() / 1000
            if (now - sc.lastStabilityPayment < Constants.STABILITY_PAYMENT_COOLDOWN_SECS.toLong())
                return

            // Stable allocations are sat-denominated — floor to whole sats so the signed
            // amount matches the keysend exactly (mirrors src/stable.rs).
            val amountMsat = (USD(abs(result.dollarsFromPar)).toMsats(price) / 1000L) * 1000L
            if (amountMsat == 0L) return

            // Chain-freshness gate (see #243): never pay on a stale chain tip, and check
            // BEFORE claiming so a deferral leaves no claimed-but-unsent marker. The next
            // stability tick retries once LDK's background sync catches up.
            val syncAge = nodeService.lightningSyncAgeSecs()
            if (syncAge == null || syncAge > Constants.STABILITY_MAX_LIGHTNING_SYNC_AGE_SECS) {
                AuditService.log(
                    "STABILITY_SKIP",
                    mapOf("reason" to "stale_lightning_sync", "sync_age_secs" to syncAge),
                )
                return
            }

            // Atomically claim the send. A denied claim means another sender (e.g. the
            // background push service) already owns an in-flight send — skip this tick. The
            // marker holds the keysend's id before it is sent, so recovery matches it exactly.
            val preimage = KeysendPreimage.random()
            val claimed =
                try {
                    databaseService?.claimPendingSend(
                        amountMsat,
                        price,
                        preimage.paymentId,
                        sc.userChannelId.ifEmpty { null },
                    ) ?: false
                } catch (e: Exception) {
                    AuditService.log(
                        "STABILITY_PAYMENT_FAILED",
                        mapOf("error" to "could_not_persist_send_guard: ${e.message}"),
                    )
                    return
                }
            if (!claimed) {
                AuditService.log(
                    "STABILITY_SKIP",
                    mapOf("reason" to "pending_send_already_claimed"),
                )
                return
            }

            // Re-validate under booksLock now that the send is claimed. The decision above was
            // made on the tick-top `sc`; an ordinary-send reconcile or an incoming settlement
            // may have committed and published since, leaving the books already on par. Re-read
            // the row and re-decide at the same price; if the answer or the amount changed,
            // release the claim and let the next tick decide afresh. This narrows the
            // stale-decision window to the sign+send below — it cannot be closed without
            // holding the lock across a network call, which would block the LDK event handler
            // (#299 review).
            val revalidated =
                synchronized(booksLock) {
                    publishBooksFromDB()
                    _stableChannel.value
                }
            val recheck = StabilityService.checkStabilityAction(revalidated, price)
            val recheckedAmountMsat =
                if (recheck.action == StabilityService.StabilityAction.PAY) {
                    (USD(abs(recheck.dollarsFromPar)).toMsats(price) / 1000L) * 1000L
                } else 0L
            if (recheckedAmountMsat != amountMsat) {
                try {
                    databaseService?.clearPendingSend()
                } catch (_: Exception) {}
                AuditService.log(
                    "STABILITY_SKIP",
                    mapOf(
                        "reason" to "books_changed_after_decision",
                        "claimed_amount_msat" to amountMsat,
                        "rechecked_amount_msat" to recheckedAmountMsat,
                    ),
                )
                return
            }

            val paymentId =
                try {
                    // Attach only the signed STABILITY_PAYMENT_V1 envelope — the legacy
                    // STABLE_CHANNEL_TLV [0x01] marker is gone (#270). If the envelope can't
                    // be built, release the claim and skip the payment entirely.
                    val signedEnvelope =
                        StabilityPaymentProtocol.buildSignedEnvelope(
                            channelId = revalidated.channelId,
                            amountMsat = amountMsat,
                            expectedUsd = revalidated.expectedUSD.amount,
                            sign = { payload -> nodeService.signMessage(payload) },
                        )
                    if (signedEnvelope == null) {
                        try {
                            databaseService?.clearPendingSend()
                        } catch (_: Exception) {}
                        AuditService.log(
                            "STABILITY_SKIP",
                            mapOf("reason" to "envelope_build_failed"),
                        )
                        return
                    }
                    val records =
                        listOf(
                            CustomTlvRecord(
                                Constants.SIGNED_STABILITY_TLV_TYPE.toULong(),
                                signedEnvelope.toByteArray(Charsets.UTF_8),
                            )
                        )
                    nodeService.sendStabilityPayment(amountMsat, sc.counterparty, records, preimage)
                } catch (e: NodeService.StaleLightningSyncException) {
                    // The wrapper's send-boundary gate fired (sync went stale after the precheck
                    // above). Send never happened — release the claim and retry next tick.
                    try {
                        databaseService?.clearPendingSend()
                    } catch (_: Exception) {}
                    AuditService.log(
                        "STABILITY_SKIP",
                        mapOf("reason" to "stale_lightning_sync", "sync_age_secs" to e.syncAgeSecs),
                    )
                    return
                } catch (e: NodeException.PersistenceFailed) {
                    // LDK may have started the keysend before failing to save it. Keep the claim:
                    // the keysend's success or failure event carries the planned id.
                    FCMService.flagPendingPayment(context)
                    AuditService.log(
                        "STABILITY_PAYMENT_OUTCOME_UNKNOWN",
                        mapOf("payment_id" to preimage.paymentId),
                    )
                    return
                } catch (e: Exception) {
                    // Send never happened — release the claim.
                    try {
                        databaseService?.clearPendingSend()
                    } catch (_: Exception) {}
                    AuditService.log(
                        "STABILITY_PAYMENT_FAILED",
                        mapOf("error" to (e.message ?: "")),
                    )
                    return
                }

            val paymentIdString = paymentId.toString()
            val guardSaved =
                try {
                    databaseService?.setPendingSendPaymentId(paymentIdString)
                    true
                } catch (e: Exception) {
                    false
                }
            FCMService.getPrefs(context).edit().putLong("bg_last_stability_sent", now).commit()
            if (!guardSaved) {
                // The payment left the device but the marker is not marked sent — the reconcile
                // path looks its planned id up in LDK's payment store.
                FCMService.flagPendingPayment(context)
                AuditService.log(
                    "STABILITY_PAYMENT_PERSISTENCE_FAILED",
                    mapOf("error" to "payment_sent_but_id_guard_update_failed"),
                )
                return
            }

            try {
                synchronized(booksLock) {
                    val persistence =
                        databaseService?.recordPaymentAndMaybeUpdateBacking(
                            paymentId = paymentIdString,
                            paymentType = "stability",
                            direction = "sent",
                            amountMsat = amountMsat,
                            amountUSD =
                                (amountMsat.toDouble() / 1000 / Constants.SATS_IN_BTC) * price,
                            btcPrice = price,
                            counterparty = sc.counterparty,
                            userChannelId = sc.userChannelId,
                            backingDeltaSats = -(amountMsat / 1000),
                        ) ?: throw IllegalStateException("DB service unavailable")
                    persistence.backingSats
                        ?: throw IllegalStateException(
                            "DB did not return backing after outgoing stability payment"
                        )
                    // Publish from the row — not from persistence.backingSats and not from the
                    // tick-top `sc` snapshot. An ordinary send can reconcile (commit + publish)
                    // at any point; republishing `sc` clobbered its expectedUSD, and publishing
                    // the transaction-returned absolute backing clobbered its newer backing,
                    // leaving in-memory books off-par and the next tick paying for nothing
                    // (#299 review). Under booksLock the read-and-publish can't interleave with
                    // another path's commit-and-publish. The debit is already durable and
                    // lastStabilityPayment isn't a column, so no save is needed here.
                    publishBooksFromDB(lastStabilityPayment = now)
                }
                databaseService?.clearPendingSend()
                AuditService.log("STABILITY_PAYMENT_SENT", mapOf("amount_msat" to amountMsat))
            } catch (e: Exception) {
                // The send already succeeded. Keep the durable marker and block all later sends
                // until the payment row and backing delta can be committed together.
                _stableChannel.update { it.copy(lastStabilityPayment = now) }
                FCMService.flagPendingPayment(context)
                AuditService.log(
                    "STABILITY_PAYMENT_PERSISTENCE_FAILED",
                    mapOf("error" to (e.message ?: "")),
                )
            }
        }
    }

    private fun clearOnchainDepositStatusIfNeeded() {
        if (_statusMessage.value.startsWith("Onchain deposit detected", ignoreCase = true)) {
            _statusMessage.value = ""
        }
    }

    private fun reconcilePendingOutgoingStabilityPayment(): Boolean {
        val db = databaseService ?: return false
        val pending =
            try {
                db.loadPendingSend()
            } catch (_: Exception) {
                return false
            } ?: return true
        var pendingPaymentId = pending.paymentId
        // Another sender may claim a new marker while this runs, so only the marker read here is
        // changed or cleared.

        if (pendingPaymentId.isEmpty()) {
            // The previous sender stopped before saving that the keysend left. Resolve the outcome
            // against LDK's payment store instead of blocking forever.
            val node =
                nodeService.node
                    ?: run {
                        FCMService.flagPendingPayment(context)
                        return false
                    }
            val outcome =
                try {
                    PendingStabilitySendRecovery.resolve(
                        pending,
                        now = System.currentTimeMillis() / 1000,
                        payment = node::payment,
                        payments = node::listPayments,
                        isRecorded = { db.paymentRecorded(it) || db.tradePaymentExists(it) },
                    )
                } catch (e: Exception) {
                    Log.w("AppState", "Payment lookup failed during reconcile: ${e.message}")
                    return false
                }
            when (outcome) {
                is UnconfirmedStabilitySend.Sent -> {
                    if (db.setPendingSendPaymentIdIfSame(pending, outcome.paymentId)) {
                        AuditService.log(
                            "STABILITY_PAYMENT_MARKER_ADOPTED",
                            mapOf(
                                "payment_id" to outcome.paymentId,
                                "amount_msat" to pending.amountMsat,
                            ),
                        )
                    }
                    pendingPaymentId = outcome.paymentId
                }
                UnconfirmedStabilitySend.Wait -> return false
                is UnconfirmedStabilitySend.NotSent -> {
                    if (db.clearPendingSendIfSame(pending)) {
                        AuditService.log(
                            "STABILITY_PAYMENT_RECONCILE_CLEARED",
                            buildMap {
                                put("reason", outcome.reason)
                                put("amount_msat", pending.amountMsat)
                                outcome.paymentId?.let { put("payment_id", it) }
                            },
                        )
                    }
                    return true
                }
            }
        }

        val sc = _stableChannel.value
        // The debit belongs to the channel that claimed the send, not to whichever is current now;
        // a marker saved by an older build names none and falls back to the current one.
        val userChannelId = pending.userChannelId ?: sc.userChannelId
        if (userChannelId.isEmpty()) {
            FCMService.flagPendingPayment(context)
            return false
        }
        val amountUsd =
            (pending.amountMsat.toDouble() / 1000 / Constants.SATS_IN_BTC) * pending.price
        val channelGone =
            try {
                pending.userChannelId != null && db.loadChannel(userChannelId) == null
            } catch (_: Exception) {
                return false
            }
        if (channelGone) {
            // The channel that paid it has closed and its books went with it. The payment is
            // recorded for history; no other channel's backing pays for it.
            return try {
                db.recordPaymentAndMaybeUpdateBacking(
                    paymentId = pendingPaymentId,
                    paymentType = "stability",
                    direction = "sent",
                    amountMsat = pending.amountMsat,
                    amountUSD = amountUsd,
                    btcPrice = pending.price,
                    userChannelId = userChannelId,
                )
                db.clearPendingSendIfSame(pending)
                AuditService.log(
                    "STABILITY_PAYMENT_CHANNEL_GONE",
                    mapOf(
                        "payment_id" to pendingPaymentId,
                        "user_channel_id" to userChannelId,
                        "amount_msat" to pending.amountMsat,
                    ),
                )
                true
            } catch (e: Exception) {
                FCMService.flagPendingPayment(context)
                AuditService.log(
                    "STABILITY_PAYMENT_RECONCILE_FAILED",
                    mapOf("error" to (e.message ?: "")),
                )
                false
            }
        }

        return try {
            synchronized(booksLock) {
                val persistence =
                    db.recordPaymentAndMaybeUpdateBacking(
                        paymentId = pendingPaymentId,
                        paymentType = "stability",
                        direction = "sent",
                        amountMsat = pending.amountMsat,
                        amountUSD = amountUsd,
                        btcPrice = pending.price,
                        counterparty = sc.counterparty.takeIf { userChannelId == sc.userChannelId },
                        userChannelId = userChannelId,
                        backingDeltaSats = -(pending.amountMsat / 1000),
                        touchChannelTimestamp = userChannelId == sc.userChannelId,
                    )
                persistence.backingSats
                    ?: throw IllegalStateException(
                        "DB did not return backing during outgoing reconciliation"
                    )
                // Same rule as runStabilityCheck(): publish from the row under booksLock. The
                // old snapshot republish + preserveBacking save here wrote a stale expected_usd
                // over a concurrent ordinary-send reconcile (#299 review).
                publishBooksFromDB()
            }
            db.clearPendingSendIfSame(pending)
            true
        } catch (e: Exception) {
            FCMService.flagPendingPayment(context)
            AuditService.log(
                "STABILITY_PAYMENT_RECONCILE_FAILED",
                mapOf("error" to (e.message ?: "")),
            )
            false
        }
    }

    internal fun detectOnchainDeposit() {
        val db = databaseService
        // Use already-updated value — refreshBalances() was just called before this
        val currentSats = _onchainBalanceSats.value
        // Deposits are deferred (not dropped) while a splice/close is in flight, since the
        // on-chain balance can swing for unrelated reasons then. prevOnchainSats is NOT advanced
        // while deferred, so a deposit landing mid-operation is picked up once it clears instead
        // of being lost. Not a complete fix if a splice sweeps the whole balance below the frozen
        // baseline — see #316. The websocket receive path below is the reliable catch-all now;
        // this is just a backstop.
        // Recovery records by txid, so it can run during a splice: the DB skips the splice's own
        // txid and refuses while a splice has no txid yet (#421).
        recoverMissedReceive()
        // An open from on-chain funds shows the balance as 0 until the wallet syncs past its
        // funding. The baseline must not follow it down, or the coins coming back into view would
        // be recorded as a deposit.
        if (isSweeping || pendingSplice != null || channelOpenHoldsOnchain) {
            return
        }
        // Only attaches txids to rows for deposits already received, so it waits for the same
        // splice/close guard; retried on every tick.
        resolveTxidlessReceives()
        if (currentSats > prevOnchainSats) {
            val depositSats = currentSats - prevOnchainSats
            if (depositSats < 1000) {
                prevOnchainSats = currentSats
                return
            }
            val price = priceService.currentPrice.value

            // Check for pending channel close (in-memory or DB) to avoid duplicate entries
            val closeId = pendingClosePaymentId ?: db?.getPendingChannelClosePaymentId()
            if (closeId != null) {
                val knownCloseTxid = db?.getPaymentTxid(closeId) ?: _lastCloseTxid.value
                if (!knownCloseTxid.isNullOrBlank()) {
                    db?.updatePaymentTxid(closeId, knownCloseTxid)
                }
                db?.updatePaymentStatus(closeId, "completed")
                pendingClosePaymentId = null
                trackedClosingFundingTxid?.let { mempoolWebSocketService.untrackTx(it) }
                trackedClosingFundingTxid = null
                isChannelClosing = false
                // Not cleared here — Home card should keep showing "Channel closing..." until
                // funds are spendable, not just detected. Cleared in refreshBalances() below.
                AuditService.log("CHANNEL_CLOSE_CONFIRMED", mapOf("sats" to depositSats))
            } else {
                val receiveAddress = _onchainReceiveAddress.value
                // The latest txid seen paying our tracked receive address. Used only to skip a
                // deposit that already has a row, never to label this one: the balance delta can
                // hold several deposits that landed between two checks (#317).
                val resolvedTxid =
                    _lastReceiveTxid.value?.takeIf {
                        !it.isNullOrBlank() &&
                            !receiveAddress.isNullOrBlank() &&
                            lastReceiveTxidAddress == receiveAddress
                    }

                // If this txid already belongs to some row (e.g. a splice self-send that
                // reconciled and deleted the original receive row for this same txid — see
                // #316), skip: inserting again here would recreate a deposit for funds a splice
                // already accounted for, as a duplicate, permanent, phantom "Receiving onchain"
                // entry. Another deposit landing in the same delta is skipped too; it gets its
                // own row from the websocket or recoverMissedReceive.
                if (
                    !resolvedTxid.isNullOrBlank() && db?.paymentExistsForTxid(resolvedTxid) == true
                ) {
                    prevOnchainSats = currentSats
                    return
                }

                // Always record the deposit, mirroring iOS, as a txid-less placeholder. Txids
                // are attached later only by paths that match the exact amount: a single
                // deposit's txid adopts the placeholder (recordWebSocketReceive,
                // resolveTxidlessReceives, reconcileResolvedReceiveTxid), and a placeholder for
                // several deposits is dropped once their own rows add up to it.
                val rowId =
                    db?.recordPayment(
                        paymentId = "onchain_deposit_${java.util.UUID.randomUUID()}",
                        paymentType = "onchain",
                        direction = "received",
                        amountMsat = depositSats * 1000,
                        amountUSD = (depositSats.toDouble() / Constants.SATS_IN_BTC) * price,
                        btcPrice = price,
                        status = "pending",
                        address = receiveAddress,
                    )

                if (rowId != null && rowId != -1L) {
                    triggerPaymentFlash()
                    AuditService.log(
                        "ONCHAIN_DEPOSIT_DETECTED",
                        mapOf("sats" to depositSats, "status" to "pending"),
                    )
                }
            }
            // Home card now carries pending receive state; remove stale capsule text.
            clearOnchainDepositStatusIfNeeded()
            startPendingDepositPolling()
        }
        prevOnchainSats = currentSats
    }

    private val rejectedTxidAdoptions: MutableSet<Pair<Long, String>> =
        java.util.concurrent.ConcurrentHashMap.newKeySet()

    /**
     * Gives txid-less pending receive rows their txid from the wallet's own payment list, matching
     * on exact amount and confirming the transaction pays the row's address. Covers deposits that
     * arrived while the app was closed, which would otherwise stay at 0 confirmations forever
     * because the confirmation poller only tracks rows with a txid.
     */
    private fun resolveTxidlessReceives() {
        val db = databaseService ?: return
        if (!db.hasTxidlessPendingReceive()) return
        viewModelScope.launch(Dispatchers.IO) {
            val inbound =
                try {
                    nodeService.node?.listPayments().orEmpty().mapNotNull { p ->
                        val kind = p.kind as? PaymentKind.Onchain ?: return@mapNotNull null
                        val msat = p.amountMsat?.toLong() ?: return@mapNotNull null
                        if (p.direction != PaymentDirection.INBOUND) return@mapNotNull null
                        TxidlessReceiveResolver.InboundTx(
                            kind.txid,
                            msat,
                            p.latestUpdateTimestamp.toLong(),
                        )
                    }
                } catch (e: Exception) {
                    Log.w("AppState", "listPayments failed resolving receive txids: ${e.message}")
                    return@launch
                }
            val adopted =
                TxidlessReceiveResolver.resolve(
                    inbound = inbound,
                    db = db,
                    rejected = rejectedTxidAdoptions,
                    paysToAddress = paymentConfirmationPass::paysToAddress,
                )
            adopted.forEach { (rowId, txid) ->
                AuditService.log(
                    "ONCHAIN_RECEIVE_TXID_RESOLVED",
                    mapOf("txid" to txid, "row" to rowId),
                )
            }
            if (adopted.isNotEmpty()) notifyPaymentRecorded()
        }
    }

    /**
     * Backstop for deposits neither the websocket nor the balance-delta path caught: asks the block
     * explorer what recently paid our current receive address and records what is missing.
     * Throttled; the DB call skips txids and amounts that already have a row.
     */
    private fun recoverMissedReceive() {
        val address = _onchainReceiveAddress.value?.takeIf { it.isNotBlank() } ?: return
        val db = databaseService ?: return
        val now = System.currentTimeMillis() / 1000
        if (now - lastMissedReceiveCheckSecs < 300) return
        lastMissedReceiveCheckSecs = now
        viewModelScope.launch(Dispatchers.IO) {
            val urls =
                listOf(chainUrl, Constants.PRIMARY_CHAIN_URL, Constants.FALLBACK_CHAIN_URL)
                    .distinct()
            for (baseUrl in urls) {
                try {
                    val request =
                        Request.Builder()
                            .url("${baseUrl.trimEnd('/')}/address/$address/txs")
                            .build()
                    val body =
                        httpClient.newCall(request).execute().use { response ->
                            if (response.isSuccessful) response.body?.string() else null
                        } ?: continue
                    val receives = MissedReceiveRecovery.recentReceives(body, address, now)
                    val recorded =
                        db.recordMissedReceives(
                            receives = receives,
                            btcPrice = priceService.currentPrice.value,
                            address = address,
                            sinceSecs = now - MissedReceiveRecovery.WINDOW_SECS,
                        )
                    recorded.forEach { receive ->
                        // Lets the balance-delta path see this txid already has a row, as the
                        // websocket path does, instead of adding a second placeholder row.
                        setLastReceiveTxid(receive.txid, address)
                        AuditService.log(
                            "ONCHAIN_RECEIVE_RECOVERED",
                            mapOf("txid" to receive.txid, "sats" to receive.sats),
                        )
                    }
                    if (recorded.isNotEmpty()) notifyPaymentRecorded()
                    return@launch
                } catch (e: Exception) {
                    Log.w("AppState", "Missed receive check failed: ${e.message}")
                }
            }
        }
    }

    /** Poll every 10s until spendable on-chain balance updates (deposit confirmed). */
    private fun startPendingDepositPolling() {
        pendingDepositJob?.cancel()
        pendingDepositJob =
            viewModelScope.launch(Dispatchers.IO) {
                // Attempt to resolve txid if we have an address but no txid yet (handles app
                // restarts)
                val address = _onchainReceiveAddress.value
                val shouldResolveTxid =
                    address != null &&
                        (_lastReceiveTxid.value == null || lastReceiveTxidAddress != address)
                if (shouldResolveTxid) {
                    // Run txid resolution in the background so it doesn't block the polling loop
                    launch {
                        val esploraUrl = com.stablechannels.app.util.Constants.PRIMARY_CHAIN_URL
                        val resolved =
                            com.stablechannels.app.services.OnchainTxidResolver.resolve(
                                address,
                                esploraUrl,
                            )
                        if (resolved != null) {
                            setLastReceiveTxid(resolved.txid, address)
                            databaseService?.reconcileResolvedReceiveTxid(
                                resolved.txid,
                                address,
                                resolved.sats * 1000,
                            )
                        }
                    }
                }

                while (
                    isActive && _spendableOnchainSats.value == 0L && _onchainBalanceSats.value > 0
                ) {
                    delay(10_000)
                    refreshBalances()
                }

                // Deposit confirmed — aggressively clear stale txid and address from state and
                // cache
                if (isActive && _spendableOnchainSats.value > 0L) {
                    setLastReceiveTxid(null, null)
                    setOnchainReceiveAddress(null)
                }
            }
    }

    // region Opening a channel from on-chain funds (#283)

    /** Callers hold [channelOpenLock]. */
    private fun setPendingChannelOpen(open: PendingChannelOpen?) {
        if (open == null) channelOpenStore.clear() else channelOpenStore.save(open)
        _pendingChannelOpen.value = open
        _isOpeningChannel.value = open != null
        nodeService.onchainSpendLocked = open != null && !open.walletSynced
        if (open == null) {
            channelOpenStartNode = null
            channelOpenCancelNode = null
            _channelOpenProgress.value = null
        }
    }

    /** Brings Home's Cancel offer in line with the saved open without waiting for a refresh. */
    private fun updateChannelOpenCancelOffer() {
        val open = _pendingChannelOpen.value ?: return
        val offered = ChannelOpenPolicy.offersCancel(open, isChannelOpenCancelAsked)
        _channelOpenProgress.update { it?.copy(canCancel = offered) }
    }

    /** What Home offers for the on-chain balance while the wallet has no channel. */
    fun channelOpenOffer(pendingOnchainSends: Int): ChannelOpenOffer =
        ChannelOpenPolicy.offer(
            ChannelOpenInputs(
                nodeRunning = nodeService.isRunning,
                channelCount = nodeService.channels.size,
                openInProgress = _pendingChannelOpen.value != null,
                totalOnchainSats = _onchainBalanceSats.value,
                spendableOnchainSats = _spendableOnchainSats.value,
                pendingOnchainSends = pendingOnchainSends,
                isChannelClosing = isChannelClosing,
                hasClosedChannelFunds = _closedChannelFunds.value != null,
                isSpliceInFlight = isSweeping || pendingSplice != null,
                openInvoiceSecsLeft = firstPaymentInvoiceSecsLeft(),
                newestDepositConfirmations = _newestDepositConfirmations.value,
            )
        )

    /**
     * Confirmations of the wallet's newest confirmed deposit, as the node tells it; null when it
     * lists none. A node that cannot be asked counts as a deposit with none, which holds the open
     * back until it can.
     */
    private fun readNewestDepositConfirmations(): Int? =
        try {
            val node = nodeService.node ?: return null
            val heights =
                node
                    .listPayments()
                    .filter {
                        it.direction == PaymentDirection.INBOUND &&
                            it.status != PaymentStatus.FAILED
                    }
                    .mapNotNull {
                        ((it.kind as? PaymentKind.Onchain)?.status as? ConfirmationStatus.Confirmed)
                            ?.height
                            ?.toInt()
                    }
            ChannelOpenPolicy.newestDepositConfirmations(
                heights,
                node.status().currentBestBlock.height.toInt(),
            )
        } catch (e: Exception) {
            Log.w("AppState", "Deposit confirmations unreadable: ${e.message}")
            0
        }

    /** A history that cannot be read counts as a send under way, which blocks the open. */
    private fun pendingOnchainSendCount(): Int =
        try {
            databaseService?.getPendingOnchainSends()?.size ?: 0
        } catch (e: Exception) {
            Log.w("AppState", "Pending on-chain sends unreadable: ${e.message}")
            1
        }

    /** A first-payment invoice was shown: until it expires, a payment to it opens a channel. */
    fun noteFirstPaymentInvoice() {
        val now = System.currentTimeMillis()
        channelOpenStore.firstPaymentInvoiceAtMs = now
        _firstPaymentInvoiceAtMs.value = now
    }

    fun firstPaymentInvoiceSecsLeft(): Long =
        ChannelOpenPolicy.openInvoiceSecsLeft(
            _firstPaymentInvoiceAtMs.value,
            System.currentTimeMillis(),
        )

    /** Why [channelOpenQuote] gave nothing: the open is no longer on offer, or no fee is known. */
    fun channelOpenQuoteFailure(): String =
        if (channelOpenOffer(pendingOnchainSendCount()) is ChannelOpenOffer.Available) {
            ChannelOpenMessages.NO_FEE_ESTIMATE
        } else {
            ChannelOpenMessages.NOT_AVAILABLE
        }

    /**
     * Amount and estimated network fee of an open now, or null when none can be given. Blocking;
     * call from Dispatchers.IO.
     */
    fun channelOpenQuote(): ChannelOpenQuote? {
        val amount =
            (channelOpenOffer(pendingOnchainSendCount()) as? ChannelOpenOffer.Available)?.amountSats
                ?: return null
        val rate = fetchFundingFeeRate() ?: return null
        val deposits =
            try {
                nodeService.node
                    ?.listPayments()
                    .orEmpty()
                    .filter {
                        it.kind is PaymentKind.Onchain &&
                            it.direction == PaymentDirection.INBOUND &&
                            it.status != PaymentStatus.FAILED
                    }
                    .sortedByDescending { it.latestUpdateTimestamp }
                    .mapNotNull { it.amountMsat?.toLong()?.div(1000) }
            } catch (e: Exception) {
                Log.w("AppState", "listPayments failed estimating the open fee: ${e.message}")
                emptyList()
            }
        val inputs = ChannelOpenFee.estimateInputs(amount, deposits)
        return ChannelOpenQuote(amount, ChannelOpenFee.estimateSats(rate, inputs))
    }

    /** The esplora estimate ldk-node funds a channel at. */
    private fun fetchFundingFeeRate(): Double? {
        val urls = listOf(chainUrl, Constants.PRIMARY_CHAIN_URL, Constants.FALLBACK_CHAIN_URL)
        for (baseUrl in urls.distinct()) {
            try {
                val request = Request.Builder().url("$baseUrl/fee-estimates").build()
                httpClient.newCall(request).execute().use { response ->
                    if (response.isSuccessful) {
                        val json = JSONObject(response.body?.string().orEmpty())
                        val estimates =
                            json
                                .keys()
                                .asSequence()
                                .mapNotNull { key ->
                                    key.toIntOrNull()?.let { it to json.optDouble(key, Double.NaN) }
                                }
                                .toMap()
                        ChannelOpenFee.fundingRateSatVb(estimates)?.let {
                            return it
                        }
                    }
                }
            } catch (_: Exception) {
                /* try next */
            }
        }
        return null
    }

    /**
     * Opens a channel to the LSP with the whole on-chain balance, which must still be [quotedSats].
     * Returns null once the open is sent, or the message to show when nothing was started.
     * Blocking; call from Dispatchers.IO.
     */
    fun startChannelOpen(quotedSats: Long): String? {
        val pendingSends = pendingOnchainSendCount()
        val open =
            synchronized(channelOpenLock) {
                if (_pendingChannelOpen.value != null) return ChannelOpenMessages.ALREADY_OPENING
                val amount =
                    (channelOpenOffer(pendingSends) as? ChannelOpenOffer.Available)?.amountSats
                        ?: return ChannelOpenMessages.NOT_AVAILABLE
                if (amount != quotedSats) return ChannelOpenMessages.BALANCE_CHANGED
                // Saved before the node is asked: a second open inside the wallet's sync window
                // would spend the same coins and leave a dead channel behind.
                val open = PendingChannelOpen(System.currentTimeMillis(), amount)
                if (!channelOpenStore.save(open)) return ChannelOpenMessages.NOT_AVAILABLE
                // The node first: a balance refresh must never find the open without it.
                channelOpenStartNode = nodeService.node
                setPendingChannelOpen(open)
                open
            }
        // An earlier attempt's result no longer describes the wallet.
        if (_statusMessage.value in ChannelOpenMessages.FAILURES) _statusMessage.value = ""
        val userChannelId =
            try {
                // The wallet learns of its own spends only when it syncs, and the open is built
                // from what the wallet lists.
                nodeService.syncWallets()
                nodeService.refreshChannels()
                val balances = nodeService.balances() ?: throw NodeService.NodeServiceError()
                val spendable = balances.spendableOnchainBalanceSats.toLong()
                if (
                    nodeService.channels.isNotEmpty() ||
                        balances.totalOnchainBalanceSats.toLong() != spendable ||
                        spendable != open.amountSats
                ) {
                    abandonChannelOpen("balance_changed")
                    return ChannelOpenMessages.BALANCE_CHANGED
                }
                nodeService.openChannelWithAllFunds(
                    LspPreferencesManager.getLspPubkey(context),
                    LspPreferencesManager.getLspAddress(context),
                )
            } catch (e: Exception) {
                // The node can fail after it has made the channel, so its list decides, and so
                // does a funding the open has already recorded.
                val dropped =
                    !nodeListsAChannel() &&
                        abandonChannelOpen(e.message ?: e.javaClass.simpleName, afterCall = true)
                if (dropped) {
                    return if (e is NodeException.ConnectionFailed) ChannelOpenMessages.UNREACHABLE
                    else WalletErrorMessages.operation(e, ChannelOpenMessages.NOT_AVAILABLE)
                }
                null
            }
        val stillOpening =
            synchronized(channelOpenLock) {
                // Null when the LSP's answer already ended it.
                val current = _pendingChannelOpen.value
                if (current != null && current.userChannelId == null && userChannelId != null) {
                    setPendingChannelOpen(current.copy(userChannelId = userChannelId))
                }
                current != null
            }
        AuditService.log(
            "CHANNEL_OPEN_STARTED",
            mapOf(
                "user_channel_id" to (userChannelId ?: ""),
                "amount_sats" to open.amountSats,
                "still_opening" to stillOpening,
            ),
        )
        refreshAfterChannelOpenStep()
        return null
    }

    private fun nodeListsAChannel(): Boolean =
        try {
            nodeService.refreshChannels()
            nodeService.channels.isNotEmpty()
        } catch (e: Exception) {
            false
        }

    /** The open's own state is saved by now; a refresh that fails must not undo or repeat it. */
    private fun refreshAfterChannelOpenStep() {
        try {
            refreshBalances()
        } catch (e: Exception) {
            Log.w("AppState", "Balance refresh after a channel open step failed: ${e.message}")
        }
    }

    /**
     * The open was not sent, so the coins are untouched. With [afterCall] the node was asked: an
     * open whose funding was sent all the same is kept for the reconcile, and this returns false.
     */
    private fun abandonChannelOpen(reason: String, afterCall: Boolean = false): Boolean {
        synchronized(channelOpenLock) {
            val open = _pendingChannelOpen.value
            if (afterCall && !ChannelOpenPolicy.canDropAfterFailedStart(open)) {
                channelOpenStartNode = null
                return false
            }
            setPendingChannelOpen(null)
        }
        AuditService.log("CHANNEL_OPEN_NOT_STARTED", mapOf("reason" to reason))
        refreshAfterChannelOpenStep()
        return true
    }

    private fun openCandidate(channel: ChannelDetails): OpenCandidate =
        OpenCandidate(
            userChannelId = channel.userChannelId,
            outbound = channel.isOutbound,
            toLsp = isLsp(channel.counterpartyNodeId),
        )

    /** A channel known from an event: who opened it is in the node's list, while it is listed. */
    private fun openCandidate(userChannelId: String, counterpartyNodeId: String?): OpenCandidate =
        nodeService.channels
            .firstOrNull { it.userChannelId == userChannelId }
            ?.let { openCandidate(it) }
            ?: OpenCandidate(userChannelId, toLsp = counterpartyNodeId?.let { isLsp(it) })

    private fun isLsp(nodeId: String): Boolean =
        nodeId.equals(LspPreferencesManager.getLspPubkey(context), ignoreCase = true)

    /** The funding transaction is signed and sent. */
    private fun onChannelOpenFunded(channel: OpenCandidate, fundingTxid: String) {
        synchronized(channelOpenLock) {
            val open = _pendingChannelOpen.value ?: return
            if (!open.matches(channel) || open.fundingTxid != null) return
            setPendingChannelOpen(
                open.copy(
                    userChannelId = channel.userChannelId,
                    fundingTxid = fundingTxid,
                    fundedAtMs = System.currentTimeMillis(),
                )
            )
            channelOpenStartNode = null
        }
        syncWalletAfterChannelOpen()
    }

    private fun onChannelOpenReady(channel: OpenCandidate) {
        synchronized(channelOpenLock) {
            val open = _pendingChannelOpen.value ?: return
            if (!open.matches(channel)) return
            setPendingChannelOpen(null)
        }
        AuditService.log("CHANNEL_OPEN_READY", mapOf("user_channel_id" to channel.userChannelId))
        _statusMessage.value = ChannelOpenMessages.READY
    }

    /**
     * True when the closed channel is an open that moved nothing: one that was never funded, or one
     * the user cancelled because its funding never reached the network. It must not reach the close
     * handling, which records a channel close and looks for its funds on chain.
     */
    private fun onChannelOpenClosed(
        channelId: String,
        userChannelId: String,
        counterpartyNodeId: String?,
        reason: ClosureReason?,
    ): Boolean {
        val cancelledFunding: String?
        synchronized(channelOpenLock) {
            val open = _pendingChannelOpen.value
            val closed =
                ChannelOpenPolicy.closedOpen(
                    open,
                    channelOpenStore.endedUnfundedId,
                    openCandidate(userChannelId, counterpartyNodeId),
                )
            when (closed) {
                ClosedOpen.OTHER -> return false
                ClosedOpen.UNFUNDED_AGAIN -> return true
                ClosedOpen.FUNDED -> {
                    setPendingChannelOpen(null)
                    return false
                }
                ClosedOpen.UNFUNDED,
                ClosedOpen.CANCELLED -> {
                    cancelledFunding = open?.fundingTxid.takeIf { closed == ClosedOpen.CANCELLED }
                    // Not saved: the open is kept and the next refresh books it. The event is this
                    // open's all the same, so it is not handled as a channel close.
                    if (
                        cancelledFunding != null && !keepCancelledOpen(channelId, cancelledFunding)
                    ) {
                        return true
                    }
                    // Saved before the open is cleared: the node delivers this event again when
                    // the app stops before it is marked handled.
                    channelOpenStore.endedUnfundedId = userChannelId
                    setPendingChannelOpen(null)
                }
            }
        }
        if (cancelledFunding != null) {
            onCancelledOpenEnded(channelId, userChannelId, cancelledFunding, "event")
        } else {
            AuditService.log(
                "CHANNEL_OPEN_REFUSED",
                mapOf("user_channel_id" to userChannelId, "reason" to closureReasonData(reason)),
            )
        }
        // A throw here would have the event delivered again, with no saved open left to match.
        refreshAfterChannelOpenStep()
        _statusMessage.value =
            when {
                cancelledFunding != null -> ChannelOpenMessages.CANCELLED
                reason is ClosureReason.CounterpartyForceClosed -> ChannelOpenMessages.REFUSED
                reason is ClosureReason.DisconnectedPeer -> ChannelOpenMessages.UNREACHABLE
                else -> ChannelOpenMessages.NOT_CREATED
            }
        return true
    }

    /**
     * The node goes on counting a cancelled open's channel amount, so the channel is kept with its
     * funding's txid and the balance leaves it out. False when that could not be saved.
     */
    private fun keepCancelledOpen(channelId: String, cancelledFunding: String): Boolean {
        val saved = channelOpenStore.addCancelledOpen(channelId, cancelledFunding)
        if (!saved) {
            AuditService.log("CHANNEL_OPEN_CANCELLED_NOT_SAVED", mapOf("channel_id" to channelId))
        }
        return saved
    }

    /** What follows once a cancelled open is booked and cleared. [by] is what booked it. */
    private fun onCancelledOpenEnded(
        channelId: String,
        userChannelId: String?,
        cancelledFunding: String,
        by: String,
    ) {
        // The funding of a channel that never was is not one to look for on chain.
        if (fundingTxid == cancelledFunding) {
            fundingTxid = null
            fundingVout = null
        }
        AuditService.log(
            "CHANNEL_OPEN_CANCELLED",
            mapOf(
                "user_channel_id" to (userChannelId ?: ""),
                "channel_id" to channelId,
                "funding_txid" to cancelledFunding,
                "by" to by,
            ),
        )
    }

    /**
     * Gives up an open whose funding never reached the network, by asking the node to close its
     * channel; the open ends when that close arrives. Returns null once the close is asked for, or
     * the message to show. Blocking; call from Dispatchers.IO.
     */
    fun cancelChannelOpen(): String? {
        val open = _pendingChannelOpen.value ?: return ChannelOpenMessages.NOT_AVAILABLE
        val fundingTxid = open.fundingTxid
        if (fundingTxid == null || !open.fundingUnseen) return ChannelOpenMessages.CANCEL_TOO_LATE
        val channel: ChannelDetails?
        val walletListsFunding: Boolean?
        try {
            // A fresh look: a funding that reached the network after all is in the wallet's own
            // list once it syncs, and then the open goes on.
            nodeService.syncWallets()
            nodeService.refreshChannels()
            channel = nodeService.channels.firstOrNull { open.matches(openCandidate(it)) }
            walletListsFunding = walletListsOnchainTxOrNull(fundingTxid)
        } catch (e: Exception) {
            Log.w("AppState", "Cancelling the channel open could not check it: ${e.message}")
            return ChannelOpenMessages.CANCEL_FAILED
        }
        // The server the wallet syncs from can be behind, so every server is asked as well.
        val serversKnowFunding = chainServersKnowTx(fundingTxid)
        val confirmations = channel?.confirmations?.toInt() ?: 0
        val canCancel =
            ChannelOpenPolicy.canCancel(
                open,
                confirmations,
                walletListsFunding,
                serversKnowFunding,
            )
        if (channel == null || !canCancel) {
            // The reconcile takes up what the sync found.
            refreshAfterChannelOpenStep()
            val unanswered = walletListsFunding == null || serversKnowFunding == null
            val found = walletListsFunding == true || serversKnowFunding == true
            return if (channel != null && unanswered && !found) {
                ChannelOpenMessages.CANCEL_FAILED
            } else {
                ChannelOpenMessages.CANCEL_TOO_LATE
            }
        }
        // Saved before the node is asked: the close can arrive before the call returns.
        val marked =
            synchronized(channelOpenLock) {
                val unchanged = _pendingChannelOpen.value == open
                if (unchanged) {
                    setPendingChannelOpen(
                        open.copy(cancelRequested = true, cancelChannelId = channel.channelId)
                    )
                    // With the mark, so it ends with the open: Cancel is not offered again while
                    // this node closes the channel.
                    channelOpenCancelNode = nodeService.node
                }
                unchanged
            }
        if (!marked) return ChannelOpenMessages.CANCEL_FAILED
        updateChannelOpenCancelOffer()
        try {
            nodeService.closeChannel(channel.userChannelId, channel.counterpartyNodeId)
        } catch (e: Exception) {
            // The channel is still there, so the open goes on as it was, and Cancel is offered.
            channelOpenCancelNode = null
            synchronized(channelOpenLock) {
                val current = _pendingChannelOpen.value
                if (current != null && current.cancelRequested != open.cancelRequested) {
                    setPendingChannelOpen(
                        current.copy(
                            cancelRequested = open.cancelRequested,
                            cancelChannelId = open.cancelChannelId,
                        )
                    )
                }
            }
            updateChannelOpenCancelOffer()
            AuditService.log(
                "CHANNEL_OPEN_CANCEL_FAILED",
                mapOf("error" to (e.message ?: e.javaClass.simpleName)),
            )
            return ChannelOpenMessages.CANCEL_FAILED
        }
        AuditService.log(
            "CHANNEL_OPEN_CANCEL_REQUESTED",
            mapOf("user_channel_id" to channel.userChannelId, "funding_txid" to fundingTxid),
        )
        return null
    }

    /**
     * Whether a chain server has [txid], asked of every server the wallet can use: true when one
     * has it, false when all answered that they do not, null when one could not be asked.
     */
    private fun chainServersKnowTx(txid: String): Boolean? {
        val urls = listOf(chainUrl, Constants.PRIMARY_CHAIN_URL, Constants.FALLBACK_CHAIN_URL)
        var unanswered = false
        for (baseUrl in urls.filter { it.isNotBlank() }.distinct()) {
            try {
                val request = Request.Builder().url("$baseUrl/tx/$txid").build()
                httpClient.newCall(request).execute().use { response ->
                    if (response.isSuccessful) return true
                    // 404 is the server's answer that it has no such transaction.
                    if (response.code != 404) unanswered = true
                }
            } catch (_: Exception) {
                unanswered = true
            }
        }
        return if (unanswered) null else false
    }

    /**
     * The channels of cancelled opens that the node still counts an amount for. One whose funding
     * the wallet lists did reach the network after all: it is no longer left out.
     */
    private fun cancelledOpenChannelIds(): Set<String> {
        val opens = channelOpenStore.cancelledOpens()
        if (opens.isEmpty()) return emptySet()
        val reached = opens.filterValues { walletListsOnchainTx(it) }
        for ((channelId, txid) in reached) {
            channelOpenStore.removeCancelledOpen(channelId)
            AuditService.log(
                "CHANNEL_OPEN_CANCELLED_FUNDING_SEEN",
                mapOf("channel_id" to channelId, "funding_txid" to txid),
            )
        }
        return opens.keys - reached.keys
    }

    /**
     * The channel of an open whose funding has not reached the network. The node counts the open's
     * amount in it while the coins are still on-chain, so a deposit or a send would not show.
     */
    private fun unseenOpenChannelIds(): Set<String> {
        val open = _pendingChannelOpen.value ?: return emptySet()
        val funding = open.fundingTxid ?: return emptySet()
        if (!open.fundingUnseen) return emptySet()
        val walletListsFunding = walletListsOnchainTxOrNull(funding)
        if (!ChannelOpenPolicy.leavesOutUnseen(open, walletListsFunding)) return emptySet()
        return nodeService.channels
            .filter { open.matches(openCandidate(it)) }
            .map { it.channelId }
            .toSet()
    }

    /** Replaces the saved open unless it changed since [expected] was read. */
    private fun updatePendingChannelOpen(
        expected: PendingChannelOpen,
        change: (PendingChannelOpen) -> PendingChannelOpen,
    ) {
        synchronized(channelOpenLock) {
            if (_pendingChannelOpen.value == expected) setPendingChannelOpen(change(expected))
        }
    }

    /** Whether the on-chain wallet has a record of [txid], which it makes when a sync finds it. */
    private fun walletListsOnchainTx(txid: String): Boolean =
        walletListsOnchainTxOrNull(txid) ?: false

    /** As [walletListsOnchainTx], and null when the wallet could not be asked. */
    private fun walletListsOnchainTxOrNull(txid: String): Boolean? =
        try {
            nodeService.node?.listPayments()?.any {
                (it.kind as? PaymentKind.Onchain)?.txid == txid
            }
        } catch (e: Exception) {
            Log.w("AppState", "listPayments failed looking for the funding: ${e.message}")
            null
        }

    /**
     * Brings the saved open in line with the node on every balance refresh. That is how the open
     * ends once the channel is ready, and it also covers a restart: a channel that got funded is
     * listed again, one that did not is gone.
     */
    private fun reconcileChannelOpen() {
        var open = _pendingChannelOpen.value ?: return
        val channel = nodeService.channels.firstOrNull { open.matches(openCandidate(it)) }
        if (channel == null) {
            if (isStartingChannelOpen) return
            // The node's events first: the close of an open that was never funded, or of one the
            // user cancelled, may be waiting, and it has to find the open still saved.
            val closeEndsIt = open.fundingTxid == null || open.cancelRequested
            if (closeEndsIt && nodeService.hasUnhandledEvent()) return
            // A cancelled open whose close did not reach the app as an event (the push service
            // handled it), or has yet to: booked here as that event would, channel and funding.
            val cancelled =
                open.fundingTxid?.let { funding ->
                    open.cancelChannelId?.takeIf { open.cancelStands }?.let { it to funding }
                }
            // Never funded, or closed while the app was away; a close is handled by its event.
            val cleared =
                synchronized(channelOpenLock) {
                    val unchanged = _pendingChannelOpen.value == open && !isStartingChannelOpen
                    // Not saved: the open is kept, and the next refresh tries again.
                    val ends =
                        unchanged &&
                            (cancelled == null ||
                                keepCancelledOpen(cancelled.first, cancelled.second))
                    if (ends) {
                        // Nothing moved, so a close that is still to come is then a repeat, not a
                        // channel close. A funded open's close is a real one and is left alone. An
                        // open saved without an id has none to remember.
                        if (cancelled != null || open.fundingTxid == null) {
                            open.userChannelId?.let { channelOpenStore.endedUnfundedId = it }
                        }
                        setPendingChannelOpen(null)
                    }
                    ends
                }
            if (!cleared) return
            if (cancelled != null) {
                onCancelledOpenEnded(
                    cancelled.first,
                    open.userChannelId,
                    cancelled.second,
                    "refresh",
                )
                _statusMessage.value = ChannelOpenMessages.CANCELLED
                return
            }
            AuditService.log(
                "CHANNEL_OPEN_ENDED",
                mapOf("funded" to (open.fundingTxid != null), "reason" to "not_listed"),
            )
            if (open.fundingTxid == null) {
                _statusMessage.value = ChannelOpenMessages.NOT_CREATED
            }
            return
        }
        // The funding was sent while the app was not handling the node's events.
        val listedFunding = channel.fundingTxo?.txid
        if (open.fundingTxid == null && listedFunding != null) {
            onChannelOpenFunded(openCandidate(channel), listedFunding)
            open = _pendingChannelOpen.value ?: return
        }
        val fundingTxid = open.fundingTxid
        if (fundingTxid != null && !(open.fundingSeen && open.walletSynced)) {
            val sight =
                ChannelOpenPolicy.fundingSight(
                    walletListsFunding = walletListsOnchainTx(fundingTxid),
                    confirmations = channel.confirmations?.toInt() ?: 0,
                    fundedAtMs = open.fundedAtMs,
                    lastWalletSyncAtMs =
                        nodeService.node
                            ?.status()
                            ?.latestOnchainWalletSyncTimestamp
                            ?.toLong()
                            ?.times(1000L),
                )
            when (sight) {
                FundingSight.SEEN ->
                    updatePendingChannelOpen(open) {
                        it.copy(walletSynced = true, fundingSeen = true)
                    }
                FundingSight.CONFIRMED -> {
                    // The wallet still lists the coins: they stay hidden and locked until it syncs.
                    if (!open.fundingSeen) {
                        updatePendingChannelOpen(open) { it.copy(fundingSeen = true) }
                    }
                    syncWalletAfterChannelOpen()
                }
                FundingSight.WAIT -> syncWalletAfterChannelOpen()
                FundingSight.UNSEEN ->
                    if (!open.walletSynced) {
                        // The coins are still the wallet's: stop hiding and locking them.
                        updatePendingChannelOpen(open) { it.copy(walletSynced = true) }
                        AuditService.log(
                            "CHANNEL_OPEN_FUNDING_UNSEEN",
                            mapOf("funding_txid" to fundingTxid),
                        )
                        _statusMessage.value = ChannelOpenMessages.FUNDING_UNSEEN
                    }
            }
            open = _pendingChannelOpen.value ?: return
        }
        // Ready ends the open only once the wallet no longer counts the coins that went into the
        // channel; until then they would show on-chain as well and could be picked for a send.
        if (channel.isChannelReady && (open.walletSynced || open.fundingTxid == null)) {
            onChannelOpenReady(openCandidate(channel))
            return
        }
        _channelOpenProgress.value =
            ChannelOpenProgress(
                amountSats = open.amountSats,
                fundingTxid = open.fundingTxid,
                confirmations = channel.confirmations?.toInt(),
                requiredConfirmations = channel.confirmationsRequired?.toInt(),
                canCancel = ChannelOpenPolicy.offersCancel(open, isChannelOpenCancelAsked),
            )
    }

    /** One wallet sync, then a refresh that checks whether the wallet lists the funding. */
    private fun syncWalletAfterChannelOpen() {
        if (channelOpenSyncJob?.isActive == true) return
        channelOpenSyncJob =
            viewModelScope.launch(Dispatchers.IO) {
                try {
                    nodeService.syncWallets()
                } catch (e: Exception) {
                    Log.w("AppState", "Wallet sync after channel open failed: ${e.message}")
                    return@launch
                }
                refreshAfterChannelOpenStep()
            }
    }

    // endregion

    fun sweepToChannel() {
        releaseStaleSpliceLock()
        if (isSweeping) {
            _statusMessage.value = "Sweep already in progress"
            return
        }

        val channel =
            nodeService.channels.find { isMoveTarget(it.isChannelReady, it.confirmations) }
                ?: run {
                    _statusMessage.value =
                        if (nodeService.channels.any { it.isChannelReady }) {
                            "Move is available once the channel confirms"
                        } else {
                            "No ready channel"
                        }
                    return
                }

        val spendable = nodeService.spendableOnchainSats()
        if (spendable <= 0) {
            _statusMessage.value = "Insufficient onchain balance"
            return
        }
        val sweepAmount = spendable

        val db =
            databaseService
                ?: run {
                    _statusMessage.value = "Payment history is unavailable — move not started"
                    return
                }
        val price = priceService.currentAccountingPrice()
        val amountUSD =
            if (price > 0) {
                (sweepAmount.toDouble() / Constants.SATS_IN_BTC) * price
            } else null
        // Persist before the native call so SpliceNegotiated always has a row to update,
        // even if the event is delivered before spliceInWithAll returns.
        val paymentRowId =
            db.recordPendingSplice(
                paymentType = "splice_in",
                userChannelId = channel.userChannelId,
                channelId = channel.channelId,
                previousFundingTxid = channel.fundingTxo?.txid,
                amountMsat = sweepAmount * 1000,
                amountUSD = amountUSD,
                btcPrice = price.takeIf { it > 0 },
            )
        if (paymentRowId <= 0) {
            _statusMessage.value = "Could not save pending move — move not started"
            return
        }
        spliceGeneration.incrementAndGet()
        isSweeping = true
        pendingSplice = PendingSplice("in", sweepAmount, paymentRowId = paymentRowId)

        try {
            nodeService.spliceInWithAll(channel.userChannelId, channel.counterpartyNodeId)
            sweepOnchainStart = spendable
            _statusMessage.value = "Moving all onchain funds to channel..."
            AuditService.log(
                "SWEEP_TO_CHANNEL",
                mapOf(
                    "amount_sats" to sweepAmount,
                    "mode" to "splice_in_with_all",
                ),
            )
        } catch (e: Exception) {
            isSweeping = false
            pendingSplice = null
            db.failPendingSplice(paymentRowId)
            _statusMessage.value = "Sweep failed: ${e.message}"
            AuditService.log("SWEEP_FAILED", mapOf("error" to (e.message ?: "")))
            return
        }
    }

    /**
     * Ask the LSP whether this node_id still has channels open with it. Restore guard: called
     * before a seed-only restore wipes LDK state (which would force-close a live channel at the
     * next reestablish). Returns null (unknown) on any failure — callers fail open. Blocking; call
     * from Dispatchers.IO.
     */
    fun lspChannelExists(nodeId: String): Boolean? {
        return try {
            val body =
                JSONObject(mapOf("node_id" to nodeId))
                    .toString()
                    .toRequestBody("application/json".toMediaType())
            val request = Request.Builder().url(Constants.LSP_CHANNEL_EXISTS_URL).post(body).build()
            httpClient.newCall(request).execute().use { response ->
                if (!response.isSuccessful) return null
                val json = JSONObject(response.body?.string() ?: return null)
                if (!json.has("exists")) return null
                json.getBoolean("exists")
            }
        } catch (_: Exception) {
            null
        }
    }

    // ---- Stablecoin onboarding swaps (#391) ----
    // A user without a channel pays USDT/USDC to a swap provider, which pays a normal LSPS2 JIT
    // invoice from this wallet. Everything after that payment is the existing onboarding flow.
    // All functions below are blocking; call them from Dispatchers.IO.

    val onboardingSwapService: OnboardingSwapService by lazy {
        HttpOnboardingSwapService(
            Constants.LSP_ONBOARDING_SWAP_BASE_URL,
            httpClient,
            sign = { nodeService.signMessage(it) },
        )
    }

    /** Rails for the picker, or null when the feature is off or unreachable (hide the entry). */
    fun loadOnboardingSwapOptions(): SwapOptions? =
        try {
            onboardingSwapService.options().takeIf { it.enabled && it.rails.isNotEmpty() }
        } catch (e: Exception) {
            Log.w("AppState", "Stablecoin onboarding unavailable: ${e.javaClass.simpleName}")
            null
        }

    /**
     * Create the JIT invoice (exactly as Receive does), persist it before any provider order exists
     * so a restart can always find it, then ask the LSP to open the provider order.
     */
    fun startOnboardingSwap(
        amountSats: Long,
        rail: SwapRail,
        generatedRange: String? = null,
    ): SwapAttempt {
        val db = databaseService ?: throw IllegalStateException("Wallet database unavailable")
        val invoice = nodeService.receiveViaJitChannel(amountSats * 1000, "Stable Channels")
        val pending =
            PendingOnboardingSwap(
                paymentHash = invoice.paymentHash(),
                bolt11 = invoice.toString(),
                payInAsset = rail.asset,
                amountSats = amountSats,
                createdAt = System.currentTimeMillis() / 1000,
                lastState = null,
            )
        db.savePendingOnboardingSwap(pending)
        val attempt =
            try {
                onboardingSwapService.create(
                    nodeService.nodeId,
                    pending.bolt11,
                    pending.paymentHash,
                    rail.asset,
                )
            } catch (e: Exception) {
                // No deposit address was shown, so nothing can have been paid to this order.
                db.clearPendingOnboardingSwap(pending.paymentHash)
                throw e
            }
        // Keep the node up while the user switches to another wallet to send the deposit: the JIT
        // channel can only open while this app is online.
        isWaitingForPayment = true
        _onboardingSwap.value = OnboardingSwapSession(pending, null, rail, generatedRange)
        recordOnboardingSwap(pending, attempt)
        pollOnboardingSwap()
        return attempt
    }

    private var onboardingSwapPollJob: Job? = null

    /**
     * Keep the swap's status fresh while one is in progress (History shows it; Receive only shows
     * the invoice). Stops at a terminal state or when the swap is forgotten.
     */
    private fun pollOnboardingSwap() {
        if (onboardingSwapPollJob?.isActive == true) return
        onboardingSwapPollJob =
            viewModelScope.launch(Dispatchers.IO) {
                while (true) {
                    delay(ONBOARDING_SWAP_POLL_MS)
                    val state = _onboardingSwap.value?.attempt?.state
                    if (_onboardingSwap.value == null || state?.isTerminal == true) break
                    try {
                        refreshOnboardingSwap()
                    } catch (e: CancellationException) {
                        throw e
                    } catch (e: Exception) {
                        Log.w("AppState", "Swap status refresh failed: ${e.javaClass.simpleName}")
                    }
                }
            }
    }

    /** Latest state from the LSP (its poller keeps it within ~30s of the provider). */
    fun refreshOnboardingSwap(): SwapAttempt? {
        val pending =
            _onboardingSwap.value?.pending
                ?: databaseService?.loadPendingOnboardingSwap()
                ?: return null
        return try {
            onboardingSwapService.status(nodeService.nodeId, pending.paymentHash).also {
                recordOnboardingSwap(pending, it)
            }
        } catch (e: OnboardingSwapError.NotFound) {
            forgetOnboardingSwap(pending.paymentHash)
            null
        }
    }

    fun requestOnboardingSwapRefund(refundAddress: String): SwapAttempt {
        val pending =
            _onboardingSwap.value?.pending
                ?: throw IllegalStateException("No stablecoin payment to refund")
        return onboardingSwapService
            .refund(nodeService.nodeId, pending.paymentHash, refundAddress.trim())
            .also { recordOnboardingSwap(pending, it) }
    }

    /**
     * "Start again", or done with a finished attempt. The LSP keeps its own record. Also lets the
     * node tear down in the background again: an abandoned swap must not keep it alive.
     */
    fun forgetOnboardingSwap(paymentHash: String) {
        isWaitingForPayment = false
        onboardingSwapPollJob?.cancel()
        databaseService?.clearPendingOnboardingSwap(paymentHash)
        if (_onboardingSwap.value?.pending?.paymentHash == paymentHash) _onboardingSwap.value = null
    }

    private fun recordOnboardingSwap(pending: PendingOnboardingSwap, attempt: SwapAttempt) {
        databaseService?.updatePendingOnboardingSwapState(pending.paymentHash, attempt.state.wire)
        // Only create returns the fee, and only Receive knows the rail and range: keep them across
        // status refreshes of the same swap.
        val previous =
            _onboardingSwap.value?.takeIf { it.pending.paymentHash == pending.paymentHash }
        val previousFee = previous?.attempt?.fee
        _onboardingSwap.value =
            OnboardingSwapSession(
                pending.copy(lastState = attempt.state.wire),
                if (attempt.fee == null && previousFee != null) attempt.copy(fee = previousFee)
                else attempt,
                rail = previous?.rail,
                generatedRange = previous?.generatedRange,
            )
    }

    /** After node start: reopen an unfinished swap, or clean it up (see OnboardingSwapResume). */
    private fun resumePendingOnboardingSwap() {
        viewModelScope.launch(Dispatchers.IO) {
            val pending = databaseService?.loadPendingOnboardingSwap() ?: return@launch
            val action =
                OnboardingSwapResume.decide(
                    createdAt = pending.createdAt,
                    invoiceExpirySecs = Constants.INVOICE_EXPIRY_SECS.toLong(),
                    hasChannel = nodeService.channels.any { it.isChannelReady },
                    nowSecs = System.currentTimeMillis() / 1000,
                )
            when (action) {
                OnboardingSwapResume.Action.SETTLE_AND_FORGET ->
                    settleOnboardingSwap(pending.paymentHash, paymentId = null)
                OnboardingSwapResume.Action.SHOW -> {
                    _onboardingSwap.value = OnboardingSwapSession(pending, null)
                    isWaitingForPayment = true
                    runCatching { refreshOnboardingSwap() }
                    pollOnboardingSwap()
                }
                OnboardingSwapResume.Action.CHECK_REFUND ->
                    try {
                        val attempt =
                            onboardingSwapService.status(nodeService.nodeId, pending.paymentHash)
                        if (OnboardingSwapResume.isRefundPath(attempt.state)) {
                            recordOnboardingSwap(pending, attempt)
                            pollOnboardingSwap()
                        } else {
                            forgetOnboardingSwap(pending.paymentHash)
                        }
                    } catch (e: OnboardingSwapError.NotFound) {
                        forgetOnboardingSwap(pending.paymentHash)
                    } catch (e: Exception) {
                        // Unreachable right now: keep the row and ask again on the next start.
                        Log.w("AppState", "Swap refund check deferred: ${e.javaClass.simpleName}")
                    }
                OnboardingSwapResume.Action.FORGET -> forgetOnboardingSwap(pending.paymentHash)
            }
        }
    }

    /**
     * The swap's invoice was paid: report the preimage so the LSP stops polling the provider, then
     * drop the pending row. Never blocks or fails onboarding, which LDK already completed.
     */
    private fun settleOnboardingSwap(paymentHash: String, paymentId: String?) {
        viewModelScope.launch(Dispatchers.IO) {
            val pending =
                databaseService?.loadPendingOnboardingSwap()?.takeIf {
                    it.paymentHash == paymentHash
                } ?: return@launch
            val preimage = runCatching {
                val node = nodeService.node
                val details =
                    paymentId?.let { node?.payment(it) }
                        ?: node?.listPayments()?.firstOrNull {
                            (it.kind as? PaymentKind.Bolt11)?.hash == paymentHash &&
                                it.direction == PaymentDirection.INBOUND &&
                                it.status == PaymentStatus.SUCCEEDED
                        }
                (details?.kind as? PaymentKind.Bolt11)?.preimage
            }
                .getOrNull()
            if (preimage != null) {
                runCatching { onboardingSwapService.settled(pending.paymentHash, preimage) }
                    .onFailure {
                        Log.w("AppState", "Swap settled report failed: ${it.javaClass.simpleName}")
                    }
            }
            forgetOnboardingSwap(pending.paymentHash)
        }
    }

    private fun fetchFeeRate(): Long? {
        val urls = listOf(Constants.PRIMARY_CHAIN_URL, Constants.FALLBACK_CHAIN_URL)
        for (baseUrl in urls) {
            try {
                val request = Request.Builder().url("$baseUrl/fee-estimates").build()
                val response = httpClient.newCall(request).execute()
                val body = response.body?.string() ?: continue
                val json = JSONObject(body)
                val rate = json.optDouble("6", -1.0)
                if (rate > 0) return rate.roundToLong()
            } catch (_: Exception) {
                /* try next */
            }
        }
        return null
    }

    /**
     * Blocking fee-rate lookup for pre-send UI estimates, never under 1 sat/vB. Call from
     * Dispatchers.IO. Display only: the recovery sweep reads [fetchFeeRate] and floors it itself.
     */
    fun currentFeeRateSatVb(): Long? = fetchFeeRate()?.let(ChannelOpenFee::displayRateSatVb)

    /**
     * Stops the node and restores the wallet from [mnemonic], picking the explorer the way a normal
     * start does. The app first stops sending its own close of the old channel (#456), once a step
     * of it ends, as the step's build restarts the node. LDK starts with no channel data, so the
     * LSP's close of the saved funding txid's channel is looked for on chain instead (#364). That
     * is set up first, so a start that fails still finds it on the next one. [channelMayExist] is
     * false when the LSP said there is no channel: one check then covers a close that already
     * happened.
     */
    suspend fun startRestoredNode(mnemonic: String, channelMayExist: Boolean) {
        isInitialized = true
        ensureInitialized()
        ownForceClose.clear()
        // No tick may sit in a native call while the old node stops.
        stabilityJob?.cancelAndJoin()
        heartbeatJob?.cancelAndJoin()
        nodeService.stop()
        // A restored seed is a different node: the old wallet's open and invoice are not its own.
        synchronized(channelOpenLock) { setPendingChannelOpen(null) }
        channelOpenStore.clearCancelledOpens()
        channelOpenStore.firstPaymentInvoiceAtMs = 0L
        _firstPaymentInvoiceAtMs.value = 0L
        // A restored seed is a different node: forget the old wallet's email and prompt answers.
        // Before the start, which wipes the old wallet even when it then fails.
        EmailPromptStore.get(context).reset()
        toRemoteRecovery.startAfterRestore(fundingTxid, fundingVout, repeat = channelMayExist)
        chainUrl = resolveChainUrl()
        nodeService.start(Network.BITCOIN, chainUrl, mnemonic)
        onNewNodeStarted()
    }

    private fun publishClosedChannelFunds() {
        _closedChannelFunds.value =
            ClosedChannelFunds.orRecovered(ldkFundsLeftOut, toRemoteRecovery.pendingSats)
    }

    /** Keys from the wallet seed, or from the keys_seed file of wallets made before mnemonics. */
    @Synchronized
    private fun toRemoteKeys(): ToRemoteKeys? {
        // None while the node is stopped. A restore stops it before it resets the recovery, and
        // start() saves the restored mnemonic before the node runs, so a run after the reset never
        // gets the replaced wallet's keys.
        if (!nodeService.isRunning) return null
        val words = nodeService.savedMnemonic
        val source = words ?: "keys_seed"
        toRemoteKeys?.let { if (it.first == source) return it.second }
        val keys =
            if (words != null) {
                ToRemoteKeys.fromMnemonic(words)
            } else {
                File(Constants.userDataDir(context), "keys_seed")
                    .takeIf { it.exists() }
                    ?.readBytes()
                    ?.takeIf { it.size == 64 }
                    ?.let { ToRemoteKeys.fromSeed(it) }
            } ?: return null
        toRemoteKeys = source to keys
        return keys
    }

    /** Test Blockstream connectivity; fall back to mempool.space if unreachable. */
    private suspend fun resolveChainUrl(): String {
        return withContext(Dispatchers.IO) {
            try {
                val request =
                    Request.Builder()
                        .url("${Constants.PRIMARY_CHAIN_URL}/blocks/tip/height")
                        .build()
                val response = httpClient.newCall(request).execute()
                if (response.isSuccessful) {
                    Constants.PRIMARY_CHAIN_URL
                } else {
                    AuditService.log(
                        "CHAIN_SOURCE_FALLBACK",
                        mapOf(
                            "primary" to Constants.PRIMARY_CHAIN_URL,
                            "using" to Constants.FALLBACK_CHAIN_URL,
                        ),
                    )
                    Constants.FALLBACK_CHAIN_URL
                }
            } catch (_: Exception) {
                AuditService.log(
                    "CHAIN_SOURCE_FALLBACK",
                    mapOf(
                        "primary" to Constants.PRIMARY_CHAIN_URL,
                        "using" to Constants.FALLBACK_CHAIN_URL,
                    ),
                )
                Constants.FALLBACK_CHAIN_URL
            }
        }
    }

    fun ensureLSPConnected() {
        val node = nodeService.node ?: return
        nodeService.refreshChannels()
        val allUsable =
            nodeService.channels.isNotEmpty() && nodeService.channels.all { it.isUsable }
        if (allUsable) return
        try {
            node.connect(
                LspPreferencesManager.getLspPubkey(context),
                LspPreferencesManager.getLspAddress(context),
                true,
            )
        } catch (e: Exception) {
            AuditService.log("LSP_CONNECT_FAILED", mapOf("error" to (e.message ?: "")))
        }
    }

    fun setOnchainReceiveAddress(address: String?) {
        val normalized = address?.let { QRCodeUtils.normalizeAddress(it) }
        val oldAddress = _onchainReceiveAddress.value
        _onchainReceiveAddress.value = normalized
        val editor =
            context.getSharedPreferences(BalanceCacheKey.PREFS_NAME, Context.MODE_PRIVATE).edit()
        if (normalized == null) {
            editor.remove(BalanceCacheKey.RECEIVE_ADDRESS)
        } else {
            editor.putString(BalanceCacheKey.RECEIVE_ADDRESS, normalized)
        }
        editor.apply()

        if (!oldAddress.isNullOrBlank() && oldAddress != normalized) {
            mempoolWebSocketService.untrackAddress(oldAddress)
        }

        if (!normalized.isNullOrBlank() && oldAddress != normalized) {
            // New receive request: drop stale txid from previous address/session.
            setLastReceiveTxid(null, null)
        }

        if (normalized == null) {
            return
        }

        mempoolWebSocketService.trackAddress(normalized)

        // Start polling for this address to be hit
        viewModelScope.launch {
            val esploraUrl = com.stablechannels.app.util.Constants.PRIMARY_CHAIN_URL
            val resolved =
                com.stablechannels.app.services.OnchainTxidResolver.resolve(normalized, esploraUrl)
            if (resolved != null) {
                setLastReceiveTxid(resolved.txid, normalized)
                databaseService?.reconcileResolvedReceiveTxid(
                    resolved.txid,
                    normalized,
                    resolved.sats * 1000,
                )
            }
        }
    }

    fun prepareChannelCloseTracking(userChannelId: String) {
        setLastCloseTxid(null)
        val liveChannel =
            nodeService.channels.firstOrNull {
                it.userChannelId == userChannelId || it.isChannelReady
            }
        val liveTxid = liveChannel?.fundingTxo?.txid

        if (!liveTxid.isNullOrBlank()) {
            fundingTxid = liveTxid
            fundingVout = liveChannel.fundingTxo?.vout?.toInt()
            trackedClosingFundingTxid = liveTxid
            mempoolWebSocketService.trackTx(liveTxid)
            context
                .getSharedPreferences("balance_cache", Context.MODE_PRIVATE)
                .edit()
                .putString("closing_funding_txid", liveTxid)
                .apply()
        }
    }

    private fun handleWebSocketTransactionDetected(event: WebSocketEvent) {
        val db = databaseService ?: return

        when (event) {
            is WebSocketEvent.Receive -> {
                // Fires only for our own tracked receive address, so unlike the balance-delta
                // fallback it can't be confused with a splice/close's own movement — safe to
                // record regardless of splice/close state (fixes deposits being dropped, #316).
                // A splice-out self-send shares this same txid; that overlap is reconciled by
                // assignPendingSpliceTxid() rather than suppressed here, since address alone
                // can't tell a self-send apart from a genuine external deposit reusing it.
                if (event.amountSats < 1000) {
                    return
                }

                val price = priceService.currentPrice.value
                val amountUsd =
                    if (price > 0) {
                        (event.amountSats.toDouble() / Constants.SATS_IN_BTC) * price
                    } else {
                        null
                    }

                val paymentId = "onchain_receive_${event.txid}"
                val rowId =
                    db.recordWebSocketReceive(
                        paymentId = paymentId,
                        amountMsat = event.amountSats * 1000,
                        amountUSD = amountUsd,
                        btcPrice = price.takeIf { it > 0 },
                        txid = event.txid,
                        address = event.target,
                    )

                if (rowId != -1L) {
                    setLastReceiveTxid(event.txid, event.target)
                    clearOnchainDepositStatusIfNeeded()
                    triggerPaymentFlash()
                    AuditService.log(
                        "WEBSOCKET_INSTANT_PAYMENT_RECORDED",
                        mapOf("txid" to event.txid, "sats" to event.amountSats),
                    )
                }
            }

            is WebSocketEvent.Removed -> {
                try {
                    db.failPaymentByTxid(event.txid)
                    AuditService.log(
                        "WEBSOCKET_RBF_FAILED_PAYMENT",
                        mapOf("target" to event.target, "txid" to event.txid),
                    )
                } catch (e: Exception) {
                    AuditService.log(
                        "WEBSOCKET_RBF_FAIL_FAILED",
                        mapOf("txid" to event.txid, "error" to (e.message ?: "")),
                    )
                }
            }

            is WebSocketEvent.TrackedOutspend -> {
                if (!isChannelClosing) {
                    return
                }

                val expectedFundingTxid =
                    trackedClosingFundingTxid
                        ?: fundingTxid
                        ?: context
                            .getSharedPreferences("balance_cache", Context.MODE_PRIVATE)
                            .getString("closing_funding_txid", null)

                if (
                    !expectedFundingTxid.isNullOrBlank() && expectedFundingTxid != event.trackedTxid
                ) {
                    return
                }

                val closeId = pendingClosePaymentId ?: db.getPendingChannelClosePaymentId()
                if (!closeId.isNullOrBlank()) {
                    db.updatePaymentTxid(closeId, event.spendingTxid)
                    setLastCloseTxid(event.spendingTxid)
                }

                mempoolWebSocketService.untrackTx(event.trackedTxid)
                trackedClosingFundingTxid = null
            }
        }
    }

    fun refreshBalances() {
        nodeService.refreshChannels()
        val balances = nodeService.balances() ?: return
        val rawOnchain = balances.totalOnchainBalanceSats.toLong()
        val rawSpendable = balances.spendableOnchainBalanceSats.toLong()
        val hasReady = nodeService.channels.any { it.isChannelReady }

        // Reconcile database channels: LDK is the source of truth for channel existence.
        // Stale database rows from closed channels can cause incorrect aggregate Stable USD
        // balances.
        val liveUserChannelIds = nodeService.channels.map { it.userChannelId }
        val liveChannelIds = nodeService.channels.map { it.channelId }
        try {
            databaseService?.reconcileChannels(liveUserChannelIds, liveChannelIds)
        } catch (e: Exception) {
            AuditService.log(
                "DB_RECONCILE_FAILED",
                mapOf("error" to (e.message ?: "Unknown error")),
            )
        }

        if (nodeService.channels.isEmpty() && _stableChannel.value.userChannelId.isNotEmpty()) {
            val closingReceiverSats = _stableChannel.value.stableReceiverBTC.sats
            _stableChannel.value = StableChannel.defaultWithLsp(context)
            _hasAuthoritativeBacking.value = true
            BalanceLaunchCache.clear(
                    context
                        .getSharedPreferences(
                            BalanceCacheKey.PREFS_NAME,
                            android.content.Context.MODE_PRIVATE,
                        )
                        .edit()
                        .putLong("closing_receiver_sats", closingReceiverSats)
                )
                .apply()
        }

        // Resolve pending outbound deduction against raw wallet observation
        val effectivePending =
            synchronized(pendingLock) {
                // Wallet-incorporation predicate: once LDK tracks the txid (pending or succeeded),
                // the wallet's raw balance already reflects the spend. Any positive balance delta
                // is a genuine incoming deposit, not a masked deduction. This fixes the
                // relaunch+deposit
                // scenario where the old "succeeded-only" check left funds stuck until 6
                // confirmations.
                // Invariant note: ldk-node creates Onchain payment rows strictly from wallet events
                // (TxUnconfirmed/TxConfirmed) diffing the wallet's tx graph, ensuring raw balances
                // already incorporate the spend when PENDING is reached.
                val paymentStatusMap by lazy {
                    val map = mutableMapOf<String, PaymentStatus>()
                    nodeService.node?.listPayments()?.forEach { p ->
                        val kind = p.kind
                        if (kind is PaymentKind.Onchain) {
                            map[kind.txid] = p.status
                        }
                    }
                    map
                }
                val incorporatedPredicate: (String) -> Boolean = { tid ->
                    val status = paymentStatusMap[tid]
                    status == PaymentStatus.SUCCEEDED || status == PaymentStatus.PENDING
                }
                val failedPredicate: (String) -> Boolean = { tid ->
                    paymentStatusMap[tid] == PaymentStatus.FAILED
                }
                pendingOutboundSend =
                    resolvePendingOutboundSend(
                        rawOnchain = rawOnchain,
                        pending = pendingOutboundSend,
                        isTxIncorporated = incorporatedPredicate,
                        isTxFailed = failedPredicate,
                    )
                pendingOutboundSend
            }
        reconcileChannelOpen()
        // An open that was cancelled before its funding reached the network holds nothing, and
        // neither does one whose funding has not reached it. Read after the reconcile, which is
        // where an open becomes either.
        val cancelledOpenIds = cancelledOpenChannelIds()
        val lightning =
            (balances.totalLightningBalanceSats.toLong() -
                    ClosedChannelFunds.neverFundedSats(
                        balances.lightningBalances,
                        cancelledOpenIds + unseenOpenChannelIds(),
                    ))
                .coerceAtLeast(0L)
        // The coins went into the channel; until the wallet syncs it would show them twice.
        val (onchain, spendable) =
            if (channelOpenHoldsOnchain) 0L to 0L
            else calculateEffectiveBalances(rawOnchain, rawSpendable, effectivePending)

        // Sync fundingTxid directly from the LDK node's channel details
        // to gracefully handle out-of-band splices (e.g. LSP-initiated)
        val channel = nodeService.channels.firstOrNull()
        if (channel != null) {
            val txo = channel.fundingTxo
            if (txo != null) {
                val currentTxid = txo.txid
                if (currentTxid != fundingTxid) {
                    fundingTxid = currentTxid
                }
                // Backfill independently of the txid check above: an existing wallet upgrading
                // to this fix already has fundingTxid cached but never had fundingVout, so its
                // txid never "changes" and the vout would otherwise stay null forever, forcing
                // CloseTxidResolver's callers to fall back to an unproven vout=0 guess (#264).
                val liveVout = txo.vout.toInt()
                if (fundingVout != liveVout) {
                    fundingVout = liveVout
                }
            }
            // Derive the authoritative counterparty from the live channel. For an open channel
            // this is the ground truth — it defends against sc.counterparty drifting from the
            // node the channel is actually with (the channels table doesn't persist the
            // counterparty pubkey, so a relaunch would otherwise fall back to the LSP-pref
            // default and could target the wrong node for trades/keysends).
            val liveCounterparty = channel.counterpartyNodeId
            if (
                liveCounterparty.isNotEmpty() &&
                    _stableChannel.value.counterparty != liveCounterparty
            ) {
                _stableChannel.update { it.copy(counterparty = liveCounterparty) }
            }
        }
        // Not in total_onchain_balance_sats yet. A broadcast sweep is, once the wallet syncs.
        val sweepSats =
            ClosedChannelFunds.unbroadcastSweepSats(balances.pendingBalancesFromChannelClosures)
        _pendingSweepBalanceSats.value = sweepSats

        _lightningBalanceSats.value = lightning
        _onchainBalanceSats.value = onchain
        _hasReadyChannel.value = hasReady
        _canMoveToChannel.value =
            nodeService.channels.any { isMoveTarget(it.isChannelReady, it.confirmations) }
        _spendableOnchainSats.value = spendable
        // Only a wallet that could open an account from this balance is asked.
        _newestDepositConfirmations.value =
            if (
                onchain > 0L && nodeService.channels.isEmpty() && _pendingChannelOpen.value == null
            ) {
                readNewestDepositConfirmations()
            } else {
                null
            }
        ldkClosedChannelFunds =
            ClosedChannelFunds.from(
                lightningBalances = balances.lightningBalances,
                pendingSweeps = balances.pendingBalancesFromChannelClosures,
                openChannelIds = nodeService.channels.map { it.channelId }.toSet(),
                coopClosedChannelIds =
                    coopClosedChannels.getStringSet(COOP_CLOSED_IDS, null).orEmpty() +
                        cancelledOpenIds,
                currentHeight = nodeService.node?.status()?.currentBestBlock?.height?.toInt() ?: 0,
            )
        // Funds of a channel LDK no longer knows, found on chain (#364).
        if (
            toRemoteRecovery.onRefresh(
                savedFundingTxid = fundingTxid,
                savedFundingVout = fundingVout,
                ldkHasChannels = nodeService.channels.isNotEmpty(),
                ldkHandlesClose =
                    ClosedChannelFunds.ldkHandlesClose(
                        ldkClosedChannelFunds,
                        balances.pendingBalancesFromChannelClosures,
                    ),
            )
        ) {
            viewModelScope.launch(Dispatchers.IO) {
                toRemoteRecovery.run(
                    keys = ::toRemoteKeys,
                    destination = { runCatching { nodeService.newOnchainAddress() }.getOrNull() },
                    feeRateSatVb = ::fetchFeeRate,
                )
                publishClosedChannelFunds()
            }
        }
        if (ownForceClose.isDue) viewModelScope.launch(Dispatchers.IO) { runOwnForceClose() }

        // lastCloseTxid labels the Home card "Channel closing..." until the close's own funds
        // confirm. Check this close's confirmations specifically, not aggregate spendable
        // balance (other unrelated funds could already be spendable), or a later deposit could
        // inherit a stale label for up to 7 days (#316).
        val closeTxid = lastCloseTxid.value
        if (closeTxid != null && !isChannelClosing && pendingClosePaymentId == null) {
            val closeConfirmations = databaseService?.getConfirmationsForCloseTxid(closeTxid)
            if (
                shouldClearLastCloseTxid(
                    closeConfirmations,
                    requiredConfirmationsForType("channel_close"),
                )
            ) {
                setLastCloseTxid(null)
            }
        }

        // Clear closing flag once lightning balance fully resolves, or if a new channel is opened
        // Don't clear pendingClosePaymentId here — let detectOnchainDeposit()
        // handle it when the on-chain funds arrive
        if (isChannelClosing && lightning == 0L) {
            isChannelClosing = false
        }

        val channelState =
            ChannelState(
                hasReady = hasReady,
                hasAnyChannel = nodeService.channels.isNotEmpty(),
                isChannelClosing = isChannelClosing,
                isOpeningChannel = channelOpenCountsOneSide,
                isSweeping = isSweeping,
            )
        _totalBalanceSats.value =
            calculateTotalBalance(
                lightning = lightning,
                onchain = onchain,
                pendingSweep = sweepSats,
                channelState = channelState,
            )
        ldkFundsLeftOut = closedChannelFundsLeftOut(ldkClosedChannelFunds, lightning, channelState)
        publishClosedChannelFunds()

        // Cache for instant display on next launch
        val editor =
            context
                .getSharedPreferences(BalanceCacheKey.PREFS_NAME, Context.MODE_PRIVATE)
                .edit()
                .putLong(BalanceCacheKey.LIGHTNING, lightning)
                .putLong(BalanceCacheKey.ONCHAIN, onchain)
                .putLong(BalanceCacheKey.SPENDABLE, spendable)
                .putBoolean(BalanceCacheKey.HAS_READY_CHANNEL, hasReady)
        persistPendingOutboundSend(editor, pendingOutboundSend)
        editor.apply()
    }

    /** Wakes screens that list pending rows (Home, History) right after a payment row is saved. */
    fun notifyPaymentRecorded() {
        _confirmationUpdateEpoch.update { it + 1 }
    }

    fun onchainSendBroadcasted(amountSats: Long, isSendAll: Boolean, txid: String? = null) {
        val currentOnchain = _onchainBalanceSats.value
        val currentSpendable = _spendableOnchainSats.value

        val newOnchain = if (isSendAll) 0L else (currentOnchain - amountSats).coerceAtLeast(0L)
        val newSpendable = if (isSendAll) 0L else (currentSpendable - amountSats).coerceAtLeast(0L)

        val gen =
            synchronized(pendingLock) {
                pendingOutboundSend =
                    recordBroadcast(
                        currentPending = pendingOutboundSend,
                        amountSats = amountSats,
                        isSendAll = isSendAll,
                        currentOnchain = currentOnchain,
                        txid = txid,
                    )
                ++sendGeneration
            }

        _onchainBalanceSats.value = newOnchain
        _spendableOnchainSats.value = newSpendable

        val lightning = _lightningBalanceSats.value
        val hasReady = _hasReadyChannel.value
        val hasAnyChannel = nodeService.channels.isNotEmpty()
        _totalBalanceSats.value =
            calculateTotalBalance(
                lightning = lightning,
                onchain = newOnchain,
                hasReady = hasReady,
                isChannelClosing = isChannelClosing,
                isSweeping = isSweeping,
                pendingSweep = _pendingSweepBalanceSats.value,
                isOpeningChannel = channelOpenCountsOneSide,
                hasAnyChannel = hasAnyChannel,
            )

        val editor =
            context
                .getSharedPreferences(BalanceCacheKey.PREFS_NAME, Context.MODE_PRIVATE)
                .edit()
                .putLong(BalanceCacheKey.ONCHAIN, newOnchain)
                .putLong(BalanceCacheKey.SPENDABLE, newSpendable)
        persistPendingOutboundSend(editor, pendingOutboundSend)
        if (!hasReady && !hasAnyChannel) {
            editor.putLong(BalanceCacheKey.LIGHTNING, 0L)
        }
        editor.apply()

        viewModelScope.launch(Dispatchers.IO) {
            var syncSuccess = false
            for (attempt in 0..2) {
                try {
                    nodeService.syncWallets()
                    syncSuccess = true
                    break
                } catch (_: Exception) {
                    delay(500L * (attempt + 1))
                }
            }
            withContext(Dispatchers.Main) {
                if (shouldClearPendingOnSyncCompletion(gen, sendGeneration, syncSuccess)) {
                    synchronized(pendingLock) {
                        if (gen == sendGeneration) {
                            pendingOutboundSend = PendingOutboundSend()
                        }
                    }
                }
                refreshBalances()
            }
        }
    }

    fun updateStableBalances() {
        val price = priceService.currentPrice.value
        _stableChannel.update { oldSc ->
            val sc =
                StabilityService.updateBalances(
                    oldSc,
                    nodeService.channels,
                    _onchainBalanceSats.value,
                    price,
                )

            if (sc.userChannelId.isNotEmpty() && sc.userChannelId != oldSc.userChannelId) {
                _hasAuthoritativeBacking.value = true
                val dbRow = databaseService?.loadChannel(sc.userChannelId)
                if (dbRow != null) {
                    val updatedSc =
                        sc.copy(
                            expectedUSD = com.stablechannels.app.models.USD(dbRow.expectedUSD),
                            backingSats = dbRow.backingSats,
                            note = dbRow.note ?: "",
                            stableReceiverBTC =
                                com.stablechannels.app.models.Bitcoin(dbRow.receiverSats),
                        )
                    StabilityService.recomputeNative(updatedSc)
                    updatedSc
                } else {
                    val updatedSc =
                        sc.copy(
                            expectedUSD = com.stablechannels.app.models.USD(0.0),
                            backingSats = 0L,
                            note = "",
                        )
                    StabilityService.recomputeNative(updatedSc)
                    updatedSc
                }
            } else {
                sc
            }
        }
    }

    private fun currentChannelFundingTxidMatches(txid: String): Boolean {
        nodeService.refreshChannels()
        return nodeService.channels.any { channel ->
            channel.isChannelReady && channel.fundingTxo?.txid == txid
        }
    }

    fun saveChannelToDB(preserveBacking: Boolean = false) {
        synchronized(booksLock) { saveChannelToDBLocked(preserveBacking) }
    }

    private fun saveChannelToDBLocked(preserveBacking: Boolean) {
        val sc = _stableChannel.value
        if (sc.userChannelId.isEmpty()) return
        // A first save (ChannelPending never writes a row) has no backing to preserve, so insert
        // the full record.
        if (preserveBacking && databaseService?.loadChannel(sc.userChannelId) != null) {
            databaseService?.saveChannelPreservingBacking(
                sc.channelId,
                sc.userChannelId,
                sc.expectedUSD.amount,
                sc.note,
                receiverSats = sc.stableReceiverBTC.sats,
                latestPrice = sc.latestPrice,
            )
        } else {
            databaseService?.saveChannel(
                sc.channelId,
                sc.userChannelId,
                sc.expectedUSD.amount,
                sc.backingSats,
                sc.note,
                receiverSats = sc.stableReceiverBTC.sats,
                latestPrice = sc.latestPrice,
            )
        }
        cacheBalanceForLaunch()
    }

    /**
     * Cache in SharedPreferences so the UI has correct state on next launch, before the database is
     * open. Must be called any time _stableChannel's expectedUSD changes and is considered durable
     * — including paths that update the DB directly (e.g. reconcileOutgoingBacking()) without going
     * through saveChannelToDB().
     */
    private fun cacheBalanceForLaunch() {
        val sc = _stableChannel.value
        _hasAuthoritativeBacking.value = true
        BalanceLaunchCache.save(
                editor =
                    context
                        .getSharedPreferences(BalanceCacheKey.PREFS_NAME, Context.MODE_PRIVATE)
                        .edit(),
                channelId = sc.channelId,
                userChannelId = sc.userChannelId,
                expectedUsd = sc.expectedUSD.amount,
                backingSats = sc.backingSats,
            )
            .apply()
    }

    /**
     * Called when the UI returns to the foreground. Reloads channel state from the DB so backing
     * increments committed by StabilityProcessingService while this process was cached are picked
     * up before any save can clobber them. Cheap and safe to call repeatedly.
     */
    /**
     * Tell the user about an order that was refused while they were away.
     *
     * A rejection delivered while the app is backgrounded is verified and committed by the event
     * handler, but the only place it is ever shown is the trade sheet's result step and a status
     * message set in that same moment — both live in process memory. The relaunch that follows is a
     * cold start, so both are gone and the refusal is silent: the balance simply never moved.
     * Resurface the most recent failure once, in the status capsule, so a rejection is never lost
     * just because the app was not in the foreground when it arrived.
     *
     * Once per outcome (a seen-marker keyed on its payment id) and only while the capsule is free,
     * so it can never displace a live message or reappear on every launch.
     */
    private fun surfaceUnseenTradeFailure() {
        val db = databaseService ?: return
        val failure =
            try {
                db.mostRecentTradeFailure(Constants.TRADE_FAILURE_RESURFACE_WINDOW_SECS)
            } catch (e: Exception) {
                Log.w("AppState", "Could not read the last trade failure: ${e.message}")
                null
            } ?: return
        val prefs = context.getSharedPreferences(BalanceCacheKey.PREFS_NAME, Context.MODE_PRIVATE)
        val lastShown = prefs.getString(BalanceCacheKey.LAST_SHOWN_TRADE_FAILURE, null)
        // Mark it seen only once it is actually on screen. start() is re-invocable (ErrorView's
        // retry button), and by then the capsule may hold a live message — recording the failure
        // as shown there would swallow it for good, since the marker is keyed on the payment id.
        if (
            !TradeFailureNotice.shouldShow(
                failure.paymentId,
                lastShown,
                _statusMessage.value.isNotEmpty(),
            )
        )
            return
        _statusMessage.value = failure.outcome.message
        markTradeFailureSeen(failure.paymentId)
        AuditService.log(
            "TRADE_FAILURE_RESURFACED",
            mapOf(
                "payment_id" to failure.paymentId,
                "resolved_at" to failure.resolvedAt,
            ),
        )
    }

    private fun markTradeFailureSeen(paymentId: String) {
        context
            .getSharedPreferences(BalanceCacheKey.PREFS_NAME, Context.MODE_PRIVATE)
            .edit()
            .putString(BalanceCacheKey.LAST_SHOWN_TRADE_FAILURE, paymentId)
            .apply()
    }

    fun onForegroundResume() {
        loadChannelFromDB()
    }

    /**
     * Heal books that claim more backing than the channel holds.
     *
     * backing > the live receiver balance cannot happen in normal operation: the backing is a slice
     * of that balance. It means a withdrawal moved sats out without its stable-books deduction —
     * the #311 splice race, which stranded wallets that cannot recover any other way (the payment
     * row is already 'completed', so no confirmation or resume path revisits it, and on Android the
     * LSP's corrective sync never applies). Deduct the excess once, at the current accounting
     * price, and pin backing to the live balance.
     *
     * Runs at cold start and from the stability check, only with no outgoing payment in flight: an
     * outgoing HTLC lowers the receiver balance for as long as it is pending and would read as an
     * overflow.
     */
    private fun repairBooksAboveLiveBalance() {
        val db = databaseService ?: return
        val sc = _stableChannel.value
        if (sc.userChannelId.isEmpty()) return
        val receiverSats = sc.stableReceiverBTC.sats
        // A zero balance is a legitimate repair case (a full splice-out closes the position), but
        // it is only meaningful against a live channel — without one the figure is not
        // authoritative and there is nothing to reconcile against.
        if (receiverSats < 0L || !_hasReadyChannel.value) return
        if (isChannelClosing || isSweeping || pendingSplice != null) return
        if (
            try {
                db.hasPendingSplice()
            } catch (_: Exception) {
                true
            }
        )
            return
        // A splice the LSP is making changes the channel under the books; repair once it locks.
        if (
            try {
                db.hasPendingLspSplice()
            } catch (_: Exception) {
                true
            }
        )
            return
        // A stability send whose backing debit has not been recorded yet looks exactly like an
        // overflow. clampBackingToLiveReceiver() re-checks this inside its transaction; this is
        // the cheap early out.
        if (
            try {
                db.loadPendingSend() != null
            } catch (_: Exception) {
                true
            }
        )
            return
        // Only an outgoing payment in flight lowers the balance for a while. An incoming one,
        // such as an unpaid invoice, stays pending with nothing taken from the balance.
        val inFlight =
            try {
                nodeService.node?.listPayments()?.any {
                    it.status == PaymentStatus.PENDING && it.direction == PaymentDirection.OUTBOUND
                } ?: true
            } catch (e: Exception) {
                true
            }
        if (inFlight) return
        val price = priceService.currentAccountingPrice()
        if (price <= 0.0) return
        val result =
            try {
                synchronized(booksLock) {
                    val clamped =
                        db.clampBackingToLiveReceiver(sc.userChannelId, receiverSats, price)
                    if (clamped != null) {
                        publishBooksFromDB(recomputeNative = true)
                        cacheBalanceForLaunch()
                    }
                    clamped
                }
            } catch (e: Exception) {
                Log.w("AppState", "Books repair failed: ${e.message}")
                AuditService.log("BOOKS_REPAIR_FAILED", mapOf("error" to (e.message ?: "")))
                return
            } ?: return
        AuditService.log(
            "BOOKS_REPAIRED_ABOVE_LIVE_BALANCE",
            mapOf(
                "user_channel_id" to sc.userChannelId,
                "overflow_sats" to result.overflowSats,
                "usd_deducted" to result.usdDeducted,
                "old_expected_usd" to result.oldExpectedUSD,
                "new_expected_usd" to result.newExpectedUSD,
                "backing_sats" to result.newBackingSats,
                "btc_price" to price,
            ),
        )
        // The repair prices what left at today's price; the LSP books it at its own. Payments to
        // it wait for its books, as after a deferred send (a send whose success a background run
        // handled has no mark of its own).
        try {
            db.markAwaitingLspBooks(
                "repair:${sc.userChannelId}:${System.currentTimeMillis() / 1000}",
                sc.userChannelId,
            )
        } catch (e: Exception) {
            AuditService.log("LSP_BOOKS_WAIT_MARK_FAILED", mapOf("error" to (e.message ?: "")))
        }
    }

    /**
     * Republish expectedUSD/backingSats from the channel row — the single source of truth for the
     * stable books — never from an earlier in-memory snapshot or a transaction's return value. Must
     * be called inside synchronized(booksLock), immediately after the transaction that changed the
     * row, so no other path can commit-and-publish in between. [recomputeNative] is only safe when
     * the in-memory receiver balance is already live.
     */
    private fun publishBooksFromDB(
        lastStabilityPayment: Long? = null,
        recomputeNative: Boolean = false,
    ) {
        val ucid = _stableChannel.value.userChannelId
        if (ucid.isEmpty()) return
        val record = databaseService?.loadChannel(ucid) ?: return
        _stableChannel.update {
            it.copy(
                    expectedUSD = USD(record.expectedUSD),
                    backingSats = record.backingSats,
                    lastStabilityPayment = lastStabilityPayment ?: it.lastStabilityPayment,
                )
                .also { c -> if (recomputeNative) StabilityService.recomputeNative(c) }
        }
        cacheBalanceForLaunch()
    }

    private fun loadChannelFromDB() {
        synchronized(booksLock) { loadChannelFromDBLocked() }
    }

    private fun loadChannelFromDBLocked() {
        val sc = _stableChannel.value
        if (sc.userChannelId.isEmpty()) return
        val record = databaseService?.loadChannel(sc.userChannelId) ?: return
        val updated =
            sc.copy(
                channelId = record.channelId,
                userChannelId = record.userChannelId,
                expectedUSD = USD(record.expectedUSD),
                backingSats = record.backingSats,
                note = record.note,
            )
        if (record.receiverSats > 0) {
            updated.stableReceiverBTC = Bitcoin(record.receiverSats)
            updated.stableReceiverUSD =
                if (record.latestPrice > 0) {
                    USD.fromBitcoin(Bitcoin(record.receiverSats), record.latestPrice)
                } else USD.ZERO
            StabilityService.recomputeNative(updated)
        }
        if (record.latestPrice > 0) {
            updated.latestPrice = record.latestPrice
            priceService.seedPrice(record.latestPrice)
        }
        _stableChannel.value = updated
        cacheBalanceForLaunch()
    }

    fun recordCurrentPrice() {
        val price = priceService.currentPrice.value
        if (price > 0) {
            databaseService?.recordPrice(price, "median")
        }
    }

    private suspend fun backfillHourlyPrices() {
        val db = databaseService ?: return
        if (!isBackfillingHourly.compareAndSet(false, true)) return
        try {
            val thirtyDaysAgo = System.currentTimeMillis() / 1000 - 30 * 24 * 3600
            val oldest = db.getOldestPriceHistoryTimestamp()
            val since =
                if (oldest != null && oldest < thirtyDaysAgo) {
                    db.getLatestPriceHistoryTimestamp() ?: thirtyDaysAgo
                } else {
                    thirtyDaysAgo
                }
            for (attempt in 1..3) {
                val candles = priceChartService.fetchKrakenHourlyOHLC(since)
                if (candles == null) {
                    if (attempt < 3) kotlinx.coroutines.delay(attempt * 1000L)
                    continue
                }
                if (candles.isNotEmpty()) {
                    val count = db.backfillHourlyPrices(candles)
                    if (count > 0) {
                        AuditService.log("CHART_BACKFILL", mapOf("points" to count))
                        cachedChartHourly = db.getPriceHistory(24 * 30)
                        _chartUpdateTrigger.value = System.currentTimeMillis()
                    }
                }
                break
            }
        } finally {
            isBackfillingHourly.set(false)
        }
    }

    private suspend fun backfillDailyPrices() {
        val db = databaseService ?: return
        if (!isBackfillingDaily.compareAndSet(false, true)) return
        try {
            val sevenTwentyDaysAgo = System.currentTimeMillis() / 1000 - 720 * 24 * 3600
            val latest = db.getLatestDailyPriceDate()
            val fmt =
                java.text.SimpleDateFormat("yyyy-MM-dd", java.util.Locale.US).apply {
                    timeZone = java.util.TimeZone.getTimeZone("UTC")
                }
            val since =
                if (latest != null) {
                    val date =
                        try {
                            fmt.parse(latest)
                        } catch (_: Exception) {
                            null
                        }
                    if (date != null) maxOf(date.time / 1000 - 86400, sevenTwentyDaysAgo)
                    else sevenTwentyDaysAgo
                } else {
                    sevenTwentyDaysAgo
                }
            for (attempt in 1..3) {
                val candles = priceChartService.fetchKrakenDailyOHLC(since)
                if (candles == null) {
                    if (attempt < 3) kotlinx.coroutines.delay(attempt * 1000L)
                    continue
                }
                if (candles.isNotEmpty()) {
                    val count = db.backfillDailyPrices(candles)
                    if (count > 0) {
                        AuditService.log("CHART_DAILY_BACKFILL", mapOf("points" to count))
                    }
                    val dailyPrices = db.getDailyPrices(99999)
                    val daily =
                        dailyPrices
                            .mapNotNull { d ->
                                val date =
                                    try {
                                        fmt.parse(d.date)
                                    } catch (_: Exception) {
                                        null
                                    } ?: return@mapNotNull null
                                val ts = date.time / 1000
                                com.stablechannels.app.models.PriceRecord(
                                    id = ts,
                                    price = d.close,
                                    source = "daily",
                                    timestamp = ts,
                                )
                            }
                            .sortedBy { it.timestamp }
                    cachedChartDaily = daily
                    _chartUpdateTrigger.value = System.currentTimeMillis()
                }
                break
            }
        } finally {
            isBackfillingDaily.set(false)
        }
    }

    private fun backgroundServiceOwnsLdk(): Boolean =
        StabilityProcessingService.isRunning ||
            LdkNodeOwner.isOwnedBy(LdkNodeOwner.STABILITY_SERVICE)

    private fun waitForBackgroundService(): Boolean {
        if (!backgroundServiceOwnsLdk()) return true
        Log.d("AppState", "Waiting for background stability service to finish...")
        val deadline = System.currentTimeMillis() + 30_000
        while (backgroundServiceOwnsLdk() && System.currentTimeMillis() < deadline) {
            Thread.sleep(500)
        }
        if (backgroundServiceOwnsLdk()) {
            val owner = LdkNodeOwner.currentOwner() ?: "background service"
            Log.w(
                "AppState",
                "Background service still owns LDK after 30s (owner=$owner); skipping node start",
            )
            _statusMessage.value = "Finishing background sync..."
            FCMService.flagPendingPayment(context)
            return false
        }
        return true
    }

    private fun scheduleNodeStartRetry() {
        if (nodeStartRetryJob?.isActive == true) return
        val delayMs = min((2.0.pow(nodeStartRetryAttempts.toDouble()) * 1000.0).toLong(), 60_000L)
        nodeStartRetryAttempts = min(nodeStartRetryAttempts + 1, 6)
        nodeStartRetryJob =
            viewModelScope.launch(Dispatchers.IO) {
                delay(delayMs)
                while (isActive && backgroundServiceOwnsLdk()) {
                    delay(1_000)
                }
                if (!isActive || nodeService.isRunning) return@launch
                // Re-check primary/fallback health so a retry doesn't keep hammering the same
                // degraded esplora endpoint that just failed the fee-rate/chain-sync fetch.
                chainUrl = resolveChainUrl()
                Log.d(
                    "AppState",
                    "Retrying node start after LDK owner released (chainUrl=$chainUrl)",
                )
                _statusMessage.value = "Syncing wallet..."
                restartNodeFromForeground()
            }
    }

    private fun resetNodeStartRetryState() {
        nodeStartRetryAttempts = 0
    }

    private fun reregisterPushTokenIfNeeded() {
        val nodeId = nodeService.nodeId
        if (nodeId.isEmpty()) return

        FCMService.saveNodeId(context, nodeId)

        try {
            FirebaseMessaging.getInstance().token.addOnSuccessListener { token ->
                FCMService.saveToken(context, token)
                viewModelScope.launch(Dispatchers.IO) {
                    FCMService.registerTokenWithLSP(token, nodeId)
                }
            }
        } catch (_: Exception) {
            // Firebase not configured — push notifications disabled
        }
    }

    private fun processPendingPushPayment() {
        if (!FCMService.hasPendingPayment(context)) return
        Log.d("AppState", "Processing pending push payment")
        FCMService.clearPendingPayment(context)
        try {
            nodeService.node?.connect(
                LspPreferencesManager.getLspPubkey(context),
                LspPreferencesManager.getLspAddress(context),
                true,
            )
        } catch (e: Exception) {
            Log.w("AppState", "LSP connect failed in processPendingPushPayment: ${e.message}")
            AuditService.log("LSP_CONNECT_FAILED", mapOf("error" to (e.message ?: "")))
        }
        refreshBalances()
        updateStableBalances()
        runStabilityCheck()
    }
}
