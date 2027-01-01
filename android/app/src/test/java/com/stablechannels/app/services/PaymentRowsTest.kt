package com.stablechannels.app.services

import android.content.ContentValues
import android.database.sqlite.SQLiteDatabase
import androidx.test.core.app.ApplicationProvider
import com.stablechannels.app.models.PaymentRecord
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class PaymentRowsTest {
    private lateinit var db: DatabaseService

    @Before
    fun setUp() {
        db = DatabaseService(ApplicationProvider.getApplicationContext())
    }

    @After
    fun tearDown() {
        db.close()
    }

    /** Every field has its own value, so a mixed-up column can't go unnoticed. */
    private fun fullRow(direction: String) =
        PaymentRecord(
            id = 41,
            paymentId = "payment",
            paymentType = "onchain",
            direction = direction,
            amountMsat = 5_000_000_000_000,
            amountUSD = 12.5,
            btcPrice = 98_765.25,
            counterparty = "counterparty",
            status = "pending",
            createdAt = 1_700_000_000,
            feeMsat = 321_000,
            txid = "txid",
            address = "address",
            confirmations = 2,
        )

    private fun save(row: PaymentRecord) {
        val values =
            ContentValues().apply {
                put("id", row.id)
                put("payment_id", row.paymentId)
                put("payment_type", row.paymentType)
                put("direction", row.direction)
                put("amount_msat", row.amountMsat)
                put("amount_usd", row.amountUSD)
                put("btc_price", row.btcPrice)
                put("counterparty", row.counterparty)
                put("status", row.status)
                put("created_at", row.createdAt)
                put("fee_msat", row.feeMsat)
                put("txid", row.txid)
                put("address", row.address)
                put("confirmations", row.confirmations)
            }
        db.writableDatabase.insertWithOnConflict(
            "payments",
            null,
            values,
            SQLiteDatabase.CONFLICT_ABORT,
        )
    }

    @Test
    fun `every reader returns a saved payment with all its fields`() {
        val received = fullRow("received")
        save(received)

        assertEquals(received, db.getPaymentByRowId(41))
        assertEquals(listOf(received), db.getRecentPayments())
        assertEquals(listOf(received), db.getPendingOnchainReceives())
        assertEquals(listOf(received), db.getPaymentsNeedingConfirmation())

        val sent = fullRow("sent").copy(id = 42, paymentId = "other payment")
        save(sent)
        assertEquals(listOf(sent), db.getPendingOnchainSends())
    }

    @Test
    fun `fields that were never saved stay empty instead of turning into zero`() {
        val bare =
            fullRow("received")
                .copy(
                    paymentId = null,
                    amountUSD = null,
                    btcPrice = null,
                    counterparty = null,
                    txid = null,
                    address = null,
                )
        save(bare)

        assertEquals(bare, db.getPaymentByRowId(41))
        assertEquals(listOf(bare), db.getRecentPayments())
        assertEquals(listOf(bare), db.getPendingOnchainReceives())
    }

    @Test
    fun `no payment gives no result`() {
        assertNull(db.getPaymentByRowId(41))
        assertEquals(emptyList<PaymentRecord>(), db.getRecentPayments())
        assertEquals(emptyList<PaymentRecord>(), db.getPendingOnchainReceives())
        assertEquals(emptyList<PaymentRecord>(), db.getPendingOnchainSends())
    }
}
