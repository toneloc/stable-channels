package com.stablechannels.app

import android.content.Context
import android.database.sqlite.SQLiteDatabase
import com.stablechannels.app.services.DatabaseService
import com.stablechannels.app.services.PendingOnboardingSwap
import com.stablechannels.app.util.Constants
import java.io.File
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class OnboardingSwapDatabaseServiceTest {
    private lateinit var context: Context
    private lateinit var dbFile: File

    private val swap =
        PendingOnboardingSwap(
            paymentHash = "ab".repeat(32),
            bolt11 = "lnbc300u1ptest",
            payInAsset = "USDT_TRON",
            amountSats = 30_000,
            createdAt = 1_800_000_000,
            lastState = null,
        )

    @Before
    fun setUp() {
        context = RuntimeEnvironment.getApplication()
        dbFile = File(Constants.userDataDir(context), "stablechannels.db")
        deleteDatabaseFiles()
    }

    @After
    fun tearDown() {
        deleteDatabaseFiles()
    }

    private fun deleteDatabaseFiles() {
        listOf(dbFile, File("${dbFile.path}-wal"), File("${dbFile.path}-shm")).forEach {
            if (it.exists()) it.delete()
        }
    }

    @Test
    fun saveLoadUpdateAndClear() {
        val db = DatabaseService(context)
        try {
            assertNull(db.loadPendingOnboardingSwap())
            db.savePendingOnboardingSwap(swap)
            assertEquals(swap, db.loadPendingOnboardingSwap())

            db.updatePendingOnboardingSwapState(swap.paymentHash, "confirming")
            assertEquals("confirming", db.loadPendingOnboardingSwap()?.lastState)

            db.clearPendingOnboardingSwap(swap.paymentHash)
            assertNull(db.loadPendingOnboardingSwap())
        } finally {
            db.close()
        }
    }

    @Test
    fun forgettingASwapReleasesTheBackgroundKeepAlive() {
        val db = DatabaseService(context)
        try {
            val appState = AppState(context)
            // databaseService has a private setter; the app sets it once the wallet opens.
            AppState::class.java.getDeclaredField("databaseService").apply {
                isAccessible = true
                set(appState, db)
            }
            db.savePendingOnboardingSwap(swap)
            // As after startOnboardingSwap: the node is kept up while the user sends the deposit.
            appState.isWaitingForPayment = true

            appState.forgetOnboardingSwap(swap.paymentHash)

            assertFalse(appState.isWaitingForPayment)
            assertNull(db.loadPendingOnboardingSwap())
            assertNull(appState.onboardingSwap.value)
        } finally {
            db.close()
        }
    }

    @Test
    fun upgradeFromVersion4CreatesThePendingSwapTable() {
        // Build a real current database, then turn it back into a version-4 one: drop the new
        // table and lower user_version, exactly what an installed 0.9.x wallet has on disk.
        DatabaseService(context).apply {
            writableDatabase
            close()
        }
        SQLiteDatabase.openDatabase(dbFile.path, null, SQLiteDatabase.OPEN_READWRITE).use {
            it.execSQL("DROP TABLE pending_onboarding_swap")
            it.version = 4
        }

        val upgraded = DatabaseService(context)
        try {
            assertEquals(5, upgraded.readableDatabase.version)
            upgraded.savePendingOnboardingSwap(swap)
            assertEquals(swap, upgraded.loadPendingOnboardingSwap())
        } finally {
            upgraded.close()
        }
    }
}
