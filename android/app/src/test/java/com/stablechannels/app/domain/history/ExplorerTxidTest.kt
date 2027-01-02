package com.stablechannels.app.domain.history

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class ExplorerTxidTest {
    private val txid = "aB".repeat(32)

    @Test
    fun `a stored transaction id is used without its output number`() {
        assertEquals(txid, payment(txid = txid).explorerTxid())
        assertEquals(txid, payment(type = "channel_close", txid = " $txid :1").explorerTxid())
    }

    @Test
    fun `an onchain payment without one can carry it in its payment id`() {
        assertEquals(txid, payment(type = "onchain", paymentId = txid).explorerTxid())
        assertEquals(
            txid,
            payment(type = "onchain", paymentId = "onchain_receive_$txid", txid = "")
                .explorerTxid(),
        )
    }

    @Test
    fun `anything else is not a transaction id`() {
        assertNull(payment(type = "onchain").explorerTxid())
        assertNull(payment(type = "onchain", paymentId = "onchain_receive_12").explorerTxid())
        assertNull(payment(type = "lightning", paymentId = txid).explorerTxid())
        assertNull(payment(type = "splice_in", txid = "g".repeat(64)).explorerTxid())
    }
}
