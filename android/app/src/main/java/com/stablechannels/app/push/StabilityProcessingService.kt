package com.stablechannels.app.push

import android.app.Service
import android.content.ContentValues
import android.content.Intent
import android.database.sqlite.SQLiteDatabase
import android.os.IBinder
import android.util.Log
import androidx.core.app.NotificationCompat
import com.stablechannels.app.R
import com.stablechannels.app.StableChannelsApp
import com.stablechannels.app.services.AuditService
import com.stablechannels.app.services.ChannelValue
import com.stablechannels.app.services.DatabaseService
import com.stablechannels.app.services.KeysendPreimage
import com.stablechannels.app.services.LdkNodeOwner
import com.stablechannels.app.services.LightningPaymentRecovery
import com.stablechannels.app.services.PaymentFailureRecorder
import com.stablechannels.app.services.PendingStabilitySend
import com.stablechannels.app.services.PendingStabilitySendRecovery
import com.stablechannels.app.services.SignedSettlementValidation
import com.stablechannels.app.services.SpliceEventRecorder
import com.stablechannels.app.services.StabilityPaymentProtocol
import com.stablechannels.app.services.StabilityService
import com.stablechannels.app.services.TradeControlApplyStatus
import com.stablechannels.app.services.TradeControlMessage
import com.stablechannels.app.services.TradeProtocol
import com.stablechannels.app.services.UnconfirmedStabilitySend
import com.stablechannels.app.services.channelValue
import com.stablechannels.app.services.lspFunding
import com.stablechannels.app.util.Constants
import com.stablechannels.app.util.LspPreferencesManager
import com.stablechannels.app.util.NamedPrice
import com.stablechannels.app.util.PriceFeedConfig
import com.stablechannels.app.util.PriceOracle
import com.stablechannels.app.util.PriceOracleAnchorStore
import com.stablechannels.app.util.PriceOracleException
import com.stablechannels.app.util.StabilityFreshness
import java.io.File
import java.util.concurrent.TimeUnit
import kotlin.math.abs
import kotlinx.coroutines.TimeoutCancellationException
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import okhttp3.OkHttpClient
import okhttp3.Request
import org.json.JSONArray
import org.json.JSONObject
import org.json.JSONTokener
import org.lightningdevkit.ldknode.*

class StabilityProcessingService : Service() {

    private enum class InsertResult {
        INSERTED,
        DUPLICATE,
        MISSING_CHANNEL,
        FAILED,
    }

    /**
     * Thrown when a stability payment DB write fails permanently; the polling catch re-throws this
     * so it escapes handleLspToUser and reaches onStartCommand's flagPendingPayment path.
     */
    private class BackingUpdateFailed(msg: String) : Exception(msg)

    private class NodeOwnerBusy(msg: String) : Exception(msg)

    /** Persist failed fee sends before acknowledging the LDK event. */
    private fun persistPaymentFailure(node: Node, event: Event.PaymentFailed) {
        val paymentId = event.paymentId ?: return
        val db = DatabaseService(this)
        try {
            PaymentFailureRecorder.record(db, paymentId, event.reason?.name) {
                node
                    .payment(paymentId)
                    ?.takeIf { payment ->
                        payment.kind is PaymentKind.Spontaneous &&
                            payment.direction == PaymentDirection.OUTBOUND
                    }
                    ?.amountMsat
                    ?.toLong()
            }
            AuditService.log(
                "PAYMENT_FAILED",
                mapOf(
                    "payment_id" to paymentId,
                    "reason" to (event.reason?.name ?: "unknown"),
                    "source" to "background",
                ),
            )
        } catch (e: Exception) {
            throw BackingUpdateFailed("Cannot persist failed payment: ${e.message}")
        } finally {
            db.close()
        }
    }

    /** Persist successful outbound payments before acknowledging the LDK event. */
    private fun persistPaymentSuccess(event: Event.PaymentSuccessful) {
        val db = DatabaseService(this)
        try {
            // The stability keysend whose sender stopped before marking it sent: mark it now, so
            // the next reconcile books it.
            val pending = db.loadPendingSend()
            if (
                pending != null &&
                    pending.paymentId.isEmpty() &&
                    event.paymentId != null &&
                    pending.plannedPaymentId == event.paymentId
            ) {
                // Only the marker read above: a newer send may have claimed a new one since.
                db.setPendingSendPaymentIdIfSame(pending, event.paymentId!!)
            }
            LightningPaymentRecovery.recordSuccess(db, event.paymentId, event.feePaidMsat?.toLong())
            AuditService.log(
                "PAYMENT_SUCCESSFUL",
                mapOf(
                    "payment_id" to event.paymentId,
                    "fee_msat" to (event.feePaidMsat?.toLong() ?: 0L),
                    "source" to "background",
                ),
            )
        } finally {
            db.close()
        }
    }

    /**
     * Both background loops commit splice details before removing the event from LDK. With
     * [lspSplice] the splice is known to be the LSP's, so no Move of the user's is given it.
     */
    internal fun persistSpliceEvent(
        event: Event,
        fundingForReady: (Event.ChannelReady) -> OutPoint?,
        lspSplice: Boolean = false,
        channelValue: (String, String) -> ChannelValue? = { _, _ -> null },
        channelValueSeen: (String, String) -> ChannelValue? = { u, c -> channelsSeen[u to c] },
        acknowledge: () -> Unit,
    ) {
        try {
            DatabaseService(this).use { db ->
                check(
                    SpliceEventRecorder.record(
                        db,
                        event,
                        lspSplice = lspSplice,
                        channelValue = channelValue,
                        channelValueSeen = channelValueSeen,
                        fundingForReady = fundingForReady,
                    )
                )
            }
        } catch (e: Exception) {
            throw BackingUpdateFailed("Cannot persist splice event: ${e.message}")
        }
        acknowledge()
    }

    /**
     * A splice failure needs the foreground's esplora-verified bookkeeping; only ack it when
     * nothing is pending.
     */
    internal fun deferSpliceFailure(acknowledge: () -> Unit) {
        val pending =
            try {
                DatabaseService(this).use { it.hasPendingSplice() }
            } catch (e: Exception) {
                throw BackingUpdateFailed("Cannot check for a pending splice: ${e.message}")
            }
        if (pending)
            throw BackingUpdateFailed(
                "Splice failure needs foreground bookkeeping — leaving for foreground"
            )
        acknowledge()
    }

    companion object {
        private const val TAG = "StabilityBgService"
        private const val POLL_TIMEOUT_SECS = 25
        // Matches the LSP's wake watch, so a receiver is still up when the top-up follows a slow
        // reconnect. Only the lsp_to_user wait uses it: that loop returns once the payment lands.
        private const val LSP_TO_USER_POLL_TIMEOUT_SECS = 60
        // An LSP splice-in: the LSP's job waits up to 60 s for the channel to be usable and sends
        // splice_init a few seconds after the push; the lock follows within seconds.
        private const val LSP_SPLICE_POLL_TIMEOUT_SECS = 60
        // After the lock, long enough for a stability payment the LSP's tick sends to a usable
        // peer.
        private const val LSP_SPLICE_SETTLE_SECS = 10
        /**
         * How long the CPU is held for one run: the longest wait plus the node's start, connect and
         * stop. A phone with its screen off suspends once the push's wake-up ends, and a suspended
         * node answers nothing.
         */
        private const val CPU_HOLD_MS = 120_000L
        private const val LSP_CONNECT_ATTEMPTS = 5
        private const val LSP_CONNECT_RETRY_MS = 2_000L
        private const val DB_RETRY_BACKOFF_MS = 500L
        private const val SYNC_FRESHNESS_POLL_MS = 500L

        @Volatile
        var isRunning = false
            private set
    }

    /**
     * Whether this run's gossip strip deleted node_metrics — resetting LDK's persisted
     * Lightning-sync timestamp, so the freshness gate can't inherit the app's last sync.
     */
    private var nodeMetricsReset = false

    /**
     * Whether this run sent a payment or saw one complete. Only then does the run wait for HTLCs
     * to settle before stopping the node, so a channel holding some unrelated stuck HTLC does not
     * make every run wait out the cap.
     */
    @Volatile private var paymentActivity = false

    private fun notePaymentActivity(event: Event) {
        if (
            event is Event.PaymentReceived ||
                event is Event.PaymentSuccessful ||
                event is Event.PaymentFailed
        ) {
            paymentActivity = true
        }
    }

    /**
     * Wait for this run's payments to settle off the LSP channel before the node stops (see
     * [SettleWait]). Best effort: never throws, so the node is always stopped afterwards.
     */
    private fun waitForSettleBeforeStop(node: Node) {
        if (!paymentActivity) return
        try {
            val lspPubkey = LspPreferencesManager.getLspPubkey(this)
            val outcome =
                SettleWait.await(
                    unsettled = {
                        SettleWait.unsettledMsat(node.listBalances().lightningBalances, lspPubkey)
                    }
                )
            when (outcome) {
                is SettleWait.Outcome.Settled ->
                    Log.d(TAG, "HTLCs settled before stop (${outcome.waitedMs} ms)")
                is SettleWait.Outcome.TimedOut -> {
                    Log.w(TAG, "HTLCs still unsettled at stop: ${outcome.unsettledMsat} msat")
                    AuditService.log(
                        "BACKGROUND_SETTLE_TIMEOUT",
                        mapOf(
                            "waited_ms" to outcome.waitedMs,
                            "unsettled_msat" to (outcome.unsettledMsat ?: -1L),
                        ),
                    )
                }
            }
        } catch (e: Exception) {
            Log.w(TAG, "Settle wait failed: ${e.message}")
        }
    }

