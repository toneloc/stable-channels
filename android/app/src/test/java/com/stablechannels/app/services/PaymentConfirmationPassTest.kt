package com.stablechannels.app.services

import android.content.Context
import com.stablechannels.app.domain.ConfirmationPolicy
import com.stablechannels.app.models.PaymentRecord
import com.stablechannels.app.util.Constants
import java.io.File
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import kotlinx.coroutines.runBlocking
import okhttp3.OkHttpClient
import okhttp3.mockwebserver.Dispatcher
import okhttp3.mockwebserver.MockResponse
import okhttp3.mockwebserver.MockWebServer
import okhttp3.mockwebserver.RecordedRequest
import okhttp3.mockwebserver.SocketPolicy
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

/**
 * Exercises the production confirmation pass that AppState runs, against a real DatabaseService and
 * a mock block explorer.
 */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class PaymentConfirmationPassTest {
    private lateinit var context: Context
    private lateinit var dbFile: File
    private lateinit var db: DatabaseService
    private lateinit var server: MockWebServer
    private val routes = mutableMapOf<String, () -> MockResponse>()
    private val rowsUpdatedCalls = mutableListOf<Boolean>()

    // Generous client timeouts: a deadline must cancel stalled requests, not wait these out.
    private val httpClient =
        OkHttpClient.Builder()
            .connectTimeout(30, TimeUnit.SECONDS)
            .readTimeout(30, TimeUnit.SECONDS)
            .callTimeout(60, TimeUnit.SECONDS)
            .build()

    @Before
    fun setUp() {
        context = RuntimeEnvironment.getApplication()
        dbFile = File(Constants.userDataDir(context), "stablechannels.db")
        deleteDatabaseFiles()
        db = DatabaseService(context)
        server = MockWebServer()
        server.dispatcher =
            object : Dispatcher() {
                override fun dispatch(request: RecordedRequest): MockResponse =
                    routes[request.path]?.invoke() ?: MockResponse().setResponseCode(404)
            }
        server.start()
    }

    @After
    fun tearDown() {
        httpClient.dispatcher.cancelAll()
        server.shutdown()
        db.close()
        deleteDatabaseFiles()
    }

    private fun pass(
        maxConcurrentLookups: Int = Constants.ESPLORA_MAX_CONCURRENT_LOOKUPS,
        onRowsUpdated: (Boolean) -> Unit = { rowsUpdatedCalls += it },
    ) =
        PaymentConfirmationPass(
            httpClient = httpClient,
            chainUrls = { listOf(server.url("/").toString()) },
            database = { db },
            onRowsUpdated = onRowsUpdated,
            maxConcurrentLookups = maxConcurrentLookups,
        )

    private fun ok(body: String) = { MockResponse().setResponseCode(200).setBody(body) }

    private val serverError = { MockResponse().setResponseCode(500) }

    private fun recordSent(paymentId: String, txid: String): Long =
        db.recordPayment(
            paymentId = paymentId,
            paymentType = "onchain",
            direction = "sent",
            amountMsat = 100_000,
            status = "pending",
            txid = txid,
        )

    private fun statusOf(rowId: Long): String =
        db.readableDatabase.rawQuery("SELECT status FROM payments WHERE id = $rowId", null).use {
            it.moveToFirst()
            it.getString(0)
        }

    private fun payment(rowId: Long): PaymentRecord =
        db.getRecentPayments().first { it.id == rowId }

    @Test
    fun `an older send completes behind more unconfirmed payments than a pass can check`() =
        runBlocking {
            val older = recordSent("older", "older")
            db.writableDatabase.execSQL("UPDATE payments SET created_at = 1 WHERE id = $older")
            routes["/blocks/tip/height"] = ok("102")
            routes["/tx/older/status"] = ok("""{"confirmed":true,"block_height":100}""")
            repeat(ConfirmationPolicy.MAX_LOOKUPS_PER_PASS + 20) {
                recordSent("new$it", "new$it")
                routes["/tx/new$it/status"] = ok("""{"confirmed":false}""")
            }

            var passes = 0
            while (statusOf(older) == "pending" && passes < 30) {
                val before = server.requestCount
                assertEquals(ConfirmationPollResult.Completed(failedLookups = 0), pass().run())
                passes++
                // One request for the chain tip, the rest are payment lookups.
                assertEquals(
                    ConfirmationPolicy.MAX_LOOKUPS_PER_PASS + 1,
                    server.requestCount - before,
                )
            }

            assertEquals("completed", statusOf(older))
        }

    @Test
    fun `chain tip failure reports ChainTipUnavailable`() = runBlocking {
        recordSent("p1", "tx1")
        routes["/blocks/tip/height"] = serverError

        assertEquals(ConfirmationPollResult.ChainTipUnavailable, pass().run())
        assertEquals(1, server.requestCount)
    }

    @Test
    fun `failed transaction lookups are counted`() = runBlocking {
        recordSent("p1", "tx1")
        db.recordPayment(
            paymentId = "p2",
            paymentType = "onchain",
            direction = "received",
            amountMsat = 100_000,
            status = "pending",
            txid = "tx2",
            address = "bc1qexampleaddress",
        )
        routes["/blocks/tip/height"] = ok("105")
        routes["/tx/tx1/status"] = serverError
        routes["/tx/tx2"] = serverError

        assertEquals(ConfirmationPollResult.Completed(failedLookups = 2), pass().run())
        assertTrue(rowsUpdatedCalls.isEmpty())
    }

    @Test
    fun `tip 102 and block 100 gives three confirmations and completes the payment`() =
        runBlocking {
            val rowId = recordSent("p1", "tx1")
            routes["/blocks/tip/height"] = ok("102")
            routes["/tx/tx1/status"] = ok("""{"confirmed":true,"block_height":100}""")

            assertEquals(ConfirmationPollResult.Completed(failedLookups = 0), pass().run())

            val row = payment(rowId)
            assertEquals(3, row.confirmations)
            assertEquals("completed", row.status)
            assertEquals(listOf(true), rowsUpdatedCalls)
        }

    @Test
    fun `a row an older build left pending at four confirmations is completed at three`() =
        runBlocking {
            // That build counted onchain payments to 6, so the row was still pending at 4.
            val rowId = recordSent("p1", "tx1")
            db.updatePaymentConfirmationState(rowId, confirmations = 4, status = "pending")
            routes["/blocks/tip/height"] = ok("110")
            routes["/tx/tx1/status"] = ok("""{"confirmed":true,"block_height":100}""")

            assertEquals(ConfirmationPollResult.Completed(failedLookups = 0), pass().run())

            val row = payment(rowId)
            assertEquals(3, row.confirmations)
            assertEquals("completed", row.status)
            assertEquals(listOf(true), rowsUpdatedCalls)
        }

    private fun age(rowId: Long, days: Long) =
        db.writableDatabase.execSQL(
            "UPDATE payments SET created_at = created_at - ? WHERE id = ?",
            arrayOf(days * 86400L, rowId),
        )

    @Test
    fun `old row is failed only when every explorer says not found`() = runBlocking {
        val notFoundRow = recordSent("p1", "tx1").also { age(it, 20) }
        val outageRow = recordSent("p2", "tx2").also { age(it, 20) }
        routes["/blocks/tip/height"] = ok("105")
        routes["/tx/tx2/status"] = serverError

        assertEquals(ConfirmationPollResult.Completed(failedLookups = 1), pass().run())

        assertEquals("failed", payment(notFoundRow).status)
        assertEquals("pending", payment(outageRow).status)
    }

    @Test
    fun `recent row the explorer does not know stays pending`() = runBlocking {
        val rowId = recordSent("p1", "tx1")
        routes["/blocks/tip/height"] = ok("105")

        assertEquals(ConfirmationPollResult.Completed(failedLookups = 1), pass().run())

        assertEquals("pending", payment(rowId).status)
    }

    @Test
    fun `old receive row the explorer does not know is failed`() = runBlocking {
        val rowId = recordReceived("p1", "tx1", "bc1qexampleaddress").also { age(it, 20) }
        routes["/blocks/tip/height"] = ok("105")

        assertEquals(ConfirmationPollResult.Completed(failedLookups = 0), pass().run())

        assertEquals("failed", payment(rowId).status)
        assertEquals(listOf(true), rowsUpdatedCalls)
    }

    private fun recordReceived(paymentId: String, txid: String, address: String): Long =
        db.recordPayment(
            paymentId = paymentId,
            paymentType = "onchain",
            direction = "received",
            amountMsat = 100_000,
            status = "pending",
            txid = txid,
            address = address,
        )

    private fun txBody(address: String, status: String? = null) =
        """{"vout":[{"scriptpubkey_address":"$address"}]""" +
            (status?.let { ""","status":$it""" } ?: "") +
            "}"

    private fun requestedPaths(): List<String> =
        (1..server.requestCount).map { server.takeRequest().path.orEmpty() }

    @Test
    fun `receive row uses the status from the single tx request`() = runBlocking {
        val rowId = recordReceived("r1", "tx1", "bc1qrecv")
        routes["/blocks/tip/height"] = ok("105")
        routes["/tx/tx1"] = ok(txBody("bc1qrecv", """{"confirmed":true,"block_height":100}"""))

        assertEquals(ConfirmationPollResult.Completed(failedLookups = 0), pass().run())

        // Deeper than the target counts as the target.
        assertEquals(3, payment(rowId).confirmations)
        assertEquals("completed", payment(rowId).status)
        assertEquals(listOf("/blocks/tip/height", "/tx/tx1"), requestedPaths())
    }

    @Test
    fun `receive row falls back to the status request when the tx has no status`() = runBlocking {
        val rowId = recordReceived("r1", "tx1", "bc1qrecv")
        routes["/blocks/tip/height"] = ok("105")
        routes["/tx/tx1"] = ok(txBody("bc1qrecv"))
        routes["/tx/tx1/status"] = ok("""{"confirmed":true,"block_height":104}""")

        assertEquals(ConfirmationPollResult.Completed(failedLookups = 0), pass().run())

        assertEquals(2, payment(rowId).confirmations)
        assertEquals(listOf("/blocks/tip/height", "/tx/tx1", "/tx/tx1/status"), requestedPaths())
    }

    @Test
    fun `receive tx paying a different address is cleared and not confirmed`() = runBlocking {
        val rowId = recordReceived("r1", "tx1", "bc1qrecv")
        routes["/blocks/tip/height"] = ok("105")
        routes["/tx/tx1"] = ok(txBody("bc1qother", """{"confirmed":true,"block_height":100}"""))
        val mismatches = mutableListOf<String>()
        val pass =
            PaymentConfirmationPass(
                httpClient = httpClient,
                chainUrls = { listOf(server.url("/").toString()) },
                database = { db },
                onReceiveTxidMismatch = { mismatches += it },
            )

        assertEquals(ConfirmationPollResult.Completed(failedLookups = 0), pass.run())

        assertEquals(listOf("tx1"), mismatches)
        assertEquals("pending", payment(rowId).status)
        assertEquals(listOf("/blocks/tip/height", "/tx/tx1"), requestedPaths())
    }

    @Test
    fun `manual refresh returns without waiting for the wallet sync`() = runBlocking {
        val rowId = recordSent("p1", "tx1")
        routes["/blocks/tip/height"] = ok("105")
        routes["/tx/tx1/status"] = ok("""{"confirmed":true,"block_height":100}""")
        // Mirrors AppState: an inline sync blocks the pass (here: forever) until released.
        val syncRelease = java.util.concurrent.CountDownLatch(1)
        val coordinator =
            ConfirmationRefreshCoordinator(nowMs = { 0L }) { manual ->
                pass { syncInline ->
                        rowsUpdatedCalls += syncInline
                        if (syncInline) syncRelease.await()
                    }
                    .run(manual)
            }

        try {
            assertEquals(
                ConfirmationPollResult.Completed(failedLookups = 0),
                coordinator.refresh(deadlineMs = 5_000),
            )
            assertEquals(listOf(false), rowsUpdatedCalls)
            assertEquals("completed", payment(rowId).status)
        } finally {
            syncRelease.countDown()
        }
    }

    @Test
    fun `automatic poll still syncs inline after updating rows`() = runBlocking {
        recordSent("p1", "tx1")
        routes["/blocks/tip/height"] = ok("105")
        routes["/tx/tx1/status"] = ok("""{"confirmed":true,"block_height":100}""")
        val coordinator =
            ConfirmationRefreshCoordinator(nowMs = { 0L }) { manual -> pass().run(manual) }

        assertEquals(
            ConfirmationPollResult.Completed(failedLookups = 0),
            coordinator.pollIfIdle(force = true),
        )
        assertEquals(listOf(true), rowsUpdatedCalls)
    }

    @Test
    fun `manual refresh deadline cancels a stalled lookup and skips remaining rows`() =
        runBlocking {
            val stalledRow = recordSent("p1", "tx1")
            recordSent("p2", "tx2")
            routes["/blocks/tip/height"] = ok("105")
            routes["/tx/tx1/status"] = { MockResponse().setSocketPolicy(SocketPolicy.NO_RESPONSE) }
            routes["/tx/tx2/status"] = { MockResponse().setSocketPolicy(SocketPolicy.NO_RESPONSE) }
            val coordinator =
                ConfirmationRefreshCoordinator(nowMs = { 0L }) { manual ->
                    pass(maxConcurrentLookups = 1).run(manual)
                }

            val startedAt = System.nanoTime()
            val result = coordinator.refresh(deadlineMs = 1_000)
            val elapsedMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - startedAt)

            assertEquals(ConfirmationPollResult.TimedOut, result)
            assertTrue("refresh took ${elapsedMs}ms", elapsedMs < 5_000)
            assertNoRunningCalls()
            // Tip + the first (stalled) lookup only; the second row was never attempted.
            assertEquals(2, server.requestCount)
            assertEquals(0, payment(stalledRow).confirmations)
            // The lock was released, so the next refresh runs.
            routes["/tx/tx1/status"] = ok("""{"confirmed":true,"block_height":100}""")
            routes["/tx/tx2/status"] = ok("""{"confirmed":false}""")
            assertEquals(
                ConfirmationPollResult.Completed(0),
                coordinator.refresh(deadlineMs = 5_000),
            )
            assertEquals(3, payment(stalledRow).confirmations)
        }

    @Test
    fun `manual refresh deadline still applies lookups that finished before it`() = runBlocking {
        val stalledRow = recordSent("p1", "tx1")
        // Older, so it comes after the stalled row in the pass order (newest first).
        val answeredRow = recordSent("p2", "tx2").also { age(it, 1) }
        routes["/blocks/tip/height"] = ok("105")
        routes["/tx/tx1/status"] = { MockResponse().setSocketPolicy(SocketPolicy.NO_RESPONSE) }
        routes["/tx/tx2/status"] = ok("""{"confirmed":true,"block_height":100}""")
        val coordinator =
            ConfirmationRefreshCoordinator(nowMs = { 0L }) { manual ->
                pass(maxConcurrentLookups = 2).run(manual)
            }

        assertEquals(ConfirmationPollResult.TimedOut, coordinator.refresh(deadlineMs = 1_000))

        assertNoRunningCalls()
        assertEquals("completed", payment(answeredRow).status)
        // The cancelled lookup is never written.
        assertEquals(0, payment(stalledRow).confirmations)
        assertEquals("pending", payment(stalledRow).status)
        assertEquals(listOf(false), rowsUpdatedCalls)
    }

    @Test
    fun `absence seen while an earlier lookup ran is rechecked before failing the row`() =
        runBlocking {
            val slowRow = recordSent("p1", "tx1")
            // Older, so it comes after the slow row in the pass order (newest first).
            val reappearedRow = recordSent("p2", "tx2").also { age(it, 20) }
            val tx2Asked = java.util.concurrent.CountDownLatch(1)
            val tx2Requests = AtomicInteger(0)
            routes["/blocks/tip/height"] = ok("105")
            routes["/tx/tx1/status"] = {
                // Answers only after tx2 was reported absent, as a slow explorer would.
                tx2Asked.await(5, TimeUnit.SECONDS)
                MockResponse().setResponseCode(200).setBody("""{"confirmed":false}""")
            }
            routes["/tx/tx2/status"] = {
                if (tx2Requests.getAndIncrement() == 0) {
                    tx2Asked.countDown()
                    MockResponse().setResponseCode(404)
                } else {
                    // Back in the mempool by the time the slow lookup returned.
                    MockResponse().setResponseCode(200).setBody("""{"confirmed":false}""")
                }
            }

            assertEquals(
                ConfirmationPollResult.Completed(failedLookups = 0),
                pass(maxConcurrentLookups = 2).run(),
            )

            assertEquals("pending", payment(reappearedRow).status)
            assertEquals("pending", payment(slowRow).status)
            assertTrue(rowsUpdatedCalls.isEmpty())
        }

    @Test
    fun `deadline cancels a response whose body stalls`() = runBlocking {
        recordSent("p1", "tx1")
        routes["/blocks/tip/height"] = ok("105")
        routes["/tx/tx1/status"] = {
            MockResponse()
                .setResponseCode(200)
                .setBody("""{"confirmed":true,"block_height":100}""")
                .throttleBody(1, 2, TimeUnit.SECONDS)
        }
        val coordinator =
            ConfirmationRefreshCoordinator(nowMs = { 0L }) { manual -> pass().run(manual) }

        val startedAt = System.nanoTime()
        assertEquals(ConfirmationPollResult.TimedOut, coordinator.refresh(deadlineMs = 1_000))
        val elapsedMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - startedAt)
        assertTrue("refresh took ${elapsedMs}ms", elapsedMs < 5_000)
        assertNoRunningCalls()
    }

    @Test
    fun `checks pending payments concurrently within limit and cancels stalled batch on deadline`() =
        runBlocking {
            val active = AtomicInteger(0)
            val peak = AtomicInteger(0)
            val barrier = java.util.concurrent.CountDownLatch(2)
            routes["/blocks/tip/height"] = ok("105")
            for (i in 1..6) {
                recordSent("p$i", "tx$i")
                routes["/tx/tx$i/status"] = {
                    val concurrent = active.incrementAndGet()
                    peak.accumulateAndGet(concurrent, ::maxOf)
                    barrier.countDown()
                    barrier.await(2, TimeUnit.SECONDS)
                    active.decrementAndGet()
                    MockResponse()
                        .setResponseCode(200)
                        .setBody("""{"confirmed":true,"block_height":100}""")
                }
            }

            val result = pass(maxConcurrentLookups = 3).run()
            assertEquals(ConfirmationPollResult.Completed(failedLookups = 0), result)
            assertTrue("expected peak concurrency in 2..3, got ${peak.get()}", peak.get() in 2..3)
            for (i in 1..6) {
                assertEquals(
                    "completed",
                    db.getRecentPayments().first { it.paymentId == "p$i" }.status,
                )
            }

            // Verify deadline cancels concurrent in-flight requests while respecting
            // maxConcurrentLookups.
            val db2Payments = (7..11).map { i -> recordSent("p$i", "tx$i") }
            for (i in 7..11) {
                routes["/tx/tx$i/status"] = {
                    MockResponse().setSocketPolicy(SocketPolicy.NO_RESPONSE)
                }
            }
            val beforeCount = server.requestCount
            val coordinator =
                ConfirmationRefreshCoordinator(nowMs = { 0L }) { manual ->
                    pass(maxConcurrentLookups = 2).run(manual)
                }
            assertEquals(ConfirmationPollResult.TimedOut, coordinator.refresh(deadlineMs = 1_000))
            assertNoRunningCalls()
            val attempted = server.requestCount - beforeCount
            assertTrue("expected tip + at most 2 stalled lookups, got $attempted", attempted <= 3)
            assertEquals(0, payment(db2Payments.first()).confirmations)
        }

    private fun assertNoRunningCalls() {
        val until = System.currentTimeMillis() + 2_000
        while (
            httpClient.dispatcher.runningCallsCount() > 0 && System.currentTimeMillis() < until
        ) {
            Thread.sleep(20)
        }
        assertEquals(0, httpClient.dispatcher.runningCallsCount())
    }

    private fun deleteDatabaseFiles() {
        listOf(dbFile, File("${dbFile.path}-wal"), File("${dbFile.path}-shm")).forEach { file ->
            if (file.exists()) assertTrue(file.delete())
        }
        assertFalse(dbFile.exists())
    }
}
