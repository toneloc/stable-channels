package com.stablechannels.app.domain.history

import org.junit.Assert.assertEquals
import org.junit.Test

class PaymentLabelsTest {
    @Test
    fun `every stored type has one name and an unknown one shows as stored`() {
        val names =
            mapOf(
                "stability" to "Stability",
                "lightning" to "Lightning",
                "lnurl" to "Lightning",
                "bolt12" to "Bolt12",
                "onchain" to "Onchain",
                "splice_in" to "Splice In",
                "splice_out" to "Splice Out",
                "channel_close" to "Channel Close",
                "something_new" to "something_new",
            )
        names.forEach { (type, name) -> assertEquals(name, payment(type = type).typeLabel) }
    }

    @Test
    fun `a payment says which way it went`() {
        assertEquals("Received", payment().directionLabel)
        assertEquals("Sent", payment(direction = "sent").directionLabel)
    }

    @Test
    fun `a conversion says which way it went, and an unknown action shows as stored`() {
        assertEquals("USD → BTC", trade(action = "buy").actionLabel)
        assertEquals("BTC → USD", trade(action = "sell").actionLabel)
        assertEquals("swap", trade(action = "swap").actionLabel)
    }
}