    /** Every channel as last listed before the event at hand, for the value before a splice. */
    private var channelsSeen: Map<Pair<String, String>, ChannelValue> = emptyMap()

    private val httpClient =
        OkHttpClient.Builder()
            .connectTimeout(Constants.PRICE_FETCH_TIMEOUT_SECS, TimeUnit.SECONDS)
            .readTimeout(Constants.PRICE_FETCH_TIMEOUT_SECS, TimeUnit.SECONDS)
            .callTimeout(Constants.PRICE_FETCH_TIMEOUT_SECS, TimeUnit.SECONDS)
            .build()

    private data class InboundClassification(
        val isStability: Boolean,
        val settlementId: String?,
        /// Local channel state was unreadable, which says nothing about the peer's envelope.
        val stateUnavailable: Boolean = false,
    )

    /**
     * A payment is a stability settlement only with a valid signed STABILITY_PAYMENT_V1 record on
     * TLV 13377333 — the legacy [0x01] marker is gone (#270), so anything without a signed record
     * is ordinary Lightning. An invalid signed record must not credit backing either, so it also
     * falls through as Lightning (mirrors desktop user.rs). Unreadable local channel state is NOT
     * an invalid envelope: it is reported separately so the caller can leave the event unacked
     * instead of demoting a real settlement.
     */
    private fun classifyInboundPayment(
        node: Node,
        records: List<CustomTlvRecord>,
        amountMsat: Long,
    ): InboundClassification {
        val signedRecord =
            records.firstOrNull {
                it.typeNum == Constants.SIGNED_STABILITY_TLV_TYPE.toULong()
            } ?: return InboundClassification(false, null)
        val channelId = loadChannelStateFromDB()?.channelId.orEmpty()
        if (channelId.isEmpty()) {
            // Retryable local condition: recording now would dedupe the payment id and make
            // the backing credit unrecoverable once the channel row is readable again.
            Log.w(TAG, "Channel state unavailable for signed stability record — deferring")
            AuditService.log(
                "STABILITY_PAYMENT_STATE_UNAVAILABLE",
                mapOf("amount_msat" to amountMsat),
            )
            return InboundClassification(false, null, stateUnavailable = true)
        }
        return when (
            val validation =
                StabilityPaymentProtocol.validateInbound(
                    signedRecord.value,
                    LspPreferencesManager.getLspPubkey(this),
                    channelId,
                    amountMsat,
                ) { msg, sig, pk ->
                    node.verifySignature(msg.map { it.toUByte() }, sig, pk)
                }
        ) {
            is SignedSettlementValidation.Valid ->
                InboundClassification(true, validation.payment.settlementId)
            is SignedSettlementValidation.Invalid -> {
                Log.w(
                    TAG,
                    "Invalid signed stability record (${validation.reason}) — recording as lightning",
                )
                AuditService.log(
                    "STABILITY_PAYMENT_INVALID",
                    mapOf(
                        "amount_msat" to amountMsat,
                        "reason" to validation.reason,
                    ),
                )
                InboundClassification(false, null)
            }
        }
    }

    private fun hasStableControlMessage(records: List<CustomTlvRecord>): Boolean = records.any {
        it.typeNum == Constants.STABLE_CHANNEL_TLV_TYPE.toULong() &&
            !it.value.contentEquals(byteArrayOf(1))
    }

    private fun handleStableControlMessage(
        node: Node,
        records: List<CustomTlvRecord>,
        amountMsat: Long,
    ): Boolean {
        val tlv =
            records.firstOrNull {
                it.typeNum == Constants.STABLE_CHANNEL_TLV_TYPE.toULong() &&
                    !it.value.contentEquals(byteArrayOf(1))
            } ?: return false

        if (amountMsat != TradeProtocol.RESULT_CONTROL_AMOUNT_MSAT) return true
        val message =
            TradeProtocol.parseSignedControl(
                tlv.value,
                LspPreferencesManager.getLspPubkey(this),
            ) { msg, sig, pk ->
                node.verifySignature(msg.map { it.toUByte() }, sig, pk)
            } ?: return true
        val db = DatabaseService(this)
        return try {
            val result =
                when (message) {
                    is TradeControlMessage.Rejected -> db.applyTradeRejection(message)
                    is TradeControlMessage.Sync ->
                        if (message.correlation != null) {
                            db.applyCorrelatedTradeAcceptance(message)
                        } else {
                            val price = fetchMedianPrice()
                            if (price <= 0.0) {
                                throw BackingUpdateFailed(
                                    "Cannot apply SYNC_V1 without a BTC price"
                                )
                            }
                            db.applyUncorrelatedSyncIfNewer(message, price)
                        }
                }
            when (result.status) {
                TradeControlApplyStatus.APPLIED,
                TradeControlApplyStatus.DUPLICATE,
                TradeControlApplyStatus.INVALID -> true
                TradeControlApplyStatus.RETRY -> {
                    try {
                        db.markTradeResponseNotCommittable(message)
                    } catch (_: Exception) {}
                    throw BackingUpdateFailed("Signed trade result could not be committed")
                }
            }
        } finally {
            db.close()
        }
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val direction = intent?.getStringExtra("direction") ?: "lsp_to_user"

        val notification =
            NotificationCompat.Builder(this, StableChannelsApp.STABILITY_CHANNEL_ID)
                .setContentTitle("Stability")
                .setContentText("Processing stability payment...")
                .setSmallIcon(R.mipmap.ic_launcher)
                .setPriority(NotificationCompat.PRIORITY_LOW)
                .build()
        if (android.os.Build.VERSION.SDK_INT >= android.os.Build.VERSION_CODES.Q) {
            startForeground(
                StableChannelsApp.STABILITY_NOTIFICATION_ID,
                notification,
                android.content.pm.ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC,
            )
        } else {
            startForeground(StableChannelsApp.STABILITY_NOTIFICATION_ID, notification)
        }

        isRunning = true
        val cpuHold = CpuHold(this, "stablechannels:stability").also { it.hold(CPU_HOLD_MS) }

        Thread {
            try {
                processStability(direction)
                FCMService.clearPendingPayment(this)
            } catch (e: NodeOwnerBusy) {
                Log.d(TAG, "Deferring stability processing: ${e.message}")
                FCMService.flagPendingPayment(this)
            } catch (e: Exception) {
                Log.e(TAG, "Stability processing failed", e)
                FCMService.flagPendingPayment(this)
            } finally {
                cpuHold.release()
                isRunning = false
                stopForeground(STOP_FOREGROUND_REMOVE)
                stopSelf()
            }
        }
            .start()

        return START_NOT_STICKY
    }

    private fun processStability(direction: String) {
        Log.d(TAG, "Processing stability: direction=$direction")
        paymentActivity = false

        val dataDir = Constants.userDataDir(this)
        // AuditService is a process-wide singleton with no path until set, so audit calls from
        // this service would silently no-op without it.
        AuditService.setLogPath(File(dataDir, "audit_log.txt").absolutePath)
        val keySeedFile = File(dataDir, "keys_seed")
        val seedPhraseFile = File(dataDir, "seed_phrase")
        if (!keySeedFile.exists() && !seedPhraseFile.exists()) {
            Log.w(TAG, "No seed file (checked keys_seed and seed_phrase), skipping")
            return
        }

        if (!LdkNodeOwner.tryAcquire(LdkNodeOwner.STABILITY_SERVICE)) {
            throw NodeOwnerBusy(
                "LDK node data is already owned by ${LdkNodeOwner.currentOwner() ?: "another owner"}"
            )
        }

        var node: Node? = null
        try {
            // Strip gossip from SQLite to avoid OOM in the foreground service.
            // The service doesn't need gossip (it only routes to the LSP, a direct peer).
            nodeMetricsReset = stripGossipFromDB(dataDir)

            val lspPubkey = LspPreferencesManager.getLspPubkey(this)
            val lspAddress = LspPreferencesManager.getLspAddress(this)

            // Build lightweight LDK node (no RGS, no LSPS2)
            val anchorConfig =
                AnchorChannelsConfig(
                    trustedPeersNoReserve = listOf(lspPubkey),
                    perChannelReserveSats = 25_000UL,
                )

            val config =
                Config(
                    storageDirPath = dataDir.absolutePath,
                    network = Network.BITCOIN,
                    listeningAddresses = null,
                    announcementAddresses = null,
                    nodeAlias = null,
                    trustedPeers0conf = listOf(lspPubkey),
                    probingLiquidityLimitMultiplier = 3UL,
                    anchorChannelsConfig = anchorConfig,
                    routeParameters = null,
                    torConfig = null,
                    hrnConfig =
                        HumanReadableNamesConfig(
                            HrnResolverConfig.Dns(
                                dnsServerAddress = "8.8.8.8:53",
                                enableHrnResolutionService = false,
                            )
                        ),
                )

            val builder = Builder.fromConfig(config)
            builder.setChainSourceEsplora(Constants.PRIMARY_CHAIN_URL, null)

            // Derive node entropy (entropy is now passed to build()): prefer the seed_phrase
            // mnemonic if present, otherwise fall back to the existing keys_seed file.
            val seedWords = if (seedPhraseFile.exists()) seedPhraseFile.readText().trim() else ""
            val nodeEntropy =
                if (seedWords.isNotEmpty()) {
                    Log.d(TAG, "Using seed_phrase mnemonic")
                    NodeEntropy.fromBip39Mnemonic(seedWords, null)
                } else {
                    NodeEntropy.fromSeedPath(keySeedFile.absolutePath)
                }
            // No RGS gossip (saves ~5s startup + ~8MB RAM)
            // No LSPS2 (not needed for stability payments)

            val startedNode = builder.build(nodeEntropy)
            node = startedNode
            startedNode.start()
            // Before the LSP can splice: a 0-conf splice locks before its events are handled.
            noteChannelsSeen(startedNode)

            // Connect to LSP
            try {
                startedNode.connect(lspPubkey, lspAddress, true)
            } catch (e: Exception) {
                Log.w(TAG, "LSP connect: ${e.message}")
            }

            val dbPath = File(dataDir, "stablechannels.db").absolutePath

            when (direction) {
                "lsp_to_user" -> handleLspToUser(startedNode, dbPath)
                "user_to_lsp" -> handleUserToLsp(startedNode, dbPath)
                "incoming_payment" -> handleIncomingPayment(startedNode, dbPath)
                LSP_SPLICE_IN_DIRECTION -> handleLspSpliceIn(startedNode, dbPath)
                else -> Log.w(TAG, "Unknown direction: $direction")
            }
        } finally {
            try {
                node?.let(::waitForSettleBeforeStop)
                node?.stop()
            } finally {
                LdkNodeOwner.release(LdkNodeOwner.STABILITY_SERVICE)
            }
        }
    }

