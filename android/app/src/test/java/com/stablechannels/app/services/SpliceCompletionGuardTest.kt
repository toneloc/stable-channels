package com.stablechannels.app.services

import android.database.sqlite.SQLiteDatabase
import com.stablechannels.app.util.Constants
import java.io.File
import org.junit.After
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.lightningdevkit.ldknode.Event
import org.lightningdevkit.ldknode.OutPoint
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class SpliceCompletionGuardTest {
    private lateinit var db: DatabaseService
    private lateinit var dbFile: File
    private val channel = "ab".repeat(32)
    private val txid = "cd".repeat(32)
    private val previous = "ef".repeat(32)
    private val funding = OutPoint(txid, 2u)
    private var row = 0L

    @Before
    fun setUp() {
        val context = RuntimeEnvironment.getApplication()
        dbFile = File(Constants.userDataDir(context), "stablechannels.db")
        SQLiteDatabase.deleteDatabase(dbFile)
        db = DatabaseService(context)
        row = db.recordPendingSplice("splice_in", 1_000_000, 1.0, 100_000.0, "7", channel, previous)
        SpliceEventRecorder.record(db, Event.SpliceNegotiated(channel, "7", "peer", funding)) {
            null
        }
        db.writableDatabase.execSQL(
            "UPDATE payments SET confirmations = 1 WHERE id = ?",
            arrayOf(row),
        )
    }

    @After
    fun tearDown() {
        db.close()
        SQLiteDatabase.deleteDatabase(dbFile)
    }

    private fun evidence(live: OutPoint?) =
        spliceLockEvidence(db, row, txid) { user, id ->
            assertEquals("7", user)
            assertEquals(channel, id)
            live
        }

    private fun reopen() {
        db.close()
        db = DatabaseService(RuntimeEnvironment.getApplication())
    }

    @Test
    fun oneConfirmationAndTheOldFundingStillWaitAfterRestart() {
        assertEquals(SpliceLockEvidence.WAIT, evidence(OutPoint(previous, 0u)))
        reopen()
        assertEquals(SpliceLockEvidence.WAIT, evidence(OutPoint(previous, 0u)))
        assertEquals("pending", db.getSplice(txid)!!.status)
    }

    @Test
    fun onlyTheExactNegotiatedLiveOutpointProvesTheLock() {
        assertEquals(SpliceLockEvidence.WAIT, evidence(OutPoint(txid, 1u)))
        assertEquals(SpliceLockEvidence.LOCKED, evidence(funding))
    }

    @Test
    fun aMissingChannelSnapshotNeverProvesClosure() {
        assertEquals(SpliceLockEvidence.WAIT, evidence(null))
    }

    @Test
    fun aDurableReadyReceiptSurvivesRestartWithoutGuessingFromDepth() {
        SpliceEventRecorder.record(db, Event.ChannelReady(channel, "7", "peer", funding)) { null }
        reopen()
        assertEquals(SpliceLockEvidence.LOCKED, evidence(null))
    }

    @Test
    fun aLegacyPaymentWithNoOperationAcceptsItsExactReadyReceipt() {
        db.writableDatabase.delete(
            "splice_operations",
            "payment_row_id = ?",
            arrayOf(row.toString()),
        )
        assertEquals(SpliceLockEvidence.WAIT, evidence(funding))
        SpliceEventRecorder.record(db, Event.ChannelReady(channel, "7", "peer", funding)) { null }
        reopen()
        assertEquals(SpliceLockEvidence.LOCKED, evidence(null))
        assertEquals(
            SpliceLockEvidence.WAIT,
            spliceLockEvidence(db, row, previous) { _, _ -> null },
        )
    }

    @Test
    fun closureEvidenceIsSpecificToTheChannelAndSurvivesRestart() {
        SpliceEventRecorder.recordClosure(db, Event.ChannelClosed("other", "8", "peer", null))
        assertEquals(SpliceLockEvidence.WAIT, evidence(null))
        SpliceEventRecorder.recordClosure(db, Event.ChannelClosed(channel, "7", "peer", null))
        reopen()
        assertEquals(SpliceLockEvidence.CLOSED, evidence(null))
    }

    @Test
    fun aClosureRecordedByAnOlderBuildStillAllowsRecovery() {
        db.recordPayment(channel, "channel_close", "received", 1_000_000, status = "completed")
        assertEquals(SpliceLockEvidence.CLOSED, evidence(null))
    }

    @Test
    fun anUnreadableStoreDoesNotBecomeClosureEvidence() {
        db.writableDatabase.execSQL("DROP TABLE splice_events")
        assertThrows(Exception::class.java) { evidence(null) }
    }
}
