package com.stablechannels.app.push

import android.database.sqlite.SQLiteDatabase
import com.stablechannels.app.services.DatabaseService
import com.stablechannels.app.services.TradeControlMessage
import com.stablechannels.app.support.fake
import com.stablechannels.app.util.Constants
import java.io.File
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.lightningdevkit.ldknode.Node
import org.lightningdevkit.ldknode.NodeStatus
import org.lightningdevkit.ldknode.SpontaneousPayment
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

/** What the background service pays the LSP at a given price, from the stored books. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class BackgroundSettlementTest {
    private lateinit var db: DatabaseService
    private lateinit var dbFile: File
    private val channelId = "ab".repeat(32)
    private val sentMsat = mutableListOf<Long>()

    @Before
    fun setUp() {
        val context = RuntimeEnvironment.getApplication()
        dbFile = File(Constants.userDataDir(context), "stablechannels.db")
        SQLiteDatabase.deleteDatabase(dbFile)
        db = DatabaseService(context)
        books(100.0, 100_000)
    }

    @After
    fun tearDown() {
        db.close()
        SQLiteDatabase.deleteDatabase(dbFile)
    }

    private fun books(target: Double, backing: Long) =
        db.saveChannel(channelId, "7", target, backing, null, 200_000L, 100_000.0)

    private fun settle(price: Double) {
        val now = (System.currentTimeMillis() / 1000).toULong()
        val status =
            fake<NodeStatus> { name, _ ->
                if (name == "getLatestLightningWalletSyncTimestamp") now else null
            }
        val keysend =
            fake<SpontaneousPayment> { name, args ->
                if (name != "sendWithPreimageAndCustomTlvs") null
                else "ee".repeat(32).also { sentMsat += args[0] as Long }
            }
        val node =
            fake<Node> { name, _ ->
                when (name) {
                    "status" -> status
                    "signMessage" -> "sig"
                    "spontaneousPayment" -> keysend
                    else -> null
                }
            }
        StabilityProcessingService::class
            .java
            .getDeclaredMethod(
                "settleAtPrice",
                Node::class.java,
                String::class.java,
                Double::class.javaPrimitiveType,
            )
            .apply { isAccessible = true }
            .invoke(
                Robolectric.buildService(StabilityProcessingService::class.java).get(),
                node,
                dbFile.absolutePath,
                price,
            )
    }

    @Test
    fun aPriceRisePaysTheSurplusInWholeSats() {
        settle(110_000.0)

        // 100,000 sats are worth $110 against a $100 target.
        assertEquals(listOf(9_090_000L), sentMsat)
        assertEquals(100_000L - 9_090, db.loadChannel("7")!!.backingSats)
        assertNull(db.loadPendingSend())
    }

    @Test
    fun aSyncNobodyAskedForDoesNotMakeTheServicePay() {
        val sync = TradeControlMessage.Sync(channelId, "lsp-id", 0.0, 100_000, 1, null)
        db.applyUncorrelatedSyncIfNewer(sync, 100_000.0)

        settle(100_000.0)

        assertEquals(emptyList<Long>(), sentMsat)
    }

    @Test
    fun whatIsLeftOfAClosedPositionIsPaid() {
        books(0.0, 5_000)

        settle(100_000.0)

        assertEquals(listOf(5_000_000L), sentMsat)
    }

    @Test
    fun nothingIsPaidWhenNothingIsOwed() {
        settle(100_100.0) // inside the threshold
        settle(90_000.0) // the price fell, so the LSP owes the user
        books(0.0, 0) // no position
        settle(110_000.0)
        books(100.0, 0) // a target the books hold no sats for
        settle(110_000.0)

        assertEquals(emptyList<Long>(), sentMsat)
    }
}