    private fun handleLspToUser(node: Node, dbPath: String) {
        // Price dropped — LSP sends us sats. Just poll for incoming payment.
        Log.d(TAG, "Polling for incoming payment...")
        val deadline = System.currentTimeMillis() + LSP_TO_USER_POLL_TIMEOUT_SECS * 1000L
        var hasUnpersistedEvent = false
        val price = RunPrice()

        while (System.currentTimeMillis() < deadline) {
            try {
                val event =
                    try {
                        runBlocking { withTimeout(1000L) { node.nextEventAsync() } }
                            .also(::notePaymentActivity)
                    } catch (e: TimeoutCancellationException) {
                        continue
                    }
                when (event) {
                    is Event.PaymentReceived ->
                        when (handleReceivedPayment(node, dbPath, event, price)) {
                            ReceiveOutcome.STABILITY_SETTLED -> return
                            ReceiveOutcome.RECORDED -> hasUnpersistedEvent = false
                            ReceiveOutcome.UNPERSISTED -> hasUnpersistedEvent = true
                            ReceiveOutcome.IGNORED -> {}
                        }
                    is Event.PaymentFailed -> {
                        persistPaymentFailure(node, event)
                        node.eventHandled()
                    }
                    is Event.PaymentSuccessful -> {
                        persistPaymentSuccess(event)
                        node.eventHandled()
                    }
                    is Event.SpliceNegotiated,
                    is Event.ChannelReady -> {
                        persistSpliceEventFrom(
                            node,
                            event,
                            lspSplice = LspSpliceExpectation.expectsLspSplice(this),
                        ) {
                            node.eventHandled()
                        }
                    }
                    is Event.SpliceNegotiationFailed -> deferSpliceFailure { node.eventHandled() }
                    else -> node.eventHandled()
                }
            } catch (e: Exception) {
                if (e is BackingUpdateFailed)
                    throw e // permanent; let onStartCommand flag for retry
                Thread.sleep(500)
            }
        }
        if (hasUnpersistedEvent) {
            throw BackingUpdateFailed(
                "DB write still failing for non-stability payment — leaving pending for foreground retry"
            )
        }
        Log.d(TAG, "Poll timeout — no payment received")
    }

    private enum class ReceiveOutcome {
        /** A stability payment was applied; the lsp_to_user wait is over. */
        STABILITY_SETTLED,
        /** The payment was recorded, or a control message handled, and the event acknowledged. */
        RECORDED,
        /** The record failed; the event stays in LDK and the loop will see it again. */
        UNPERSISTED,
        /** Nothing to record. */
        IGNORED,
    }

    /** One run's price, fetched the first time a payment needs it. */
    private inner class RunPrice {
        private var value = 0.0

        fun get(): Double {
            if (value <= 0) value = fetchMedianPrice()
            return value
        }
    }

    /** The lsp_to_user wait's handling of one incoming payment, shared with the LSP splice wait. */
    private fun handleReceivedPayment(
        node: Node,
        dbPath: String,
        event: Event.PaymentReceived,
        price: RunPrice,
    ): ReceiveOutcome {
        Log.d(TAG, "Payment received: ${event.amountMsat} msat")
        if (hasStableControlMessage(event.customRecords)) {
            if (handleStableControlMessage(node, event.customRecords, event.amountMsat.toLong())) {
                node.eventHandled()
                return ReceiveOutcome.RECORDED
            }
            throw BackingUpdateFailed(
                "Unrecognized stable-control message — leaving for foreground"
            )
        }
        if (event.amountMsat.toLong() < 1000L) {
            node.eventHandled()
            Log.d(TAG, "Ignored sub-sat incoming event")
            return ReceiveOutcome.IGNORED
        }
        val inbound = classifyInboundPayment(node, event.customRecords, event.amountMsat.toLong())
        if (inbound.stateUnavailable) {
            throw BackingUpdateFailed(
                "Channel state unavailable for signed settlement — not acknowledging, foreground will heal"
            )
        }
        val isStabilityPayment = inbound.isStability
        val paymentId = event.paymentId ?: event.paymentHash
        if (isStabilityPayment) {
            val amountSats = event.amountMsat.toLong() / 1000
            val userChannelId = activeUserChannelId()
            val result =
                recordPaymentAtomicInDB(
                    dbPath,
                    paymentId,
                    "stability",
                    "received",
                    event.amountMsat.toLong(),
                    price.get(),
                    amountSats,
                    userChannelId = userChannelId,
                    settlementId = inbound.settlementId,
                    liveReceiverSats = liveReceiverSats(node, userChannelId),
                )
            when (result) {
                InsertResult.INSERTED,
                InsertResult.DUPLICATE -> {
                    node.eventHandled()
                    if (result == InsertResult.INSERTED) {
                        Log.d(TAG, "Applied incoming stability payment at the local target")
                    }
                }
                InsertResult.MISSING_CHANNEL ->
                    throw BackingUpdateFailed(
                        "No channel row for stability payment — not acknowledging, foreground will heal"
                    )
                InsertResult.FAILED ->
                    throw BackingUpdateFailed(
                        "DB write failed for stability payment — not acknowledging, LDK will retry"
                    )
            }
            return ReceiveOutcome.STABILITY_SETTLED
        }
        Log.d(
            TAG,
            "Non-stability payment received, recording as lightning and continuing to poll",
        )
        val result =
            recordPaymentAtomicInDB(
                dbPath,
                paymentId,
                "lightning",
                "received",
                event.amountMsat.toLong(),
                price.get(),
                null,
            )
        return when (result) {
            InsertResult.INSERTED,
            InsertResult.DUPLICATE -> {
                node.eventHandled()
                ReceiveOutcome.RECORDED
            }
            InsertResult.MISSING_CHANNEL,
            InsertResult.FAILED -> {
                Log.e(
                    TAG,
                    "DB write failed for non-stability payment — backing off before retry",
                )
                Thread.sleep(DB_RETRY_BACKOFF_MS)
                ReceiveOutcome.UNPERSISTED
            }
        }
    }

    /** The live funding outpoint of the channel a ready event is for. */
    private fun fundingOf(node: Node, ready: Event.ChannelReady): OutPoint? =
        node
            .listChannels()
            .singleOrNull {
                it.userChannelId == ready.userChannelId && it.channelId == ready.channelId
            }
            ?.fundingTxo

    /**
     * Persists a splice event from the live node and, once the channel is ready on new funding,
     * takes the listing it leaves behind, so a later splice knows the value before it.
     */
    private fun persistSpliceEventFrom(
        node: Node,
        event: Event,
        lspSplice: Boolean,
        acknowledge: () -> Unit,
    ) {
        persistSpliceEvent(
            event,
            { ready -> fundingOf(node, ready) },
            lspSplice = lspSplice,
            channelValue = channelValueOf(node),
            acknowledge = acknowledge,
        )
        if (event is Event.ChannelReady) noteChannelsSeen(node)
    }

    /** The live value of a channel and the funding it is on, for the size of an LSP splice. */
    private fun channelValueOf(node: Node): (String, String) -> ChannelValue? =
        { userChannelId, channelId ->
            node.listChannels().channelValue(userChannelId, channelId)
        }

    /** Remembers every channel's value on the funding it is on now. */
    private fun noteChannelsSeen(node: Node) {
        channelsSeen =
            node.listChannels().associate {
                (it.userChannelId to it.channelId) to it.channelValue()
            }
    }

    /** The funding outpoint of the channel with the LSP, if there is one. */
    private fun lspChannelFunding(node: Node, lspPubkey: String): OutPoint? =
        node.listChannels().lspFunding(lspPubkey)

