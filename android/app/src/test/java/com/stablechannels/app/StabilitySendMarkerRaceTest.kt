package com.stablechannels.app

import android.content.Context
import android.database.sqlite.SQLiteDatabase
import com.stablechannels.app.models.StableChannel
import com.stablechannels.app.push.StabilityProcessingService
import com.stablechannels.app.services.DatabaseService
import com.stablechannels.app.util.Constants
import java.io.File
import kotlinx.coroutines.flow.MutableStateFlow
import org.junit.After
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.lightningdevkit.ldknode.Node
import org.lightningdevkit.ldknode.PaymentDetails
import org.lightningdevkit.ldknode.PaymentStatus
import org.mockito.Mockito
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

/** A stability send marker claimed while a reconcile runs is never changed or cleared by it. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class StabilitySendMarkerRaceTest {
    private lateinit var context: Context
    private lateinit var db: DatabaseService
    private lateinit var dbFile: File
    private val channelId = "ab".repeat(32)
    private val amountMsat = 9_090_000L
    private val price = 110_000.0
    private val firstId = "ef".repeat(32)
    private val newerId = "12".repeat(32)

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

    /**
     * The first send's keysend is in [status]; a newer send claims the marker during the lookup.
     */
    private fun nodeWhereANewerSendClaimsDuringTheLookup(status: PaymentStatus): Node {
        val payment = Mockito.mock(PaymentDetails::class.java)
        Mockito.`when`(payment.status).thenReturn(status)
        val node = Mockito.mock(Node::class.java)
        Mockito.`when`(node.payment(firstId)).thenAnswer {
            db.clearPendingSend()
            assertTrue(db.claimPendingSend(amountMsat, price, newerId))
            payment
        }
        return node
    }

    private fun assertTheNewerMarkerIsKept() {
        val marker = db.loadPendingSend()!!
        assertEquals(newerId, marker.plannedPaymentId)
        assertEquals("", marker.paymentId)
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

    private fun foregroundReconcile(node: Node): Boolean {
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
        books.value = StableChannel(channelId = channelId, userChannelId = "7")
        state.nodeService.javaClass
            .getDeclaredField("node")
            .apply { isAccessible = true }
            .set(state.nodeService, node)
        return AppState::class
            .java
            .getDeclaredMethod("reconcilePendingOutgoingStabilityPayment")
            .apply { isAccessible = true }
            .invoke(state) as Boolean
    }

    @Test
    fun aBackgroundReconcileOfAFailedSendKeepsANewerMarker() {
        assertTrue(db.claimPendingSend(amountMsat, price, firstId))
        assertTrue(
            backgroundReconcile(nodeWhereANewerSendClaimsDuringTheLookup(PaymentStatus.FAILED))
        )
        assertTheNewerMarkerIsKept()
    }

    @Test
    fun aBackgroundReconcileOfASentSendBooksItAndKeepsANewerMarker() {
        assertTrue(db.claimPendingSend(amountMsat, price, firstId))
        assertTrue(
            backgroundReconcile(nodeWhereANewerSendClaimsDuringTheLookup(PaymentStatus.SUCCEEDED))
        )
        assertTheNewerMarkerIsKept()
        assertTrue(db.isOutgoingStabilityPayment(firstId))
    }

    @Test
    fun aForegroundReconcileOfAFailedSendKeepsANewerMarker() {
        assertTrue(db.claimPendingSend(amountMsat, price, firstId))
        assertTrue(
            foregroundReconcile(nodeWhereANewerSendClaimsDuringTheLookup(PaymentStatus.FAILED))
        )
        assertTheNewerMarkerIsKept()
    }

    @Test
    fun aForegroundReconcileOfASentSendBooksItAndKeepsANewerMarker() {
        assertTrue(db.claimPendingSend(amountMsat, price, firstId))
        assertTrue(
            foregroundReconcile(nodeWhereANewerSendClaimsDuringTheLookup(PaymentStatus.SUCCEEDED))
        )
        assertTheNewerMarkerIsKept()
        assertTrue(db.isOutgoingStabilityPayment(firstId))
    }

    @Test
    fun aMarkerFromAnOlderBuildIsChangedAndClearedByItsOwnRead() {
        // Older builds saved no planned id.
        db.writableDatabase.execSQL(
            "INSERT INTO pending_stability_send (id, payment_id, amount_msat, price, created_at) VALUES (1, '', ?, ?, ?)",
            arrayOf<Any>(amountMsat, price, 1_000L),
        )
        val read = db.loadPendingSend()!!
        assertTrue(db.setPendingSendPaymentIdIfSame(read, firstId))
        assertEquals(firstId, db.loadPendingSend()!!.paymentId)
        assertTrue(db.clearPendingSendIfSame(read))
        assertNull(db.loadPendingSend())
    }
}
