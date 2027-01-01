package com.stablechannels.app

import android.content.Context
import androidx.test.core.app.ApplicationProvider
import com.stablechannels.app.domain.stability.StabilityAllocation
import com.stablechannels.app.domain.trade.TradeBacking
import com.stablechannels.app.models.StableChannel
import com.stablechannels.app.models.USD
import com.stablechannels.app.services.DatabaseService
import com.stablechannels.app.services.StabilityService
import com.stablechannels.app.services.SyncBacking
import com.stablechannels.app.services.TradeControl
import com.stablechannels.app.services.TradeControlApplyStatus
import com.stablechannels.app.services.TradeControlMessage
import com.stablechannels.app.util.signedEnvelope
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner

/**
 * Plays the LSP: signs a SYNC, hands the bytes to the wallet, and checks what the user would owe. A
 * SYNC may correct the books, but it may never make the user owe more than before it.
 */
@RunWith(RobolectricTestRunner::class)
class SyncDebtTest {
    /** At 100,000 USD per BTC, 1,000 sats are one dollar. */
    private data class Case(
        val name: String,
        val newTarget: Double,
        val newBacking: Long,
        val owedSats: Long,
        val target: Double = 100.0,
        val backing: Long = 100_000,
        val receiver: Long = 200_000,
        val price: Double = 100_000.0,
        val waitingSend: Boolean = false,
    )

    @Test
    fun aSyncCannotTurnTheStableBalanceIntoADebt() =
        check(
            Case("zero target, old backing", 0.0, 100_000, 0),
            Case("more backing than the wallet has", 0.0, 5_000_000, 0),
            Case("the largest backing", 0.0, Long.MAX_VALUE, 0),
            Case("a target under one cent counts as zero", 0.009, 100_000, 0),
            Case("part of the backing", 0.0, 40_000, 0),
            Case("the channel holds less than the backing", 0.0, 100_000, 0, receiver = 30_000),
            Case("the price fell first", 0.0, 100_000, 0, price = 90_000.0),
            Case("lower target while a send waits", 40.0, 100_000, 0, waitingSend = true),
            Case("a 30 cent balance", 0.0, 300, 0, target = 0.3, backing = 300),
        )

    /** At 125,000 USD the 100 dollar target needs 80,000 sats, so 20,000 were already owed. */
    @Test
    fun aSyncKeepsExactlyWhatWasAlreadyOwed() =
        check(
            Case("old backing", 0.0, 100_000, 20_000, price = 125_000.0),
            Case("the LSP books the leftover", 0.0, 20_000, 20_000, price = 125_000.0),
            Case("the LSP books less", 0.0, 5_000, 5_000, price = 125_000.0),
            Case("a send waits", 50.0, 100_000, 20_000, price = 125_000.0, waitingSend = true),
        )

    @Test
    fun ordinarySyncsOweNothing() =
        check(
            Case("position closed", 0.0, 0, 0),
            Case("same target", 100.0, 100_000, 0),
            Case("lower target", 40.0, 40_000, 0),
            Case("lower target, old backing", 40.0, 100_000, 0),
            Case("higher target", 150.0, 150_000, 0),
        )

    /** Every mix of target, backing, price and channel size, not only the cases listed above. */
    @Test
    fun noSyncRaisesWhatIsOwed() {
        var checked = 0
        for (target in listOf(0.0, 0.3, 40.0, 100.0)) for (backing in
            listOf(0L, 300L, 40_000L, 100_000L, 130_000L)) for (price in
            listOf(60_000.0, 99_999.99, 100_000.0, 125_000.0)) for (receiver in
            listOf(backing, 200_000L)) for (newTarget in
            listOf(0.0, 0.009, 0.3, 39.99, 100.0)) for (newBacking in
            listOf(0L, 1L, 40_000L, 100_000L, 5_000_000L)) for (waiting in listOf(false, true)) {
            val case =
                Case("sweep", newTarget, newBacking, 0, target, backing, receiver, price, waiting)
            val stored = storedBacking(case) ?: continue
            val before = owedSats(target, backing, price)
            assertTrue("$case owes more than $before", owedSats(newTarget, stored, price) <= before)
            checked++
        }
        assertTrue("only $checked checked", checked > 5_000)
    }

    @Test
    fun aSyncIsNotAppliedWhenATargetHasNoSatsValue() {
        assertNull(storedBacking(Case("no price", 0.0, 100_000, 0, price = 0.0)))
        assertNull(storedBacking(Case("the old target", 40.0, 40_000, 0, target = HUGE)))
        assertNull(storedBacking(Case("the new target", HUGE, 100_000, 0)))
        // A channel holding every sat a Long can count still has no room for this target.
        val everySatInUsd = Long.MAX_VALUE.toDouble() / 100_000_000
        assertNull(TradeBacking.tradeBackingAfterDelta(Long.MAX_VALUE, 0, 0.0, everySatInUsd, 1.0))
    }