    /**
     * Connects to the LSP until the channel with it is usable, which is what the LSP's job waits
     * for before it sends splice_init. True once it is; false when the attempts run out.
     */
    private fun connectToLspWithRetry(node: Node, lspPubkey: String, lspAddress: String): Boolean {
        fun usable() = node.listChannels().any { it.counterpartyNodeId == lspPubkey && it.isUsable }
        repeat(LSP_CONNECT_ATTEMPTS) { attempt ->
            if (usable()) return true
            try {
                node.connect(lspPubkey, lspAddress, true)
            } catch (e: Exception) {
                Log.w(TAG, "LSP connect attempt ${attempt + 1}: ${e.message}")
            }
            Thread.sleep(LSP_CONNECT_RETRY_MS)
        }
        return usable()
    }

    /**
     * The LSP queued a splice-in of its own funds and woke this phone for it. The node has to stay
     * up through the negotiation: the LSP sends splice_init once it sees the channel usable, both
     * sides sign, and the channel locks the new funding 0-conf. The wait ends at the lock plus a
     * short settle window, or at the deadline. A failed negotiation does not end it: the event
     * names no funding, so it cannot be told from one left over from an earlier attempt. Splice
     * events are persisted the way the other waits persist them, so the app's bookkeeping sees
     * them; an incoming payment in the window is recorded like one in an lsp_to_user wait. An event
     * that has to be left for the app stops the wait taking events, but the node stays up: LDK
     * signs and locks the splice without them.
     */
    private fun handleLspSpliceIn(node: Node, dbPath: String) {
        val lspPubkey = LspPreferencesManager.getLspPubkey(this)
        val lspAddress = LspPreferencesManager.getLspAddress(this)
        val startMs = System.currentTimeMillis()
        val connected = connectToLspWithRetry(node, lspPubkey, lspAddress)
        val fundingBefore = lspChannelFunding(node, lspPubkey)
        AuditService.log(
            "LSP_SPLICE_WAKE",
            mapOf(
                "connected" to connected,
                "connect_ms" to (System.currentTimeMillis() - startMs),
                "funding_txid" to fundingBefore?.txid,
                "wait_secs" to LSP_SPLICE_POLL_TIMEOUT_SECS,
            ),
        )
        val wait =
            LspSpliceWait(
                startMs,
                LSP_SPLICE_POLL_TIMEOUT_SECS * 1000L,
                LSP_SPLICE_SETTLE_SECS * 1000L,
            )
        val price = RunPrice()
        var hasUnpersistedEvent = false
        var leftForApp: BackingUpdateFailed? = null
        fun isOwnMove(txid: String) = DatabaseService(this).use { it.paymentExistsForTxid(txid) }
        fun lockedNow() =
            try {
                val fundingNow = lspChannelFunding(node, lspPubkey)?.txid
                lspSpliceLocked(fundingBefore?.txid, fundingNow, ::isOwnMove)
            } catch (e: Exception) {
                Log.w(TAG, "Could not check the LSP's splice: ${e.message}")
                false
            }

        while (!wait.isDone(System.currentTimeMillis())) {
            if (leftForApp != null) {
                if (lockedNow()) wait.onLocked(System.currentTimeMillis())
                Thread.sleep(1000)
                continue
            }
            try {
                val event =
                    try {
                        runBlocking { withTimeout(1000L) { node.nextEventAsync() } }
                            .also(::notePaymentActivity)
                    } catch (e: TimeoutCancellationException) {
                        continue
                    }
                when (event) {
                    is Event.PaymentReceived ->
                        when (handleReceivedPayment(node, dbPath, event, price)) {
                            ReceiveOutcome.STABILITY_SETTLED,
                            ReceiveOutcome.RECORDED -> hasUnpersistedEvent = false
                            ReceiveOutcome.UNPERSISTED -> hasUnpersistedEvent = true
                            ReceiveOutcome.IGNORED -> {}
                        }
                    is Event.PaymentFailed -> {
                        persistPaymentFailure(node, event)
                        node.eventHandled()
                    }
                    is Event.PaymentSuccessful -> {
                        persistPaymentSuccess(event)
                        node.eventHandled()
                    }
                    is Event.SpliceNegotiated -> {
                        persistSpliceEventFrom(
                            node,
                            event,
                            lspSplice =
                                LspSpliceExpectation.expectsLspSplice(
                                    this,
                                    handlingSplicePush = true,
                                ),
                        ) {
                            node.eventHandled()
                        }
                    }
                    is Event.ChannelReady -> {
                        persistSpliceEventFrom(
                            node,
                            event,
                            lspSplice =
                                LspSpliceExpectation.expectsLspSplice(
                                    this,
                                    handlingSplicePush = true,
                                ),
                        ) {
                            node.eventHandled()
                        }
                        if (lockedNow()) wait.onLocked(System.currentTimeMillis())
                    }
                    is Event.SpliceNegotiationFailed -> {
                        deferSpliceFailure { node.eventHandled() }
                        wait.onFailed()
                    }
                    else -> node.eventHandled()
                }
            } catch (e: Exception) {
                // Permanent: the events stay for the app, and onStartCommand flags for retry once
                // the wait is over.
                if (e is BackingUpdateFailed) leftForApp = e else Thread.sleep(500)
            }
        }
        AuditService.log(
            "LSP_SPLICE_WAKE_DONE",
            mapOf(
                "outcome" to wait.outcome.name.lowercase(),
                "waited_ms" to (System.currentTimeMillis() - startMs),
                "funding_txid" to lspChannelFunding(node, lspPubkey)?.txid,
                "left_for_app" to (leftForApp != null),
            ),
        )
        leftForApp?.let { throw it }
        if (hasUnpersistedEvent) {
            throw BackingUpdateFailed(
                "DB write still failing for incoming payment — leaving pending for foreground retry"
            )
        }
    }

    /** Our live balance in the given channel, or null if it can't be read. */
    private fun liveReceiverSats(node: Node, userChannelId: String?): Long? =
        try {
            node
                .listChannels()
                .singleOrNull { it.userChannelId == userChannelId && it.isChannelReady }
                ?.let(StabilityService::receiverBalanceSats)
        } catch (e: Exception) {
            Log.w(TAG, "Could not read the live channel balance", e)
            null
        }

    /**
     * Insert a payment and optionally update channel backing sats in one SQLite transaction. BEGIN
     * IMMEDIATE is used so the write lock is held before the dedup SELECT, preventing TOCTOU races
     * across processes.
     */
    private fun recordPaymentAtomicInDB(
        dbPath: String,
        paymentId: String?,
        paymentType: String,
        direction: String,
        amountMsat: Long,
        btcPrice: Double,
        backingDeltaSats: Long?,
        userChannelId: String? = null,
        settlementId: String? = null,
        liveReceiverSats: Long? = null,
    ): InsertResult =
        persistPaymentAtomicInDB(
            dbPath = dbPath,
            paymentId = paymentId,
            paymentType = paymentType,
            direction = direction,
            amountMsat = amountMsat,
            btcPrice = btcPrice,
            backingDeltaSats = backingDeltaSats,
            userChannelId = userChannelId,
            settlementId = settlementId,
            liveReceiverSats = liveReceiverSats,
            touchChannelTimestamp = true,
        )

