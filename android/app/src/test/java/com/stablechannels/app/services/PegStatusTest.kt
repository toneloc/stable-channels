package com.stablechannels.app.services

import com.stablechannels.app.models.Bitcoin
import com.stablechannels.app.models.StableChannel
import com.stablechannels.app.models.USD
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class PegStatusTest {
    private val channel =
        StableChannel(
            expectedUSD = USD(100.0),
            backingSats = 100_000,
            stableReceiverBTC = Bitcoin(200_000),
        )

    @Test
    fun `peg status needs a price and a stable position`() {
        assertNull(StabilityService.pegStatus(channel, 0.0))
        assertNull(StabilityService.pegStatus(channel, Double.NaN))
        assertNull(StabilityService.pegStatus(StableChannel(), 100_000.0))
        val status = StabilityService.pegStatus(channel, 200_000.0)!!
        assertEquals(StabilityService.checkStabilityAction(channel, 200_000.0), status)
        assertEquals(StabilityService.StabilityAction.PAY, status.action)
    }
}
