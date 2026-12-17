package com.stablechannels.app

import android.app.Notification
import android.content.Context
import android.content.Intent
import android.database.sqlite.SQLiteException
import com.stablechannels.app.models.Bitcoin
import com.stablechannels.app.models.PendingSplice
import com.stablechannels.app.models.StableChannel
import com.stablechannels.app.models.USD
import com.stablechannels.app.push.LspSpliceExpectation
import com.stablechannels.app.push.StabilityProcessingService
import com.stablechannels.app.services.DatabaseService
import com.stablechannels.app.services.LdkBackgroundService
import com.stablechannels.app.services.SpliceBroadcastChecker
import com.stablechannels.app.services.SpliceEventRecorder
import com.stablechannels.app.services.SpliceLockEvidence
import com.stablechannels.app.services.spliceLockEvidence
import com.stablechannels.app.util.Constants
import java.io.File
import java.util.Date
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicLong
import kotlinx.coroutines.Job
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import okhttp3.OkHttpClient
import okhttp3.mockwebserver.Dispatcher
import okhttp3.mockwebserver.MockResponse
import okhttp3.mockwebserver.MockWebServer
import okhttp3.mockwebserver.RecordedRequest
import org.junit.After
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.lightningdevkit.ldknode.ChannelDetails
import org.lightningdevkit.ldknode.Event
import org.lightningdevkit.ldknode.Node
import org.lightningdevkit.ldknode.OutPoint
import org.mockito.Mockito
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class SpliceEventRecoveryTest {
    private lateinit var context: Context
    private lateinit var db: DatabaseService
    private val channel = "ab".repeat(32)
    private val txid = "cd".repeat(32)
    private val oldTxid = "ef".repeat(32)
    private val funding = OutPoint(txid, 2u)
    private val negotiated
        get() = Event.SpliceNegotiated(channel, "7", "peer", funding)

    private val ready
        get() = Event.ChannelReady(channel, "7", "peer", funding)

    @Before
    fun setUp() {
        context = RuntimeEnvironment.getApplication()
        context.deleteDatabase(
            File(Constants.userDataDir(context), "stablechannels.db").absolutePath
        )
        db = DatabaseService(context)
        db.saveChannel(channel, "7", 10.0, 10_000, null, 10_000, 100_000.0)
    }

    @After
    fun tearDown() {
        db.close()
        context.deleteDatabase(
            File(Constants.userDataDir(context), "stablechannels.db").absolutePath
        )
    }

    private fun pending(
        type: String = "splice_out",
        user: String = "7",
        channelId: String = channel,
    ): Long =
        db.recordPendingSplice(
            type,
            1_000_000,
            1.0,
            100_000.0,
            user,
            channelId,
            previousFundingTxid = oldTxid,
        )

    private fun record(event: Event): Boolean = SpliceEventRecorder.record(db, event) { null }

    private fun payment(id: Long) = db.getRecentPayments(100).single { it.id == id }

    private fun reopen() {
        db.close()
        db = DatabaseService(context)
    }

    @Test
    fun genericConfirmationUpdatesCannotFinishASplice() {
        for (type in listOf("splice_in", "splice_out")) {
            val id = pending(type)
            val own = negotiated.copy(newFundingTxo = OutPoint("$type-txid", 2u))
            record(own)
            assertTrue(db.updatePaymentConfirmationState(id, 1, "completed"))
            assertEquals("pending", payment(id).status)
            assertTrue(db.updatePaymentConfirmationState(id, 6, "completed"))
            reopen()
            assertEquals("pending", payment(id).status)
            assertEquals(6, payment(id).confirmations)
            assertFalse(db.getPaymentsNeedingConfirmation().any { it.id == id })
            // End this fixture before creating the next operation on the channel.
            db.writableDatabase.execSQL(
                "UPDATE payments SET status = 'failed' WHERE id = ?",
                arrayOf(id),
            )
        }
    }

    @Test
    fun replacementKeepsTheOperationAndBooksAcrossRestartAndOldReplay() {
        val id = pending()
        record(negotiated)
        val replacement = OutPoint("12".repeat(32), 3u)
        val event = negotiated.copy(newFundingTxo = replacement)
        SpliceEventRecorder.record(
            db,
            event,
            channelValue = { _, _ ->
                com.stablechannels.app.services.ChannelValue(oldTxid, 10_000)
            },
        ) {
            null
        }
        assertEquals(replacement.txid, payment(id).txid)
        assertEquals(1_000_000L, payment(id).amountMsat)
        assertEquals(1, db.getRecentPayments(100).size)
        assertEquals(10_000L, db.loadChannel("7")!!.backingSats)
        reopen()
        record(negotiated)
        SpliceEventRecorder.recoverAssignments(db)
        assertEquals(replacement.txid, payment(id).txid)
        assertNull(db.getLspSplice(replacement.txid))
        assertEquals(
            2,
            db.readableDatabase
                .rawQuery(
                    "SELECT COUNT(*) FROM splice_events WHERE payment_row_id = ? AND event_type = 'negotiated'",
                    arrayOf(id.toString()),
                )
                .use {
                    it.moveToFirst()
                    it.getInt(0)
                },
        )
        // If the original transaction wins, ChannelReady is authoritative for that exact alias.
        record(ready)
        assertEquals(txid, payment(id).txid)
        record(event)
        assertEquals(txid, payment(id).txid)
        assertEquals(10_000L, db.loadChannel("7")!!.backingSats)
    }

    @Test
    fun replacementNeedsTheExactChannelAndBaseFunding() {
        val id = pending()
        record(negotiated)
        val replacement = negotiated.copy(newFundingTxo = OutPoint("12".repeat(32), 3u))
        SpliceEventRecorder.record(
            db,
            replacement,
            channelValue = { _, _ ->
                com.stablechannels.app.services.ChannelValue("unrelated", 10_000)
            },
        ) {
            null
        }
        assertEquals(txid, payment(id).txid)
        val other =
            negotiated.copy(channelId = "other", newFundingTxo = OutPoint("34".repeat(32), 0u))
        SpliceEventRecorder.record(
            db,
            other,
            channelValue = { _, _ ->
                com.stablechannels.app.services.ChannelValue(oldTxid, 10_000)
            },
        ) {
            null
        }
        assertEquals(txid, payment(id).txid)
    }

    @Test
    fun liveFundingRecoversAnOlderWinningCandidateAfterRestart() {
        val id = pending()
        record(negotiated)
        val replacement = negotiated.copy(newFundingTxo = OutPoint("12".repeat(32), 3u))
        SpliceEventRecorder.record(
            db,
            replacement,
            channelValue = { _, _ ->
                com.stablechannels.app.services.ChannelValue(oldTxid, 10_000)
            },
        ) {
            null
        }
        reopen()
        SpliceEventRecorder.recoverReadyEvents(db) { _, _ -> OutPoint(txid, 99u) }
        assertEquals(replacement.newFundingTxo.txid, payment(id).txid)
        SpliceEventRecorder.recoverReadyEvents(db) { u, c ->
            assertEquals("7", u)
            assertEquals(channel, c)
            funding
        }
        assertEquals(txid, payment(id).txid)
        record(replacement)
        assertEquals(txid, payment(id).txid)
    }

    @Test
    fun feeBumpFailurePreservesACandidateWhoseHistoryAssignmentIsBlocked() {
        val id = pending()
        db.recordPayment(null, "onchain", "sent", 1_000_000, status = "pending", txid = txid)
        record(negotiated)
        assertNull(payment(id).txid)
        val state = appState()
        set(state, "pendingSplice", PendingSplice("out", 1_000, "addr", id))
        handle(state, Event.SpliceNegotiationFailed(channel, "7", "peer", null, null))
        assertEquals("pending", payment(id).status)
        assertNotNull(read(state, "pendingSplice"))
    }

    @Test
    fun startupWithAnEmptyNodeSnapshotKeepsANegotiatedSplicePending() {
        val id = pending()
        record(negotiated)
        val state = appState()
        setRunning(state)
        resume(state)
        assertEquals("pending", payment(id).status)
        assertTrue(state.isSpliceInFlight)
    }

    @Test
    fun upgradeReleasesANegotiatedSpliceWhenTheOldFundingWasClosed() {
        recoverAfterMissedClose(spliceConfirmed = false)
    }

    @Test
    fun upgradeCompletesAConfirmedSpliceWhenItsFundingWasLaterClosed() {
        recoverAfterMissedClose(spliceConfirmed = true)
    }

    @Test
    fun upgradeRecoveryDoesNotTreatAReplacementOrAnUnrelatedOutputAsClosure() {
        val previous = OutPoint(oldTxid, 3u)
        val closeTxid = "12".repeat(32)
        MockWebServer().use { server ->
            server.start()
            for ((confirmed, vout, script) in
                listOf(
                    Triple(false, 3, "0014${"a0".repeat(20)}"),
                    Triple(true, 0, "0014${"a0".repeat(20)}"),
                    Triple(true, 3, "0020${"a0".repeat(32)}"),
                )) {
                server.enqueue(
                    MockResponse()
                        .setBody(
                            """{"spent":true,"txid":"$closeTxid","status":{"confirmed":$confirmed}}"""
                        )
                )
                if (confirmed) {
                    server.enqueue(
                        MockResponse()
                            .setBody(
                                """
                            {"txid":"$closeTxid","status":{"confirmed":true},
                             "vin":[{"txid":"$oldTxid","vout":$vout}],
                             "vout":[{"scriptpubkey":"$script"}]}
                            """
                                    .trimIndent()
                            )
                    )
                }
                val checker = SpliceBroadcastChecker(OkHttpClient())
                assertNull(
                    checker.confirmedFundingClose(previous, listOf(server.url("/").toString()))
                )
            }
        }
    }

    private fun recoverAfterMissedClose(spliceConfirmed: Boolean) {
        val previous = OutPoint(oldTxid, 3u)
        record(ready.copy(fundingTxo = previous))
        val id = pending()
        record(negotiated)
        reopen()
        assertEquals(SpliceLockEvidence.WAIT, spliceLockEvidence(db, id, txid) { _, _ -> null })
        val state = appState()
        val node = Mockito.mock(Node::class.java)
        Mockito.`when`(node.listChannels()).thenReturn(emptyList())
        set(state.nodeService, "node", node)
        setRunning(state)
        val spent = if (spliceConfirmed) funding else previous
        val closeTxid = "12".repeat(32)
        MockWebServer().use { server ->
            server.start()
            routeEsploraTo(state, server) { request ->
                when (request.path) {
                    "/tx/$txid/status" ->
                        MockResponse().setBody("""{"confirmed":$spliceConfirmed}""")
                    "/tx/${spent.txid}/outspend/${spent.vout}" ->
                        MockResponse()
                            .setBody(
                                """{"spent":true,"txid":"$closeTxid","status":{"confirmed":true}}"""
                            )
                    "/tx/$closeTxid" ->
                        MockResponse()
                            .setBody(
                                """
                            {"txid":"$closeTxid","status":{"confirmed":true},
                             "vin":[{"txid":"${spent.txid}","vout":${spent.vout}}],
                             "vout":[{"scriptpubkey":"0014${"a0".repeat(20)}"}]}
                            """
                                    .trimIndent()
                            )
                    else -> MockResponse().setResponseCode(404)
                }
            }
            try {
                resume(state)
                runBlocking {
                    withTimeout(5_000) {
                        while (payment(id).status == "pending" || state.isSpliceInFlight) delay(10)
                    }
                }
                assertEquals(if (spliceConfirmed) "completed" else "failed", payment(id).status)
                assertEquals(10.0, db.loadChannel("7")!!.expectedUSD, 0.0)
            } finally {
                runBlocking { (read(state, "spliceConfirmationJob") as? Job)?.cancelAndJoin() }
            }
        }
    }

    private fun appState(): AppState = AppState(context).also { set(it, "databaseService", db) }

    private fun set(target: Any, name: String, value: Any?) =
        target.javaClass.getDeclaredField(name).apply { isAccessible = true }.set(target, value)

    private fun read(target: Any, name: String): Any? =
        target.javaClass.getDeclaredField(name).apply { isAccessible = true }.get(target)

    private fun handle(state: AppState, event: Event) {
        AppState::class
            .java
            .getDeclaredMethod("handleEvent", Event::class.java)
            .apply { isAccessible = true }
            .invoke(state, event)
    }

    private fun tick(state: AppState) {
        AppState::class
            .java
            .getDeclaredMethod("runStabilityCheck")
            .apply { isAccessible = true }
            .invoke(state)
    }

    private fun resume(state: AppState) {
        AppState::class
            .java
            .getDeclaredMethod("resumePendingSpliceConfirmation")
            .apply { isAccessible = true }
            .invoke(state)
    }

    @Suppress("UNCHECKED_CAST")
    private fun setRunning(state: AppState) {
        (read(state.nodeService, "_isRunning") as MutableStateFlow<Boolean>).value = true
    }

    @Suppress("UNCHECKED_CAST")
    private fun setChannel(state: AppState, userChannelId: String) {
        (read(state, "_stableChannel") as MutableStateFlow<StableChannel>).value =
            StableChannel(channelId = channel, userChannelId = userChannelId)
    }

    /** Every esplora URL, including the hard-coded public fallbacks, is answered by the mock. */
    private fun routeEsploraTo(
        state: AppState,
        server: MockWebServer,
        response: (RecordedRequest) -> MockResponse,
    ) {
        server.dispatcher =
            object : Dispatcher() {
                override fun dispatch(request: RecordedRequest): MockResponse = response(request)
            }
        val client =
            OkHttpClient.Builder()
                .addInterceptor { chain ->
                    val url =
                        chain
                            .request()
                            .url
                            .newBuilder()
                            .scheme("http")
                            .host(server.hostName)
                            .port(server.port)
                            .build()
                    chain.proceed(chain.request().newBuilder().url(url).build())
                }
                .build()
        set(state, "httpClient", client)
        set(state, "spliceBroadcastChecker", SpliceBroadcastChecker(client, sleep = {}))
        set(state, "chainUrl", server.url("/").toString())
    }

    private fun expire(id: Long) {
        db.writableDatabase.execSQL(
            "UPDATE payments SET created_at = created_at - 3600 WHERE id = ?",
            arrayOf(id),
        )
    }

    /**
     * Books worth $10 backed by 10,000 sats, with 9,000 sats left in the channel after a 1,000-sat
     * move out.
     */
    @Suppress("UNCHECKED_CAST")
    private fun setBooks(state: AppState) {
        db.saveChannel(channel, "7", 10.0, 10_000, null, 9_000, 100_000.0)
        (read(state, "_stableChannel") as MutableStateFlow<StableChannel>).value =
            StableChannel(
                channelId = channel,
                userChannelId = "7",
                expectedUSD = USD(10.0),
                backingSats = 10_000,
                stableReceiverBTC = Bitcoin(9_000),
                latestPrice = 100_000.0,
            )
        state.priceService.seedPrice(100_000.0)
        (read(state.priceService, "_lastUpdate") as MutableStateFlow<Date>).value = Date()
    }

    private fun generation(state: AppState) = (read(state, "spliceGeneration") as AtomicLong).get()

    private fun completeSplice(state: AppState, rowId: Long): String =
        AppState::class
            .java
            .getDeclaredMethod(
                "completeConfirmedSplice",
                String::class.java,
                Long::class.javaPrimitiveType,
                Long::class.javaObjectType,
            )
            .apply { isAccessible = true }
            .invoke(state, txid, generation(state), rowId)!!
            .toString()

    @Test
    fun anExplicitClosureFinishesAConfirmedMoveWithoutInventingUsableLiquidity() {
        val id = pending()
        record(negotiated)
        val state = appState()
        setBooks(state)
        // Without a running node or a ready receipt, a confirmed tx stays pending.
        assertEquals("DEFERRED", completeSplice(state, id))
        assertEquals("pending", payment(id).status)
        SpliceEventRecorder.recordClosure(db, Event.ChannelClosed(channel, "7", "peer", null))
        // A different channel is now active, with books that would be reduced if completion
        // incorrectly reconciled this old splice against the new channel's receiver balance.
        db.saveChannel("new-channel", "8", 15.0, 15_000, null, 5_000, 100_000.0)
        @Suppress("UNCHECKED_CAST")
        val books = read(state, "_stableChannel") as MutableStateFlow<StableChannel>
        books.value =
            StableChannel(
                channelId = "new-channel",
                userChannelId = "8",
                expectedUSD = USD(15.0),
                backingSats = 15_000,
                stableReceiverBTC = Bitcoin(5_000),
                latestPrice = 100_000.0,
            )
        assertEquals("COMPLETED", completeSplice(state, id))
        assertEquals("completed", payment(id).status)
        // Closing-channel accounting owns these books; splice completion must not clamp them
        // against a stale or empty channel snapshot.
        assertEquals(10.0, db.loadChannel("7")!!.expectedUSD, 0.0)
        assertEquals(15.0, db.loadChannel("8")!!.expectedUSD, 0.0)
        assertEquals(15_000L, db.loadChannel("8")!!.backingSats)
    }

    @Suppress("UNCHECKED_CAST")
    @Test
    fun theEmergencyCloseWaitsForAMoveUntilLdkReportsItsSplice() {
        val state = appState()
        val inFlight = read(state, "_isSpliceInFlight") as MutableStateFlow<Boolean>
        val waits = { funding: String -> state.emergencyCloseWaitsForMove("7", funding) }
        assertFalse(waits(oldTxid))

        // A move starts.
        pending()
        inFlight.value = true
        assertTrue(waits(oldTxid))
        // Its splice is negotiated.
        assertTrue(record(negotiated))
        assertTrue(waits(oldTxid))
        // Its splice confirms, and the app's move flag clears. LDK reports the pre-splice output
        // until the splice locks.
        assertTrue(db.completeSplice(txid))
        inFlight.value = false
        assertFalse(state.isSpliceInFlight)
        assertTrue(waits(oldTxid))
        // The splice locks: LDK reports its output.
        assertFalse(waits(txid))
    }

    @Test
    fun onlyAMoveThatHasNotFailedSpendsLdksFunding() {
        val move = pending()
        assertTrue(db.moveSpends("7", oldTxid))
        assertFalse(db.moveSpends("8", oldTxid))
        // A later splice the app didn't record, such as one the LSP started, moved the funding on.
        assertFalse(db.moveSpends("7", "12".repeat(32)))
        assertTrue(db.failPendingSplice(move))
        assertFalse(db.moveSpends("7", oldTxid))
    }

    @Test
    fun negotiatedEventsSurviveBackgroundHandoffRestartAndReplayForBothDirections() {
        for (type in listOf("splice_out", "splice_in")) {
            val id = pending(type)
            val event = negotiated.copy(newFundingTxo = OutPoint("$txid-$type", 2u))
            // A separate helper represents the background process using the same durable DB.
            DatabaseService(context).use { background ->
                assertTrue(SpliceEventRecorder.record(background, event) { null })
            }
            reopen()
            assertTrue(db.hasPendingSplice())
            assertEquals(event.newFundingTxo.txid, db.getPendingSpliceTxid())
            assertEquals(event.newFundingTxo.txid, payment(id).txid)
            assertTrue(record(event))
            assertTrue(db.completeSplice(event.newFundingTxo.txid))
            assertTrue(record(event))
            assertEquals("completed", payment(id).status)
        }
    }

    @Test
    fun peerOnlyReadyCannotClaimAMoveWaitingForItsNegotiation() {
        val id = pending()
        val peerFunding = OutPoint("peer-only-funding", 0u)
        assertTrue(record(ready.copy(fundingTxo = peerFunding)))
        reopen()
        assertNull(payment(id).txid)

        assertTrue(record(negotiated))
        assertTrue(SpliceEventRecorder.record(db, ready) { OutPoint("wrong-live-snapshot", 0u) })
        reopen()
        assertEquals(txid, payment(id).txid)
        assertEquals(txid, db.getPendingSpliceTxid())
        assertEquals("pending", payment(id).status)
        assertEquals(0, payment(id).confirmations)
        assertEquals(SpliceLockEvidence.LOCKED, spliceLockEvidence(db, id, txid) { _, _ -> null })
    }

    @Test
    fun delayedNegotiationRetainsItsCapturedOperationPastThePreNegotiationTimeout() {
        val id = pending()
        db.writableDatabase.execSQL(
            "UPDATE payments SET created_at = created_at - 3600 WHERE id = ?",
            arrayOf(id),
        )
        assertTrue(record(negotiated))
        reopen()
        assertTrue(db.hasPendingSplice())
        assertEquals(txid, payment(id).txid)
    }

    @Test
    fun journalFailureCannotAcknowledgeOrPartiallyAssignAndRetryWorks() {
        val id = pending()
        db.writableDatabase.execSQL(
            "CREATE TRIGGER refuse_event BEFORE INSERT ON splice_events BEGIN SELECT RAISE(ABORT, 'test'); END"
        )
        assertThrows(SQLiteException::class.java) { record(negotiated) }
        assertNull(payment(id).txid)
        db.writableDatabase.execSQL("DROP TRIGGER refuse_event")
        assertTrue(record(negotiated))
        assertEquals(txid, payment(id).txid)
    }

    @Test
    fun assignmentFailureRollsBackJournalAndRetriesAfterReopen() {
        val id = pending()
        db.writableDatabase.execSQL(
            "CREATE TRIGGER refuse_assignment BEFORE UPDATE OF txid ON payments BEGIN SELECT RAISE(ABORT, 'test'); END"
        )
        assertThrows(SQLiteException::class.java) { record(negotiated) }
        assertEquals(
            0,
            db.readableDatabase.rawQuery("SELECT COUNT(*) FROM splice_events", null).use {
                it.moveToFirst()
                it.getInt(0)
            },
        )
        assertNull(payment(id).txid)
        db.writableDatabase.execSQL("DROP TRIGGER refuse_assignment")
        reopen()
        assertTrue(record(negotiated))
        assertEquals(txid, payment(id).txid)
    }

    @Test
    fun unrelatedChannelAndAmbiguousRowsRemainUnassignedAfterReplayAndNewOperations() {
        val wrong = pending(user = "8", channelId = "other-channel")
        assertTrue(record(negotiated))
        val later = pending()
        assertTrue(record(negotiated))
        assertNull(payment(wrong).txid)
        assertNull(payment(later).txid)
        val another = pending()
        val ambiguous = negotiated.copy(newFundingTxo = OutPoint("ambiguous", 0u))
        assertTrue(record(ambiguous))
        assertTrue(db.failPendingSplice(another))
        reopen()
        assertTrue(record(ambiguous))
        assertNull(payment(later).txid)
    }

    @Test
    fun failedOrCompletedOldEventsCannotClaimANewOperation() {
        val first = pending()
        assertTrue(record(negotiated))
        assertTrue(db.completeSplice(txid))
        val second = pending()
        assertTrue(record(ready))
        assertTrue(record(negotiated))
        assertNull(payment(second).txid)
        assertEquals("completed", payment(first).status)
        assertTrue(db.failPendingSplice(second))
        assertTrue(record(negotiated.copy(newFundingTxo = OutPoint("failed-event", 0u))))
        assertEquals("failed", payment(second).status)
        assertNull(payment(second).txid)
    }

    @Test
    fun initialChannelReadyCannotClaimAPendingSplice() {
        val id = pending()
        assertTrue(record(ready.copy(fundingTxo = OutPoint(oldTxid, 0u))))
        assertNull(payment(id).txid)
        assertTrue(record(negotiated))
        assertEquals(txid, payment(id).txid)
    }

    @Test
    fun legacyReadyWithoutFundingIsSavedThenResolvedAgainstTheSameChannel() {
        val id = pending()
        assertTrue(record(negotiated))
        assertTrue(record(ready.copy(fundingTxo = null)))
        reopen()
        assertEquals(SpliceLockEvidence.WAIT, spliceLockEvidence(db, id, txid) { _, _ -> null })
        SpliceEventRecorder.recoverReadyEvents(db) { user, chan ->
            assertEquals("7", user)
            assertEquals(channel, chan)
            funding
        }
        assertEquals(SpliceLockEvidence.LOCKED, spliceLockEvidence(db, id, txid) { _, _ -> null })
    }

    @Test
    fun backgroundAcknowledgesBothSpliceEventsOnlyAfterTheDatabaseCommit() {
        val id = pending()
        val background = Robolectric.buildService(StabilityProcessingService::class.java).get()
        for (event in listOf(negotiated, ready)) {
            var acknowledgements = 0
            background.persistSpliceEvent(event, { null }) {
                // A separate connection must see committed history before LDK loses the event.
                DatabaseService(context).use { reader ->
                    assertEquals(id, reader.getSplice(txid)?.id)
                }
                acknowledgements++
            }
            assertEquals(1, acknowledgements)
        }
    }

    @Test
    fun backgroundDatabaseFailureLeavesTheEventUnacknowledgedAndRetryable() {
        pending()
        val background = Robolectric.buildService(StabilityProcessingService::class.java).get()
        var acknowledgements = 0
        db.writableDatabase.execSQL(
            "CREATE TRIGGER refuse_background_event BEFORE INSERT ON splice_events BEGIN SELECT RAISE(ABORT, 'test'); END"
        )
        for (event in listOf(negotiated, ready)) {
            assertThrows(Exception::class.java) {
                background.persistSpliceEvent(event, { null }) { acknowledgements++ }
            }
        }
        assertEquals(0, acknowledgements)
        db.writableDatabase.execSQL("DROP TRIGGER refuse_background_event")
        background.persistSpliceEvent(negotiated, { null }) { acknowledgements++ }
        assertEquals(1, acknowledgements)
    }

    @Test
    fun foregroundResumeReconstructsTheExactOperationAndDuplicateResumeKeepsItsMonitor() {
        val id = pending()
        record(negotiated)
        reopen()
        val state = AppState(context)
        AppState::class
            .java
            .getDeclaredField("databaseService")
            .apply { isAccessible = true }
            .set(state, db)
        val server = MockWebServer()
        server.start()
        routeEsploraTo(state, server) { MockResponse().setBody("{\"confirmed\":false}") }
        val resume =
            AppState::class.java.getDeclaredMethod("resumePendingSpliceConfirmation").apply {
                isAccessible = true
            }
        fun field(name: String): Any? =
            AppState::class.java.getDeclaredField(name).apply { isAccessible = true }.get(state)
        var job: Job? = null
        try {
            resume.invoke(state)
            job = field("spliceConfirmationJob") as Job
            assertNotNull(server.takeRequest(5, TimeUnit.SECONDS))
            val restored = field("pendingSplice") as PendingSplice
            assertEquals(id, restored.paymentRowId)
            assertEquals(1_000L, restored.amountSats)
            assertEquals(txid, field("spliceTxid"))
            val generation = (field("spliceGeneration") as AtomicLong).get()
            resume.invoke(state)
            assertSame(job, field("spliceConfirmationJob"))
            assertEquals(generation, (field("spliceGeneration") as AtomicLong).get())
            assertEquals("pending", payment(id).status)
        } finally {
            runBlocking { job?.cancelAndJoin() }
            server.shutdown()
        }
    }

    @Test
    fun legacyReadyForOriginalFundingDoesNotPreventAnAbandonedOperationTimingOut() {
        val id = pending()
        record(ready.copy(fundingTxo = null))
        SpliceEventRecorder.recoverReadyEvents(db) { _, _ -> OutPoint(oldTxid, 0u) }
        assertNull(payment(id).txid)
        db.writableDatabase.execSQL(
            "UPDATE payments SET created_at = created_at - 3600 WHERE id = ?",
            arrayOf(id),
        )
        assertFalse(db.hasPendingSplice())
        assertEquals("failed", payment(id).status)
    }

    @Test
    fun databaseUpgradeAndLegacyNegotiationKeepExistingHistoryAndBooks() {
        val id = db.recordPayment(null, "splice_out", "sent", 1_000_000, status = "pending")
        db.writableDatabase.execSQL("DROP TABLE splice_events")
        db.writableDatabase.execSQL("DROP TABLE splice_operations")
        reopen()
        record(negotiated)
        assertEquals(txid, payment(id).txid)
        assertEquals(10.0, db.loadChannel("7")!!.expectedUSD, 0.0)
    }

    @Test
    fun legacyReadyReplayCannotRecaptureANewerOperationFromALiveSnapshot() {
        pending()
        assertTrue(record(negotiated))
        val legacy = ready.copy(fundingTxo = null)
        assertTrue(SpliceEventRecorder.record(db, legacy) { funding })
        assertTrue(db.completeSplice(txid))
        val later = pending()
        reopen()
        assertTrue(SpliceEventRecorder.record(db, legacy) { OutPoint("new-live-funding", 0u) })
        assertNull(payment(later).txid)
    }

    @Test
    fun negotiationForTheExistingFundingCannotClaimANewSplice() {
        val id = pending()
        record(negotiated.copy(newFundingTxo = OutPoint(oldTxid, 0u)))
        assertNull(payment(id).txid)
        record(negotiated)
        assertEquals(txid, payment(id).txid)
    }

    @Test
    fun restartKeepsNewSplicesBlockedWhileTheTransactionIdIsStillUnknown() {
        val id = pending()
        reopen()
        val state = AppState(context)
        AppState::class
            .java
            .getDeclaredField("databaseService")
            .apply { isAccessible = true }
            .set(state, db)
        AppState::class
            .java
            .getDeclaredMethod("resumePendingSpliceConfirmation")
            .apply { isAccessible = true }
            .invoke(state)
        assertTrue(state.isSpliceInFlight)
        assertNull(payment(id).txid)
        assertEquals("pending", payment(id).status)
    }

    @Test
    fun newChannelWithNoSpliceDoesNotCreateOrCompleteAPayment() {
        assertTrue(record(ready))
        reopen()
        assertFalse(db.hasPendingSplice())
        assertTrue(db.getRecentPayments().isEmpty())
    }

    @Test
    fun duplicateTxidRowsAreNeverAmbiguouslyCompleted() {
        repeat(2) {
            db.recordPayment(null, "splice_out", "sent", 1_000_000, status = "pending", txid = txid)
        }
        assertFalse(db.hasPendingSpliceFor(txid))
        assertFalse(db.completeSplice(txid))
        assertTrue(db.getRecentPayments().all { it.status == "pending" })
    }

    @Test
    fun operationIdentityFailureRollsBackThePaymentToo() {
        db.writableDatabase.execSQL(
            "CREATE TRIGGER refuse_operation BEFORE INSERT ON splice_operations BEGIN SELECT RAISE(ABORT, 'test'); END"
        )
        assertThrows(SQLiteException::class.java) { pending() }
        assertTrue(db.getRecentPayments().isEmpty())
    }

    @Test
    fun aFirstChannelReadyCreatesTheChannelRowAndLaterOnesPreserveBacking() {
        val state = appState()
        setChannel(state, "9")
        val firstReady = Event.ChannelReady(channel, "9", "peer", OutPoint(oldTxid, 0u))
        handle(state, firstReady)
        assertEquals(0L, db.loadChannel("9")!!.backingSats)
        // A stability credit committed by the background process must survive the next metadata
        // save.
        db.saveChannel(channel, "9", 5.0, 5_000, null)
        handle(state, firstReady)
        assertEquals(5_000L, db.loadChannel("9")!!.backingSats)
    }

    @Test
    fun insideThePushWindowAFailureWithNoMoveOfTheAppsOwnLeavesALeftoverOperationAlone() {
        val id = pending()
        val state = appState()
        setChannel(state, "7")
        resume(state)
        assertTrue("the leftover still blocks a new Move", state.isSpliceInFlight)
        // The LSP's splice failed; the app is negotiating nothing of its own.
        LspSpliceExpectation.note(context)
        handle(state, Event.SpliceNegotiationFailed(channel, "7", "peer", null, null))
        assertEquals("pending", payment(id).status)
        assertTrue(db.hasPendingSplice())
        // The leftover expires on its own, as before.
        expire(id)
        assertFalse(db.hasPendingSplice())
    }

    @Test
    fun afterARelaunchOutsideThePushWindowAFailureFailsTheLeftoverAsBefore() {
        val id = pending()
        val state = appState()
        setChannel(state, "7")
        resume(state)
        assertTrue(state.isSpliceInFlight)
        handle(state, Event.SpliceNegotiationFailed(channel, "7", "peer", null, null))
        assertEquals("failed", payment(id).status)
        assertFalse(state.isSpliceInFlight)
    }

    @Test
    fun outsideThePushWindowAFailureLeavesAMoveAnLspSpliceNamedForADay() {
        val id = pending()
        assertTrue(SpliceEventRecorder.record(db, negotiated, lspSplice = true) { null })
        val named =
            db.readableDatabase
                .rawQuery("SELECT move_row_id FROM lsp_splices WHERE txid = ?", arrayOf(txid))
                .use { if (it.moveToFirst()) it.getLong(0) else null }
        assertEquals(id, named)
        val state = appState()
        setChannel(state, "7")
        resume(state)
        assertTrue(state.isSpliceInFlight)
        handle(state, Event.SpliceNegotiationFailed(channel, "7", "peer", null, null))
        assertEquals("pending", payment(id).status)
        assertTrue("the Move still waits on the LSP's splice", state.isSpliceInFlight)
        // A day after the LSP splice named it, the Move is no longer held.
        db.writableDatabase.execSQL(
            "UPDATE lsp_splices SET created_at = created_at - ?",
            arrayOf(SpliceEventRecorder.LSP_SPLICE_PENDING_MAX_AGE_SECS + 60),
        )
        handle(state, Event.SpliceNegotiationFailed(channel, "7", "peer", null, null))
        assertEquals("failed", payment(id).status)
        assertFalse(state.isSpliceInFlight)
    }

    @Test
    fun aSpliceIsTakenForTheLspsWhileItsPushIsHandledOrInsideItsWindowAndNeverWithAMoveInFlight() {
        assertFalse(LspSpliceExpectation.expectsLspSplice(context))
        assertTrue(LspSpliceExpectation.expectsLspSplice(context, handlingSplicePush = true))
        assertFalse(
            LspSpliceExpectation.expectsLspSplice(
                context,
                handlingSplicePush = true,
                moveInFlight = true,
            )
        )
        LspSpliceExpectation.note(context)
        assertTrue(LspSpliceExpectation.expectsLspSplice(context))
        assertFalse(LspSpliceExpectation.expectsLspSplice(context, moveInFlight = true))
    }

    @Test
    fun theAppsOwnPreNegotiationFailureStillFailsItsRow() {
        val id = pending()
        val state = appState()
        setChannel(state, "7")
        set(state, "pendingSplice", PendingSplice("out", 1_000, "addr", id))
        handle(state, Event.SpliceNegotiationFailed(channel, "7", "peer", null, null))
        assertEquals("failed", payment(id).status)
        assertNull(read(state, "pendingSplice"))
        assertFalse(state.isSpliceInFlight)
    }

    @Test
    fun theLspsSpliceIsRecordedByTheForegroundOutsideTheUsersHistory() {
        val state = appState()
        setChannel(state, "7")
        handle(state, negotiated)
        assertEquals("negotiated", db.getLspSplice(txid)!!.status)
        assertTrue(db.getRecentPayments(100).isEmpty())
        assertFalse(db.hasPendingSplice())
        handle(state, ready)
        assertEquals("locked", db.getLspSplice(txid)!!.status)
        assertTrue(db.getRecentPayments(100).isEmpty())
    }

    @Test
    fun insideThePushWindowALeftoverMoveIsNotGivenTheLspsTransactionButAMoveInFlightKeepsItsOwn() {
        val id = pending()
        val state = appState()
        setChannel(state, "7")
        LspSpliceExpectation.note(context)
        handle(state, negotiated)
        assertNull(payment(id).txid)
        assertEquals("negotiated", db.getLspSplice(txid)!!.status)
        // Nor at its lock, whose recovery binds a lone negotiation to a Move still waiting.
        handle(state, ready)
        assertEquals("locked", db.getLspSplice(txid)!!.status)
        assertNull(payment(id).txid)
        assertEquals("pending", payment(id).status)
        // A Move this process is negotiating takes the next negotiation as its own.
        set(state, "pendingSplice", PendingSplice("out", 1_000, "addr", id))
        val own = OutPoint("12".repeat(32), 0u)
        handle(state, negotiated.copy(newFundingTxo = own))
        assertEquals(own.txid, payment(id).txid)
        assertNull(db.getLspSplice(own.txid))
    }

    @Test
    fun aFailedFeeBumpAfterRestartPreservesTheOriginalEvenIfEsploraHasNotSeenIt() {
        val id = pending()
        record(negotiated)
        reopen()
        val state = appState()
        val server = MockWebServer().also { it.start() }
        try {
            routeEsploraTo(state, server) { MockResponse().setResponseCode(404) }
            handle(state, Event.SpliceNegotiationFailed(channel, "7", "peer", null, null))
            assertEquals("pending", payment(id).status)
            assertFalse(state.isSpliceInFlight)
            assertTrue(db.hasPendingSplice())
            assertEquals(0, server.requestCount)
        } finally {
            server.shutdown()
        }
    }

    @Test
    fun aStaleFailureReplayForABroadcastTransactionKeepsTheOperationPending() {
        val id = pending()
        record(negotiated)
        reopen()
        val state = appState()
        val server = MockWebServer().also { it.start() }
        try {
            routeEsploraTo(state, server) { MockResponse().setBody("{\"confirmed\":false}") }
            handle(state, Event.SpliceNegotiationFailed(channel, "7", "peer", null, null))
            assertEquals("pending", payment(id).status)
            assertTrue(db.hasPendingSplice())
        } finally {
            server.shutdown()
        }
    }

    @Test
    fun closingTheChannelFailsItsMoveEsploraNeverSaw() {
        val id = pending()
        record(negotiated)
        val state = appState()
        setChannel(state, "7")
        val server = MockWebServer().also { it.start() }
        try {
            routeEsploraTo(state, server) { MockResponse().setResponseCode(404) }
            resume(state)
            assertTrue(state.isSpliceInFlight)
            handle(state, Event.ChannelClosed(channel, "7", "peer", null))
            assertEquals("failed", payment(id).status)
            assertFalse(state.isSpliceInFlight)
        } finally {
            server.shutdown()
        }
    }

    @Test
    fun closingTheChannelKeepsAMoveEsploraHas() {
        val id = pending()
        record(negotiated)
        val state = appState()
        setChannel(state, "7")
        val server = MockWebServer().also { it.start() }
        try {
            routeEsploraTo(state, server) { MockResponse().setBody("0200") }
            resume(state)
            handle(state, Event.ChannelClosed(channel, "7", "peer", null))
            assertEquals("pending", payment(id).status)
            assertTrue(state.isSpliceInFlight)
        } finally {
            server.shutdown()
        }
    }

    @Test
    fun aMovePendingAtStartupWithAnExplicitClosureIsFailedWhenEsploraNeverSawIt() {
        val id = pending()
        record(negotiated)
        SpliceEventRecorder.recordClosure(db, Event.ChannelClosed(channel, "7", "peer", null))
        val state = appState()
        setRunning(state)
        val server = MockWebServer().also { it.start() }
        try {
            routeEsploraTo(state, server) { MockResponse().setResponseCode(404) }
            resume(state)
            // The check runs off the calling thread.
            val deadline = System.currentTimeMillis() + 5_000
            while (state.isSpliceInFlight && System.currentTimeMillis() < deadline) {
                Thread.sleep(20)
            }
            assertFalse(state.isSpliceInFlight)
            assertEquals("failed", payment(id).status)
        } finally {
            server.shutdown()
        }
    }

    @Test
    fun anExpiredPreNegotiationOperationReleasesTheRestartLockForTheNextMove() {
        val id = pending()
        val state = appState()
        setChannel(state, "7")
        resume(state)
        assertTrue(state.isSpliceInFlight)
        assertThrows(IllegalStateException::class.java) {
            state.beginSpliceOut(1_000, "addr", 100_000.0)
        }
        expire(id)
        state.beginSpliceOut(1_000, "addr", 100_000.0)
        assertEquals("failed", payment(id).status)
        assertTrue(state.isSpliceInFlight)
        assertEquals(2, db.getRecentPayments(100).size)
    }

    @Test
    fun resumeReleasesALockWhoseOperationExpiredWhileTheAppRan() {
        val id = pending()
        val state = appState()
        resume(state)
        assertTrue(state.isSpliceInFlight)
        expire(id)
        resume(state)
        assertFalse(state.isSpliceInFlight)
        assertEquals("failed", payment(id).status)
    }

    @Test
    fun backgroundLeavesASpliceFailureForTheForegroundOnlyWhileAnOperationIsPending() {
        val background = Robolectric.buildService(StabilityProcessingService::class.java).get()
        var acknowledgements = 0
        background.deferSpliceFailure { acknowledgements++ }
        assertEquals(1, acknowledgements)
        pending()
        assertThrows(Exception::class.java) { background.deferSpliceFailure { acknowledgements++ } }
        assertEquals(1, acknowledgements)
    }

    @Test
    fun anUnresolvedLegacyReadyDoesNotExemptAnAbandonedOperationFromTheTimeout() {
        val id = pending()
        assertTrue(record(ready.copy(fundingTxo = null)))
        SpliceEventRecorder.recoverReadyEvents(db) { _, _ -> null }
        expire(id)
        assertFalse(db.hasPendingSplice())
        assertEquals("failed", payment(id).status)
    }

    @Test
    fun aNegotiatedTxidTheAssignmentRefusesCannotExemptTheOperationFromTheTimeout() {
        val id = pending()
        // A row the assignment never reclaims already carries the negotiated txid.
        db.recordPayment(null, "onchain", "sent", 1_000_000, txid = txid)
        assertTrue(record(negotiated))
        assertNull(payment(id).txid)
        expire(id)
        assertFalse(db.hasPendingSplice())
        assertEquals("failed", payment(id).status)
    }

    @Test
    fun theStabilityTickReleasesALockWhoseOperationExpiredWithoutAnyUserAction() {
        val id = pending()
        val state = appState()
        setChannel(state, "7")
        resume(state)
        assertTrue(state.isSpliceInFlight)
        expire(id)
        // A claimed send makes the tick bail out right after the release, so the release must come
        // first.
        assertTrue(db.claimPendingSend(1_000_000, 100_000.0, "ab".repeat(32)))
        tick(state)
        assertFalse(state.isSpliceInFlight)
        assertEquals("failed", payment(id).status)
    }

    @Test
    fun aFailingStaleLockCheckOnTheTickNeitherCrashesNorReleasesTheLock() {
        val id = pending()
        val state = appState()
        setChannel(state, "7")
        resume(state)
        expire(id)
        db.writableDatabase.execSQL(
            "CREATE TRIGGER refuse_expiry BEFORE UPDATE OF status ON payments BEGIN SELECT RAISE(ABORT, 'test'); END"
        )
        tick(state)
        assertTrue(state.isSpliceInFlight)
        assertEquals("pending", payment(id).status)
        db.writableDatabase.execSQL("DROP TRIGGER refuse_expiry")
        tick(state)
        assertFalse(state.isSpliceInFlight)
        assertEquals("failed", payment(id).status)
    }

    @Test
    fun aMoveOutCompletesEndToEndFromBeginThroughNegotiationAndConfirmation() {
        val state = appState()
        setBooks(state)
        val server = MockWebServer().also { it.start() }
        var job: Job? = null
        try {
            routeEsploraTo(state, server) { MockResponse().setBody("{\"confirmed\":false}") }
            state.beginSpliceOut(1_000, "addr", 100_000.0)
            val rowId = (read(state, "pendingSplice") as PendingSplice).paymentRowId
            handle(state, negotiated)
            job = read(state, "spliceConfirmationJob") as Job
            assertNotNull(server.takeRequest(5, TimeUnit.SECONDS))
            assertEquals(txid, payment(rowId).txid)
            assertEquals(txid, read(state, "spliceTxid"))
            // The monitor cannot sync a wallet here, so confirm through the same completion step it
            // runs.
            runBlocking { job.cancelAndJoin() }
            val complete =
                AppState::class
                    .java
                    .getDeclaredMethod(
                        "completeConfirmedSplice",
                        String::class.java,
                        Long::class.javaPrimitiveType,
                        Long::class.javaObjectType,
                    )
                    .apply { isAccessible = true }
            // A confirmed transaction can still be waiting for the counterparty's splice_locked.
            val live = Mockito.mock(ChannelDetails::class.java)
            Mockito.`when`(live.userChannelId).thenReturn("7")
            Mockito.`when`(live.channelId).thenReturn(channel)
            Mockito.`when`(live.fundingTxo).thenReturn(OutPoint(oldTxid, 0u))
            Mockito.`when`(live.isChannelReady).thenReturn(true)
            Mockito.`when`(live.outboundCapacityMsat).thenReturn(9_000_000UL)
            Mockito.`when`(live.channelValueSats).thenReturn(10_000UL)
            val node = Mockito.mock(Node::class.java)
            Mockito.`when`(node.listChannels()).thenReturn(listOf(live))
            set(state.nodeService, "node", node)
            assertEquals(
                "DEFERRED",
                complete.invoke(state, txid, generation(state), rowId)!!.toString(),
            )
            assertEquals("pending", payment(rowId).status)
            assertTrue(state.isSpliceInFlight)
            // Neither a missing node nor an empty live channel list is a closure receipt.
            Mockito.`when`(node.listChannels()).thenReturn(emptyList())
            assertEquals(
                "DEFERRED",
                complete.invoke(state, txid, generation(state), rowId)!!.toString(),
            )
            Mockito.`when`(node.listChannels()).thenReturn(listOf(live))
            Mockito.`when`(live.fundingTxo).thenReturn(funding)
            val completion = complete.invoke(state, txid, generation(state), rowId)!!.toString()
            assertEquals("COMPLETED", completion)
            assertEquals("completed", payment(rowId).status)
            assertEquals(txid, payment(rowId).txid)
            assertFalse(state.isSpliceInFlight)
            assertNull(read(state, "pendingSplice"))
            assertEquals("Move confirmed", state.statusMessage.value)
            assertEquals(9.0, db.loadChannel("7")!!.expectedUSD, 0.0)
        } finally {
            runBlocking { job?.cancelAndJoin() }
            server.shutdown()
        }
    }

    @Test
    fun aMoveOutOfAnotherChannelIsTrackedOnTheChannelItSplices() {
        val other = "12".repeat(32)
        val state = appState()
        setChannel(state, "7")
        val server = MockWebServer().also { it.start() }
        var job: Job? = null
        try {
            routeEsploraTo(state, server) { MockResponse().setBody("{\"confirmed\":false}") }
            state.beginSpliceOut(1_000, "addr", 100_000.0, userChannelId = "8", channelId = other)
            val rowId = (read(state, "pendingSplice") as PendingSplice).paymentRowId
            handle(state, Event.SpliceNegotiated(other, "8", "peer", funding))
            job = read(state, "spliceConfirmationJob") as? Job
            assertEquals(txid, payment(rowId).txid)
        } finally {
            runBlocking { job?.cancelAndJoin() }
            server.shutdown()
        }
    }

    @Test
    fun aReplayedNegotiationKeepsTheLiveOperationsMonitorAndGeneration() {
        val state = appState()
        setChannel(state, "7")
        val server = MockWebServer().also { it.start() }
        var job: Job? = null
        try {
            routeEsploraTo(state, server) { MockResponse().setBody("{\"confirmed\":false}") }
            state.beginSpliceOut(1_000, "addr", 100_000.0)
            val rowId = (read(state, "pendingSplice") as PendingSplice).paymentRowId
            handle(state, negotiated)
            job = read(state, "spliceConfirmationJob") as Job
            assertNotNull(server.takeRequest(5, TimeUnit.SECONDS))
            val generation = generation(state)
            handle(state, negotiated)
            assertSame(job, read(state, "spliceConfirmationJob"))
            assertEquals(generation, generation(state))
            assertEquals(rowId, (read(state, "pendingSplice") as PendingSplice).paymentRowId)
            assertEquals(txid, read(state, "spliceTxid"))
            assertTrue(state.isSpliceInFlight)
        } finally {
            runBlocking { job?.cancelAndJoin() }
            server.shutdown()
        }
    }

    @Test
    fun backgroundingKeepsTheNodeAliveOnlyWhileASpliceIsStillNegotiating() {
        val state = appState()
        setChannel(state, "7")
        val app = RuntimeEnvironment.getApplication()
        fun keepAliveReason(): String? {
            state.stopNodeForBackground()
            val started = shadowOf(app).nextStartedService
            (read(state, "backgroundStopJob") as? Job)?.cancel()
            if (started?.component?.className != LdkBackgroundService::class.java.name) return null
            return started.getStringExtra(LdkBackgroundService.EXTRA_REASON)
        }
        assertNull(keepAliveReason())
        state.beginSpliceOut(1_000, "addr", 100_000.0)
        assertEquals(LdkBackgroundService.REASON_SPLICE, keepAliveReason())
        // Alongside a payment wait the move still wins: it is the hold that dies with the node.
        state.isWaitingForPayment = true
        assertEquals(LdkBackgroundService.REASON_SPLICE, keepAliveReason())
        state.isWaitingForPayment = false
        // Once the transaction is negotiated, confirmation survives a node stop; nothing to hold.
        state.spliceTxid = txid
        assertNull(keepAliveReason())
        state.spliceTxid = null
        state.cancelPendingSpliceStart()
        assertNull(keepAliveReason())
        // A lock restored after a restart guards a negotiation that died with the old process.
        pending()
        resume(state)
        assertTrue(state.isSpliceInFlight)
        assertNull(keepAliveReason())
        // A payment wait still keeps its own notification text.
        state.isWaitingForPayment = true
        assertEquals(LdkBackgroundService.REASON_PAYMENT, keepAliveReason())
    }

    @Test
    fun theKeepAliveNotificationNamesTheSpliceWhenThatIsWhatHoldsTheNode() {
        val app = RuntimeEnvironment.getApplication()
        fun notificationText(reason: String?): String {
            val intent = Intent(app, LdkBackgroundService::class.java)
            if (reason != null) intent.putExtra(LdkBackgroundService.EXTRA_REASON, reason)
            val controller =
                Robolectric.buildService(LdkBackgroundService::class.java, intent)
                    .create()
                    .startCommand(0, 1)
            val notification = shadowOf(controller.get()).lastForegroundNotification
            return notification.extras.getCharSequence(Notification.EXTRA_TEXT).toString()
        }
        assertEquals(
            "Stable Channels is completing your onchain move...",
            notificationText(LdkBackgroundService.REASON_SPLICE),
        )
        assertEquals(
            "Stable Channels is waiting for your payment to complete...",
            notificationText(LdkBackgroundService.REASON_PAYMENT),
        )
        assertEquals(
            "Stable Channels is waiting for your payment to complete...",
            notificationText(null),
        )
    }
}