    private fun persistPaymentAtomicInDB(
        dbPath: String,
        paymentId: String?,
        paymentType: String,
        direction: String,
        amountMsat: Long,
        btcPrice: Double,
        backingDeltaSats: Long?,
        userChannelId: String? = null,
        settlementId: String? = null,
        liveReceiverSats: Long? = null,
        touchChannelTimestamp: Boolean = true,
    ): InsertResult {
        return try {
            val db = SQLiteDatabase.openDatabase(dbPath, null, SQLiteDatabase.OPEN_READWRITE)
            ensureSettlementTable(db)
            DatabaseService.addPaymentBackingColumns(db)
            // BEGIN IMMEDIATE acquires the write lock before the dedup SELECT.
            db.execSQL("BEGIN IMMEDIATE")
            try {
                if (!paymentId.isNullOrEmpty()) {
                    val cursor =
                        db.rawQuery(
                            "SELECT id FROM payments WHERE payment_id = ?",
                            arrayOf(paymentId),
                        )
                    val exists = cursor.use { it.moveToFirst() }
                    if (exists) {
                        Log.d(TAG, "recordPaymentAtomicInDB: already exists, skipping")
                        db.execSQL("ROLLBACK")
                        db.close()
                        return InsertResult.DUPLICATE
                    }
                }
                if (settlementId != null) {
                    // Replay guard: an already-applied settlement id never credits backing again.
                    val cursor =
                        db.rawQuery(
                            "SELECT settlement_id FROM stability_settlements WHERE settlement_id = ?",
                            arrayOf(settlementId),
                        )
                    val seen = cursor.use { it.moveToFirst() }
                    if (seen) {
                        Log.d(
                            TAG,
                            "recordPaymentAtomicInDB: settlement $settlementId already applied, skipping",
                        )
                        db.execSQL("ROLLBACK")
                        db.close()
                        return InsertResult.DUPLICATE
                    }
                }
                val amountUsd =
                    if (btcPrice > 0)
                        (amountMsat.toDouble() / 1000.0 / Constants.SATS_IN_BTC) * btcPrice
                    else 0.0
                db.execSQL(
                    "INSERT INTO payments (payment_id, payment_type, direction, amount_msat, amount_usd, btc_price, status) VALUES (?, ?, ?, ?, ?, ?, 'completed')",
                    arrayOf<Any?>(
                        paymentId,
                        paymentType,
                        direction,
                        amountMsat,
                        amountUsd,
                        btcPrice,
                    ),
                )
                val rowId =
                    db.compileStatement("SELECT last_insert_rowid()").use {
                        it.simpleQueryForLong()
                    }
                if (settlementId != null) {
                    db.execSQL(
                        "INSERT INTO stability_settlements (settlement_id) VALUES (?)",
                        arrayOf(settlementId),
                    )
                }
                if (backingDeltaSats != null) {
                    // Target the backing UPDATE by the explicit user_channel_id — never by recency
                    // —
                    // so a push-triggered payment can't credit/debit the wrong channel row.
                    if (userChannelId.isNullOrEmpty()) {
                        throw Exception(
                            "Backing delta requested without user_channel_id — rolling back"
                        )
                    }
                    val backingCursor =
                        db.rawQuery(
                            "SELECT stable_sats, expected_usd FROM channels WHERE user_channel_id = ?",
                            arrayOf(userChannelId),
                        )
                    val books = backingCursor.use {
                        if (it.moveToFirst()) it.getLong(0) to it.getDouble(1) else null
                    }
                    if (books == null) {
                        Log.e(
                            TAG,
                            "recordPaymentAtomicInDB: no channel row for user_channel_id=$userChannelId — rolling back",
                        )
                        db.execSQL("ROLLBACK")
                        db.close()
                        return InsertResult.MISSING_CHANNEL
                    }
                    val (currentBacking, expectedUSD) = books
                    val incomingStability = paymentType == "stability" && direction == "received"
                    val newBacking =
                        if (incomingStability) {
                            StabilityService.backingAfterIncomingStability(
                                currentBacking,
                                expectedUSD,
                                btcPrice,
                                backingDeltaSats,
                            )
                                ?: throw IllegalStateException(
                                    "Incoming stability allocation unavailable"
                                )
                        } else {
                            // Outgoing sats already moved; retain the existing debit clamp.
                            maxOf(0L, currentBacking + backingDeltaSats)
                        }
                    if (!incomingStability && currentBacking + backingDeltaSats < 0) {
                        Log.w(
                            TAG,
                            "BACKING_CLAMPED: current=$currentBacking delta=$backingDeltaSats clamped_to=$newBacking user_channel_id=$userChannelId",
                        )
                    }
                    // A trade result bounds its backing by receiver_sats, so store the live
                    // balance with the credit, as the app does after each save. Adding the
                    // credit instead would count it twice if the app already saved a balance
                    // that includes it. If the balance could not be read, keep the stored one.
                    // Only the current channel refreshes updated_at so a recovered debit on an
                    // older channel never moves loadChannelStateFromDB() back to it.
                    val updateSql =
                        if (touchChannelTimestamp) {
                            "UPDATE channels SET stable_sats = ?, receiver_sats = COALESCE(?, receiver_sats), updated_at = strftime('%s','now') WHERE user_channel_id = ?"
                        } else {
                            "UPDATE channels SET stable_sats = ?, receiver_sats = COALESCE(?, receiver_sats) WHERE user_channel_id = ?"
                        }
                    val updateStmt = db.compileStatement(updateSql)
                    updateStmt.bindLong(1, newBacking)
                    if (liveReceiverSats != null) updateStmt.bindLong(2, liveReceiverSats)
                    else updateStmt.bindNull(2)
                    updateStmt.bindString(3, userChannelId)
                    val rowsAffected = updateStmt.executeUpdateDelete()
                    if (rowsAffected != 1) {
                        throw Exception(
                            "Backing UPDATE affected $rowsAffected rows, expected 1 — rolling back"
                        )
                    }
                    if (paymentType == "stability" && direction == "sent") {
                        DatabaseService.saveStabilityDebit(
                            db,
                            rowId,
                            userChannelId,
                            currentBacking,
                            newBacking,
                        )
                    }
                }
                db.execSQL("COMMIT")
                db.close()
                Log.d(TAG, "recordPaymentAtomicInDB: saved $direction $amountMsat msat")
                InsertResult.INSERTED
            } catch (e: Exception) {
                try {
                    db.execSQL("ROLLBACK")
                } catch (_: Exception) {}
                db.close()
                throw e
            }
        } catch (e: Exception) {
            Log.e(TAG, "recordPaymentAtomicInDB failed", e)
            InsertResult.FAILED
        }
    }

    private fun handleIncomingPayment(node: Node, dbPath: String) {
        // Wake push — stay online for POLL_TIMEOUT_SECS to receive any pending payments.
        Log.d(TAG, "Polling for incoming payments (wake push)...")
        val deadline = System.currentTimeMillis() + POLL_TIMEOUT_SECS * 1000L
        var received = false
        var price = 0.0
        var hasUnpersistedEvent = false

        while (System.currentTimeMillis() < deadline) {
            try {
                val event =
                    try {
                        runBlocking { withTimeout(1000L) { node.nextEventAsync() } }
                            .also(::notePaymentActivity)
                    } catch (e: TimeoutCancellationException) {
                        continue
                    }
                when (event) {
                    is Event.PaymentReceived -> {
                        Log.d(TAG, "Payment received: ${event.amountMsat} msat")
                        if (hasStableControlMessage(event.customRecords)) {
                            if (
                                handleStableControlMessage(
                                    node,
                                    event.customRecords,
                                    event.amountMsat.toLong(),
                                )
                            ) {
                                node.eventHandled()
                                received = true
                                hasUnpersistedEvent = false
                                continue
                            }
                            throw BackingUpdateFailed(
                                "Unrecognized stable-control message — leaving for foreground"
                            )
                        }
                        if (event.amountMsat.toLong() < 1000L) {
                            node.eventHandled()
                            Log.d(TAG, "Ignored sub-sat incoming event")
                            continue
                        }
                        if (price <= 0) price = fetchMedianPrice()
                        val pid = event.paymentId ?: event.paymentHash
                        // Classify by TLV like handleLspToUser — a stability payment must credit
                        // backing, not be misfiled as a plain lightning receive.
                        val inbound =
                            classifyInboundPayment(
                                node,
                                event.customRecords,
                                event.amountMsat.toLong(),
                            )
                        if (inbound.stateUnavailable) {
                            throw BackingUpdateFailed(
                                "Channel state unavailable for signed settlement — not acknowledging, foreground will heal"
                            )
                        }
                        val isStabilityPayment = inbound.isStability
                        val result =
                            if (isStabilityPayment) {
                                val amountSats = event.amountMsat.toLong() / 1000
                                val userChannelId = activeUserChannelId()
                                recordPaymentAtomicInDB(
                                    dbPath,
                                    pid,
                                    "stability",
                                    "received",
                                    event.amountMsat.toLong(),
                                    price,
                                    amountSats,
                                    userChannelId = userChannelId,
                                    settlementId = inbound.settlementId,
                                    liveReceiverSats = liveReceiverSats(node, userChannelId),
                                )
                            } else {
                                recordPaymentAtomicInDB(
                                    dbPath,
                                    pid,
                                    "lightning",
                                    "received",
                                    event.amountMsat.toLong(),
                                    price,
                                    null,
                                )
                            }
                        when (result) {
                            InsertResult.INSERTED,
                            InsertResult.DUPLICATE -> {
                                node.eventHandled()
                                received = true
                                hasUnpersistedEvent = false
                            }
                            InsertResult.MISSING_CHANNEL ->
                                throw BackingUpdateFailed(
                                    "No channel row for stability payment — not acknowledging, foreground will heal"
                                )
                            InsertResult.FAILED -> {
                                if (isStabilityPayment) {
                                    throw BackingUpdateFailed(
                                        "DB write failed for stability payment — not acknowledging, LDK will retry"
                                    )
                                }
                                hasUnpersistedEvent = true
                                Log.e(
                                    TAG,
                                    "DB write failed for incoming payment — backing off before retry",
                                )
                                Thread.sleep(DB_RETRY_BACKOFF_MS)
                            }
                        }
                        // Keep polling — there might be more payments
                    }
                    is Event.PaymentFailed -> {
                        persistPaymentFailure(node, event)
                        node.eventHandled()
                    }
                    is Event.PaymentSuccessful -> {
                        persistPaymentSuccess(event)
                        node.eventHandled()
                    }
                    is Event.SpliceNegotiated,
                    is Event.ChannelReady -> {
                        persistSpliceEventFrom(
                            node,
                            event,
                            lspSplice = LspSpliceExpectation.expectsLspSplice(this),
                        ) {
                            node.eventHandled()
                        }
                    }
                    is Event.SpliceNegotiationFailed -> deferSpliceFailure { node.eventHandled() }
                    else -> node.eventHandled()
                }
            } catch (e: Exception) {
                if (e is BackingUpdateFailed)
                    throw e // permanent; let onStartCommand flag for retry
                Thread.sleep(500)
            }
        }
        if (hasUnpersistedEvent) {
            throw BackingUpdateFailed(
                "DB write still failing for incoming payment — leaving pending for foreground retry"
            )
        }
        if (received) {
            Log.d(TAG, "Incoming payment(s) received during wake")
        } else {
            Log.d(TAG, "No incoming payments during wake poll")
        }
    }