    /** Without this the wallet would refuse the LSP's reset forever. */
    @Test
    fun aResetAppliesEvenWhenTheOldTargetHasNoSatsValue() {
        check(
            Case("the LSP books nothing", 0.0, 0, 0, target = HUGE),
            Case("a send waits", 0.0, 0, 0, target = HUGE, waitingSend = true),
            Case("the wallet holds no backing", 0.0, 100_000, 0, target = HUGE, backing = 0),
            Case("the channel is empty", 0.0, 100_000, 0, target = HUGE, receiver = 0),
        )
        // Some backing would stay, and nobody can tell how much of it was already owed.
        assertNull(storedBacking(Case("backing stays", 0.0, 1, 0, target = HUGE)))
    }

    @Test
    fun theAppStoresAResetOfATargetWithNoSatsValue() {
        val books = DatabaseService(ApplicationProvider.getApplicationContext<Context>())
        books.saveChannel(CHANNEL, "7", HUGE, 100_000, null, 200_000, 100_000.0)
        val result = books.applyUncorrelatedSyncIfNewer(receive(signedSync(0.0, 0))!!, 100_000.0)
        val row = books.loadChannel("7")!!
        books.close()
        assertEquals(TradeControlApplyStatus.APPLIED, result.status)
        assertEquals(0.0, row.expectedUSD, 0.0)
        assertEquals(0L, row.backingSats)
    }

    @Test
    fun onlyTheLspCanSendASync() {
        assertNotNull(receive(signedSync(0.0, 100_000)))
        assertNull(receive(signedSync(0.0, 100_000, signature = "someone-else")))
        assertNull(receive(signedSync(0.0, -1)))
        assertNull(receive(signedSync(-1.0, 100_000)))
    }

    @Test
    fun theAppOwesNothingAfterTheSyncIsStoredEvenWhenItIsSentAgain() {
        val books = DatabaseService(ApplicationProvider.getApplicationContext<Context>())
        books.saveChannel(CHANNEL, "7", 100.0, 100_000, null, 200_000, 100_000.0)
        for (version in listOf(1L, 1L, 2L)) {
            val sync = receive(signedSync(0.0, 100_000, version))!!
            books.applyUncorrelatedSyncIfNewer(sync, 100_000.0)
            val row = books.loadChannel("7")!!
            val channel =
                StableChannel(
                    isStableReceiver = true,
                    expectedUSD = USD(row.expectedUSD),
                    backingSats = row.backingSats,
                )
            assertEquals(0.0, row.expectedUSD, 0.0)
            assertEquals(
                StabilityService.StabilityAction.STABLE,
                StabilityService.checkStabilityAction(channel, 100_000.0).action,
            )
        }
        books.close()
    }

    private fun check(vararg cases: Case) = cases.forEach {
        val stored = storedBacking(it)
        assertNotNull(it.name, stored)
        assertEquals(it.name, it.owedSats, owedSats(it.newTarget, stored!!, it.price))
    }

    private fun storedBacking(case: Case): Long? =
        SyncBacking.afterUncorrelatedSync(
            case.receiver,
            case.backing,
            case.target,
            receive(signedSync(case.newTarget, case.newBacking))!!,
            case.price,
            case.waitingSend,
        )

    private fun owedSats(target: Double, backing: Long, price: Double): Long {
        val needed =
            StabilityAllocation.floorTargetSats(
                StabilityAllocation.normalizeExpectedUsd(target),
                price,
            )!!
        return (backing - needed).coerceAtLeast(0)
    }

    /** The bytes the LSP would send. */
    private fun signedSync(
        target: Double,
        backing: Long,
        version: Long = 1,
        signature: String = SIGNATURE,
    ): ByteArray {
        val payload =
            JSONObject()
                .put("type", "SYNC_V1")
                .put("channel_id", CHANNEL)
                .put("user_channel_id", "7")
                .put("expected_usd", target)
                .put("backing_sats", backing)
                .put("sync_version", version)
        return signedEnvelope(payload.toString(), signature).toByteArray()
    }

    /** The wallet's side: null when it refuses the message. */
    private fun receive(data: ByteArray): TradeControlMessage.Sync? =
        TradeControl.parseSignedControl(data, LSP) { _, signature, key ->
            signature == SIGNATURE && key == LSP
        } as? TradeControlMessage.Sync

    private companion object {
        val CHANNEL = "ab".repeat(32)
        /** Dollars no Long can hold in sats. */
        const val HUGE = 1e300
        const val LSP = "lsp-node-key"
        const val SIGNATURE = "signed-by-the-lsp"
    }
}
