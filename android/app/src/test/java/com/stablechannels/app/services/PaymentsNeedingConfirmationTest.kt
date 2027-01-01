package com.stablechannels.app.services

import android.content.Context
import com.stablechannels.app.domain.ConfirmationPolicy.MAX_LOOKUPS_PER_PASS
import com.stablechannels.app.domain.ConfirmationPolicy.NEWEST_PER_PASS
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

/** Which payments one confirmation pass looks up when more are waiting than it can check. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class PaymentsNeedingConfirmationTest {
    private val context: Context = RuntimeEnvironment.getApplication()
    private lateinit var db: DatabaseService

    @Before
    fun setUp() {
        db = DatabaseService(context)
    }

    @After
    fun tearDown() {
        db.close()
    }

    private fun insert(
        createdAt: Long,
        type: String = "onchain",
        status: String = "pending",
        confirmations: Int = 0,
        txid: String? = "tx$createdAt",
    ): Long {
        val id =
            db.recordPayment(
                paymentId = "$type-$createdAt-${txid.orEmpty()}",
                paymentType = type,
                direction = "received",
                amountMsat = 1_000,
                status = status,
                txid = txid,
            )
        db.writableDatabase.execSQL(
            "UPDATE payments SET created_at = ?, confirmations = ? WHERE id = ?",
            arrayOf<Any>(createdAt, confirmations, id),
        )
        return id
    }

    private fun offered(): List<Long> = db.getPaymentsNeedingConfirmation().map { it.id }

    /** Every row offered over 200 passes. Missing one by chance has odds of about 1 in 10^17. */
    private fun offeredOverManyPasses(): Set<Long> = buildSet { repeat(200) { addAll(offered()) } }

    private fun strings(sql: String, column: Int = 0): List<String> =
        db.readableDatabase.rawQuery(sql, null).use { c ->
            buildList { while (c.moveToNext()) add(c.getString(column)) }
        }

    private fun indexCount(): Int =
        strings("SELECT name FROM sqlite_master WHERE name = 'idx_payments_awaiting_confirmation'")
            .size

    @Test
    fun `nothing waiting gives an empty pass`() {
        insert(1, status = "completed", confirmations = 3)

        assertEquals(emptyList<Long>(), offered())
    }

    @Test
    fun `a full pass offers every row, newest first and in saved order within a second`() {
        val ids = (1L..MAX_LOOKUPS_PER_PASS - 2L).map { insert(createdAt = it) }
        val first = insert(createdAt = 500, txid = "first")
        val second = insert(createdAt = 500, txid = "second")

        repeat(5) { assertEquals(listOf(first, second) + ids.reversed(), offered()) }
    }

    @Test
    fun `one row over the limit still gets its turn`() {
        val ids = (1L..MAX_LOOKUPS_PER_PASS + 1L).map { insert(createdAt = it) }

        assertEquals(MAX_LOOKUPS_PER_PASS, offered().size)
        assertEquals(ids.toSet(), offeredOverManyPasses())
    }

    @Test
    fun `every pass takes the newest rows, stays in the limit and reaches all others`() {
        val ids = (1L..3L * MAX_LOOKUPS_PER_PASS).map { insert(createdAt = it) }
        val newest = ids.takeLast(NEWEST_PER_PASS).reversed()

        repeat(20) {
            val pass = offered()
            assertEquals(newest, pass.take(NEWEST_PER_PASS))
            assertEquals(MAX_LOOKUPS_PER_PASS, pass.toSet().size)
            assertEquals(pass.sortedDescending(), pass)
        }
        assertEquals(ids.toSet(), offeredOverManyPasses())
    }

    @Test
    fun `a flood saved within one second cannot shut a row out`() {
        val ids = (1..2 * MAX_LOOKUPS_PER_PASS).map { insert(createdAt = 7, txid = "same$it") }

        assertEquals(ids.toSet(), offeredOverManyPasses())
    }

    @Test
    fun `older rows of every waiting kind are reached behind a flood`() {
        val older =
            setOf(
                insert(1),
                insert(2, confirmations = 2, status = "completed"),
                insert(3, confirmations = 5),
                insert(4, type = "channel_close", confirmations = 5, status = "completed"),
            )
        repeat(2 * MAX_LOOKUPS_PER_PASS) { insert(createdAt = 100L + it) }

        assertTrue(offeredOverManyPasses().containsAll(older))
    }

    @Test
    fun `rows the pass cannot confirm take no place in it`() {
        val waiting = insert(1)
        repeat(NEWEST_PER_PASS) {
            val at = 100L + it
            insert(at, type = "splice_in", txid = "splice$it")
            insert(at, type = "lightning", txid = "ln$it")
            insert(at, status = "failed", txid = "failed$it")
            insert(at, txid = null)
            insert(at, status = "completed", confirmations = 3, txid = "done$it")
            insert(
                at,
                type = "channel_close",
                status = "completed",
                confirmations = 6,
                txid = "c$it",
            )
        }
        insert(900, txid = "")

        repeat(5) { assertEquals(listOf(waiting), offered()) }
    }

    @Test
    fun `a payment leaves the pass once final and returns when a reorg resets it`() {
        val id = insert(1, confirmations = 2)
        db.updatePaymentConfirmationState(id, 3, "completed")
        assertEquals(emptyList<Long>(), offered())

        db.updatePaymentConfirmationState(id, 0, "pending")
        assertEquals(listOf(id), offered())
    }

    @Test
    fun `waiting payments are read from an index that holds nothing else`() {
        val rule = DatabaseService.AWAITING_CONFIRMATION
        val plan =
            strings(
                "EXPLAIN QUERY PLAN SELECT id, created_at FROM payments WHERE $rule ORDER BY created_at DESC, id DESC",
                column = 3,
            )
        val index =
            strings(
                "SELECT sql FROM sqlite_master WHERE name = 'idx_payments_awaiting_confirmation'"
            )

        // One step, so nothing is sorted either.
        assertEquals(1, plan.size)
        assertTrue(plan.single(), "INDEX idx_payments_awaiting_confirmation" in plan.single())
        assertTrue(index.single(), index.single().endsWith("WHERE $rule"))
    }

    @Test
    fun `opening a database without the index adds it and keeps the payments`() {
        val id = insert(1)
        db.writableDatabase.execSQL("DROP INDEX IF EXISTS idx_payments_awaiting_confirmation")
        assertEquals(0, indexCount())

        // The second open finds the index in place.
        repeat(2) {
            db.close()
            db = DatabaseService(context)
            assertEquals(1, indexCount())
            assertEquals(listOf(id), offered())
        }
    }
}