    private fun handleUserToLsp(node: Node, dbPath: String) {
        if (!reconcilePendingOutgoingPayment(node, dbPath)) {
            throw BackingUpdateFailed(
                "Previous outgoing payment marker is unresolved — refusing to send again"
            )
        }

        // Cooldown: skip if we sent a stability payment recently
        val prefs = FCMService.getPrefs(this)
        val lastSent = prefs.getLong("bg_last_stability_sent", 0)
        val now = System.currentTimeMillis() / 1000
        if (lastSent > 0 && (now - lastSent) < 120) {
            Log.d(TAG, "Cooldown: ${now - lastSent}s since last payment, skipping (120s required)")
            return
        }

        val price = fetchMedianPrice()
        if (price <= 0) {
            Log.w(TAG, "Could not fetch BTC price")
            return
        }
        // The LSP's books first: a sync the app kept for a trusted price would otherwise wait for
        // the app's next stability check. A send whose deduction still waits for those books holds
        // the payment: the LSP priced it itself, so paying now would pay the gap. Unreadable counts
        // as waiting.
        val awaitingLspBooks =
            try {
                DatabaseService(this).use { db ->
                    db.applyKeptSyncs(price)
                    db.awaitsLspBooks()
                }
            } catch (_: Exception) {
                true
            }
        if (awaitingLspBooks) {
            Log.d(TAG, "A send waits for the LSP's books, not paying")
            return
        }

        // Price rose — user owes LSP sats. Read channel state and send keysend.
        val channelState =
            loadChannelStateFromDB()
                ?: run {
                    Log.w(TAG, "No channel state in DB")
                    return
                }

        val expectedUsd = channelState.expectedUsd

        // Use backingSats from DB directly — set at trade time, reset after payments
        val backingSats = channelState.backingSats

        // A sub-cent target with backing is an unsettled LSP surplus (#322), not "no position":
        // fall through so the surplus settles as a normal above-par payment.
        if (expectedUsd < 0.01 && backingSats == 0L) {
            Log.d(TAG, "No stable position, skipping")
            return
        }

        Log.d(TAG, "Channel state: expectedUSD=$expectedUsd, backingSats=$backingSats")

        // Calculate stability check using backing_sats from DB
        val stableUsdValue =
            if (backingSats > 0) {
                (backingSats.toDouble() / Constants.SATS_IN_BTC) * price
            } else {
                0.0
            }

        val dollarsFromPar = stableUsdValue - expectedUsd
        // Clamp the denominator: at a zero/tiny target an unclamped ratio would pin the residue
        // inside the deadband (percentFromPar == 0) and block its settlement.
        val percentFromPar =
            abs(dollarsFromPar / maxOf(expectedUsd, StabilityService.MINIMUM_STABLE_USD)) * 100.0

        if (
            percentFromPar < Constants.STABILITY_THRESHOLD_PERCENT ||
                abs(dollarsFromPar) < Constants.STABILITY_THRESHOLD_USD
        ) {
            Log.d(TAG, "Within threshold (${percentFromPar}%), skipping")
            return
        }

        if (dollarsFromPar <= 0) {
            Log.d(TAG, "Price went down, not up — nothing to pay")
            return
        }

        // Stable allocations are sat-denominated — floor to whole sats so the signed amount
        // matches the keysend exactly (mirrors src/stable.rs).
        val amountMsat =
            Math.floor(dollarsFromPar / price * Constants.SATS_IN_BTC * 1000).toLong() / 1000L *
                1000L
        if (amountMsat <= 0) return

        Log.d(TAG, "Sending stability payment: $amountMsat msat ($$dollarsFromPar)")

        // Chain-freshness gate (see #243): never keysend on a stale chain tip — an outbound
        // HTLC built on an old best block understates its expiry, and LDK later force-closes
        // on it. If stale, wait for LDK's background sync within this service's existing
        // work budget. Checked BEFORE the claim so a deferral never leaves a
        // claimed-but-unsent marker that would block the foreground retry.
        val initialSyncAge = lightningSyncAgeSecs(node)
        logStabilityGateEvent("stability_background_attempted", initialSyncAge, waitedMs = 0)
        var waitedMs = 0L
        if (!lightningSyncIsFresh(node)) {
            val waitStart = System.currentTimeMillis()
            val waitDeadline = waitStart + POLL_TIMEOUT_SECS * 1000L
            while (System.currentTimeMillis() < waitDeadline && !lightningSyncIsFresh(node)) {
                Thread.sleep(SYNC_FRESHNESS_POLL_MS)
            }
            waitedMs = System.currentTimeMillis() - waitStart
            if (!lightningSyncIsFresh(node)) {
                logStabilityGateEvent(
                    "stability_background_deferred_stale_sync",
                    initialSyncAge,
                    waitedMs,
                )
                Log.w(
                    TAG,
                    "Lightning sync still stale after ${waitedMs}ms — deferring to foreground",
                )
                FCMService.flagPendingPayment(this)
                return
            }
            logStabilityGateEvent("stability_background_fresh_after_wait", initialSyncAge, waitedMs)
        } else {
            logStabilityGateEvent("stability_background_fresh_ready", initialSyncAge, waitedMs)
        }

        // Atomically claim the send before starting it. If another process (foreground timer)
        // already holds the marker, the claim is denied and we skip this tick — this is the
        // check-and-set that prevents a double send. The marker holds the keysend's id before it
        // is sent, so recovery matches it exactly.
        val preimage = KeysendPreimage.random()
        if (
            !claimPendingSendInDB(
                dbPath,
                amountMsat,
                price,
                preimage.paymentId,
                channelState.userChannelId.ifEmpty { null },
            )
        ) {
            Log.d(TAG, "Pending send already claimed by another sender — skipping this tick")
            return
        }

        // Re-check after the claim: the SQLite claim can take up to ~2s under cross-process
        // contention and could carry the timestamp past the 120s boundary. No send happened,
        // so clear the claim rather than blocking the foreground retry.
        if (!lightningSyncIsFresh(node)) {
            try {
                clearPendingSendInDB(dbPath)
            } catch (_: Exception) {}
            logStabilityGateEvent(
                "stability_background_deferred_stale_sync",
                initialSyncAge,
                waitedMs,
            )
            Log.w(TAG, "Lightning sync went stale during claim — deferring to foreground")
            FCMService.flagPendingPayment(this)
            return
        }

        val paymentIdString: String
        try {
            // Attach only the signed STABILITY_PAYMENT_V1 envelope bound to this exact
            // amount and channel — the legacy [0x01] marker is gone (#270). If the
            // envelope can't be built, release the claim and skip the payment entirely.
            val signedEnvelope =
                StabilityPaymentProtocol.buildSignedEnvelope(
                    channelId = channelState.channelId,
                    amountMsat = amountMsat,
                    expectedUsd = channelState.expectedUsd,
                    sign = { payload -> node.signMessage(payload.map { it.toUByte() }) },
                )
            if (signedEnvelope == null) {
                try {
                    clearPendingSendInDB(dbPath)
                } catch (_: Exception) {}
                Log.w(TAG, "Could not build signed stability envelope — skipping payment")
                return
            }
            val records =
                listOf(
                    CustomTlvRecord(
                        Constants.SIGNED_STABILITY_TLV_TYPE.toULong(),
                        signedEnvelope.toByteArray(Charsets.UTF_8),
                    )
                )
            // Set before the call: LDK may add the HTLC even when the call then throws.
            paymentActivity = true
            val paymentId =
                node
                    .spontaneousPayment()
                    .sendWithPreimageAndCustomTlvs(
                        amountMsat.toULong(),
                        LspPreferencesManager.getLspPubkey(this),
                        records,
                        preimage.hex,
                        null,
                    )
            paymentIdString = paymentId.toString()
        } catch (e: NodeException.PersistenceFailed) {
            // LDK may have started the keysend before failing to save it. Keep the claim:
            // the keysend's success or failure event carries the planned id.
            throw BackingUpdateFailed(
                "Stability keysend outcome unknown; marker kept for ${preimage.paymentId}"
            )
        } catch (e: Exception) {
            // The send failed, so there is no successful payment to protect.
            try {
                clearPendingSendInDB(dbPath)
            } catch (_: Exception) {}
            Log.e(TAG, "Stability keysend failed", e)
            throw e
        }
        // Only an accepted send counts as sent_* — denied-claim and send-failure runs must
        // not inflate the pilot's send numbers.
        logStabilityGateEvent(
            if (waitedMs > 0) "stability_background_sent_after_sync"
            else "stability_background_sent_fresh",
            initialSyncAge,
            waitedMs,
        )
        Log.d(TAG, "Stability keysend sent successfully")

        try {
            setPendingSendPaymentIdInDB(dbPath, paymentIdString)
        } catch (e: Exception) {
            throw BackingUpdateFailed(
                "Payment was sent but could not be marked sent; reconcile will look up its planned id"
            )
        }
        val sentAt = System.currentTimeMillis() / 1000
        FCMService.getPrefs(this).edit().putLong("bg_last_stability_sent", sentAt).commit()

        val amountSats = amountMsat / 1000
        val result =
            recordPaymentAtomicInDB(
                dbPath,
                paymentIdString,
                "stability",
                "sent",
                amountMsat,
                price,
                -amountSats,
                userChannelId = channelState.userChannelId,
            )
        if (result == InsertResult.FAILED || result == InsertResult.MISSING_CHANNEL) {
            throw BackingUpdateFailed(
                "Payment was sent but DB persistence failed; durable marker will drive reconciliation"
            )
        }
        clearPendingSendInDB(dbPath)
        Log.d(TAG, "Recorded outgoing payment and updated backingSats -= $amountSats atomically")
    }

