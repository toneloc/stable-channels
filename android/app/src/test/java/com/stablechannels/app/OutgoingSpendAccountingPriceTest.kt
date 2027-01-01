package com.stablechannels.app

import android.content.Context
import com.stablechannels.app.models.Bitcoin
import com.stablechannels.app.models.StableChannel
import com.stablechannels.app.models.USD
import com.stablechannels.app.services.DatabaseService
import com.stablechannels.app.services.NodeService
import com.stablechannels.app.services.TradeControlMessage
import com.stablechannels.app.util.Constants
import com.stablechannels.app.util.signedEnvelope
import java.io.File
import java.util.Date
import kotlinx.coroutines.flow.MutableStateFlow
import org.json.JSONObject
import org.junit.After
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.lightningdevkit.ldknode.ChannelDetails
import org.lightningdevkit.ldknode.CustomTlvRecord
import org.lightningdevkit.ldknode.Node
import org.lightningdevkit.ldknode.PaymentDetails
import org.lightningdevkit.ldknode.PaymentDirection
import org.lightningdevkit.ldknode.PaymentStatus
import org.mockito.Answers
import org.mockito.Mockito.mock
import org.mockito.stubbing.Answer
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

/** An ordinary send that dips into the stable balance is priced only at a trusted price. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class OutgoingSpendAccountingPriceTest {
    private lateinit var context: Context
    private lateinit var db: DatabaseService
    private val dbPath
        get() = File(Constants.userDataDir(context), "stablechannels.db").absolutePath

    private val channelId = "ab".repeat(32)
    private val paymentId = "cd".repeat(32)

    /** What the channel holds for the user, in msat. */
    private var liveMsat = 50_000_000L

    /** Stability payments the app sent to the LSP, in msat. */
    private val sentMsat = mutableListOf<Long>()

    @Before
    fun setUp() {
        context = RuntimeEnvironment.getApplication()
        context.getSharedPreferences("balance_cache", Context.MODE_PRIVATE).edit().clear().commit()
        context.deleteDatabase(dbPath)
        db = DatabaseService(context)
        // $100 backed by 100,000 sats; the channel holds nothing else.
        db.saveChannel(channelId, "7", 100.0, 100_000L, null, 100_000L, 100_000.0)
        db.recordPayment(paymentId, "lightning", "sent", 50_000_000L, status = "pending")
    }

    @After
    fun tearDown() {
        db.close()
        context.deleteDatabase(dbPath)
    }

    private fun set(target: Any, name: String, value: Any?) =
        target.javaClass.getDeclaredField(name).apply { isAccessible = true }.set(target, value)

    @Suppress("UNCHECKED_CAST")
    private fun <T> flow(target: Any, name: String): MutableStateFlow<T> =
        target.javaClass.getDeclaredField(name).apply { isAccessible = true }.get(target)
            as MutableStateFlow<T>

    /**
     * The app after a 50,000-sat send settled: the channel now holds 50,000 sats. [pending] lists
     * the node's pending payments.
     */
    private fun appAfterSend(vararg pending: PaymentDirection): AppState {
        val state = AppState(context)
        set(state, "databaseService", db)
        flow<StableChannel>(state, "_stableChannel").value =
            StableChannel(
                channelId = channelId,
                userChannelId = "7",
                expectedUSD = USD(100.0),
                backingSats = 100_000L,
                stableReceiverBTC = Bitcoin(100_000L),
                latestPrice = 100_000.0,
            )
        flow<Boolean>(state, "_hasReadyChannel").value = true
        val channel =
            mock(
                ChannelDetails::class.java,
                Answer<Any?> { call ->
                    when {
                        call.method.name == "getChannelId" -> channelId
                        call.method.name == "getUserChannelId" -> "7"
                        call.method.name == "isChannelReady" -> true
                        call.method.name.startsWith("getOutboundCapacityMsat") -> liveMsat
                        call.method.name.startsWith("getChannelValueSats") -> 200_000L
                        else -> Answers.RETURNS_DEFAULTS.answer(call)
                    }
                },
            )
        val payments = pending.map { direction ->
            mock(
                PaymentDetails::class.java,
                Answer<Any?> { call ->
                    when (call.method.name) {
                        "getStatus" -> PaymentStatus.PENDING
                        "getDirection" -> direction
                        else -> Answers.RETURNS_DEFAULTS.answer(call)
                    }
                },
            )
        }
        val node =
            mock(
                Node::class.java,
                Answer<Any?> { call ->
                    if (call.method.name == "listPayments") payments
                    else Answers.RETURNS_DEFAULTS.answer(call)
                },
            )
        set(
            state,
            "nodeService",
            mock(
                NodeService::class.java,
                Answer<Any?> { call ->
                    when (call.method.name) {
                        "getChannels" -> listOf(channel)
                        "getNode" -> node
                        "verifySignature" -> true
                        "lightningSyncAgeSecs" -> 0L
                        "signMessage" -> "sig"
                        "sendStabilityPayment" -> {
                            sentMsat += call.arguments[0] as Long
                            "ee".repeat(32)
                        }
                        else -> Answers.RETURNS_DEFAULTS.answer(call)
                    }
                },
            ),
        )
        return state
    }

    /** A price the app shows but has not checked against its feeds. */
    private fun displayOnlyPrice(state: AppState, price: Double) {
        state.priceService.seedPrice(price)
        assertEquals(0.0, state.priceService.currentAccountingPrice(), 0.0)
    }

    private fun trustedPrice(state: AppState, price: Double) {
        flow<Double>(state.priceService, "_currentPrice").value = price
        flow<Date>(state.priceService, "_lastUpdate").value = Date()
        assertEquals(price, state.priceService.currentAccountingPrice(), 0.0)
    }

    private fun paymentSucceeded(state: AppState) {
        AppState::class
            .java
            .getDeclaredMethod(
                "handlePaymentSuccessful",
                String::class.java,
                String::class.java,
                Long::class.javaObjectType,
            )
            .apply { isAccessible = true }
            .invoke(state, paymentId, "ef".repeat(32), 0L)
    }

    private fun stabilityCheck(state: AppState) {
        AppState::class
            .java
            .getDeclaredMethod("runStabilityCheck")
            .apply { isAccessible = true }
            .invoke(state)
    }

    private fun paymentStatus(): String =
        db.readableDatabase
            .rawQuery("SELECT status FROM payments WHERE payment_id = ?", arrayOf(paymentId))
            .use {
                it.moveToFirst()
                it.getString(0)
            }

    @Test
    fun withoutATrustedPriceTheSendLeavesTheBooksUntilOneArrives() {
        val state = appAfterSend()
        displayOnlyPrice(state, 100_000.0)

        paymentSucceeded(state)

        assertEquals("completed", paymentStatus())
        assertEquals(50_000L, state.stableChannel.value.stableReceiverBTC.sats)
        assertEquals(100.0, db.loadChannel("7")!!.expectedUSD, 0.0)
        assertEquals(100_000L, db.loadChannel("7")!!.backingSats)
        assertEquals(100.0, state.stableChannel.value.expectedUSD.amount, 0.0)

        // A stability check still without a trusted price changes nothing.
        stabilityCheck(state)
        assertEquals(100.0, db.loadChannel("7")!!.expectedUSD, 0.0)

        // The first trusted price, $50,000, prices the 50,000 sats that left at $25.
        trustedPrice(state, 50_000.0)
        stabilityCheck(state)
        assertEquals(75.0, db.loadChannel("7")!!.expectedUSD, 1e-9)
        assertEquals(50_000L, db.loadChannel("7")!!.backingSats)
        assertEquals(75.0, state.stableChannel.value.expectedUSD.amount, 1e-9)
        assertEquals(50_000L, state.stableChannel.value.backingSats)
    }

    @Test
    fun withATrustedPriceTheSendIsDeductedRightAway() {
        val state = appAfterSend()
        trustedPrice(state, 80_000.0)

        paymentSucceeded(state)

        // 50,000 sats at $80,000 is $40.
        assertFalse(db.awaitsLspBooks())
        assertEquals("completed", paymentStatus())
        assertEquals(60.0, db.loadChannel("7")!!.expectedUSD, 1e-9)
        assertEquals(50_000L, db.loadChannel("7")!!.backingSats)
        assertEquals(60.0, state.stableChannel.value.expectedUSD.amount, 1e-9)
    }

    @Test
    fun anUnpaidInvoiceDoesNotHoldTheWaitingDeduction() {
        val state = appAfterSend(PaymentDirection.INBOUND)
        displayOnlyPrice(state, 100_000.0)
        paymentSucceeded(state)
        assertEquals(100.0, db.loadChannel("7")!!.expectedUSD, 0.0)

        trustedPrice(state, 50_000.0)
        stabilityCheck(state)

        assertEquals(75.0, db.loadChannel("7")!!.expectedUSD, 1e-9)
        assertEquals(50_000L, db.loadChannel("7")!!.backingSats)
    }

    @Test
    fun anOutgoingPaymentInFlightHoldsTheDeduction() {
        val state = appAfterSend(PaymentDirection.OUTBOUND)
        displayOnlyPrice(state, 100_000.0)
        paymentSucceeded(state)

        trustedPrice(state, 50_000.0)
        stabilityCheck(state)

        // Its sats may come back, so the books wait.
        assertEquals(100.0, db.loadChannel("7")!!.expectedUSD, 0.0)
        assertEquals(100_000L, db.loadChannel("7")!!.backingSats)
    }

    /** The LSP's signed SYNC_V1 with the books it now holds, as a payment's custom record. */
    private fun lspSync(expectedUsd: Double, backingSats: Long, version: Long): CustomTlvRecord {
        val payload =
            JSONObject().apply {
                put("type", "SYNC_V1")
                put("channel_id", channelId)
                put("user_channel_id", "lsp-id")
                put("expected_usd", expectedUsd)
                put("backing_sats", backingSats)
                put("sync_version", version)
            }
        return CustomTlvRecord(
            Constants.STABLE_CHANNEL_TLV_TYPE.toULong(),
            signedEnvelope(payload.toString(), "sig").toByteArray(),
        )
    }

    /** True when the app is done with the payment that carried [record]. */
    private fun syncArrives(state: AppState, record: CustomTlvRecord, hash: String): Boolean =
        AppState::class
            .java
            .getDeclaredMethod(
                "handleSyncMessage",
                List::class.java,
                String::class.java,
                Long::class.javaPrimitiveType,
            )
            .apply { isAccessible = true }
            .invoke(state, listOf(record), hash, 1L) as Boolean

    @Test
    fun aReceiveHidesTheWaitingDeductionUntilTheLspSync() {
        val state = appAfterSend()
        displayOnlyPrice(state, 100_000.0)
        paymentSucceeded(state)

        // The LSP booked the forwarded 50,000 sats at $100,000. Its sync arrives with no trusted
        // price: the app keeps it and is done with the payment.
        assertTrue(syncArrives(state, lspSync(50.0, 50_000L, 1L), "12".repeat(32)))
        stabilityCheck(state)
        assertEquals(100.0, db.loadChannel("7")!!.expectedUSD, 0.0)
        assertEquals(1, db.deferredSyncMessages().size)

        // 60,000 sats arrive before a trusted price: the channel holds more than the books, so
        // the repair finds nothing. The kept sync books the send.
        liveMsat = 110_000_000L
        trustedPrice(state, 100_000.0)
        stabilityCheck(state)

        assertEquals(50.0, db.loadChannel("7")!!.expectedUSD, 1e-9)
        assertEquals(50_000L, db.loadChannel("7")!!.backingSats)
        assertEquals(50.0, state.stableChannel.value.expectedUSD.amount, 1e-9)
        assertTrue(db.deferredSyncMessages().isEmpty())
    }

    @Test
    fun aKeptSyncNeverOverwritesANewerOne() {
        val state = appAfterSend()
        displayOnlyPrice(state, 100_000.0)
        paymentSucceeded(state)
        assertTrue(syncArrives(state, lspSync(50.0, 50_000L, 1L), "12".repeat(32)))

        // A newer sync arrives once the price is trusted and applies straight away.
        trustedPrice(state, 100_000.0)
        assertTrue(syncArrives(state, lspSync(40.0, 40_000L, 2L), "34".repeat(32)))
        assertEquals(40.0, db.loadChannel("7")!!.expectedUSD, 1e-9)

        stabilityCheck(state)

        assertEquals(40.0, db.loadChannel("7")!!.expectedUSD, 1e-9)
        assertTrue(db.deferredSyncMessages().isEmpty())
    }

    @Test
    fun aKeptSyncAppliesAsSoonAsATrustedPriceArrives() {
        val state = appAfterSend()
        displayOnlyPrice(state, 100_000.0)
        paymentSucceeded(state)
        assertTrue(syncArrives(state, lspSync(50.0, 50_000L, 1L), "12".repeat(32)))
        withStabilityTimer(state) {
            trustedPrice(state, 100_000.0)
            awaitNoKeptSync()

            assertEquals(50.0, db.loadChannel("7")!!.expectedUSD, 1e-9)
            assertEquals(50_000L, db.loadChannel("7")!!.backingSats)
        }
    }

    @Test
    fun aKeptSyncIsMeasuredAgainstWhatTheChannelHoldsNow() {
        val state = appAfterSend()
        displayOnlyPrice(state, 100_000.0)
        paymentSucceeded(state)
        assertTrue(syncArrives(state, lspSync(50.0, 50_000L, 1L), "12".repeat(32)))
        // A saved balance from before the send, as when nothing has saved one since.
        db.updateReceiverSats(channelId, 100_000L)

        withStabilityTimer(state) {
            trustedPrice(state, 110_000.0)
            awaitNoKeptSync()

            // The books never claim more than the 50,000 sats the channel holds.
            assertEquals(50_000L, db.loadChannel("7")!!.receiverSats)
            assertTrue(db.loadChannel("7")!!.backingSats <= 50_000L)
            assertEquals(50.0, db.loadChannel("7")!!.expectedUSD, 1e-9)
        }
    }

    /** Runs [block] with the stability timer on; its first tick is a minute away. */
    private fun withStabilityTimer(state: AppState, block: () -> Unit) {
        AppState::class
            .java
            .getDeclaredMethod("startStabilityTimer")
            .apply { isAccessible = true }
            .invoke(state)
        try {
            block()
        } finally {
            for (name in listOf("stabilityJob", "heartbeatJob")) {
                (AppState::class
                        .java
                        .getDeclaredField(name)
                        .apply { isAccessible = true }
                        .get(state) as? kotlinx.coroutines.Job)
                    ?.cancel()
            }
        }
    }

    private fun awaitNoKeptSync() {
        val deadline = System.currentTimeMillis() + 5_000
        while (db.deferredSyncMessages().isNotEmpty() && System.currentTimeMillis() < deadline) {
            Thread.sleep(20)
        }
        assertTrue(db.deferredSyncMessages().isEmpty())
    }

    @Test
    fun aPaymentToTheLspWaitsForTheLspsBooksOfAWaitingSend() {
        val state = appAfterSend()
        displayOnlyPrice(state, 100_000.0)
        paymentSucceeded(state)

        // The price rises 10% before the LSP's books for the send land.
        trustedPrice(state, 110_000.0)
        stabilityCheck(state)
        assertTrue(sentMsat.isEmpty())

        // The LSP booked the 50,000 sats at $100,000: $50 left, worth $55 now.
        assertTrue(syncArrives(state, lspSync(50.0, 50_000L, 1L), "12".repeat(32)))
        stabilityCheck(state)

        // The LSP is owed $5 at $110,000.
        assertEquals(listOf(4_545_000L), sentMsat)
    }

    /** [sats] arrive over Lightning, through the app's receive handler. */
    private fun received(state: AppState, sats: Long) {
        liveMsat += sats * 1000
        AppState::class
            .java
            .getDeclaredMethod(
                "handlePaymentReceived",
                String::class.java,
                Long::class.javaPrimitiveType,
                String::class.java,
                List::class.java,
            )
            .apply { isAccessible = true }
            .invoke(state, "77".repeat(32), sats * 1000, "77".repeat(32), emptyList<Any>())
    }

    @Test
    fun aPaymentToTheLspAfterAReceivePaysWhatTheLspsBooksOwe() {
        val state = appAfterSend()
        displayOnlyPrice(state, 100_000.0)
        paymentSucceeded(state)

        // 60,000 sats arrive: the books no longer sit above the channel balance.
        received(state, 60_000L)
        trustedPrice(state, 110_000.0)
        stabilityCheck(state)
        assertTrue(sentMsat.isEmpty())

        // The LSP booked the 50,000 sats at $100,000: $50 backed by 50,000 sats.
        assertTrue(syncArrives(state, lspSync(50.0, 50_000L, 1L), "12".repeat(32)))
        assertEquals(50_000L, db.loadChannel("7")!!.backingSats)
        stabilityCheck(state)

        // $55 of backing against $50: the LSP is owed $5 at $110,000.
        assertEquals(listOf(4_545_000L), sentMsat)
    }

    @Test
    fun aPaymentToTheLspAfterARepairAndAReceivePaysWhatTheLspsBooksOwe() {
        val state = appAfterSend()
        displayOnlyPrice(state, 100_000.0)
        paymentSucceeded(state)

        // The price returns at $110,000: the repair books the send at that price and the payment
        // waits. Then 60,000 sats arrive.
        trustedPrice(state, 110_000.0)
        stabilityCheck(state)
        received(state, 60_000L)
        stabilityCheck(state)
        assertTrue(sentMsat.isEmpty())

        // The LSP's books raise the target back to $50, on its 50,000 sats.
        assertTrue(syncArrives(state, lspSync(50.0, 50_000L, 1L), "12".repeat(32)))
        assertEquals(50_000L, db.loadChannel("7")!!.backingSats)
        stabilityCheck(state)

        assertEquals(listOf(4_545_000L), sentMsat)
    }

    @Test
    fun afterAPriceFallTheLspsBooksSetTheBacking() {
        val state = appAfterSend()
        displayOnlyPrice(state, 100_000.0)
        paymentSucceeded(state)

        // The price returns 10% lower: the repair books the send at $90,000.
        trustedPrice(state, 90_000.0)
        stabilityCheck(state)

        // The LSP booked the 50,000 sats at $100,000: $50 backed by 50,000 sats.
        assertTrue(syncArrives(state, lspSync(50.0, 50_000L, 1L), "12".repeat(32)))
        assertEquals(50_000L, db.loadChannel("7")!!.backingSats)

        // At $110,000 the LSP is owed $5, as its books say.
        trustedPrice(state, 110_000.0)
        stabilityCheck(state)
        assertEquals(listOf(4_545_000L), sentMsat)
    }

    @Test
    fun aSyncNobodyAskedForDoesNotMakeTheAppPay() {
        liveMsat = 200_000_000L
        val state = appAfterSend()
        trustedPrice(state, 100_000.0)

        // No send, trade or price move: the LSP signs a $0 target and keeps the 100,000 sats
        // booked.
        assertTrue(syncArrives(state, lspSync(0.0, 100_000L, 1L), "12".repeat(32)))
        stabilityCheck(state)

        assertEquals(0.0, db.loadChannel("7")!!.expectedUSD, 0.0)
        assertEquals(emptyList<Long>(), sentMsat)
    }

    private fun sync(expectedUsd: Double, backingSats: Long, version: Long) =
        TradeControlMessage.Sync(channelId, "lsp-id", expectedUsd, backingSats, version, null)

    @Test
    fun aLaterCorrectionKeepsTheWalletsOwnBacking() {
        db.saveChannel(channelId, "7", 50.0, 50_000L, null, 110_000L, 100_000.0)
        db.markAwaitingLspBooks("send", "7")
        db.applyUncorrelatedSyncIfNewer(sync(50.0, 50_000L, 1L), 100_000.0)

        // The send's mark is answered, though still stored: no payment check has dropped it.
        db.applyUncorrelatedSyncIfNewer(sync(60.0, 30_000L, 2L), 100_000.0)

        // $10 more at $100,000 on the wallet's own 50,000 (the rule rounds a sat down), not the
        // LSP's 30,000.
        assertEquals(59_999L, db.loadChannel("7")!!.backingSats)
    }

    @Test
    fun aSyncAfterTheHourKeepsTheWalletsOwnBacking() {
        db.saveChannel(channelId, "7", 50.0, 50_000L, null, 110_000L, 100_000.0)
        val now = System.currentTimeMillis() / 1000
        db.markAwaitingLspBooks("send", "7", nowSecs = now - Constants.AWAIT_LSP_BOOKS_MAX_SECS - 1)

        db.applyUncorrelatedSyncIfNewer(sync(40.0, 30_000L, 1L), 100_000.0)

        // $10 less at $100,000 is 10,000 fewer sats.
        assertEquals(40_000L, db.loadChannel("7")!!.backingSats)
    }

    @Test
    fun aPaymentToTheLspWaitsForItsBooksAfterARepair() {
        // A background run handled the send's success, so the send itself left no mark.
        val state = appAfterSend()
        trustedPrice(state, 110_000.0)
        stabilityCheck(state)
        assertTrue(sentMsat.isEmpty())

        assertTrue(syncArrives(state, lspSync(50.0, 50_000L, 1L), "12".repeat(32)))
        stabilityCheck(state)

        assertEquals(listOf(4_545_000L), sentMsat)
    }

    @Test
    fun aWaitStampedWhileTheClockRanAheadDoesNotOutliveTheHour() {
        val state = appAfterSend()
        val now = System.currentTimeMillis() / 1000
        db.markAwaitingLspBooks("ahead", "7", nowSecs = now + 86_400)

        assertFalse(db.awaitsLspBooks(now))
    }

    @Test
    fun theWaitForTheLspsBooksEndsAfterAnHour() {
        val state = appAfterSend()
        displayOnlyPrice(state, 100_000.0)
        paymentSucceeded(state)
        val now = System.currentTimeMillis() / 1000

        assertTrue(db.awaitsLspBooks(now))
        assertFalse(db.awaitsLspBooks(now + Constants.AWAIT_LSP_BOOKS_MAX_SECS + 1))
        // Dropped, so the next check does not wait either.
        assertFalse(db.awaitsLspBooks(now))
    }
}
