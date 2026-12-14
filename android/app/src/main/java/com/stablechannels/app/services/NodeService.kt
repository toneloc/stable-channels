package com.stablechannels.app.services

import android.content.Context
import android.util.Log
import com.stablechannels.app.domain.seed.MnemonicInput
import com.stablechannels.app.domain.send.OutboundPaymentStatus
import com.stablechannels.app.domain.send.PaymentFeeEstimator
import com.stablechannels.app.util.Constants
import com.stablechannels.app.util.LspPreferencesManager
import com.stablechannels.app.util.QRCodeUtils
import com.stablechannels.app.util.StabilityFreshness
import fr.acinq.bitcoin.MnemonicCode
import java.io.File
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.channels.ReceiveChannel
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch
import org.lightningdevkit.ldknode.*

class NodeService(private val context: Context) {

    var node: Node? = null
        private set

    private val _isRunning = MutableStateFlow(false)
    val isRunningFlow: StateFlow<Boolean> = _isRunning.asStateFlow()
    val isRunning: Boolean
        get() = _isRunning.value

    var nodeId: String = ""
        private set

    /** Network of the running node, set on start. */
    var activeNetwork: Network? = null
        private set

    var channels: List<ChannelDetails> = emptyList()
        private set

    /**
     * Set from the moment a channel open may have spent the on-chain coins until the wallet has
     * synced past it. Until then the wallet still lists those coins, and a send or another open
     * would spend them a second time (#283).
     */
    @Volatile var onchainSpendLocked = false

    private fun requireOnchainSpendAllowed() {
        if (onchainSpendLocked) throw OnchainSpendLockedException()
    }

    private val _savedMnemonic =
        MutableStateFlow(
            // Pre-load saved mnemonic from disk so it's available immediately
            File(Constants.userDataDir(context), "seed_phrase")
                .takeIf { it.exists() }
                ?.readText()
                ?.trim()
                ?.ifEmpty { null }
        )
    val savedMnemonicFlow: StateFlow<String?> = _savedMnemonic.asStateFlow()
    val savedMnemonic: String?
        get() = _savedMnemonic.value

    /**
     * The 64-byte seed [start] builds the node from: the BIP39 seed of the mnemonic, or a
     * pre-upgrade wallet's keys_seed.
     */
    fun walletSeed(): ByteArray =
        savedMnemonic?.let { MnemonicCode.toSeed(it.trim().split(Regex("\\s+")), "") }
            ?: File(Constants.userDataDir(context), "keys_seed").readBytes()

    private var eventJob: Job? = null
    private val scope = CoroutineScope(Dispatchers.IO)

    // Each event is paired with a CompletableDeferred. The event loop awaits the deferred
    // before calling n.eventHandled(), ensuring ack happens after processing completes.
    // Boolean deferred: true = call n.eventHandled(); false = skip (LDK will retry this event).
    private val _eventChannel =
        Channel<Pair<Event, CompletableDeferred<Boolean>>>(Channel.RENDEZVOUS)
    val eventChannel: ReceiveChannel<Pair<Event, CompletableDeferred<Boolean>>> = _eventChannel

