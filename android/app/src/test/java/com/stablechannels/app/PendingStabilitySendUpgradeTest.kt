package com.stablechannels.app

import android.database.sqlite.SQLiteDatabase
import com.stablechannels.app.services.DatabaseService
import com.stablechannels.app.util.Constants
import java.io.File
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

/** A database from an older build gets the planned id column when it is opened. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class PendingStabilitySendUpgradeTest {
    private lateinit var dbFile: File

    @Before
    fun setUp() {
        dbFile =
            File(Constants.userDataDir(RuntimeEnvironment.getApplication()), "stablechannels.db")
        SQLiteDatabase.deleteDatabase(dbFile)
    }

    @After
    fun tearDown() {
        SQLiteDatabase.deleteDatabase(dbFile)
    }

    @Test
    fun anOlderMarkerTableGetsThePlannedIdColumnAndKeepsItsRow() {
        val context = RuntimeEnvironment.getApplication()
        DatabaseService(context).use { db ->
            db.writableDatabase.execSQL("DROP TABLE pending_stability_send")
            db.writableDatabase.execSQL(
                """
                CREATE TABLE pending_stability_send (
                    id INTEGER PRIMARY KEY CHECK (id = 1),
                    payment_id TEXT NOT NULL,
                    amount_msat INTEGER NOT NULL,
                    price REAL NOT NULL,
                    created_at INTEGER NOT NULL
                )
                """
            )
            db.writableDatabase.execSQL(
                "INSERT INTO pending_stability_send VALUES (1, '', 5000000, 100000.0, 1000)"
            )
        }

        DatabaseService(context).use { db ->
            val older = db.loadPendingSend()!!
            assertEquals(5_000_000L, older.amountMsat)
            assertNull(older.plannedPaymentId)

            db.clearPendingSend()
            assertTrue(db.claimPendingSend(5_000_000L, 100_000.0, "ab".repeat(32)))
            assertEquals("ab".repeat(32), db.loadPendingSend()!!.plannedPaymentId)
        }
    }
}