    private fun lightningSyncAgeSecs(node: Node): Long? =
        StabilityFreshness.syncAgeSecs(
            node.status().latestLightningWalletSyncTimestamp?.toLong(),
            System.currentTimeMillis() / 1000,
        )

    private fun lightningSyncIsFresh(node: Node): Boolean =
        StabilityFreshness.isFresh(
            node.status().latestLightningWalletSyncTimestamp?.toLong(),
            System.currentTimeMillis() / 1000,
        )

    /**
     * Structured pilot metric for the background user_to_lsp freshness gate. No wallet secrets or
     * payment identifiers — platform, sync age, wait time, and strip state only.
     */
    private fun logStabilityGateEvent(event: String, prevSyncAgeSecs: Long?, waitedMs: Long) {
        val json =
            JSONObject()
                .put("event", event)
                .put("platform", "android")
                .put("prev_sync_age_secs", prevSyncAgeSecs ?: JSONObject.NULL)
                .put("waited_ms", waitedMs)
                .put("node_metrics_reset", nodeMetricsReset)
        Log.i(TAG, "STABILITY_GATE $json")
    }

    /**
     * Resolve any leftover pending-send marker. Returns true when no unresolved marker blocks a new
     * send; false means wait (a send may still be in flight).
     */
    private fun reconcilePendingOutgoingPayment(node: Node, dbPath: String): Boolean {
        val pending = loadPendingSendFromDB(dbPath) ?: return true
        var pendingPaymentId = pending.paymentId
        // Another sender may claim a new marker while this runs, so only the marker read here is
        // changed or cleared.

        if (pendingPaymentId.isEmpty()) {
            // The previous sender stopped before saving that the keysend left. Resolve the outcome
            // against LDK's payment store instead of blocking forever.
            val outcome =
                try {
                    PendingStabilitySendRecovery.resolve(
                        pending,
                        now = System.currentTimeMillis() / 1000,
                        payment = node::payment,
                        payments = node::listPayments,
                        isRecorded = { id -> isBookedInDB(dbPath, id) },
                    )
                } catch (e: Exception) {
                    Log.w(TAG, "Payment lookup failed during reconcile: ${e.message}")
                    return false
                }
            when (outcome) {
                is UnconfirmedStabilitySend.Sent -> {
                    if (setPendingSendPaymentIdInDBIfSame(dbPath, pending, outcome.paymentId)) {
                        Log.d(
                            TAG,
                            "Reconcile: keysend ${outcome.paymentId} was sent for this marker",
                        )
                    }
                    pendingPaymentId = outcome.paymentId
                }
                UnconfirmedStabilitySend.Wait -> return false
                is UnconfirmedStabilitySend.NotSent -> {
                    if (clearPendingSendInDBIfSame(dbPath, pending)) {
                        Log.w(TAG, "Reconcile: ${outcome.reason} — cleared marker, no debit")
                    }
                    return true
                }
            }
        }

        if (pending.amountMsat <= 0) {
            if (clearPendingSendInDBIfSame(dbPath, pending)) {
                Log.w(
                    TAG,
                    "Reconcile: corrupt marker (amount_msat=${pending.amountMsat}) — cleared",
                )
            }
            return true
        }

        val amountSats = pending.amountMsat / 1000
        // The debit belongs to the channel that claimed the send; a marker saved by an older build
        // names none and falls back to the current one. A closed channel's books went with it, so
        // its payment is recorded without taking it from another channel's backing.
        val currentUserChannelId = activeUserChannelId()
        val userChannelId = pending.userChannelId ?: currentUserChannelId
        val channelGone =
            pending.userChannelId != null && !channelRowExistsInDB(dbPath, pending.userChannelId)
        val result =
            persistPaymentAtomicInDB(
                dbPath,
                pendingPaymentId,
                "stability",
                "sent",
                pending.amountMsat,
                pending.price,
                if (channelGone) null else -amountSats,
                userChannelId = userChannelId,
                touchChannelTimestamp =
                    userChannelId != null && userChannelId == currentUserChannelId,
            )
        if (result == InsertResult.FAILED || result == InsertResult.MISSING_CHANNEL) {
            Log.e(TAG, "Could not reconcile previously sent payment — will retry later")
            return false
        }
        if (channelGone) {
            AuditService.log(
                "STABILITY_PAYMENT_CHANNEL_GONE",
                mapOf(
                    "payment_id" to pendingPaymentId,
                    "user_channel_id" to userChannelId,
                    "amount_msat" to pending.amountMsat,
                ),
            )
        }
        clearPendingSendInDBIfSame(dbPath, pending)
        Log.d(TAG, "Reconciled previously sent outgoing payment $pendingPaymentId")
        return true
    }

    // --- Pending outgoing stability send marker (raw-SQLite copies of DatabaseService's
    //     pending_stability_send operations, usable without the main app process) ---

    private fun ensurePendingSendTable(db: SQLiteDatabase) =
        DatabaseService.createPendingStabilitySendTable(db)

    /**
     * Applied inbound STABILITY_PAYMENT_V1 settlement ids (replay guard). Same schema as
     * DatabaseService.createStabilitySettlementsTable — IF NOT EXISTS for either process.
     */
    private fun ensureSettlementTable(db: SQLiteDatabase) {
        db.execSQL(
            """
            CREATE TABLE IF NOT EXISTS stability_settlements (
                settlement_id TEXT PRIMARY KEY,
                created_at INTEGER DEFAULT (strftime('%s','now'))
            )
        """
        )
    }

    /**
     * Atomic check-and-set: returns false when a marker already exists (claim denied). BEGIN
     * IMMEDIATE holds the write lock across the SELECT + INSERT.
     */
    private fun claimPendingSendInDB(
        dbPath: String,
        amountMsat: Long,
        price: Double,
        plannedPaymentId: String,
        userChannelId: String?,
    ): Boolean {
        val db = SQLiteDatabase.openDatabase(dbPath, null, SQLiteDatabase.OPEN_READWRITE)
        try {
            ensurePendingSendTable(db)
            db.execSQL("BEGIN IMMEDIATE")
            try {
                val cursor = db.rawQuery("SELECT id FROM pending_stability_send WHERE id = 1", null)
                val exists = cursor.use { it.moveToFirst() }
                if (exists) {
                    db.execSQL("ROLLBACK")
                    return false
                }
                db.execSQL(
                    "INSERT INTO pending_stability_send (id, payment_id, amount_msat, price, created_at, planned_payment_id, user_channel_id) VALUES (1, '', ?, ?, ?, ?, ?)",
                    arrayOf<Any?>(
                        amountMsat,
                        price,
                        System.currentTimeMillis() / 1000,
                        plannedPaymentId,
                        userChannelId,
                    ),
                )
                db.execSQL("COMMIT")
                return true
            } catch (e: Exception) {
                try {
                    db.execSQL("ROLLBACK")
                } catch (_: Exception) {}
                throw e
            }
        } finally {
            db.close()
        }
    }

    private fun setPendingSendPaymentIdInDB(dbPath: String, paymentId: String) {
        val db = SQLiteDatabase.openDatabase(dbPath, null, SQLiteDatabase.OPEN_READWRITE)
        try {
            ensurePendingSendTable(db)
            db.execSQL(
                "UPDATE pending_stability_send SET payment_id = ? WHERE id = 1",
                arrayOf(paymentId),
            )
        } finally {
            db.close()
        }
    }

    private fun loadPendingSendFromDB(dbPath: String): PendingStabilitySend? {
        if (!File(dbPath).exists()) return null
        // READWRITE so ensurePendingSendTable can create the table on first touch.
        val db = SQLiteDatabase.openDatabase(dbPath, null, SQLiteDatabase.OPEN_READWRITE)
        try {
            ensurePendingSendTable(db)
            val cursor =
                db.rawQuery(
                    "SELECT payment_id, amount_msat, price, created_at, planned_payment_id, user_channel_id FROM pending_stability_send WHERE id = 1",
                    null,
                )
            return cursor.use {
                if (it.moveToFirst()) {
                    PendingStabilitySend(
                        paymentId = it.getString(0),
                        amountMsat = it.getLong(1),
                        price = it.getDouble(2),
                        createdAt = it.getLong(3),
                        plannedPaymentId = if (it.isNull(4)) null else it.getString(4),
                        userChannelId = if (it.isNull(5)) null else it.getString(5),
                    )
                } else null
            }
        } finally {
            db.close()
        }
    }

    /** Unreadable counts as present: the debit then waits for a readable row, as before. */
    private fun channelRowExistsInDB(dbPath: String, userChannelId: String): Boolean =
        try {
            val db = SQLiteDatabase.openDatabase(dbPath, null, SQLiteDatabase.OPEN_READONLY)
            try {
                db.rawQuery(
                        "SELECT 1 FROM channels WHERE user_channel_id = ?",
                        arrayOf(userChannelId),
                    )
                    .use { it.moveToFirst() }
            } finally {
                db.close()
            }
        } catch (_: Exception) {
            true
        }

    /** Whether this payment id is already booked as a payment or as a trade fee. */
    private fun isBookedInDB(dbPath: String, paymentId: String): Boolean {
        val db = SQLiteDatabase.openDatabase(dbPath, null, SQLiteDatabase.OPEN_READONLY)
        try {
            return db.rawQuery(
                    "SELECT 1 FROM payments WHERE payment_id = ?1 UNION ALL SELECT 1 FROM trades WHERE trade_payment_id = ?1 LIMIT 1",
                    arrayOf(paymentId),
                )
                .use { it.moveToFirst() }
        } finally {
            db.close()
        }
    }

