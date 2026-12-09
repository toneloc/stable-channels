package com.stablechannels.app

import android.database.sqlite.SQLiteDatabase
import com.stablechannels.app.push.StabilityProcessingService
import com.stablechannels.app.services.DatabaseService
import com.stablechannels.app.util.Constants
import java.io.File
import org.junit.After
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.lightningdevkit.ldknode.Node
import org.lightningdevkit.ldknode.PaymentDirection
import org.lightningdevkit.ldknode.PaymentKind
import org.lightningdevkit.ldknode.PaymentStatus
import org.mockito.Mockito
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

/** The background sender's recovery of a stability keysend whose outcome was never saved. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class BackgroundStabilitySendRecoveryTest {
    private lateinit var db: DatabaseService
    private lateinit var dbFile: File
    private lateinit var service: StabilityProcessingService
    private lateinit var node: Node
    private val amountMsat = 9_090_000L
    private val otherId = "cd".repeat(32)
    private val settlementId = "ef".repeat(32)

    @Before
    fun setUp() {
        val context = RuntimeEnvironment.getApplication()
        dbFile = File(Constants.userDataDir(context), "stablechannels.db")
        SQLiteDatabase.deleteDatabase(dbFile)
        db = DatabaseService(context)
        db.saveChannel("ab".repeat(32), "7", 100.0, 100_000L, null, 200_000L, 110_000.0)
        service = Robolectric.buildService(StabilityProcessingService::class.java).get()
        node = Mockito.mock(Node::class.java, Mockito.RETURNS_DEEP_STUBS)
        // An ordinary keysend of the same amount, already in History.
        db.recordPayment(otherId, "lightning", "sent", amountMsat, status = "completed")
    }

    @After
    fun tearDown() {
        db.close()
        SQLiteDatabase.deleteDatabase(dbFile)
    }

    private fun stubKeysends(settlementStatus: PaymentStatus, createdAt: Long) {
        val other = node.payment(otherId)!!
        val settlement = node.payment(settlementId)!!
        for ((payment, id) in listOf(other to otherId, settlement to settlementId)) {
            Mockito.`when`(payment.id).thenReturn(id)
            Mockito.`when`(payment.direction).thenReturn(PaymentDirection.OUTBOUND)
            Mockito.`when`(payment.kind).thenReturn(PaymentKind.Spontaneous(id, null))
            Mockito.`when`(payment.amountMsat).thenReturn(amountMsat.toULong())
            Mockito.`when`(payment.latestUpdateTimestamp).thenReturn(createdAt.toULong())
        }
        Mockito.`when`(other.status).thenReturn(PaymentStatus.SUCCEEDED)
        Mockito.`when`(settlement.status).thenReturn(settlementStatus)
        Mockito.`when`(node.listPayments()).thenReturn(listOf(other, settlement))
    }

    private fun reconcile(): Boolean =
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
    fun aPendingSettlementKeepsBlockingASecondSend() {
        // The sender stopped after the keysend left but before saving that it did.
        assertTrue(db.claimPendingSend(amountMsat, 110_000.0, settlementId))
        stubKeysends(PaymentStatus.PENDING, db.loadPendingSend()!!.createdAt)

        assertFalse(reconcile())
        assertNotNull(db.loadPendingSend())
        assertEquals(100_000L, db.loadChannel("7")!!.backingSats)
        assertFalse(db.claimPendingSend(amountMsat, 110_000.0, "12".repeat(32)))
    }

    @Test
    fun theSettledKeysendIsBookedUnderItsPlannedId() {
        assertTrue(db.claimPendingSend(amountMsat, 110_000.0, settlementId))
        stubKeysends(PaymentStatus.SUCCEEDED, db.loadPendingSend()!!.createdAt)

        assertTrue(reconcile())
        assertNull(db.loadPendingSend())
        assertEquals(100_000L - amountMsat / 1000, db.loadChannel("7")!!.backingSats)
        assertTrue(db.isOutgoingStabilityPayment(settlementId))
    }

    @Test
    fun aMarkerFromAnOlderBuildWaitsInsteadOfTakingABookedPayment() {
        // Older builds saved no planned id.
        db.writableDatabase.execSQL(
            "INSERT INTO pending_stability_send (id, payment_id, amount_msat, price, created_at) VALUES (1, '', ?, 110000.0, ?)",
            arrayOf<Any>(amountMsat, System.currentTimeMillis() / 1000),
        )
        stubKeysends(PaymentStatus.PENDING, db.loadPendingSend()!!.createdAt)

        assertFalse(reconcile())
        assertNotNull(db.loadPendingSend())
        assertEquals(100_000L, db.loadChannel("7")!!.backingSats)
    }
}
