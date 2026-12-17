package com.stablechannels.app.services

import fr.acinq.bitcoin.ByteVector
import fr.acinq.bitcoin.Transaction
import java.util.Collections
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.runBlocking
import kotlinx.serialization.json.Json
import okhttp3.OkHttpClient
import okhttp3.mockwebserver.Dispatcher
import okhttp3.mockwebserver.MockResponse
import okhttp3.mockwebserver.MockWebServer
import okhttp3.mockwebserver.RecordedRequest
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class ToRemoteRecoveryTest {
    companion object {
        private val keys by lazy {
            ToRemoteKeys.fromMnemonic(
                "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about"
            )
        }
    }

    private val funding = "aa".repeat(32)
    private val close = "7b0abcb56f5196eaa8ec0db3ddad1e1a7980ca8c428530b95c39eb9380c89243"
    private val ours = "0020976a6b80c817104437bd4024cfd4b44fe495a0b8061bb61998e690b695546811"
    /** A channel funding output: P2WSH. */
    private val p2wsh = "0020" + "33".repeat(32)
    private val lspOutput = """{"scriptpubkey":"0014${"11".repeat(20)}","value":5000}"""
    private val address = "bc1qmf6gnapjkfg4pg675v7y2l94vtv7s4evevr40l"

    private val routes = mutableMapOf<String, String>()
    // Paths the explorer says it doesn't have. Any other unknown path is an explorer error.
    private val missing = mutableSetOf<String>()
    private val posted = mutableListOf<String>()
    // Requests arrive on the server's threads.
    private val requested = Collections.synchronizedList(mutableListOf<String>())
    private var postStatus = 200
    private var addressRequests = 0
    private var feeRate: Long? = 2L
    private var onRequest: (String) -> Unit = {}
    private val swept = mutableListOf<Triple<String, Long, String>>()
    private val server =
        MockWebServer().apply {
            dispatcher =
                object : Dispatcher() {
                    override fun dispatch(request: RecordedRequest): MockResponse {
                        val path = request.path.orEmpty()
                        requested += path
                        onRequest(path)
                        if (request.method == "POST") {
                            posted += request.body.readUtf8()
                            return MockResponse().setResponseCode(postStatus).setBody("sweep")
                        }
                        routes[path]?.let {
                            return MockResponse().setBody(it)
                        }
                        return MockResponse().setResponseCode(if (path in missing) 404 else 503)
                    }
                }
            start()
        }
    private val http = OkHttpClient.Builder().callTimeout(2, TimeUnit.SECONDS).build()
    private var saved: String? = null
    private var clock = 1_000_000L

    @After
    fun tearDown() {
        server.shutdown()
    }

    private fun recovery() =
        ToRemoteRecovery(
            http,
            chainUrls = { listOf(server.url("/").toString()) },
            loadState = { saved },
            saveState = { saved = it },
            now = { clock },
            log = { _, _ -> },
            onSwept = { txid, sats, to -> swept += Triple(txid, sats, to) },
        )

    private fun ToRemoteRecovery.runNow() = runBlocking {
        run(
            { keys },
            {
                addressRequests++
                address
            },
            { feeRate },
        )
    }

    private fun closeConfirmed() {
        routes["/tx/$close/outspend/3"] = """{"spent":false}"""
        routes["/tx/$close/status"] = """{"confirmed":true}"""
    }

    private fun afterSettleInterval() {
        clock += ToRemoteRecovery.SETTLE_INTERVAL_MS
    }

    private fun closePaysUs(sats: Long = 94_467, confirmed: Boolean = true) {
        routes["/tx/$funding"] = """{"vout":[{"scriptpubkey":"$p2wsh","value":200000}]}"""
        routes["/tx/$funding/outspends"] =
            """[{"spent":true,"txid":"$close","vin":0,"status":{"confirmed":$confirmed}}]"""
        routes["/tx/$close"] =
            """{"vout":[$lspOutput,$lspOutput,$lspOutput,{"scriptpubkey":"$ours","value":$sats}]}"""
        routes["/tx/$close/outspends"] =
            """[{"spent":false},{"spent":false},{"spent":false},{"spent":false}]"""
    }

    @Test
    fun replacingAnUnconfirmedCloseDoesNotStrandRecoveryAfterRestart() {
        val replacement = "bb".repeat(32)
        closePaysUs()
        routes["/tx/$funding/outspends"] =
            """[{"spent":true,"txid":"$close","vin":0,"status":{"confirmed":false}}]"""
        routes["/tx/$close"] =
            """{"txid":"$close","status":{"confirmed":false},"vin":[{"txid":"$funding","vout":0}],"vout":[$lspOutput,$lspOutput,$lspOutput,{"scriptpubkey":"$ours","value":94467}]}"""
        recovery().apply {
            start(funding, 0)
            runNow()
        }

        // A different, valid commitment wins the funding-output conflict.
        // The explorer now reports the replacement and forgets the old close.
        routes.remove("/tx/$close")
        routes.remove("/tx/$close/outspends")
        missing += "/tx/$close/outspend/3"
        missing += "/tx/$close/status"
        routes["/tx/$funding/outspends"] =
            """[{"spent":true,"txid":"$replacement","vin":0,"status":{"confirmed":true}}]"""
        routes["/tx/$replacement"] =
            """{"txid":"$replacement","status":{"confirmed":true},"vin":[{"txid":"$funding","vout":0}],"vout":[{"scriptpubkey":"$ours","value":94000}]}"""
        routes["/tx/$replacement/outspends"] = """[{"spent":false}]"""
        routes["/tx/$replacement/outspend/0"] = """{"spent":false}"""
        routes["/tx/$replacement/status"] = """{"confirmed":true}"""

        clock += ToRemoteRecovery.MAX_BACKOFF_MS
        val restarted = recovery()
        restarted.onRefresh(funding, 0, ldkHasChannels = false, ldkHandlesClose = false)
        restarted.runNow()
        assertTrue(
            "Recovery must discover the confirmed replacement instead of polling the dead txid forever",
            restarted.state.found.any { it.txid == replacement && it.valueSats == 94_000L },
        )
        // The replaced close's output will never confirm, so it is no longer counted.
        assertEquals(94_000L, restarted.pendingSats)
        afterSettleInterval()
        restarted.runNow()
        assertEquals(
            replacement,
            Transaction.read(posted.last()).txIn.single().outPoint.txid.toString(),
        )
    }

    @Test
    fun findsTheCloseFromTheFundingTxidAndSweepsItOnceConfirmed() {
        closePaysUs()
        val recovery = recovery()
        recovery.start(funding, 0)
        recovery.runNow()
        assertEquals(
            listOf(
                ToRemoteRecovery.Output(
                    close,
                    3,
                    94_467,
                    45,
                    fundingTxid = funding,
                    fundingVout = 0,
                    closeConfirmed = true,
                )
            ),
            recovery.state.found,
        )
        assertEquals(94_467, recovery.pendingSats)

        // Not swept while the close is unconfirmed.
        routes["/tx/$close/outspend/3"] = """{"spent":false}"""
        routes["/tx/$close/status"] = """{"confirmed":false}"""
        recovery.runNow()
        assertTrue(posted.isEmpty())

        routes["/tx/$close/status"] = """{"confirmed":true,"block_height":900000}"""
        clock += ToRemoteRecovery.SETTLE_INTERVAL_MS
        recovery.runNow()
        val sweep = Transaction.read(posted.single())
        assertEquals(close, sweep.txIn.single().outPoint.txid.toString())
        assertEquals(3L, sweep.txIn.single().outPoint.index)
        assertEquals(1L, sweep.txIn.single().sequence)
        assertEquals(
            "0014da7489f432b25150a35ea33c457cb562d9e8572c",
            sweep.txOut.single().publicKeyScript.toHex(),
        )
        assertTrue(94_467 - sweep.txOut.single().amount.sat >= (sweep.weight() + 3) / 4 * 2L)

        // Left out once the sweep is broadcast, as the wallet counts it, and kept until the sweep
        // confirms, then done.
        assertEquals(0, recovery.pendingSats)
        routes["/tx/$close/outspend/3"] =
            """{"spent":true,"txid":"sweep","status":{"confirmed":false}}"""
        clock += ToRemoteRecovery.SETTLE_INTERVAL_MS
        recovery.runNow()
        assertEquals(0, recovery.pendingSats)
        assertTrue(recovery.state.active)
        routes["/tx/$close/outspend/3"] =
            """{"spent":true,"txid":"sweep","status":{"confirmed":true}}"""
        clock += ToRemoteRecovery.SETTLE_INTERVAL_MS
        recovery.runNow()
        assertEquals(0, recovery.pendingSats)
        assertFalse(recovery.state.active)
        assertEquals(1, posted.size)
        assertFalse(recovery.needsCheck(funding))
    }

    /** A sweep the explorer shows unconfirmed is left out, and broadcast again if it drops out. */
    @Test
    fun anUnconfirmedSweepIsLeftOutAndBroadcastAgainIfItDropsOut() {
        closePaysUs()
        val recovery = recovery()
        recovery.start(funding, 0)
        recovery.runNow()
        assertEquals(94_467, recovery.pendingSats)

        // Swept before, as by this wallet before a restore.
        routes["/tx/$close/outspend/3"] =
            """{"spent":true,"txid":"sweep","status":{"confirmed":false}}"""
        recovery.runNow()
        assertEquals(0, recovery.pendingSats)
        assertTrue(recovery.state.active)

        // Dropped out of the mempool.
        closeConfirmed()
        afterSettleInterval()
        recovery.runNow()
        assertEquals(1, posted.size)
        assertTrue(recovery.state.active)
    }

    @Test
    fun aCloseThatDoesNotPayUsEndsTheCheck() {
        routes["/tx/$funding/outspends"] =
            """[{"spent":true,"txid":"$close","vin":0,"status":{"confirmed":true}}]"""
        routes["/tx/$close"] = """{"vout":[$lspOutput]}"""
        val recovery = recovery()
        recovery.start(funding, 0)
        recovery.runNow()
        assertFalse(recovery.state.active)
        assertEquals(funding, recovery.state.checkedFundingTxid)
    }

    @Test
    fun anOutputAlreadySweptIsLeftOut() {
        closePaysUs()
        routes["/tx/$close/outspends"] =
            """[{"spent":false},{"spent":false},{"spent":false},{"spent":true,"txid":"x","status":{"confirmed":true}}]"""
        val recovery = recovery()
        recovery.start(funding, 0)
        recovery.runNow()
        assertTrue(recovery.state.found.isEmpty())
        assertFalse(recovery.state.active)
    }

    @Test
    fun unspentFundingIsRetriedLater() {
        routes["/tx/$funding/outspends"] = """[{"spent":false}]"""
        val recovery = recovery()
        recovery.start(funding, 0)
        recovery.runNow()
        assertTrue(recovery.state.active)
        assertEquals(clock + ToRemoteRecovery.backoffMs(1), recovery.state.nextAt)

        // Not due yet: no new request.
        val requests = server.requestCount
        recovery.runNow()
        assertEquals(requests, server.requestCount)

        closePaysUs()
        clock += ToRemoteRecovery.backoffMs(1)
        recovery.runNow()
        assertEquals(94_467, recovery.pendingSats)
    }

    @Test
    fun stateSurvivesARestart() {
        closePaysUs()
        recovery().apply {
            start(funding, 0)
            runNow()
        }
        assertEquals(94_467, recovery().pendingSats)
        assertNull(recovery().state.fundingTxid)
    }

    @Test
    fun backoffStartsAtAMinuteThenDoublesUpToADay() {
        assertEquals(60 * 1000L, ToRemoteRecovery.backoffMs(1))
        assertEquals(10 * 60 * 1000L, ToRemoteRecovery.backoffMs(2))
        assertEquals(20 * 60 * 1000L, ToRemoteRecovery.backoffMs(3))
        assertEquals(24 * 60 * 60 * 1000L, ToRemoteRecovery.backoffMs(20))
    }

    /** Case B without a restore: LDK lost the channel but the funding txid is still saved. */
    @Test
    fun lostChannelDataIsCheckedOnRefresh() {
        val recovery = recovery()
        assertFalse(recovery.onRefresh(funding, 0, ldkHasChannels = true, ldkHandlesClose = false))
        assertFalse(recovery.onRefresh(funding, 0, ldkHasChannels = false, ldkHandlesClose = true))
        assertFalse(recovery.state.active)

        assertTrue(recovery.onRefresh(funding, 0, ldkHasChannels = false, ldkHandlesClose = false))
        assertEquals(funding, recovery.state.fundingTxid)
        closePaysUs()
        recovery.runNow()
        assertEquals(94_467, recovery.pendingSats)

        // Never runs while LDK handles a close itself.
        assertFalse(recovery.onRefresh(null, null, ldkHasChannels = false, ldkHandlesClose = true))
        assertTrue(recovery.onRefresh(null, null, ldkHasChannels = false, ldkHandlesClose = false))
    }

    @Test
    fun aCheckedFundingTxidIsNotLookedUpAgain() {
        routes["/tx/$funding/outspends"] =
            """[{"spent":true,"txid":"$close","vin":0,"status":{"confirmed":true}}]"""
        routes["/tx/$close"] = """{"vout":[$lspOutput]}"""
        val recovery = recovery()
        assertTrue(recovery.onRefresh(funding, 0, ldkHasChannels = false, ldkHandlesClose = false))
        recovery.runNow()
        val requests = requested.size
        assertFalse(recovery.onRefresh(funding, 0, ldkHasChannels = false, ldkHandlesClose = false))
        recovery.runNow()
        assertEquals(requests, requested.size)
    }

    @Test
    fun explorerDownKeepsTheSearchGoing() {
        val recovery = recovery()
        recovery.start(funding, 0)
        recovery.runNow()
        assertEquals(funding, recovery.state.fundingTxid)
        assertEquals(1, recovery.state.attempts)
        assertEquals(clock + ToRemoteRecovery.backoffMs(1), recovery.state.nextAt)
    }

    @Test
    fun aRepeatingSearchGoesOnOnceADayAfterTwoWeeks() {
        routes["/tx/$funding/outspends"] = """[{"spent":false}]"""
        val recovery = recovery()
        recovery.start(funding, 0)
        recovery.runNow()
        assertTrue(recovery.state.active)
        clock += ToRemoteRecovery.SEARCH_MS
        recovery.runNow()
        assertEquals(funding, recovery.state.fundingTxid)
        assertNull(recovery.state.checkedFundingTxid)
        assertEquals(clock + ToRemoteRecovery.MAX_BACKOFF_MS, recovery.state.nextAt)

        // The LSP closes later still.
        closePaysUs()
        clock += ToRemoteRecovery.MAX_BACKOFF_MS
        recovery.runNow()
        assertEquals(94_467, recovery.pendingSats)
    }

    @Test
    fun knownVoutChecksOnlyTheFundingOutput() {
        routes["/tx/$funding/outspends"] = """[{"spent":false},{"spent":true,"txid":"other"}]"""
        val recovery = recovery()
        recovery.start(funding, 0)
        recovery.runNow()
        assertTrue(requested.none { it == "/tx/other" })
        assertEquals(funding, recovery.state.fundingTxid)
    }

    @Test
    fun failedBroadcastIsRetriedWithTheSameAddress() {
        closePaysUs()
        val recovery = recovery()
        recovery.start(funding, 0)
        recovery.runNow()
        closeConfirmed()
        postStatus = 400
        recovery.runNow()
        assertEquals(1, posted.size)
        assertEquals(94_467, recovery.pendingSats)

        postStatus = 200
        afterSettleInterval()
        recovery.runNow()
        assertEquals(2, posted.size)
        assertEquals(posted[0], posted[1])
        assertEquals(1, addressRequests)
    }

    /** History gets the close from the sweep, as LDK never reports it (#364). */
    @Test
    fun onlyABroadcastSweepIsReported() {
        closePaysUs()
        val recovery = recovery()
        recovery.start(funding, 0)
        recovery.runNow()
        closeConfirmed()
        postStatus = 400
        recovery.runNow()
        assertTrue(swept.isEmpty())

        postStatus = 200
        afterSettleInterval()
        recovery.runNow()
        val sweep = Transaction.read(posted.last())
        assertEquals(
            listOf(Triple(sweep.txid.toString(), sweep.txOut.single().amount.sat, address)),
            swept,
        )
    }

    @Test
    fun noFeeRateMeansNoBroadcastYet() {
        closePaysUs()
        val recovery = recovery()
        recovery.start(funding, 0)
        recovery.runNow()
        closeConfirmed()
        feeRate = null
        recovery.runNow()
        assertTrue(posted.isEmpty())
        feeRate = 2L
        afterSettleInterval()
        recovery.runNow()
        assertEquals(1, posted.size)
    }

    @Test
    fun dustIsDroppedWithoutABroadcast() {
        routes["/tx/$funding/outspends"] =
            """[{"spent":true,"txid":"$close","vin":0,"status":{"confirmed":true}}]"""
        routes["/tx/$close"] =
            """{"vout":[$lspOutput,$lspOutput,$lspOutput,{"scriptpubkey":"$ours","value":400}]}"""
        routes["/tx/$close/outspends"] =
            """[{"spent":false},{"spent":false},{"spent":false},{"spent":false}]"""
        val recovery = recovery()
        recovery.start(funding, 0)
        recovery.runNow()
        assertEquals(400, recovery.pendingSats)
        closeConfirmed()
        feeRate = 5L
        recovery.runNow()
        assertTrue(posted.isEmpty())
        assertFalse(recovery.state.active)
    }

    @Test
    fun aFeeOverATenthOfTheOutputWaits() {
        closePaysUs(3_000)
        val recovery = recovery()
        recovery.start(funding, 0)
        recovery.runNow()
        closeConfirmed()
        // About 550 sats at 5 sat/vB.
        feeRate = 5L
        recovery.runNow()
        assertTrue(posted.isEmpty())
        assertEquals(3_000, recovery.pendingSats)

        feeRate = 2L
        afterSettleInterval()
        recovery.runNow()
        assertEquals(1, posted.size)
    }

    /** Even 1 sat/vB costs over a tenth of 800 sats, so waiting for lower fees would never end. */
    @Test
    fun anOutputThatCannotWaitSweepsAt1SatVb() {
        closePaysUs(800)
        val recovery = recovery()
        recovery.start(funding, 0)
        recovery.runNow()
        closeConfirmed()
        feeRate = 5L
        recovery.runNow()
        val script = ByteVector("0014da7489f432b25150a35ea33c457cb562d9e8572c").toByteArray()
        val atFloor = ToRemoteSweep.build(keys.keys[45], close, 3, 800, script, 1)!!
        assertEquals(listOf(ByteVector(Transaction.write(atFloor)).toHex()), posted)
    }

    @Test
    fun theFeeRateIsCappedAtWhatAManualSendMayPay() {
        closePaysUs(100_000_000)
        val recovery = recovery()
        recovery.start(funding, 0)
        recovery.runNow()
        closeConfirmed()
        feeRate = 50_000L
        recovery.runNow()
        // Times the size, this would overflow.
        feeRate = Long.MAX_VALUE
        afterSettleInterval()
        recovery.runNow()
        assertEquals(2, posted.size)
        for (hex in posted) {
            val sweep = Transaction.read(hex)
            val vsize = (sweep.weight() + 3) / 4
            val fee = 100_000_000 - sweep.txOut.single().amount.sat
            assertTrue("fee $fee", fee in vsize * 10_000L..(vsize + 2) * 10_000L)
        }
    }

    @Test
    fun aStartDuringASearchIsKept() {
        val other = "cc".repeat(32)
        routes["/tx/$funding/outspends"] = """[{"spent":false}]"""
        val recovery = recovery()
        recovery.start(funding, 0)
        onRequest = {
            if (it == "/tx/$funding/outspends") recovery.start(other, 1)
        }
        recovery.runNow()
        assertEquals(other, recovery.state.fundingTxid)
        assertEquals(0, recovery.state.attempts)
        assertEquals(0L, recovery.state.nextAt)
    }

    @Test
    fun aMalformedReplyDoesNotCrash() {
        routes["/tx/$funding/outspends"] = """[{"spent":true}]"""
        val recovery = recovery()
        recovery.start(funding, 0)
        recovery.runNow()
        assertTrue(recovery.state.active)
    }

    /** A spend without a txid is no answer, so the search waits as after any other. */
    @Test
    fun aSpendWithoutATxidIsRetriedLater() {
        routes["/tx/$funding/outspends"] = """[{"spent":true}]"""
        val recovery = recovery()
        recovery.start(funding, 0)
        recovery.runNow()
        assertEquals(funding, recovery.state.fundingTxid)
        assertEquals(clock + ToRemoteRecovery.backoffMs(1), recovery.state.nextAt)

        // Not due yet: no new request.
        val requests = requested.size
        recovery.runNow()
        assertEquals(requests, requested.size)
    }

    @Test
    fun withoutAVoutTheChannelOutputIsTheP2wshOne() {
        // Output 0 is the LSP's change, still unspent; output 1 is the channel, closed by coop.
        routes["/tx/$funding"] =
            """{"vout":[$lspOutput,{"scriptpubkey":"$p2wsh","value":200000}]}"""
        routes["/tx/$funding/outspends"] =
            """[{"spent":false},{"spent":true,"txid":"$close","vin":0,"status":{"confirmed":true}}]"""
        routes["/tx/$close"] = """{"vout":[$lspOutput]}"""
        val recovery = recovery()
        recovery.start(funding, null)
        recovery.runNow()
        assertFalse(recovery.state.active)
        assertEquals(funding, recovery.state.checkedFundingTxid)
    }

    @Test
    fun withoutAVoutAMultisigSpendIsNotOursWhenTheFundingTxHasAnotherOne() {
        // With two 2-of-2 outputs the spent one may be someone else's: only a close paying one of
        // our keys would show it is our channel's.
        val multisig = "5221" + "02".padEnd(66, '1') + "21" + "03".padEnd(66, '2') + "52ae"
        routes["/tx/$funding"] =
            """{"vout":[{"scriptpubkey":"$p2wsh","value":200000},{"scriptpubkey":"$p2wsh","value":50000}]}"""
        routes["/tx/$funding/outspends"] =
            """[{"spent":false},{"spent":true,"txid":"$close","vin":0,"status":{"confirmed":true}}]"""
        routes["/tx/$close"] =
            """{"vin":[{"txid":"$funding","vout":1,"witness":["","30","30","$multisig"]}],"vout":[$lspOutput]}"""
        val recovery = recovery()
        recovery.start(funding, null)
        recovery.runNow()
        assertEquals(funding, recovery.state.fundingTxid)
        assertNull(recovery.state.checkedFundingTxid)

        // Paying one of our keys doesn't make it ours either: the opener knows that script, so a
        // dust output to it could end the search. What it pays us is still found and swept.
        routes["/tx/$close"] =
            """{"vin":[{"txid":"$funding","vout":1,"witness":["","30","30","$multisig"]}],"vout":[$lspOutput,{"scriptpubkey":"$ours","value":94467}]}"""
        routes["/tx/$close/outspends"] = """[{"spent":false},{"spent":false}]"""
        clock = recovery.state.nextAt
        recovery.runNow()
        assertEquals(funding, recovery.state.fundingTxid)
        assertEquals(
            listOf(
                ToRemoteRecovery.Output(
                    close,
                    1,
                    94_467,
                    45,
                    fundingTxid = funding,
                    fundingVout = 1,
                    closeConfirmed = true,
                )
            ),
            recovery.state.found,
        )

        // Once our channel's output closes too, it ends.
        routes["/tx/$funding/outspends"] =
            """[{"spent":true,"txid":"$close","vin":1,"status":{"confirmed":true}},{"spent":true,"txid":"$close","vin":0,"status":{"confirmed":true}}]"""
        clock = recovery.state.nextAt
        recovery.runNow()
        assertNull(recovery.state.fundingTxid)
        assertEquals(funding, recovery.state.checkedFundingTxid)
    }

    @Test
    fun withoutAVoutOnlyP2wshOutputsCountAsChannels() {
        // A P2TR output is the same length as a P2WSH one but is not a channel.
        val p2tr = "5120" + "44".repeat(32)
        routes["/tx/$funding"] =
            """{"vout":[{"scriptpubkey":"$p2tr","value":50000},{"scriptpubkey":"$p2wsh","value":200000}]}"""
        routes["/tx/$funding/outspends"] =
            """[{"spent":false},{"spent":true,"txid":"$close","vin":0,"status":{"confirmed":true}}]"""
        routes["/tx/$close"] = """{"vout":[$lspOutput]}"""
        val recovery = recovery()
        recovery.start(funding, null)
        recovery.runNow()
        assertFalse(recovery.state.active)
    }

    @Test
    fun aOneTimeCheckWaitsForAPendingCloseToConfirm() {
        closePaysUs(confirmed = false)
        val recovery = recovery()
        recovery.start(funding, 0, repeat = false)
        recovery.runNow()
        assertEquals(funding, recovery.state.fundingTxid)

        closePaysUs(confirmed = true)
        clock = recovery.state.nextAt
        recovery.runNow()
        assertNull(recovery.state.fundingTxid)
        assertEquals(funding, recovery.state.checkedFundingTxid)
    }

    @Test
    fun aOneTimeCheckEndsWhenOnlyAnotherChannelOutputIsSpent() {
        // Our output is unspent, so nothing of ours waits to confirm.
        routes["/tx/$funding"] =
            """{"vout":[{"scriptpubkey":"$p2wsh","value":200000},{"scriptpubkey":"$p2wsh","value":50000}]}"""
        routes["/tx/$funding/outspends"] =
            """[{"spent":false},{"spent":true,"txid":"$close","vin":0,"status":{"confirmed":false}}]"""
        routes["/tx/$close"] = """{"vout":[$lspOutput]}"""
        val recovery = recovery()
        recovery.start(funding, null, repeat = false)
        recovery.runNow()
        assertFalse(recovery.state.active)
    }

    @Test
    fun aReplyThatHasNotSeenTheCloseKeepsWhatWasFound() {
        closePaysUs(confirmed = false)
        val recovery = recovery()
        recovery.start(funding, 0)
        recovery.runNow()
        assertEquals(94_467, recovery.pendingSats)

        // An explorer that hasn't seen the close, then one that can't be reached.
        routes["/tx/$funding/outspends"] = """[{"spent":false}]"""
        clock = recovery.state.nextAt
        recovery.runNow()
        assertEquals(94_467, recovery.pendingSats)
        routes.remove("/tx/$funding/outspends")
        clock = recovery.state.nextAt
        recovery.runNow()
        assertEquals(94_467, recovery.pendingSats)
    }

    @Test
    fun withoutAVoutAReplyThatHasNotSeenOurCloseKeepsWhatWasFound() {
        // The funding tx's other output (the opener's change) is spent, so the reply names a
        // spender, but not of our channel's output.
        val changeSpend = "cc".repeat(32)
        routes["/tx/$funding"] =
            """{"vout":[{"scriptpubkey":"$p2wsh","value":200000},$lspOutput]}"""
        routes["/tx/$changeSpend"] = """{"vout":[$lspOutput]}"""
        routes["/tx/$funding/outspends"] =
            """[{"spent":true,"txid":"$close","vin":0,"status":{"confirmed":false}},{"spent":true,"txid":"$changeSpend","vin":0,"status":{"confirmed":true}}]"""
        routes["/tx/$close"] = """{"vout":[$lspOutput,{"scriptpubkey":"$ours","value":94467}]}"""
        routes["/tx/$close/outspends"] = """[{"spent":false},{"spent":false}]"""
        val recovery = recovery()
        recovery.start(funding, null)
        recovery.runNow()
        assertEquals(94_467, recovery.pendingSats)

        routes["/tx/$funding/outspends"] =
            """[{"spent":false},{"spent":true,"txid":"$changeSpend","vin":0,"status":{"confirmed":true}}]"""
        clock = recovery.state.nextAt
        recovery.runNow()
        assertEquals(94_467, recovery.pendingSats)
    }

    @Test
    fun aOneTimeCheckIsNotEndedByAReplyThatHasNotSeenItsClose() {
        val replacement = "bb".repeat(32)
        closePaysUs(confirmed = false)
        val recovery = recovery()
        recovery.startAfterRestore(funding, 0, repeat = false)
        recovery.runNow()
        routes["/tx/$funding/outspends"] = """[{"spent":false}]"""
        clock = recovery.state.nextAt
        recovery.runNow()
        assertEquals(funding, recovery.state.fundingTxid)

        // Another commitment confirms instead: it is found, and the replaced output dropped.
        missing += "/tx/$close/outspend/3"
        missing += "/tx/$close/status"
        routes["/tx/$funding/outspends"] =
            """[{"spent":true,"txid":"$replacement","vin":0,"status":{"confirmed":true}}]"""
        routes["/tx/$replacement"] = """{"vout":[{"scriptpubkey":"$ours","value":94000}]}"""
        routes["/tx/$replacement/outspends"] = """[{"spent":false}]"""
        clock = recovery.state.nextAt
        recovery.runNow()
        assertEquals(94_000L, recovery.pendingSats)
        assertNull(recovery.state.fundingTxid)
    }

    @Test
    fun aOneTimeCheckWithoutAVoutWaitsWhileItsFoundOutputIsUnconfirmed() {
        // Our close pays us but is unconfirmed: whether another 2-of-2 output is unspent, or the
        // funding tx can't be looked up, the check goes on.
        routes["/tx/$funding"] =
            """{"vout":[{"scriptpubkey":"$p2wsh","value":200000},{"scriptpubkey":"$p2wsh","value":50000}]}"""
        routes["/tx/$funding/outspends"] =
            """[{"spent":true,"txid":"$close","vin":0,"status":{"confirmed":false}},{"spent":false}]"""
        routes["/tx/$close"] = """{"vout":[$lspOutput,{"scriptpubkey":"$ours","value":94467}]}"""
        routes["/tx/$close/outspends"] = """[{"spent":false},{"spent":false}]"""
        val recovery = recovery()
        recovery.startAfterRestore(funding, null, repeat = false)
        recovery.runNow()
        assertEquals(funding, recovery.state.fundingTxid)

        routes.remove("/tx/$funding")
        missing += "/tx/$funding"
        clock = recovery.state.nextAt
        recovery.runNow()
        assertEquals(funding, recovery.state.fundingTxid)
    }

    @Test
    fun aDustOutputFoundAgainEachSearchKeepsOneSweepAddress() {
        // Our channel's output is unspent; another 2-of-2 output's spend pays our key dust.
        val decoy = "bb".repeat(32)
        routes["/tx/$funding"] =
            """{"vout":[{"scriptpubkey":"$p2wsh","value":200000},{"scriptpubkey":"$p2wsh","value":1000}]}"""
        routes["/tx/$funding/outspends"] =
            """[{"spent":false},{"spent":true,"txid":"$decoy","vin":0,"status":{"confirmed":true}}]"""
        routes["/tx/$decoy"] = """{"vout":[{"scriptpubkey":"$ours","value":330}]}"""
        routes["/tx/$decoy/outspends"] = """[{"spent":false}]"""
        routes["/tx/$decoy/outspend/0"] = """{"spent":false}"""
        routes["/tx/$decoy/status"] = """{"confirmed":true}"""
        val recovery = recovery()
        recovery.start(funding, null)
        repeat(3) {
            recovery.runNow()
            afterSettleInterval()
            recovery.runNow()
            clock = maxOf(clock, recovery.state.nextAt)
        }
        assertEquals(funding, recovery.state.fundingTxid)
        assertTrue(posted.isEmpty())
        assertEquals(1, addressRequests)
        // Dropped as dust, it is not found again.
        clock = recovery.state.nextAt
        recovery.runNow()
        assertEquals(0, recovery.pendingSats)
    }

    private val otherClose = "cc".repeat(32)
    /** The other channel's close confirmed; an explorer that hasn't seen ours. */
    private val onlyTheOtherChannelSpent =
        """[{"spent":false},{"spent":true,"txid":"$otherClose","vin":0,"status":{"confirmed":true}}]"""

    /** A funding tx with two channel outputs: ours at 0 and another channel's at 1. */
    private fun twoChannelsOursUnconfirmed() {
        routes["/tx/$funding"] =
            """{"vout":[{"scriptpubkey":"$p2wsh","value":200000},{"scriptpubkey":"$p2wsh","value":50000}]}"""
        routes["/tx/$funding/outspends"] =
            """[{"spent":true,"txid":"$close","vin":0,"status":{"confirmed":false}},{"spent":false}]"""
        routes["/tx/$close"] = """{"vout":[$lspOutput,{"scriptpubkey":"$ours","value":94467}]}"""
        routes["/tx/$close/outspends"] = """[{"spent":false},{"spent":false}]"""
        routes["/tx/$otherClose"] = """{"vout":[$lspOutput]}"""
    }

    @Test
    fun withoutAVoutAnotherChannelsCloseDoesNotDropWhatWasFound() {
        twoChannelsOursUnconfirmed()
        val recovery = recovery()
        recovery.start(funding, null)
        recovery.runNow()
        assertEquals(94_467, recovery.pendingSats)

        routes["/tx/$funding/outspends"] = onlyTheOtherChannelSpent
        clock = recovery.state.nextAt
        recovery.runNow()
        assertEquals(94_467, recovery.pendingSats)

        // Another commitment replaces our close while the other channel's output is unspent. Until
        // it confirms, both are tracked.
        val replacement = "bb".repeat(32)
        routes["/tx/$funding/outspends"] =
            """[{"spent":true,"txid":"$replacement","vin":0,"status":{"confirmed":false}},{"spent":false}]"""
        routes["/tx/$replacement"] = """{"vout":[{"scriptpubkey":"$ours","value":94000}]}"""
        routes["/tx/$replacement/outspends"] = """[{"spent":false}]"""
        routes["/tx/$close/status"] = """{"confirmed":false}"""
        clock = recovery.state.nextAt
        recovery.runNow()
        assertEquals(188_467L, recovery.pendingSats)

        // Once it confirms and our close is gone, what the replaced close paid is dropped.
        routes.remove("/tx/$close/status")
        routes["/tx/$funding/outspends"] =
            """[{"spent":true,"txid":"$replacement","vin":0,"status":{"confirmed":true}},{"spent":false}]"""
        missing += "/tx/$close/status"
        clock = recovery.state.nextAt
        recovery.runNow()
        assertEquals(94_000L, recovery.pendingSats)
    }

    /** Our close found unconfirmed, then a confirmed replacement paying us 94,000. */
    private fun replacedByAConfirmedClose(): ToRemoteRecovery {
        twoChannelsOursUnconfirmed()
        val recovery = recovery()
        recovery.start(funding, null)
        recovery.runNow()
        val replacement = "bb".repeat(32)
        routes["/tx/$funding/outspends"] =
            """[{"spent":true,"txid":"$replacement","vin":0,"status":{"confirmed":true}},{"spent":false}]"""
        routes["/tx/$replacement"] = """{"vout":[{"scriptpubkey":"$ours","value":94000}]}"""
        routes["/tx/$replacement/outspends"] = """[{"spent":false}]"""
        return recovery
    }

    @Test
    fun aCloseSeenConfirmedIsNotDroppedByAReplyNamingAnotherSpender() {
        twoChannelsOursUnconfirmed()
        routes["/tx/$funding/outspends"] =
            """[{"spent":true,"txid":"$close","vin":0,"status":{"confirmed":true}},{"spent":false}]"""
        val recovery = recovery()
        recovery.start(funding, null)
        recovery.runNow()
        assertTrue(recovery.state.found.single().closeConfirmed)

        // A reorg, or an explorer that disagrees, names another confirmed spender.
        val other = "bb".repeat(32)
        routes["/tx/$funding/outspends"] =
            """[{"spent":true,"txid":"$other","vin":0,"status":{"confirmed":true}},{"spent":false}]"""
        routes["/tx/$other"] = """{"vout":[$lspOutput]}"""
        missing += "/tx/$close/status"
        clock = recovery.state.nextAt
        recovery.runNow()
        assertEquals(94_467, recovery.pendingSats)
    }

    @Test
    fun aCloseAnExplorerStillHasConfirmedIsNotDropped() {
        val recovery = replacedByAConfirmedClose()
        routes["/tx/$close/status"] = """{"confirmed":true}"""
        clock = recovery.state.nextAt
        recovery.runNow()
        assertEquals(188_467L, recovery.pendingSats)
    }

    @Test
    fun aSweptOutputIsNotDroppedByAReplacement() {
        val before = replacedByAConfirmedClose().state
        saved =
            Json.encodeToString(
                ToRemoteRecovery.State.serializer(),
                before.copy(found = before.found.map { it.copy(swept = true) }),
            )
        val recovery = recovery()
        missing += "/tx/$close/status"
        clock = recovery.state.nextAt
        recovery.runNow()
        assertTrue(recovery.state.found.any { it.txid == close })
    }

    @Test
    fun aOneTimeCheckWithoutAVoutIsNotEndedByAnotherChannelsClose() {
        twoChannelsOursUnconfirmed()
        val recovery = recovery()
        recovery.startAfterRestore(funding, null, repeat = false)
        recovery.runNow()

        routes["/tx/$funding/outspends"] = onlyTheOtherChannelSpent
        clock = recovery.state.nextAt
        recovery.runNow()
        assertEquals(funding, recovery.state.fundingTxid)
        assertEquals(94_467, recovery.pendingSats)

        // Both closes confirm: it ends, and our output is still to sweep.
        routes["/tx/$funding/outspends"] =
            """[{"spent":true,"txid":"$close","vin":0,"status":{"confirmed":true}},{"spent":true,"txid":"$otherClose","vin":0,"status":{"confirmed":true}}]"""
        clock = recovery.state.nextAt
        recovery.runNow()
        assertNull(recovery.state.fundingTxid)
        assertEquals(94_467, recovery.pendingSats)
    }

    @Test
    fun aCheckThatEndsAfterItsSweepConfirmedForgetsTheSweepAddress() {
        // Our close is confirmed, but the other channel's output is unspent, so the check goes on
        // while our output is tracked.
        twoChannelsOursUnconfirmed()
        routes["/tx/$funding/outspends"] =
            """[{"spent":true,"txid":"$close","vin":0,"status":{"confirmed":true}},{"spent":false}]"""
        routes["/tx/$close/outspend/1"] = """{"spent":false}"""
        routes["/tx/$close/status"] = """{"confirmed":true}"""
        val recovery = recovery()
        recovery.startAfterRestore(funding, null, repeat = false)
        recovery.runNow()
        afterSettleInterval()
        recovery.runNow()
        assertEquals(1, posted.size)
        assertEquals(address, recovery.state.destination)

        val sweep =
            """{"spent":true,"txid":"${"ee".repeat(32)}","vin":0,"status":{"confirmed":true}}"""
        routes["/tx/$close/outspend/1"] = sweep
        routes["/tx/$close/outspends"] = """[{"spent":false},$sweep]"""
        clock = maxOf(clock + ToRemoteRecovery.SETTLE_INTERVAL_MS, recovery.state.nextAt)
        recovery.runNow()
        assertFalse(recovery.state.active)
        assertNull(recovery.state.destination)
    }

    @Test
    fun aNewChannelsRecoveryGetsAFreshSweepAddress() {
        // Our sweep confirms while the search goes on, as the other channel's output is unspent.
        twoChannelsOursUnconfirmed()
        routes["/tx/$funding/outspends"] =
            """[{"spent":true,"txid":"$close","vin":0,"status":{"confirmed":true}},{"spent":false}]"""
        routes["/tx/$close/outspend/1"] = """{"spent":false}"""
        routes["/tx/$close/status"] = """{"confirmed":true}"""
        val recovery = recovery()
        recovery.start(funding, null)
        recovery.runNow()
        afterSettleInterval()
        recovery.runNow()
        val sweep =
            """{"spent":true,"txid":"${"ee".repeat(32)}","vin":0,"status":{"confirmed":true}}"""
        routes["/tx/$close/outspend/1"] = sweep
        routes["/tx/$close/outspends"] = """[{"spent":false},$sweep]"""
        clock = maxOf(clock + ToRemoteRecovery.SETTLE_INTERVAL_MS, recovery.state.nextAt)
        recovery.runNow()
        assertEquals(funding, recovery.state.fundingTxid)
        assertTrue(recovery.state.found.isEmpty())
        assertEquals(address, recovery.state.destination)

        recovery.start("dd".repeat(32), 0)
        assertNull(recovery.state.destination)
    }

    @Test
    fun anotherFundingSearchKeepsAnEarlierChannelsOutput() {
        closePaysUs(confirmed = false)
        val recovery = recovery()
        recovery.start(funding, 0)
        recovery.runNow()
        assertEquals(94_467, recovery.pendingSats)

        // A later channel's funding is looked up while the first close waits to confirm.
        val other = "cc".repeat(32)
        routes["/tx/$other/outspends"] =
            """[{"spent":true,"txid":"${"dd".repeat(32)}","vin":0,"status":{"confirmed":true}}]"""
        routes["/tx/${"dd".repeat(32)}"] = """{"vout":[$lspOutput]}"""
        recovery.start(other, 0)
        recovery.runNow()
        assertEquals(94_467, recovery.pendingSats)
    }

    @Test
    fun anUnconfirmedCloseIsFoundAndTheSearchEndsOnceItConfirms() {
        closePaysUs(confirmed = false)
        val recovery = recovery()
        recovery.start(funding, 0)
        recovery.runNow()
        assertEquals(94_467, recovery.pendingSats)
        // It could still be replaced by another commitment, so the funding output is watched.
        assertEquals(funding, recovery.state.fundingTxid)
        assertNull(recovery.state.checkedFundingTxid)

        closePaysUs(confirmed = true)
        clock = recovery.state.nextAt
        recovery.runNow()
        assertNull(recovery.state.fundingTxid)
        assertEquals(funding, recovery.state.checkedFundingTxid)
        assertEquals(
            listOf(
                ToRemoteRecovery.Output(
                    close,
                    3,
                    94_467,
                    45,
                    fundingTxid = funding,
                    fundingVout = 0,
                    closeConfirmed = true,
                )
            ),
            recovery.state.found,
        )
    }

    @Test
    fun anUnrelatedConfirmedMultisigSpendCannotFinishRecovery() {
        val auxiliarySpend = "bb".repeat(32)
        // Two attacker-owned keys, unrelated to this wallet's channel.
        val auxiliaryScript =
            "5221" +
                "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798" +
                "21" +
                "02c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5" +
                "52ae"
        // Output 0 is our still-open channel; output 1 is another 2-of-2 output.
        routes["/tx/$funding/outspends"] =
            """[{"spent":false},{"spent":true,"txid":"$auxiliarySpend","vin":0,"status":{"confirmed":true}}]"""
        routes["/tx/$auxiliarySpend"] =
            """{"txid":"$auxiliarySpend","status":{"confirmed":true},"vin":[{"txid":"$funding","vout":1,"witness":["","30","30","$auxiliaryScript"]}],"vout":[$lspOutput]}"""
        val recovery = recovery()
        recovery.start(funding, null)
        recovery.runNow()
        assertTrue(
            "An unrelated 2-of-2 spend must not terminate our recovery",
            recovery.state.active,
        )
        assertNull(recovery.state.checkedFundingTxid)
    }

    @Test
    fun withoutAVoutASpendOfAnOutputThatIsNotAChannelDoesNotEndTheCheck() {
        // Output 0 is our channel, still open; output 1 is the opener's change.
        routes["/tx/$funding"] =
            """{"vout":[{"scriptpubkey":"$p2wsh","value":200000},$lspOutput]}"""
        routes["/tx/$funding/outspends"] =
            """[{"spent":false},{"spent":true,"txid":"$close","vin":0,"status":{"confirmed":true}}]"""
        routes["/tx/$close"] = """{"vout":[$lspOutput]}"""
        val recovery = recovery()
        recovery.start(funding, null)
        recovery.runNow()
        assertEquals(funding, recovery.state.fundingTxid)
    }

    @Test
    fun aZeroFeeEstimateSweepsAtTheFloor() {
        closePaysUs()
        val recovery = recovery()
        recovery.start(funding, 0)
        recovery.runNow()
        closeConfirmed()
        feeRate = 0L
        recovery.runNow()
        val sweep = Transaction.read(posted.single())
        assertTrue(94_467 - sweep.txOut.single().amount.sat >= (sweep.weight() + 3) / 4)
    }

    /** After a restore the saved funding txid is checked until the LSP's close shows up. */
    @Test
    fun aRestoreWaitsForTheLspCloseThenSweeps() {
        routes["/tx/$funding/outspends"] = """[{"spent":false}]"""
        val recovery = recovery()
        recovery.startAfterRestore(funding, 0, repeat = true)
        recovery.runNow()
        assertTrue(recovery.state.active)
        assertEquals(0, recovery.pendingSats)

        // The LSP closes after the restored node reconnects.
        closePaysUs()
        clock += ToRemoteRecovery.backoffMs(1)
        recovery.runNow()
        assertEquals(94_467, recovery.pendingSats)

        closeConfirmed()
        afterSettleInterval()
        recovery.runNow()
        assertEquals(1, posted.size)

        routes["/tx/$close/outspend/3"] =
            """{"spent":true,"txid":"sweep","status":{"confirmed":true}}"""
        afterSettleInterval()
        recovery.runNow()
        assertFalse(recovery.state.active)
    }

    @Test
    fun aOneTimeRestoreCheckStopsWhenNothingIsFound() {
        routes["/tx/$funding/outspends"] = """[{"spent":false}]"""
        val recovery = recovery()
        recovery.startAfterRestore(funding, 0, repeat = false)
        recovery.runNow()
        assertFalse(recovery.state.active)
    }

    @Test
    fun aOneTimeRestoreCheckIsRetriedWhileTheExplorerIsDown() {
        val recovery = recovery()
        recovery.startAfterRestore(funding, 0, repeat = false)
        recovery.runNow()
        assertEquals(funding, recovery.state.fundingTxid)

        closePaysUs()
        clock += ToRemoteRecovery.backoffMs(1)
        recovery.runNow()
        assertEquals(94_467, recovery.pendingSats)
    }

    @Test
    fun aFundingTxNoExplorerKnowsIsNotSpent() {
        missing += "/tx/$funding/outspends"
        val recovery = recovery()
        recovery.startAfterRestore(funding, 0, repeat = false)
        recovery.runNow()
        assertFalse(recovery.state.active)
        assertEquals(funding, recovery.state.checkedFundingTxid)
    }

    @Test
    fun aRestoreDuringASweepStopsIt() {
        closePaysUs()
        val recovery = recovery()
        recovery.start(funding, 0)
        recovery.runNow()
        closeConfirmed()
        // The restore lands while the sweep asks the node for an address. It looks for the close
        // of the saved funding txid again, with the restored wallet's keys.
        runBlocking {
            recovery.run(
                { keys },
                {
                    recovery.startAfterRestore(funding, 0, repeat = true)
                    address
                },
                { feeRate },
            )
        }
        assertNull(recovery.state.destination)
        assertTrue(posted.isEmpty())
        assertTrue(swept.isEmpty())
        // Not searched with the replaced wallet's keys.
        assertTrue(recovery.state.found.isEmpty())
        assertEquals(funding, recovery.state.fundingTxid)
    }

    @Test
    fun aNativeLibraryThatFailsToLoadDoesNotCrash() {
        val recovery = recovery()
        recovery.start(funding, 0)
        // As when R8 strips secp256k1's JNI loader.
        runBlocking {
            recovery.run({ throw ExceptionInInitializerError() }, { address }, { feeRate })
        }
        assertTrue(recovery.state.active)
    }

    @Test
    fun aRestoreWithoutAFundingTxidLooksForNothing() {
        val recovery = recovery()
        recovery.startAfterRestore(null, null, repeat = true)
        recovery.runNow()
        assertFalse(recovery.state.active)
        assertTrue(requested.isEmpty())
    }

    @Test
    fun aRestoreStartsOver() {
        closePaysUs()
        val recovery = recovery()
        recovery.start(funding, 0)
        recovery.runNow()
        closeConfirmed()
        recovery.runNow()
        assertEquals(address, recovery.state.destination)

        val other = "dd".repeat(32)
        recovery.startAfterRestore(other, 1, repeat = true)
        assertTrue(recovery.state.found.isEmpty())
        assertNull(recovery.state.destination)
        assertNull(recovery.state.checkedFundingTxid)
        assertEquals(other, recovery.state.fundingTxid)
    }

    @Test
    fun deduplicatesSharedCloseTxidAcrossFundingOutputsAndSweepsAll() {
        val secondOurs = "0020ebc7c7f178b97ab61b89d7e483287ea3393bea45b8770067dfb9c26f33631634"
        routes["/tx/$funding"] =
            """{"vout":[{"scriptpubkey":"$p2wsh","value":100000},{"scriptpubkey":"$p2wsh","value":100000}]}"""
        routes["/tx/$funding/outspends"] =
            """[{"spent":true,"txid":"$close","vin":0,"status":{"confirmed":true}},{"spent":true,"txid":"$close","vin":1,"status":{"confirmed":true}}]"""
        routes["/tx/$close"] =
            """{"vout":[{"scriptpubkey":"$ours","value":94467},{"scriptpubkey":"$secondOurs","value":95000}]}"""
        routes["/tx/$close/outspends"] = """[{"spent":false},{"spent":false}]"""

        val recovery = recovery()
        recovery.start(funding, null)
        recovery.runNow()

        assertEquals(2, recovery.state.found.size)
        assertEquals(1, requested.count { it == "/tx/$close" })
        assertEquals(1, requested.count { it == "/tx/$close/outspends" })

        routes["/tx/$close/outspend/0"] = """{"spent":false}"""
        routes["/tx/$close/outspend/1"] = """{"spent":false}"""
        routes["/tx/$close/status"] = """{"confirmed":true}"""
        afterSettleInterval()
        recovery.runNow()

        assertEquals(1, requested.count { it == "/tx/$close/status" })
        assertEquals(2, posted.size)
        assertEquals(2, swept.size)
    }
}
