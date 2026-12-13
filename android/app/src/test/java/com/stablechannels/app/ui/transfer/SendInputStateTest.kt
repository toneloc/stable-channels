package com.stablechannels.app.ui.transfer

import com.stablechannels.app.domain.send.BitcoinNetwork
import com.stablechannels.app.domain.send.DecodedBolt11
import com.stablechannels.app.domain.send.DecodedBolt12
import com.stablechannels.app.domain.send.LightningInvoiceDecoder
import com.stablechannels.app.domain.send.PaymentDestinationClassifier
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** Decodes only the strings registered here; JVM tests cannot load the node library. */
private class FakeDecoder(private val invoices: Map<String, DecodedBolt11>) :
    LightningInvoiceDecoder {
    override fun decodeBolt11(raw: String): DecodedBolt11? = invoices[raw]

    override fun decodeBolt12(raw: String): DecodedBolt12? = null
}

class SendInputStateTest {
    private companion object {
        const val MAINNET_ADDRESS = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq"
        const val TESTNET_ADDRESS = "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx"
        const val BAD_CHECKSUM = "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t5"
        const val MAINNET_INVOICE = "lnbc2500u1fakemainnetinvoice"
        const val REGTEST_INVOICE = "lnbcrt500n1fakeregtestinvoice"
    }

    private val classifier =
        PaymentDestinationClassifier(
            FakeDecoder(
                mapOf(
                    MAINNET_INVOICE to DecodedBolt11(BitcoinNetwork.BITCOIN, 250_000_000),
                    REGTEST_INVOICE to DecodedBolt11(BitcoinNetwork.REGTEST, 50_000),
                    "lntb1faketestnetinvoice" to DecodedBolt11(BitcoinNetwork.TESTNET, null),
                )
            )
        )

    private fun state(raw: String) = sendInputState(raw, BitcoinNetwork.BITCOIN, classifier)

    private fun rejected(raw: String) = (state(raw) as SendInputState.Rejected).message

    @Test
    fun `valid mainnet address and invoice are recognised`() {
        val address = state(MAINNET_ADDRESS) as SendInputState.Recognised
        assertEquals(InputType.ONCHAIN, address.type)
        assertEquals(InputType.BOLT11, (state(MAINNET_INVOICE) as SendInputState.Recognised).type)
    }

    @Test
    fun `an address with a bad checksum is rejected`() {
        assertEquals(SendInputMessages.INVALID_ONCHAIN, rejected("bc1qthisisnotavalidaddress"))
        assertEquals(SendInputMessages.INVALID_ONCHAIN, rejected(BAD_CHECKSUM))
    }

    @Test
    fun `a testnet address is rejected on mainnet`() {
        assertEquals(SendInputMessages.WRONG_NETWORK, rejected(TESTNET_ADDRESS))
    }

    @Test
    fun `a testnet address is recognised on testnet`() {
        val result = sendInputState(TESTNET_ADDRESS, BitcoinNetwork.TESTNET, classifier)
        assertTrue(result is SendInputState.Recognised)
    }

    @Test
    fun `invoices that do not decode or belong to another network are rejected`() {
        assertEquals(SendInputMessages.INVALID_INVOICE, rejected("lnbc1fakeinvoice"))
        assertEquals(SendInputMessages.INVALID_INVOICE, rejected("lntb1notregistered"))
        assertEquals(SendInputMessages.WRONG_NETWORK, rejected(REGTEST_INVOICE))
        assertEquals(SendInputMessages.WRONG_NETWORK, rejected("lntb1faketestnetinvoice"))
    }

    @Test
    fun `unrecognised text gets a message and blank input none`() {
        assertEquals(SendInputMessages.UNRECOGNIZED, rejected("hello"))
        assertEquals(SendInputState.Empty, state(""))
        assertEquals(SendInputState.Empty, state("   "))
    }

    @Test
    fun `a typed URI gives the same result as the scanned payload`() {
        for (uri in
            listOf(
                "bitcoin:$MAINNET_ADDRESS",
                "BITCOIN:$MAINNET_ADDRESS?amount=0.001",
                "bitcoin://$MAINNET_ADDRESS",
            )) {
            val result = state(uri) as SendInputState.Recognised
            assertEquals(uri, InputType.ONCHAIN, result.type)
            assertEquals(MAINNET_ADDRESS, result.payload)
        }
        val invoice = state("lightning:$MAINNET_INVOICE") as SendInputState.Recognised
        assertEquals(InputType.BOLT11, invoice.type)
        assertEquals(MAINNET_INVOICE, invoice.payload)
        assertEquals(SendInputMessages.WRONG_NETWORK, rejected("bitcoin:$TESTNET_ADDRESS"))
    }

    @Test
    fun `a URI with an unmet required parameter is rejected`() {
        assertEquals(
            SendInputMessages.CANT_PAY,
            rejected("bitcoin:$MAINNET_ADDRESS?req-somethingnew=1"),
        )
    }

    @Test
    fun `amount is cleared when the destination changes or the field empties`() {
        val a = state(MAINNET_ADDRESS) as SendInputState.Recognised
        val b = state(MAINNET_INVOICE) as SendInputState.Recognised

        val first = amountOwnerAfter(null, a)
        assertEquals(a.key, first.key)

        // Same destination again, e.g. a URI prefix or whitespace added: keep the amount.
        val same =
            amountOwnerAfter(
                a.key,
                state(" bitcoin:$MAINNET_ADDRESS ") as SendInputState.Recognised,
            )
        assertFalse(same.clearAmount)

        val changed = amountOwnerAfter(a.key, b)
        assertTrue(changed.clearAmount)
        assertEquals(b.key, changed.key)

        val emptied = amountOwnerAfter(a.key, SendInputState.Empty)
        assertTrue(emptied.clearAmount)
        assertNull(emptied.key)
    }

    @Test
    fun `fixing a typo in the same destination keeps the amount`() {
        val a = state(MAINNET_ADDRESS) as SendInputState.Recognised
        val broken = amountOwnerAfter(a.key, state(MAINNET_ADDRESS.dropLast(1)))
        assertFalse(broken.clearAmount)
        assertEquals(a.key, broken.key)
        assertFalse(amountOwnerAfter(broken.key, a).clearAmount)
    }
}
