package com.stablechannels.app.util

import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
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

    @Test
    fun onlyWholeNumbersAreReadAsIntegers() {
        val json =
            JSONObject("""{"i":4,"l":1786310000000,"n":-1,"f":1.5,"t":"4","b":true,"z":null}""")
        assertEquals(4L, json.integerOrNull("i"))
        assertEquals(1_786_310_000_000L, json.integerOrNull("l"))
        assertEquals(-1L, json.integerOrNull("n"))
        for (key in listOf("f", "t", "b", "z", "missing")) assertNull(key, json.integerOrNull(key))
    }
}
