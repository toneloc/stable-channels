package com.stablechannels.app.services

import android.content.Context
import com.stablechannels.app.util.Constants
import java.io.File
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicInteger
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.runBlocking
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class TxidlessReceiveResolverTest {
    private lateinit var context: Context
    private lateinit var dbFile: File
    private lateinit var db: DatabaseService

    @Before
    fun setUp() {
        context = RuntimeEnvironment.getApplication()
        dbFile = File(Constants.userDataDir(context), "stablechannels.db")
        deleteDatabaseFiles()
        db = DatabaseService(context)
    }

    @After
    fun tearDown() {
        db.close()
        deleteDatabaseFiles()
    }

    private fun deleteDatabaseFiles() {
        listOf(dbFile, File("${dbFile.path}-wal"), File("${dbFile.path}-shm")).forEach { file ->
            if (file.exists()) file.delete()
        }
    }

    private fun recordPlaceholder(paymentId: String, amountMsat: Long, address: String): Long =
        db.recordPayment(
            paymentId = paymentId,
            paymentType = "onchain",
            direction = "received",
            amountMsat = amountMsat,
            status = "pending",
            address = address,
        )

    @Test
    fun `resolves paying candidates, skips rejected, leaves ambiguous or unknown untouched`() =
        runBlocking(Dispatchers.Default) {
            val now = System.currentTimeMillis() / 1000L
            val rowResolved = recordPlaceholder("p1", 100_000L, "bc1qone")
            val rowAmbiguous = recordPlaceholder("p2", 200_000L, "bc1qtwo")
            val rowOutage = recordPlaceholder("p3", 300_000L, "bc1qthree")

            val inbound =
                listOf(
                    TxidlessReceiveResolver.InboundTx("tx_wrong", 100_000L, now),
                    TxidlessReceiveResolver.InboundTx("tx_right", 100_000L, now),
                    TxidlessReceiveResolver.InboundTx("tx_ambig_a", 200_000L, now),
                    TxidlessReceiveResolver.InboundTx("tx_ambig_b", 200_000L, now),
                    TxidlessReceiveResolver.InboundTx("tx_outage", 300_000L, now),
                )
            val rejected = mutableSetOf<Pair<Long, String>>()
            val inFlight = AtomicInteger(0)
            val peak = AtomicInteger(0)

            val adopted =
                TxidlessReceiveResolver.resolve(
                    inbound = inbound,
                    db = db,
                    rejected = rejected,
                    paysToAddress = { txid, _ ->
                        val cur = inFlight.incrementAndGet()
                        peak.updateAndGet { maxOf(it, cur) }
                        delay(15)
                        inFlight.decrementAndGet()
                        when (txid) {
                            "tx_wrong" -> false
                            "tx_right",
                            "tx_ambig_a",
                            "tx_ambig_b" -> true
                            else -> null
                        }
                    },
                )

            assertEquals(listOf(TxidlessReceiveResolver.Adopted(rowResolved, "tx_right")), adopted)
            assertEquals("tx_right", db.getPaymentTxid("onchain_receive_tx_right"))
            assertTrue((rowResolved to "tx_wrong") in rejected)
            assertNull(db.getPaymentTxid("p2"))
            assertNull(db.getPaymentTxid("p3"))
            assertTrue("peak concurrency was ${peak.get()}", peak.get() <= 4)

            // Re-running does not re-query previously rejected pairs.
            val queried = ConcurrentHashMap.newKeySet<String>()
            TxidlessReceiveResolver.resolve(
                inbound = inbound,
                db = db,
                rejected = rejected,
                paysToAddress = { txid, _ ->
                    queried += txid
                    null
                },
            )
            assertTrue("tx_wrong" !in queried)
            assertEquals(rowAmbiguous > 0 && rowOutage > 0, true)
        }
}
