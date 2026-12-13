package com.stablechannels.app

import android.content.Context
import android.database.sqlite.SQLiteDatabase
import com.stablechannels.app.models.StableChannel
import com.stablechannels.app.push.StabilityProcessingService
import com.stablechannels.app.services.DatabaseService
import com.stablechannels.app.services.PaymentFailureRecorder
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
import org.lightningdevkit.ldknode.PaymentFailureReason
import org.mockito.Mockito
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

/** A stability payment is booked when its keysend leaves; a later failure puts its debit back. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class StabilityPaymentLateFailureTest {
    private lateinit var context: Context
    private lateinit var db: DatabaseService
    private lateinit var dbFile: File
    private val channelId = "ab".repeat(32)
    private val paymentId = "ef".repeat(32)
    private val laterId = "12".repeat(32)
    private val amountMsat = 9_090_000L
    private val price = 110_000.0

    @Before
    fun setUp() {
        context = RuntimeEnvironment.getApplication()
        dbFile = File(Constants.userDataDir(context), "stablechannels.db")
        SQLiteDatabase.deleteDatabase(dbFile)
        db = DatabaseService(context)
        db.saveChannel(channelId, "7", 100.0, 100_000L, null, 200_000L, price)
    }

    @After
    fun tearDown() {
        db.close()
        SQLiteDatabase.deleteDatabase(dbFile)
    }

    private fun book(id: String = paymentId) =
        db.recordPaymentAndMaybeUpdateBacking(
            paymentId = id,
            paymentType = "stability",
            direction = "sent",
            amountMsat = amountMsat,
            btcPrice = price,
            userChannelId = "7",
            backingDeltaSats = -(amountMsat / 1000),
        )

    private fun fail(id: String = paymentId) =
        PaymentFailureRecorder.record(db, id, "RETRIES_EXHAUSTED") { null }

    private fun backing() = db.loadChannel("7")!!.backingSats

    private fun status(id: String = paymentId): String =
        db.readableDatabase
            .rawQuery("SELECT status FROM payments WHERE payment_id = ?", arrayOf(id))
            .use {
                it.moveToFirst()
                it.getString(0)
            }

    @Test
    fun aBookedStabilityPaymentThatFailsGetsItsDebitBack() {
        book()
        assertEquals(90_910L, backing())

        assertTrue(fail().isStability)
        assertEquals(100_000L, backing())
        assertEquals("failed", status())

        // The same failure again changes nothing.
        fail()
        assertEquals(100_000L, backing())
    }

    @Test
    fun aNewerChangeToTheBackingIsKept() {
        book()
        book(laterId)
        assertEquals(81_820L, backing())

        assertTrue(fail().isStability)
        assertEquals(81_820L, backing())
        assertEquals("failed", status())
        assertEquals("completed", status(laterId))
    }

    @Test
    fun aFailureWhileTheSendMarkerIsStillThereAlsoPutsTheDebitBack() {
        assertTrue(db.claimPendingSend(amountMsat, price, paymentId))
        db.setPendingSendPaymentId(paymentId)
        book()

        assertTrue(fail().isStability)
        assertNull(db.loadPendingSend())
        assertEquals(100_000L, backing())
    }

    @Test
    fun aFailureHandledBeforeTheBookingMakesTheBookingDebitNothing() {
        assertTrue(db.claimPendingSend(amountMsat, price, paymentId))
        db.setPendingSendPaymentId(paymentId)

        assertTrue(fail().isStability)
        assertNull(db.loadPendingSend())
        // The sender books after the failure was handled.
        assertFalse(book().isNewPayment)
        assertEquals(100_000L, backing())
        assertEquals("failed", status())
    }

    @Test
    fun aPaymentBookedByAnOlderBuildIsOnlyMarkedFailed() {
        // Older builds saved no backing with the payment row.
        db.recordPayment(paymentId, "stability", "sent", amountMsat, status = "completed")
        db.saveChannel(channelId, "7", 100.0, 90_910L, null, 200_000L, price)

        assertTrue(fail().isStability)
        assertEquals(90_910L, backing())
        assertEquals("failed", status())
    }

    @Test
    fun aPaymentBookedByTheBackgroundServiceGetsItsDebitBack() {
        // The background sender saved that the keysend left, then stopped before booking it.
        assertTrue(db.claimPendingSend(amountMsat, price, paymentId))
        db.setPendingSendPaymentId(paymentId)
        val service = Robolectric.buildService(StabilityProcessingService::class.java).get()
        val reconciled =
            StabilityProcessingService::class
                .java
                .getDeclaredMethod(
                    "reconcilePendingOutgoingPayment",
                    Node::class.java,
                    String::class.java,
                )
                .apply { isAccessible = true }
                .invoke(service, Mockito.mock(Node::class.java), dbFile.absolutePath) as Boolean
        assertTrue(reconciled)
        assertEquals(90_910L, backing())

        assertTrue(fail().isStability)
        assertEquals(100_000L, backing())
    }

    @Test
    fun theAppShowsTheBackingPutBack() {
        book()
        val state = AppState(context)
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
        books.value =
            StableChannel(channelId = channelId, userChannelId = "7", backingSats = 90_910L)

        AppState::class
            .java
            .getDeclaredMethod("handleEvent", Event::class.java)
            .apply { isAccessible = true }
            .invoke(
                state,
                Event.PaymentFailed(paymentId, null, PaymentFailureReason.RETRIES_EXHAUSTED),
            )
        assertEquals(100_000L, state.stableChannel.value.backingSats)
    }
}
