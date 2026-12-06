package com.stablechannels.app.services

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class KeysendPreimageTest {
    @Test
    fun paymentIdIsTheSha256OfThePreimage() {
        val preimage = KeysendPreimage.of(ByteArray(32))
        assertEquals("00".repeat(32), preimage.hex)
        assertEquals(
            "66687aadf862bd776c8fc18b8e9f8e20089714856ee233b3902a591d0d5f2925",
            preimage.paymentId,
        )
    }

    @Test
    fun randomPreimagesGiveDistinctCanonicalIds() {
        val a = KeysendPreimage.random()
        val b = KeysendPreimage.random()
        assertTrue(TradeProtocol.isCanonicalIdentifier(a.hex))
        assertTrue(TradeProtocol.isCanonicalIdentifier(a.paymentId))
        assertNotEquals(a.hex, b.hex)
        assertNotEquals(a.paymentId, b.paymentId)
    }
}
