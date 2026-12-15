package com.stablechannels.app

import android.content.Context
import android.database.sqlite.SQLiteDatabase
import com.stablechannels.app.models.Bitcoin
import com.stablechannels.app.models.StableChannel
import com.stablechannels.app.models.USD
import com.stablechannels.app.push.StabilityProcessingService
import com.stablechannels.app.services.DatabaseService
import com.stablechannels.app.services.NodeService
import com.stablechannels.app.services.PaymentFailureRecorder
import com.stablechannels.app.services.StabilityPaymentProtocol
import com.stablechannels.app.util.Constants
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
import org.mockito.Answers
import org.mockito.Mockito
import org.mockito.stubbing.Answer
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

/** A sent stability payment is taken from the books of the channel that sent it. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class StabilitySendChannelTest {
    private lateinit var context: Context
    private lateinit var db: DatabaseService
    private lateinit var dbFile: File

    private val sentId = "ef".repeat(32)
    private val amountMsat = 10_000_000L

    @Before
    fun setUp() {
        context = RuntimeEnvironment.getApplication()
        dbFile = File(Constants.userDataDir(context), "stablechannels.db")
        SQLiteDatabase.deleteDatabase(dbFile)
        db = DatabaseService(context)
        // Channel A ("7") and channel B ("8"), each $100 on 100,000 sats.
        db.saveChannel("ab".repeat(32), "7", 100.0, 100_000L, null, 100_000L, 100_000.0)
        db.saveChannel("cd".repeat(32), "8", 100.0, 100_000L, null, 100_000L, 100_000.0)
    }

    @After
    fun tearDown() {
        db.close()
        SQLiteDatabase.deleteDatabase(dbFile)
    }

    /** A sent 10,000 sats and saved the keysend's id, but its debit was never booked. */
    private fun sentFromAWithoutItsDebit() {
        assertTrue(db.claimPendingSend(amountMsat, 100_000.0, sentId, "7"))
        db.setPendingSendPaymentId(sentId)
    }

    @Suppress("UNCHECKED_CAST")
    private fun <T> flow(target: Any, name: String): MutableStateFlow<T> =
        target.javaClass.getDeclaredField(name).apply { isAccessible = true }.get(target)
            as MutableStateFlow<T>

    private fun set(target: Any, name: String, value: Any?) =
        target.javaClass.getDeclaredField(name).apply { isAccessible = true }.set(target, value)

    private fun appOn(channelId: String, userChannelId: String): AppState {
        val state = AppState(context)
        set(state, "databaseService", db)
        flow<StableChannel>(state, "_stableChannel").value =
            StableChannel(
                channelId = channelId,
                userChannelId = userChannelId,
                counterparty = "02" + "11".repeat(32),
                expectedUSD = USD(100.0),
                backingSats = 100_000L,
                stableReceiverBTC = Bitcoin(100_000L),
                latestPrice = 100_000.0,
            )
        return state
    }

    /** The app with channel B current. */
    private fun appOnChannelB(): AppState = appOn("cd".repeat(32), "8")

    private fun reconcileInApp(state: AppState): Boolean =
        AppState::class
            .java
            .getDeclaredMethod("reconcilePendingOutgoingStabilityPayment")
            .apply { isAccessible = true }
            .invoke(state) as Boolean

    private fun reconcileInBackground(): Boolean {
        val service = Robolectric.buildService(StabilityProcessingService::class.java).get()
        return StabilityProcessingService::class
            .java
            .getDeclaredMethod(
                "reconcilePendingOutgoingPayment",
                Node::class.java,
                String::class.java,
            )
            .apply { isAccessible = true }
            .invoke(service, Mockito.mock(Node::class.java), dbFile.absolutePath) as Boolean
    }

    @Test
    fun theSendIsTakenFromTheChannelThatSentItNotTheCurrentOne() {
        sentFromAWithoutItsDebit()

        assertTrue(reconcileInApp(appOnChannelB()))

        assertEquals(90_000L, db.loadChannel("7")!!.backingSats)
        assertEquals(100_000L, db.loadChannel("8")!!.backingSats)
        assertNull(db.loadPendingSend())
    }

    @Test
    fun aClosedChannelsSendLeavesTheCurrentChannelAlone() {
        sentFromAWithoutItsDebit()
        db.deleteChannel("7")

        assertTrue(reconcileInApp(appOnChannelB()))

        assertEquals(100_000L, db.loadChannel("8")!!.backingSats)
        assertNull(db.loadPendingSend())
        // Still recorded, so History shows it and a replay finds it booked.
        assertTrue(db.paymentRecorded(sentId))
    }

    @Test
    fun theBackgroundSenderLeavesTheCurrentChannelAloneToo() {
        sentFromAWithoutItsDebit()
        db.deleteChannel("7")

        assertTrue(reconcileInBackground())

        assertEquals(100_000L, db.loadChannel("8")!!.backingSats)
        assertNull(db.loadPendingSend())
        assertTrue(db.paymentRecorded(sentId))
    }

    @Test
    fun theBackgroundSenderTakesItFromTheChannelThatSentIt() {
        sentFromAWithoutItsDebit()
        // B is the background service's channel: the one changed last.
        db.writableDatabase.execSQL(
            "UPDATE channels SET updated_at = 1000 WHERE user_channel_id = '7'"
        )
        db.writableDatabase.execSQL(
            "UPDATE channels SET updated_at = 2000 WHERE user_channel_id = '8'"
        )

        assertTrue(reconcileInBackground())

        assertEquals(90_000L, db.loadChannel("7")!!.backingSats)
        assertEquals(100_000L, db.loadChannel("8")!!.backingSats)
    }

    private fun backgroundUserChannelId(service: StabilityProcessingService): String? {
        val state =
            StabilityProcessingService::class
                .java
                .getDeclaredMethod("loadChannelStateFromDB")
                .apply { isAccessible = true }
                .invoke(service) ?: return null
        return state.javaClass
            .getDeclaredField("userChannelId")
            .apply { isAccessible = true }
            .get(state) as String
    }

    private fun isClassifiedAsStability(
        service: StabilityProcessingService,
        channelId: String,
        amountMsat: Long,
    ): Boolean {
        val now = System.currentTimeMillis() / 1000L
        val payload =
            StabilityPaymentProtocol.buildPayload(
                settlementId = "11".repeat(32),
                channelId = channelId,
                amountMsat = amountMsat,
                direction = StabilityPaymentProtocol.DIRECTION_LSP_TO_USER,
                expectedUsd = 100.0,
                createdAt = now,
                expiresAt = now + Constants.STABILITY_PAYMENT_TTL_SECS,
            )!!
        val envelope =
            JSONObject().apply {
                put("payload", payload)
                put("signature", "sig")
            }
        val record =
            CustomTlvRecord(
                Constants.SIGNED_STABILITY_TLV_TYPE.toULong(),
                envelope.toString().toByteArray(Charsets.UTF_8),
            )
        val node =
            Mockito.mock(
                Node::class.java,
                Answer<Any?> { call ->
                    when (call.method.name) {
                        "verifySignature" -> true
                        else -> Answers.RETURNS_DEFAULTS.answer(call)
                    }
                },
            )
        val classification =
            StabilityProcessingService::class
                .java
                .getDeclaredMethod(
                    "classifyInboundPayment",
                    Node::class.java,
                    List::class.java,
                    Long::class.javaPrimitiveType,
                )
                .apply { isAccessible = true }
                .invoke(service, node, listOf(record), amountMsat)!!
        return classification.javaClass
            .getDeclaredField("isStability")
            .apply { isAccessible = true }
            .getBoolean(classification)
    }

    @Test
    fun recoveringOldChannelKeepsNewerChannelCurrentInBackground() {
        sentFromAWithoutItsDebit()
        db.writableDatabase.execSQL(
            "UPDATE channels SET updated_at = 1000 WHERE user_channel_id = '7'"
        )
        db.writableDatabase.execSQL(
            "UPDATE channels SET updated_at = 2000 WHERE user_channel_id = '8'"
        )

        assertTrue(reconcileInBackground())

        val service = Robolectric.buildService(StabilityProcessingService::class.java).get()
        assertEquals("8", backgroundUserChannelId(service))
        assertTrue(isClassifiedAsStability(service, "cd".repeat(32), 5_000_000L))
    }

    @Test
    fun recoveringOldChannelInAppKeepsNewerChannelCurrentForBackground() {
        sentFromAWithoutItsDebit()
        db.writableDatabase.execSQL(
            "UPDATE channels SET updated_at = 1000 WHERE user_channel_id = '7'"
        )
        db.writableDatabase.execSQL(
            "UPDATE channels SET updated_at = 2000 WHERE user_channel_id = '8'"
        )

        assertTrue(reconcileInApp(appOnChannelB()))

        val service = Robolectric.buildService(StabilityProcessingService::class.java).get()
        assertEquals("8", backgroundUserChannelId(service))
        assertTrue(isClassifiedAsStability(service, "cd".repeat(32), 5_000_000L))
    }

    @Test
    fun aStabilityPaymentRemembersTheChannelThatSentIt() {
        // A is current and $10 above par at $110,000, so the check pays the LSP 9,090 sats.
        val state = appOn("ab".repeat(32), "7")
        flow<Double>(state.priceService, "_currentPrice").value = 110_000.0
        flow<Date>(state.priceService, "_lastUpdate").value = Date()
        val channel =
            Mockito.mock(
                ChannelDetails::class.java,
                Answer<Any?> { call ->
                    when {
                        call.method.name == "getChannelId" -> "ab".repeat(32)
                        call.method.name == "getUserChannelId" -> "7"
                        call.method.name == "isChannelReady" -> true
                        call.method.name.startsWith("getOutboundCapacityMsat") -> 100_000_000L
                        call.method.name.startsWith("getChannelValueSats") -> 200_000L
                        else -> Answers.RETURNS_DEFAULTS.answer(call)
                    }
                },
            )
        set(
            state,
            "nodeService",
            Mockito.mock(
                NodeService::class.java,
                Answer<Any?> { call ->
                    when (call.method.name) {
                        "getChannels" -> listOf(channel)
                        "lightningSyncAgeSecs" -> 0L
                        "signMessage" -> "sig"
                        "sendStabilityPayment" -> sentId
                        else -> Answers.RETURNS_DEFAULTS.answer(call)
                    }
                },
            ),
        )
        // The keysend leaves, but its debit cannot be written.
        db.writableDatabase.execSQL(
            "CREATE TRIGGER no_stability_rows BEFORE INSERT ON payments " +
                "WHEN NEW.payment_type = 'stability' BEGIN SELECT RAISE(ABORT, 'disk full'); END"
        )
        AppState::class
            .java
            .getDeclaredMethod("runStabilityCheck")
            .apply { isAccessible = true }
            .invoke(state)
        db.writableDatabase.execSQL("DROP TRIGGER no_stability_rows")

        assertEquals("7", db.loadPendingSend()!!.userChannelId)

        // B becomes current before the debit is booked: it still comes off A.
        assertTrue(reconcileInApp(appOnChannelB()))
        assertEquals(100_000L - 9_090L, db.loadChannel("7")!!.backingSats)
        assertEquals(100_000L, db.loadChannel("8")!!.backingSats)
    }

    @Test
    fun failingRecoveredOldChannelSendKeepsNewerChannelCurrentInBackground() {
        sentFromAWithoutItsDebit()
        db.writableDatabase.execSQL(
            "UPDATE channels SET updated_at = 1000 WHERE user_channel_id = '7'"
        )
        db.writableDatabase.execSQL(
            "UPDATE channels SET updated_at = 2000 WHERE user_channel_id = '8'"
        )

        assertTrue(reconcileInApp(appOnChannelB()))
        assertEquals(90_000L, db.loadChannel("7")!!.backingSats)

        val failure = PaymentFailureRecorder.record(db, sentId, "RecipientRejected") { null }
        assertTrue(failure.isStability)
        assertEquals(100_000L, db.loadChannel("7")!!.backingSats)

        val service = Robolectric.buildService(StabilityProcessingService::class.java).get()
        assertEquals("8", backgroundUserChannelId(service))
        assertTrue(isClassifiedAsStability(service, "cd".repeat(32), 5_000_000L))
    }
}
