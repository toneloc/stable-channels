package com.stablechannels.app

import android.content.Context
import android.database.sqlite.SQLiteDatabase
import com.stablechannels.app.models.Bitcoin
import com.stablechannels.app.models.StableChannel
import com.stablechannels.app.models.USD
import com.stablechannels.app.push.StabilityProcessingService
import com.stablechannels.app.services.DatabaseService
import com.stablechannels.app.services.PreparedTrade
import com.stablechannels.app.services.TradeControlMessage
import com.stablechannels.app.services.TradeCorrelation
import com.stablechannels.app.services.TradeProtocol
import com.stablechannels.app.util.Constants
import java.io.File
import kotlinx.coroutines.flow.MutableStateFlow
import org.junit.After
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.lightningdevkit.ldknode.Event
import org.lightningdevkit.ldknode.Node
import org.lightningdevkit.ldknode.PaymentDetails
import org.lightningdevkit.ldknode.PaymentDirection
import org.lightningdevkit.ldknode.PaymentKind
import org.lightningdevkit.ldknode.PaymentStatus
import org.mockito.Mockito
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

/** Success and failure events for keysends whose id was saved before they were sent. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class PlannedPaymentIdEventTest {
    private lateinit var context: Context
    private lateinit var db: DatabaseService
    private lateinit var dbFile: File
    private val channelId = "ab".repeat(32)
    private val plannedId = "ef".repeat(32)
    private val otherId = "cd".repeat(32)
    private val amountMsat = 9_090_000L

    @Before
    fun setUp() {
        context = RuntimeEnvironment.getApplication()
        dbFile = File(Constants.userDataDir(context), "stablechannels.db")
        SQLiteDatabase.deleteDatabase(dbFile)
        db = DatabaseService(context)
        db.saveChannel(channelId, "7", 100.0, 100_000L, null, 200_000L, 100_000.0)
    }

    @After
    fun tearDown() {
        db.close()
        SQLiteDatabase.deleteDatabase(dbFile)
    }

    private fun prepare(action: String = "buy"): PreparedTrade =
        TradeProtocol.prepare(
            spendableSats = 150_000,
            sc =
                StableChannel(
                    channelId = channelId,
                    userChannelId = "7",
                    expectedUSD = USD(100.0),
                    stableReceiverBTC = Bitcoin(150_000),
                    backingSats = 100_000,
                ),
            action = action,
            amountUsd = 10.0,
            amountBtc = 0.0001,
            feeUsd = 0.1,
            newExpectedUsd = if (action == "buy") 90.0 else 109.9,
            quotePrice = 100_000.0,
            tradeId = "12".repeat(32),
        )!!

    private fun keysend(id: String, amount: Long, status: PaymentStatus) =
        PaymentDetails(
            id,
            PaymentKind.Spontaneous(id, null),
            amount.toULong(),
            null,
            PaymentDirection.OUTBOUND,
            status,
            (System.currentTimeMillis() / 1000).toULong(),
        )

    private fun appState(): AppState =
        AppState(context).also { state ->
            AppState::class
                .java
                .getDeclaredField("databaseService")
                .apply { isAccessible = true }
                .set(state, db)
            @Suppress("UNCHECKED_CAST")
            val books =
                AppState::class
                    .java
                    .getDeclaredField("_stableChannel")
                    .apply { isAccessible = true }
                    .get(state) as MutableStateFlow<StableChannel>
            books.value = StableChannel(channelId = channelId, userChannelId = "7")
        }

    private fun setNode(state: AppState, node: Node?) {
        state.nodeService.javaClass
            .getDeclaredField("node")
            .apply { isAccessible = true }
            .set(state.nodeService, node)
    }

    private fun handle(state: AppState, event: Event) {
        AppState::class
            .java
            .getDeclaredMethod("handleEvent", Event::class.java)
            .apply { isAccessible = true }
            .invoke(state, event)
    }

    private fun success(id: String) = Event.PaymentSuccessful(id, id, null, 0uL, null)

    private fun tradeRow(rowId: Long): Pair<String, String?> =
        db.readableDatabase
            .rawQuery(
                "SELECT status, trade_payment_id FROM trades WHERE id = ?",
                arrayOf(rowId.toString()),
            )
            .use {
                it.moveToFirst()
                it.getString(0) to (if (it.isNull(1)) null else it.getString(1))
            }

    private val service: StabilityProcessingService by lazy {
        Robolectric.buildService(StabilityProcessingService::class.java).get()
    }

    private fun backgroundReconcile(node: Node): Boolean =
        StabilityProcessingService::class
            .java
            .getDeclaredMethod(
                "reconcilePendingOutgoingPayment",
                Node::class.java,
                String::class.java,
            )
            .apply { isAccessible = true }
            .invoke(service, node, dbFile.absolutePath) as Boolean

    @Test
    fun foregroundBooksThePlannedKeysendAndIgnoresAnotherOfTheSameAmount() {
        assertTrue(db.claimPendingSend(amountMsat, 100_000.0, plannedId))
        val state = appState()
        val node = Mockito.mock(Node::class.java)
        Mockito.`when`(node.payment(otherId))
            .thenReturn(keysend(otherId, amountMsat, PaymentStatus.SUCCEEDED))
        setNode(state, node)

        handle(state, success(otherId))
        assertEquals("", db.loadPendingSend()!!.paymentId)
        assertEquals(100_000L, db.loadChannel("7")!!.backingSats)

        setNode(state, null)
        handle(state, success(plannedId))
        assertNull(db.loadPendingSend())
        assertTrue(db.isOutgoingStabilityPayment(plannedId))
        assertEquals(100_000L - amountMsat / 1000, db.loadChannel("7")!!.backingSats)
    }

    @Test
    fun backgroundSuccessEventMarksThePlannedKeysendSent() {
        // LDK may not have saved the keysend, so the node has no record of it; its event does.
        assertTrue(db.claimPendingSend(amountMsat, 100_000.0, plannedId))
        StabilityProcessingService::class
            .java
            .getDeclaredMethod("persistPaymentSuccess", Event.PaymentSuccessful::class.java)
            .apply { isAccessible = true }
            .invoke(service, success(plannedId))
        assertEquals(plannedId, db.loadPendingSend()!!.paymentId)

        db.writableDatabase.execSQL(
            "UPDATE pending_stability_send SET created_at = created_at - 121"
        )
        assertTrue(backgroundReconcile(Mockito.mock(Node::class.java)))
        assertNull(db.loadPendingSend())
        assertTrue(db.isOutgoingStabilityPayment(plannedId))
        assertEquals(100_000L - amountMsat / 1000, db.loadChannel("7")!!.backingSats)
    }

    @Test
    fun anOlderMarkerSkipsAKeysendThatIsAKnownTradeFee() {
        val trade = prepare()
        val feeId = "34".repeat(32)
        val row = db.recordPreparedTrade(trade, feeId)
        assertTrue(db.attachTradePaymentId(row, feeId))
        // A marker saved by an older build, for the fee's amount.
        db.writableDatabase.execSQL(
            "INSERT INTO pending_stability_send (id, payment_id, amount_msat, price, created_at) VALUES (1, '', ?, 100000.0, ?)",
            arrayOf<Any>(trade.feeMsat, System.currentTimeMillis() / 1000),
        )
        val node = Mockito.mock(Node::class.java)
        Mockito.`when`(node.listPayments())
            .thenReturn(listOf(keysend(feeId, trade.feeMsat, PaymentStatus.SUCCEEDED)))

        assertFalse(backgroundReconcile(node))
        assertNotNull(db.loadPendingSend())
        assertFalse(db.isOutgoingStabilityPayment(feeId))
        assertEquals(100_000L, db.loadChannel("7")!!.backingSats)
    }

    @Test
    fun anOlderTradeRowDoesNotTakeThePlannedStabilityKeysend() {
        val trade = prepare()
        val row = db.recordPreparedTrade(trade, tradePaymentId = null)
        assertTrue(db.claimPendingSend(trade.feeMsat, 100_000.0, plannedId))
        val state = appState()
        val node = Mockito.mock(Node::class.java)
        Mockito.`when`(node.payment(plannedId))
            .thenReturn(keysend(plannedId, trade.feeMsat, PaymentStatus.SUCCEEDED))
        setNode(state, node)

        handle(state, success(plannedId))

        assertEquals("prepared" to null, tradeRow(row))
        assertNull(db.loadPendingSend())
        assertTrue(db.isOutgoingStabilityPayment(plannedId))
    }

    @Test
    fun aFeeSuccessBeforeTheSendReturnedIsTrackedAsThatTrade() {
        // The app stopped after saving the row with its fee id, before the send returned.
        db.recordPreparedTrade(prepare("buy"), plannedId)
        val state = appState()

        handle(state, success(plannedId))

        assertEquals("fee_paid", state.pendingTradePayments.value[plannedId]?.status)
        assertEquals("Buy fee paid; awaiting signed result", state.statusMessage.value)
    }

    private fun trackTrade(trade: PreparedTrade): Pair<AppState, Long> {
        val row = db.recordPreparedTrade(trade, plannedId)
        assertTrue(db.attachTradePaymentId(row, plannedId))
        val state = appState()
        val pending = db.unresolvedTradePayments().getValue(plannedId)
        assertTrue(state.addPendingTradePayment(plannedId, pending))
        return state to row
    }

    @Test
    fun lateFeeSuccessKeepsTheConfirmedBuy() {
        val buy = prepare()
        val (state, row) = trackTrade(buy)
        val sync =
            TradeControlMessage.Sync(
                channelId = channelId,
                userChannelId = "7",
                expectedUsd = buy.newExpectedUsd,
                backingSats = buy.newBackingSats,
                syncVersion = 1,
                correlation = TradeCorrelation(buy.tradeId, plannedId, buy.requestHash),
            )
        AppState::class
            .java
            .getDeclaredMethod(
                "processSignedSyncMessage",
                TradeControlMessage::class.java,
                String::class.java,
                Long::class.javaPrimitiveType,
            )
            .apply { isAccessible = true }
            .invoke(state, sync, otherId, TradeProtocol.RESULT_CONTROL_AMOUNT_MSAT)
        assertEquals("Buy confirmed", state.statusMessage.value)

        handle(state, success(plannedId))

        assertEquals("Buy confirmed", state.statusMessage.value)
        assertEquals("accepted" to plannedId, tradeRow(row))
        assertTrue(state.pendingTradePayments.value.isEmpty())
        assertTrue(state.tradeOutcomes.value.getValue(plannedId).accepted)
    }

    @Test
    fun lateFeeSuccessPicksUpARejectionRecordedInTheBackground() {
        val sell = prepare("sell")
        val (state, row) = trackTrade(sell)
        state.setStatus("Syncing wallet...")
        db.applyTradeRejection(
            TradeControlMessage.Rejected(
                channelId = channelId,
                correlation = TradeCorrelation(sell.tradeId, plannedId, sell.requestHash),
                reasonCode = "quote_deviation",
                decidedAt = System.currentTimeMillis() / 1000,
            )
        )
        assertEquals("rejected" to plannedId, tradeRow(row))

        handle(state, success(plannedId))

        assertEquals("Syncing wallet...", state.statusMessage.value)
        assertTrue(state.pendingTradePayments.value.isEmpty())
        assertEquals(db.terminalTradeOutcome(plannedId), state.tradeOutcomes.value[plannedId])
    }

    @Test
    fun repeatedFeeSuccessDoesNotReplaceANewerMessage() {
        db.recordPreparedTrade(prepare("sell"), plannedId)
        val state = appState()
        handle(state, success(plannedId))
        assertEquals("Sell fee paid; awaiting signed result", state.statusMessage.value)
        state.setStatus("Syncing wallet...")

        handle(state, success(plannedId))

        assertEquals("Syncing wallet...", state.statusMessage.value)
        assertEquals("fee_paid", state.pendingTradePayments.value.getValue(plannedId).status)
    }

    @Test
    fun onlyAFeeThatLeftComesBackAsTheNextLaunchFailureNotice() {
        // Refused at once: the error was shown then.
        val refused = db.recordPreparedTrade(prepare(), plannedId)
        assertTrue(db.markTradeSendFailed(refused))
        assertNull(db.mostRecentTradeFailure(3600))
        db.writableDatabase.execSQL("DELETE FROM trades")

        // Failed later, after it left: reported on the next launch.
        db.recordPreparedTrade(prepare(), otherId)
        assertTrue(db.markTradePaymentFailed(otherId, "ROUTE_NOT_FOUND"))
        assertEquals(otherId, db.mostRecentTradeFailure(3600)?.paymentId)
    }
}
