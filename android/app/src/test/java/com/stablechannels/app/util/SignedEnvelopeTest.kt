package com.stablechannels.app.util

import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner

@RunWith(RobolectricTestRunner::class)
class SignedEnvelopeTest {
    @Test
    fun theEnvelopeCarriesTheSignedTextUnchanged() {
        assertEquals("""{"payload":"p","signature":"s"}""", signedEnvelope("p", "s"))
        val payload = """{"type":"TRADE_V1","note":"a/b \"c\""}"""
        assertEquals(payload, JSONObject(signedEnvelope(payload, "s")).getString("payload"))
    }
}
