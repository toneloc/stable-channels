package com.stablechannels.app.services

import android.content.Context
import com.stablechannels.app.models.StableChannel
import com.stablechannels.app.models.USD
import com.stablechannels.app.support.fake
import com.stablechannels.app.util.Constants
import java.io.File
import org.json.JSONObject
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Test
import org.junit.runner.RunWith
import org.lightningdevkit.ldknode.ChannelDetails
import org.lightningdevkit.ldknode.CustomTlvRecord
import org.lightningdevkit.ldknode.Node
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class TradeServiceTest {
    @Test
    fun aTradeSendsTheExactTextThatWasSigned() {
        val context = RuntimeEnvironment.getApplication() as Context
        val dbPath = File(Constants.userDataDir(context), "stablechannels.db").absolutePath
        context.deleteDatabase(dbPath)
        val channelId = "ab".repeat(32)
        val channel =
            fake<ChannelDetails> { name, _ ->
                when (name) {
                    "getUserChannelId" -> "7"
                    "isChannelReady" -> true
                    "getOutboundCapacityMsat",
                    "getInboundCapacityMsat" -> 200_000_000L
                    else -> null
                }
            }
        val node =
            fake<Node> { name, _ ->
                if (name == "listChannels") listOf(channel) else null
            }
        var signed = byteArrayOf()
        var sent = emptyList<CustomTlvRecord>()
        val nodeService =
            fake<NodeService> { name, args ->
                when (name) {
                    "getNode" -> node
                    "signMessage" -> "sig".also { signed = args[0] as ByteArray }
                    "sendKeysendWithTLV" -> {
                        @Suppress("UNCHECKED_CAST")
                        sent = args[2] as List<CustomTlvRecord>
                        "ee".repeat(32)
                    }
                    else -> null
                }
            }
        DatabaseService(context).use { db ->
            val books =
                StableChannel(
                    channelId = channelId,
                    userChannelId = "7",
                    counterparty = "02" + "11".repeat(32),
                    expectedUSD = USD(100.0),
                    backingSats = 100_000L,
                )
            val result = TradeService(nodeService, db).executeBuy(books, 50.0, 0.5, 100_000.0)
            assertEquals(50.0, result.newExpectedUSD, 0.0)
        }

        val envelope = JSONObject(String(sent.single().value))
        assertEquals("sig", envelope.getString("signature"))
        assertArrayEquals(signed, envelope.getString("payload").toByteArray())
        assertEquals(channelId, JSONObject(String(signed)).getString("channel_id"))
    }
}
