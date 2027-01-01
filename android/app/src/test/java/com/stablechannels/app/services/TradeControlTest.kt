package com.stablechannels.app.services

import com.stablechannels.app.util.signedEnvelope
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

private const val PEER = "peer"

/** The LSP's SYNC message. Its rejections are covered by `TradeRejectionProtocolTest`. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class TradeControlTest {
    private val identifier = "ab".repeat(32)
    private val ids = listOf("trade_id", "trade_payment_id", "request_hash")
    private var signatureChecks = 0

    private fun sync(change: JSONObject.() -> Unit = {}) =
        JSONObject()
            .put("type", "SYNC_V1")
            .put("channel_id", identifier)
            .put("user_channel_id", "7")
            .put("expected_usd", 25.0)
            .put("backing_sats", 31_250)
            .put("sync_version", 4)
            .apply(change)

    private fun parse(payload: JSONObject, accept: Boolean = true): TradeControlMessage? {
        val bytes = signedEnvelope(payload.toString(), "valid").toByteArray()
        return TradeControl.parseSignedControl(bytes, PEER) { signed, signature, peer ->
            signatureChecks++
            accept &&
                signed.contentEquals(payload.toString().toByteArray()) &&
                signature == "valid" &&
                peer == PEER
        }
    }

    private fun assertRefusedBeforeSignature(name: String, payload: JSONObject) {
        signatureChecks = 0
        assertNull(name, parse(payload))
        assertEquals("$name reached the signature check", 0, signatureChecks)
    }

    @Test
    fun aSignedSyncIsRead() {
        val expected = TradeControlMessage.Sync(identifier, "7", 25.0, 31_250, 4, null)
        assertEquals(expected, parse(sync()))
        assertNull("wrong signature", parse(sync(), accept = false))
    }

    @Test
    fun aSyncCarriesAllThreeTradeIdsOrNone() {
        val whole = sync { ids.forEach { put(it, identifier) } }
        val correlation = TradeCorrelation(identifier, identifier, identifier)
        assertEquals(correlation, (parse(whole) as TradeControlMessage.Sync).correlation)
        // A null id is the same as a missing one.
        val empty = sync { ids.forEach { put(it, JSONObject.NULL) } }
        assertNull((parse(empty) as TradeControlMessage.Sync).correlation)
        for (id in ids) {
            assertRefusedBeforeSignature("no $id", JSONObject("$whole").apply { remove(id) })
            assertRefusedBeforeSignature("bad $id", JSONObject("$whole").put(id, "AB".repeat(32)))
        }
    }

    @Test
    fun aTargetUnderACentIsReadAsZero() {
        val message = parse(sync { put("expected_usd", 0.004) }) as TradeControlMessage.Sync
        assertEquals(0.0, message.expectedUsd, 0.0)
    }

    @Test
    fun aSyncWithABadFieldNeverReachesTheSignatureCheck() {
        val bad =
            listOf<Pair<String, Any>>(
                "type" to "SYNC_V2",
                "channel_id" to "AB".repeat(32),
                "channel_id" to "ab",
                "user_channel_id" to " ",
                "expected_usd" to -1.0,
                "expected_usd" to true,
                "expected_usd" to "25",
                "backing_sats" to -1,
                "backing_sats" to 1.5,
                "sync_version" to 0,
                "sync_version" to 1.5,
            )
        for ((key, value) in bad) {
            assertRefusedBeforeSignature("$key = $value", sync { put(key, value) })
        }
        for (key in listOf("type", "expected_usd", "backing_sats", "sync_version")) {
            assertRefusedBeforeSignature("no $key", sync { remove(key) })
        }
    }

    @Test
    fun brokenTextInsideAValidMessageIsRefused() {
        val whole = signedEnvelope(sync { put("user_channel_id", "7~") }.toString(), "valid")
        val bytes = whole.toByteArray()
        assertNotNull(TradeControl.parseSignedControl(bytes, PEER) { _, _, _ -> true })
        bytes[whole.indexOf('~')] = 0xC3.toByte()
        assertNull(TradeControl.parseSignedControl(bytes, PEER) { _, _, _ -> true })
    }

    @Test
    fun anIdentifierIsSixtyFourLowercaseHexDigits() {
        assertEquals(true, TradeProtocol.isCanonicalIdentifier("0123456789abcdef".repeat(4)))
        for (bad in
            listOf(
                "",
                "ab",
                "g".repeat(64),
                "AB".repeat(32),
                "/".repeat(64),
                ":".repeat(64),
            )) assertFalse(bad, TradeProtocol.isCanonicalIdentifier(bad))
    }
}
