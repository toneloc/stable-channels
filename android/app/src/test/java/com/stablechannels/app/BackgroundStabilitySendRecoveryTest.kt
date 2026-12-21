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
import org.lightningdevkit.ldknode.PageToken
import org.lightningdevkit.ldknode.PaymentDetails
import org.lightningdevkit.ldknode.PaymentDetailsPage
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
        node = Mockito.mock(Node::class.java)
        // An ordinary keysend of the same amount, already in History.
        db.recordPayment(otherId, "lightning", "sent", amountMsat, status = "completed")
    }

    @After
    fun tearDown() {
        db.close()
        SQLiteDatabase.deleteDatabase(dbFile)
    }

    private fun stubKeysends(settlementStatus: PaymentStatus, createdAt: Long) {
        fun keysend(id: String, status: PaymentStatus) =
            PaymentDetails(
                id,
                PaymentKind.Spontaneous(id, null),
                amountMsat.toULong(),
                null,
                PaymentDirection.OUTBOUND,
                status,
                createdAt.toULong(),
            )
        val other = keysend(otherId, PaymentStatus.SUCCEEDED)
        val settlement = keysend(settlementId, settlementStatus)
        Mockito.`when`(node.payment(otherId)).thenReturn(other)
        Mockito.`when`(node.payment(settlementId)).thenReturn(settlement)
        Mockito.`when`(node.listPayments(null))
            .thenReturn(
                org.lightningdevkit.ldknode.PaymentDetailsPage(listOf(other, settlement), null)
            )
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

    private fun oldMarkerAndPaginatedSettlement(status: PaymentStatus): PageToken {
        // This marker predates planned IDs and has already passed the never-sent timeout.
        val createdAt = System.currentTimeMillis() / 1000 - 600
        db.writableDatabase.execSQL(
            "INSERT INTO pending_stability_send (id, payment_id, amount_msat, price, created_at) VALUES (1, '', ?, 110000.0, ?)",
            arrayOf<Any>(amountMsat, createdAt),
        )
        stubKeysends(status, createdAt)
        val recent =
            (1..50).map {
                val id = it.toString(16).padStart(64, '0')
                PaymentDetails(
                    id,
                    PaymentKind.Spontaneous(id, null),
                    1_000UL,
                    null,
                    PaymentDirection.OUTBOUND,
                    PaymentStatus.SUCCEEDED,
                    createdAt.toULong(),
                )
            }
        val next = Mockito.mock(PageToken::class.java)
        Mockito.`when`(next.toString()).thenReturn("older-page")
        Mockito.`when`(node.listPayments(null)).thenReturn(PaymentDetailsPage(recent, next))
        val settlement = node.payment(settlementId)!!
        Mockito.`when`(node.listPayments(next))
            .thenReturn(PaymentDetailsPage(listOf(settlement), null))
        return next
    }

    @Test
    fun aRestartRecoversAnOlderSuccessBeyondTheFirstPageExactlyOnce() {
        oldMarkerAndPaginatedSettlement(PaymentStatus.SUCCEEDED)
        db.close()
        db = DatabaseService(RuntimeEnvironment.getApplication())
        service = Robolectric.buildService(StabilityProcessingService::class.java).get()

        assertTrue(reconcile())
        assertNull(db.loadPendingSend())
        assertTrue(db.isOutgoingStabilityPayment(settlementId))
        assertEquals(100_000L - amountMsat / 1000, db.loadChannel("7")!!.backingSats)
        assertTrue(reconcile())
        assertEquals(100_000L - amountMsat / 1000, db.loadChannel("7")!!.backingSats)
    }

    @Test
    fun aLaterPageFailureKeepsTheMarkerAndBlocksAnotherSendUntilRecovery() {
        val next = oldMarkerAndPaginatedSettlement(PaymentStatus.SUCCEEDED)
        Mockito.`when`(node.listPayments(next))
            .thenThrow(IllegalStateException("Store unavailable"))

        assertFalse(reconcile())
        assertNotNull(db.loadPendingSend())
        assertFalse(db.claimPendingSend(amountMsat, 110_000.0, "12".repeat(32)))
        assertEquals(100_000L, db.loadChannel("7")!!.backingSats)

        Mockito.doReturn(PaymentDetailsPage(listOf(node.payment(settlementId)!!), null))
            .`when`(node)
            .listPayments(next)
        service = Robolectric.buildService(StabilityProcessingService::class.java).get()
        assertTrue(reconcile())
        assertEquals(100_000L - amountMsat / 1000, db.loadChannel("7")!!.backingSats)
    }

    @Test
    fun anOlderPendingPaymentOnTheSecondPageKeepsBlockingAfterTimeout() {
        oldMarkerAndPaginatedSettlement(PaymentStatus.PENDING)
        assertFalse(reconcile())
        assertNotNull(db.loadPendingSend())
        assertFalse(db.claimPendingSend(amountMsat, 110_000.0, "12".repeat(32)))
    }

    @Test
    fun aSuccessfulFirstPageMatchDoesNotHideAnAmbiguousSecondPageMatch() {
        val next = oldMarkerAndPaginatedSettlement(PaymentStatus.SUCCEEDED)
        val firstPage = node.listPayments(null)
        val another =
            PaymentDetails(
                "aa".repeat(32),
                PaymentKind.Spontaneous("aa".repeat(32), null),
                amountMsat.toULong(),
                null,
                PaymentDirection.OUTBOUND,
                PaymentStatus.SUCCEEDED,
                db.loadPendingSend()!!.createdAt.toULong(),
            )
        Mockito.`when`(node.listPayments(null))
            .thenReturn(PaymentDetailsPage(firstPage.payments.dropLast(1) + another, next))

        assertFalse(reconcile())
        assertNotNull(db.loadPendingSend())
        assertEquals(100_000L, db.loadChannel("7")!!.backingSats)
    }

    @Test
    fun anUnreadablePlannedPaymentCannotBeClassifiedAsNeverSent() {
        assertTrue(db.claimPendingSend(amountMsat, 110_000.0, settlementId))
        db.writableDatabase.execSQL(
            "UPDATE pending_stability_send SET created_at = ? WHERE id = 1",
            arrayOf<Any>(System.currentTimeMillis() / 1000 - 600),
        )
        Mockito.`when`(node.payment(settlementId))
            .thenThrow(IllegalStateException("Store unavailable"))
        assertFalse(reconcile())
        assertNotNull(db.loadPendingSend())
        assertFalse(db.claimPendingSend(amountMsat, 110_000.0, "12".repeat(32)))
        assertEquals(100_000L, db.loadChannel("7")!!.backingSats)
    }
}