    private fun setPendingSendPaymentIdInDBIfSame(
        dbPath: String,
        marker: PendingStabilitySend,
        paymentId: String,
    ): Boolean {
        val db = SQLiteDatabase.openDatabase(dbPath, null, SQLiteDatabase.OPEN_READWRITE)
        try {
            ensurePendingSendTable(db)
            val (where, args) = DatabaseService.samePendingSend(marker)
            val values = ContentValues().apply { put("payment_id", paymentId) }
            return db.update("pending_stability_send", values, where, args) > 0
        } finally {
            db.close()
        }
    }

    private fun clearPendingSendInDBIfSame(dbPath: String, marker: PendingStabilitySend): Boolean {
        val db = SQLiteDatabase.openDatabase(dbPath, null, SQLiteDatabase.OPEN_READWRITE)
        try {
            ensurePendingSendTable(db)
            val (where, args) = DatabaseService.samePendingSend(marker)
            return db.delete("pending_stability_send", where, args) > 0
        } finally {
            db.close()
        }
    }

    private fun clearPendingSendInDB(dbPath: String) {
        val db = SQLiteDatabase.openDatabase(dbPath, null, SQLiteDatabase.OPEN_READWRITE)
        try {
            ensurePendingSendTable(db)
            db.execSQL("DELETE FROM pending_stability_send WHERE id = 1")
        } finally {
            db.close()
        }
    }

    private data class ChannelState(
        val expectedUsd: Double,
        val receiverSats: Long,
        val nativeSats: Long,
        val backingSats: Long,
        val latestPrice: Double,
        val userChannelId: String,
        val channelId: String,
    )

    private fun loadChannelStateFromDB(): ChannelState? {
        val dbFile = File(Constants.userDataDir(this), "stablechannels.db")
        if (!dbFile.exists()) return null

        return try {
            val db =
                SQLiteDatabase.openDatabase(dbFile.absolutePath, null, SQLiteDatabase.OPEN_READONLY)
            val cursor =
                db.rawQuery(
                    // Pick the single active channel deterministically. The user_channel_id it
                    // returns is
                    // the stable key every backing UPDATE targets by — the write never re-selects
                    // by recency.
                    "SELECT expected_usd, receiver_sats, latest_price, stable_sats, user_channel_id, channel_id FROM channels WHERE user_channel_id IS NOT NULL AND user_channel_id != '' ORDER BY updated_at DESC, channel_id DESC LIMIT 1",
                    null,
                )
            val result = cursor.use {
                if (it.moveToFirst()) {
                    ChannelState(
                        expectedUsd = it.getDouble(0),
                        receiverSats = it.getLong(1),
                        nativeSats = 0, // not in DB schema, computed at runtime
                        backingSats = it.getLong(3),
                        latestPrice = it.getDouble(2),
                        userChannelId = it.getString(4),
                        channelId = it.getString(5),
                    )
                } else null
            }
            db.close()
            result
        } catch (e: Exception) {
            Log.e(TAG, "Failed to read channel state from DB", e)
            null
        }
    }

    /**
     * Resolve the single active channel's user_channel_id — the stable key backing UPDATEs target.
     * Returns null when no channel row exists, in which case a backing update must fail (not
     * guess).
     */
    private fun activeUserChannelId(): String? =
        loadChannelStateFromDB()?.userChannelId?.takeIf { it.isNotEmpty() }

    private fun fetchMedianPrice(): Double {
        // Anchor to the app's last accepted price so the large-move circuit breaker also
        // protects the unattended path (mirrors the iOS notification extension).
        val lastTrustedPrice = PriceOracleAnchorStore.freshPrice(this)
        val usdPrices = fetchOracleFeeds(PriceOracle.DIRECT_USD_FEEDS)
        val price =
            try {
                PriceOracle.resolve(usdPrices, emptyList(), emptyList(), lastTrustedPrice).price
            } catch (error: PriceOracleException) {
                if (error.quarantinesPrice) {
                    Log.w(TAG, "Rejected direct USD price: ${error.message}")
                    return 0.0
                }
                Log.w(TAG, "Direct USD unavailable: ${error.message}; trying USDT fallback")
                val fallback =
                    fetchOracleFeeds(PriceOracle.BITCOIN_USDT_FEEDS + PriceOracle.USDT_USD_FEEDS)
                val usdtNames = PriceOracle.BITCOIN_USDT_FEEDS.map { it.name }.toSet()
                val pegNames = PriceOracle.USDT_USD_FEEDS.map { it.name }.toSet()
                try {
                    PriceOracle.resolve(
                            emptyList(),
                            fallback.filter { it.feedName in usdtNames },
                            fallback.filter { it.feedName in pegNames },
                            lastTrustedPrice,
                        )
                        .price
                } catch (fallbackError: Exception) {
                    Log.w(TAG, "Rejected USDT fallback: ${fallbackError.message}")
                    return 0.0
                }
            }
        if (price > 0.0) {
            PriceOracleAnchorStore.save(this, price)
        }
        return price
    }

    private fun fetchOracleFeeds(feeds: List<PriceFeedConfig>): List<NamedPrice> {
        val prices = java.util.Collections.synchronizedList(mutableListOf<NamedPrice>())
        val latch = java.util.concurrent.CountDownLatch(feeds.size)

        for (feed in feeds) {
            val request = Request.Builder().url(feed.urlFormat).build()
            httpClient
                .newCall(request)
                .enqueue(
                    object : okhttp3.Callback {
                        override fun onFailure(call: okhttp3.Call, e: java.io.IOException) {
                            Log.w(TAG, "${feed.name} failed: ${e.message}")
                            latch.countDown()
                        }

                        override fun onResponse(call: okhttp3.Call, response: okhttp3.Response) {
                            try {
                                if (!response.isSuccessful) {
                                    Log.w(TAG, "${feed.name} failed: HTTP ${response.code}")
                                    return
                                }
                                val body = response.body?.string() ?: return
                                val json = JSONTokener(body).nextValue()
                                val price = extractPrice(json, feed.jsonPath)
                                if (price != null) {
                                    prices.add(NamedPrice(feed.name, price))
                                    Log.d(TAG, "${feed.name} succeeded")
                                }
                            } catch (error: Exception) {
                                Log.w(TAG, "${feed.name} failed: ${error.message}")
                            } finally {
                                response.close()
                                latch.countDown()
                            }
                        }
                    }
                )
        }

        latch.await(Constants.PRICE_FETCH_TIMEOUT_SECS + 1, TimeUnit.SECONDS)
        return synchronized(prices) { prices.toList() }
    }

    private fun extractPrice(json: Any, path: List<String>): Double? {
        var current: Any = json
        for (key in path) {
            current =
                when (current) {
                    is JSONObject -> current.opt(key) ?: return null
                    is JSONArray -> current.opt(key.toIntOrNull() ?: return null) ?: return null
                    else -> return null
                }
        }
        return when (current) {
            is Double -> current
            is Int -> current.toDouble()
            is Long -> current.toDouble()
            is String -> current.toDoubleOrNull()
            is JSONArray ->
                when (val first = current.opt(0)) {
                    is String -> first.toDoubleOrNull()
                    is Double -> first
                    is Int -> first.toDouble()
                    is Long -> first.toDouble()
                    else -> null
                }
            else -> null
        }
    }

    /**
     * Delete network_graph, scorer, and node_metrics from the LDK SQLite DB. The background service
     * doesn't need gossip (it only routes to the LSP, a direct peer). This reduces the DB from
     * ~10MB to ~30KB, preventing OOM on low-memory devices.
     *
     * Returns true when node_metrics was deleted: that resets LDK's persisted
     * latest_lightning_wallet_sync_timestamp, so the freshness gate must wait for a new sync on
     * this run instead of inheriting the foreground app's recent one.
     */
    private fun stripGossipFromDB(dataDir: File): Boolean {
        val ldkDbPath = File(dataDir, "ldk_node_data.sqlite")
        if (!ldkDbPath.exists()) return false

        try {
            val db =
                SQLiteDatabase.openDatabase(
                    ldkDbPath.absolutePath,
                    null,
                    SQLiteDatabase.OPEN_READWRITE,
                )

            // Check if network_graph exists and is large enough to matter
            val cursor =
                db.rawQuery(
                    "SELECT LENGTH(value) FROM ldk_node_data WHERE key = 'network_graph'",
                    null,
                )
            val graphSize = cursor.use { if (it.moveToFirst()) it.getInt(0) else 0 }

            val stripped = graphSize > 100_000
            if (stripped) {
                db.execSQL("DELETE FROM ldk_node_data WHERE key = 'network_graph'")
                db.execSQL("DELETE FROM ldk_node_data WHERE key = 'scorer'")
                db.execSQL("DELETE FROM ldk_node_data WHERE key = 'node_metrics'")
                Log.d(TAG, "Stripped gossip from LDK DB (saved ${graphSize / 1024}KB)")
            } else {
                Log.d(TAG, "Gossip data small ($graphSize bytes), skipping strip")
            }
            db.close()
            return stripped
        } catch (e: Exception) {
            Log.w(TAG, "Failed to strip gossip from LDK DB: ${e.message}")
            return false
        }
    }
}