    @Synchronized
    fun start(
        network: Network,
        esploraURL: String,
        mnemonic: String?,
        strictLspConnect: Boolean = false,
    ) {
        if (node != null || _isRunning.value) {
            throw AlreadyRunningException()
        }
        // A restore phrase that fails BIP39 is rejected before the wallet is wiped or overwritten.
        require(mnemonic == null || isValidMnemonic(mnemonic)) {
            "This recovery phrase is not valid. Check the words and their order against your backup."
        }
        if (!LdkNodeOwner.tryAcquire(LdkNodeOwner.MAIN_APP)) {
            throw IllegalStateException(
                "LDK node data is already owned by ${LdkNodeOwner.currentOwner() ?: "another owner"}"
            )
        }

        var ldkNode: Node? = null

        try {
            val dataDir = Constants.userDataDir(context)
            val lspPubkey = LspPreferencesManager.getLspPubkey(context)
            val lspAddress = LspPreferencesManager.getLspAddress(context)
            val anchorConfig =
                AnchorChannelsConfig(
                    trustedPeersNoReserve = listOf(lspPubkey),
                    perChannelReserveSats = 25_000UL,
                )

            val config =
                Config(
                    storageDirPath = dataDir.absolutePath,
                    network = network,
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
            builder.setChainSourceEsplora(esploraURL, null)

            val rgsUrl =
                when (network) {
                    Network.BITCOIN -> Constants.RGSServer.BITCOIN
                    Network.SIGNET -> Constants.RGSServer.SIGNET
                    Network.TESTNET -> Constants.RGSServer.TESTNET
                    else -> Constants.RGSServer.BITCOIN
                }
            builder.setGossipSourceRgs(rgsUrl)

            builder.setLiquiditySourceLsps2(
                lspPubkey,
                lspAddress,
                null,
            )

            val seedPhrasePath = File(Constants.userDataDir(context), "seed_phrase")
            val keySeedPath = File(Constants.userDataDir(context), "keys_seed")

            // Which mnemonic to use; a restore or a truly new wallet starts from wiped data.
            val wipesData = mnemonic != null || (!seedPhrasePath.exists() && !keySeedPath.exists())
            val words: String =
                when {
                    mnemonic != null -> mnemonic.trim()
                    seedPhrasePath.exists() -> seedPhrasePath.readText().trim()
                    !keySeedPath.exists() -> generateEntropyMnemonic(null)
                    // Pre-upgrade wallet with only keys_seed, no mnemonic available
                    else -> ""
                }

            // Entropy comes before any wipe or write, so a phrase LDK rejects changes nothing.
            val nodeEntropy =
                if (words.isNotEmpty()) {
                    NodeEntropy.fromBip39Mnemonic(words, null)
                } else {
                    // Pre-upgrade wallet with only keys_seed: derive entropy from that seed file.
                    NodeEntropy.fromSeedPath(keySeedPath.absolutePath)
                }
            if (wipesData) wipeWalletData(context)
            if (words.isNotEmpty()) {
                seedPhrasePath.writeText(words)
                _savedMnemonic.value = words
            }

            val startedNode = builder.build(nodeEntropy)
            ldkNode = startedNode
            startedNode.start()

            node = startedNode
            _isRunning.value = true
            nodeId = startedNode.nodeId()
            activeNetwork = network

            // Connect to LSP. Only the LSP-switch restart path (strictLspConnect) treats a
            // failed connect as fatal so it can roll back; ordinary starts log-and-continue so a
            // transient LSP outage at cold start / foreground resume doesn't brick the node.
            try {
                startedNode.connect(lspPubkey, lspAddress, true)
            } catch (e: Exception) {
                Log.w("NodeService", "LSP connect failed: ${e.message}")
                if (strictLspConnect) {
                    throw e
                }
            }

            refreshChannels()
            startEventLoop()
        } catch (e: Exception) {
            eventJob?.cancel()
            eventJob = null
            try {
                ldkNode?.stop()
            } catch (stopError: Exception) {
                Log.w(
                    "NodeService",
                    "Failed to stop node after start failure: ${stopError.message}",
                )
            }
            node = null
            _isRunning.value = false
            LdkNodeOwner.release(LdkNodeOwner.MAIN_APP)
            throw e
        }
    }

    // Synchronized like start(): a start waits for a stop in flight to finish and release the owner
    // lock, and a stop waits for a start in flight, so the two never overlap.
    @Synchronized
    fun stop() {
        // A start that has acquired the process-wide owner may still be building the node.
        // Do not release that owner until start() either succeeds or cleans up its own failure.
        if (node == null && !_isRunning.value) return

        try {
            eventJob?.cancel()
            eventJob = null
            node?.stop()
        } finally {
            node = null
            _isRunning.value = false
            LdkNodeOwner.release(LdkNodeOwner.MAIN_APP)
        }
    }

    /** Whether the node holds an event the app has not marked handled yet. */
    fun hasUnhandledEvent(): Boolean =
        try {
            node?.nextEvent() != null
        } catch (e: Exception) {
            false
        }

    private fun startEventLoop() {
        eventJob = scope.launch {
            val n = node ?: return@launch
            var retryDelayMs = 1_000L
            while (true) {
                val event = n.nextEventAsync()
                val ack = CompletableDeferred<Boolean>()
                _eventChannel.send(Pair(event, ack)) // suspends until AppState receives
                if (ack.await()) {
                    n.eventHandled()
                    retryDelayMs = 1_000L
                } else {
                    Log.w("NodeService", "Event processing failed; retrying in ${retryDelayMs}ms")
                    delay(retryDelayMs)
                    retryDelayMs = (retryDelayMs * 2).coerceAtMost(30_000L)
                }
            }
        }
    }

    fun refreshChannels() {
        channels = node?.listChannels() ?: emptyList()
    }

    /**
     * Opens a channel to the LSP with the whole on-chain balance and returns its user channel id.
     * The LSP is asked to keep no reserve in it: LDK allows that on anchor channels only, so a
     * refused open ends as a closed channel instead of being retried as a non-anchor one, which the
     * app's recovery and own force close do not handle (#283).
     */
    fun openChannelWithAllFunds(lspPubkey: String, lspAddress: String): String {
        val n = node ?: throw NodeServiceError()
        return n.open0reserveChannelWithAll(lspPubkey, lspAddress, null, null)
    }

    fun closeChannel(userChannelId: String, counterpartyNodeId: String) {
        val n = node ?: throw NodeServiceError()
        n.closeChannel(userChannelId, counterpartyNodeId)
    }

    /**
     * Unilateral close. With the LSP as a trusted peer, ldk-node does not broadcast our close;
     * [com.stablechannels.app.AppState.emergencyCloseChannel] follows it (#456).
     */
    fun forceCloseChannel(userChannelId: String, counterpartyNodeId: String) {
        val n = node ?: throw NodeServiceError()
        n.forceCloseChannel(userChannelId, counterpartyNodeId, "user_emergency_force_close")
    }

    fun spliceIn(userChannelId: String, counterpartyNodeId: String, amountSats: Long) {
        val n = node ?: throw NodeServiceError()
        requireOnchainSpendAllowed()
        n.spliceIn(userChannelId, counterpartyNodeId, amountSats.toULong())
    }

    fun spliceInWithAll(userChannelId: String, counterpartyNodeId: String) {
        val n = node ?: throw NodeServiceError()
        requireOnchainSpendAllowed()
        n.spliceInWithAll(userChannelId, counterpartyNodeId)
    }

    fun spliceOut(
        userChannelId: String,
        counterpartyNodeId: String,
        address: String,
        amountSats: Long,
    ) {
        val n = node ?: throw NodeServiceError()
        n.spliceOut(
            userChannelId,
            counterpartyNodeId,
            QRCodeUtils.normalizeAddress(address),
            amountSats.toULong(),
        )
    }

    fun sendPayment(invoice: Bolt11Invoice): String {
        val n = node ?: throw NodeServiceError()
        return n.bolt11Payment().send(invoice, null)
    }

    fun sendPaymentUsingAmount(invoice: Bolt11Invoice, amountMsat: Long): String {
        val n = node ?: throw NodeServiceError()
        return n.bolt11Payment().sendUsingAmount(invoice, amountMsat.toULong(), null)
    }

    fun sendBolt12(offer: Offer): String {
        val n = node ?: throw NodeServiceError()
        return n.bolt12Payment().send(offer, null, null, null)
    }

    fun sendBolt12UsingAmount(offer: Offer, amountMsat: Long): String {
        val n = node ?: throw NodeServiceError()
        return n.bolt12Payment().sendUsingAmount(offer, amountMsat.toULong(), null, null, null)
    }

    fun sendKeysend(amountMsat: Long, toNodeId: String): String {
        val n = node ?: throw NodeServiceError()
        return n.spontaneousPayment().send(amountMsat.toULong(), toNodeId, null)
    }

    /** Sends with [preimage], so the payment id is [KeysendPreimage.paymentId]. */
    fun sendKeysendWithTLV(
        amountMsat: Long,
        toNodeId: String,
        tlvs: List<CustomTlvRecord>,
        preimage: KeysendPreimage,
    ): String {
        val n = node ?: throw NodeServiceError()
        return n.spontaneousPayment()
            .sendWithPreimageAndCustomTlvs(amountMsat.toULong(), toNodeId, tlvs, preimage.hex, null)
    }

    /**
     * Age in seconds of LDK's last successful Lightning-wallet chain sync, or null when the node
     * isn't running, the wallet has never synced, or the timestamp is in the future.
     */
    fun lightningSyncAgeSecs(): Long? {
        val n = node ?: return null
        val ts = n.status().latestLightningWalletSyncTimestamp?.toLong()
        return StabilityFreshness.syncAgeSecs(ts, System.currentTimeMillis() / 1000)
    }

    /**
     * Send-boundary gate for stability payments (see #243): all foreground stability sends must go
     * through this wrapper, which refuses to pay on a stale chain tip. Throws
     * [StaleLightningSyncException] so the caller can release its send claim and retry on the next
     * stability tick once LDK's background sync catches up.
     */
    fun sendStabilityPayment(
        amountMsat: Long,
        toNodeId: String,
        tlvs: List<CustomTlvRecord>,
        preimage: KeysendPreimage,
    ): String {
        val n = node ?: throw NodeServiceError()
        val ts = n.status().latestLightningWalletSyncTimestamp?.toLong()
        val now = System.currentTimeMillis() / 1000
        if (!StabilityFreshness.isFresh(ts, now)) {
            throw StaleLightningSyncException(StabilityFreshness.syncAgeSecs(ts, now))
        }
        return n.spontaneousPayment()
            .sendWithPreimageAndCustomTlvs(amountMsat.toULong(), toNodeId, tlvs, preimage.hex, null)
    }

    fun receivePayment(amountMsat: Long, description: String): Bolt11Invoice {
        val n = node ?: throw NodeServiceError()
        return n.bolt11Payment()
            .receive(
                amountMsat.toULong(),
                Bolt11InvoiceDescription.Direct(description),
                Constants.INVOICE_EXPIRY_SECS.toUInt(),
            )
    }

    fun receiveVariablePayment(description: String): Bolt11Invoice {
        val n = node ?: throw NodeServiceError()
        return n.bolt11Payment()
            .receiveVariableAmount(
                Bolt11InvoiceDescription.Direct(description),
                Constants.INVOICE_EXPIRY_SECS.toUInt(),
            )
    }

    fun receiveViaJitChannel(amountMsat: Long, description: String): Bolt11Invoice {
        val n = node ?: throw NodeServiceError()
        return n.bolt11Payment()
            .receiveViaJitChannel(
                amountMsat.toULong(),
                Bolt11InvoiceDescription.Direct(description),
                Constants.INVOICE_EXPIRY_SECS.toUInt(),
                null,
            )
    }

    fun newOnchainAddress(): String {
        val n = node ?: throw NodeServiceError()
        return QRCodeUtils.normalizeAddress(n.onchainPayment().newAddress())
    }

    /** A null [feeRateSatVb] lets the node pick the rate. */
    fun sendOnchain(address: String, amountSats: Long, feeRateSatVb: Double? = null): String {
        val n = node ?: throw NodeServiceError()
        requireOnchainSpendAllowed()
        return n.onchainPayment()
            .sendToAddress(
                QRCodeUtils.normalizeAddress(address),
                amountSats.toULong(),
                ldkFeeRate(feeRateSatVb),
            )
    }

    /** Sends the whole on-chain balance; the fee at [feeRateSatVb] comes out of it. */
    fun sendAllOnchain(address: String, feeRateSatVb: Double? = null): String {
        val n = node ?: throw NodeServiceError()
        requireOnchainSpendAllowed()
        return n.onchainPayment()
            .sendAllToAddress(
                QRCodeUtils.normalizeAddress(address),
                false,
                ldkFeeRate(feeRateSatVb),
            )
    }

    /** Rounded up to sat/kwu, so the rate broadcast is never below the rate shown. */
    private fun ldkFeeRate(feeRateSatVb: Double?): FeeRate? =
        feeRateSatVb
            ?.let(PaymentFeeEstimator::satPerKwu)
            ?.takeIf { it > 0 }
            ?.let { FeeRate.fromSatPerKwu(it.toULong()) }

    /** Status of an earlier outbound payment for [paymentHash], or null when there is none. */
    fun outboundPaymentStatus(paymentHash: String): OutboundPaymentStatus? {
        val payment = node?.payment(paymentHash) ?: return null
        if (payment.direction != PaymentDirection.OUTBOUND) return null
        return when (payment.status) {
            PaymentStatus.PENDING -> OutboundPaymentStatus.PENDING
            PaymentStatus.SUCCEEDED -> OutboundPaymentStatus.SUCCEEDED
            PaymentStatus.FAILED -> OutboundPaymentStatus.FAILED
        }
    }

    fun syncWallets() {
        val n = node ?: throw NodeServiceError()
        n.syncWallets()
    }

    fun balances(): BalanceDetails? = node?.listBalances()

    fun spendableOnchainSats(): Long {
        val b = balances() ?: return 0
        return b.spendableOnchainBalanceSats.toLong()
    }

    fun totalOnchainSats(): Long {
        val b = balances() ?: return 0
        return b.totalOnchainBalanceSats.toLong()
    }

    fun signMessage(message: ByteArray): String {
        val n = node ?: throw NodeServiceError()
        return n.signMessage(message.map { it.toUByte() })
    }

    fun verifySignature(message: ByteArray, signature: String, pubkey: String): Boolean {
        return try {
            val n = node ?: return false
            n.verifySignature(message.map { it.toUByte() }, signature, pubkey)
        } catch (_: Exception) {
            false
        }
    }

    companion object {
        /** BIP39 check (words and checksum) that runs before a restore touches any wallet file. */
        fun isValidMnemonic(phrase: String): Boolean = MnemonicInput.isValidBIP39(phrase)

        fun wipeWalletData(context: Context) {
            val dir = Constants.userDataDir(context)
            listOf(
                    "keys_seed",
                    "seed_phrase",
                    "ldk_node_data.sqlite",
                    "ldk_node_data.sqlite-wal",
                    "ldk_node_data.sqlite-shm",
                )
                .forEach { File(dir, it).delete() }
        }

        /**
         * Derive the node_id a mnemonic maps to by building (never starting) a throwaway node in a
         * temp directory. Used by the restore guard to ask the LSP whether this wallet still has an
         * open channel BEFORE the restore wipes LDK state (which would force-close it at
         * reestablish). Returns null on any failure so the guard fails open. Never touches the real
         * wallet data directory.
         */
        fun deriveNodeId(context: Context, mnemonic: String): String? {
            val tmp = File(context.cacheDir, "nodeid-probe-${java.util.UUID.randomUUID()}")
            return try {
                tmp.mkdirs()
                val config =
                    Config(
                        storageDirPath = tmp.absolutePath,
                        network = Network.BITCOIN,
                        listeningAddresses = null,
                        announcementAddresses = null,
                        nodeAlias = null,
                        trustedPeers0conf = emptyList(),
                        probingLiquidityLimitMultiplier = 3UL,
                        anchorChannelsConfig = null,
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
                // A chain source is required to build; nothing syncs without start().
                builder.setChainSourceEsplora(Constants.PRIMARY_CHAIN_URL, null)
                val probe = builder.build(NodeEntropy.fromBip39Mnemonic(mnemonic.trim(), null))
                probe.nodeId() // available without start(); node is discarded
            } catch (e: Exception) {
                Log.w("NodeService", "deriveNodeId failed: ${e.message}")
                null
            } finally {
                tmp.deleteRecursively()
            }
        }
    }

    class NodeServiceError : Exception("Node not running")

    class AlreadyRunningException : IllegalStateException("LDK node already running")

    /** The on-chain coins are being moved into a new channel; see [onchainSpendLocked]. */
    class OnchainSpendLockedException : IllegalStateException(ChannelOpenMessages.SPEND_LOCKED)

    /**
     * Thrown by [sendStabilityPayment] when the Lightning wallet's chain sync is too old to safely
     * pay. [syncAgeSecs] is null when the wallet has never synced.
     */
    class StaleLightningSyncException(val syncAgeSecs: Long?) :
        Exception("Lightning wallet sync is stale (age=${syncAgeSecs ?: "never"}s)")
}
