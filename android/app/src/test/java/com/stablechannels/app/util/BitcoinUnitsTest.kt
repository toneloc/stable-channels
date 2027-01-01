package com.stablechannels.app.util

import com.stablechannels.app.models.Bitcoin
import com.stablechannels.app.models.USD
import org.junit.Assert.assertEquals
import org.junit.Test

class BitcoinUnitsTest {
    @Test
    fun satsAndMsatsBecomeDollarsAtThePrice() {
        assertEquals(50.0, BitcoinUnits.usdFromSats(100_000, 50_000.0), 1e-12)
        assertEquals(50.0, BitcoinUnits.usdFromMsats(100_000_000, 50_000.0), 1e-12)
        // Part of a sat still counts.
        assertEquals(0.0015, BitcoinUnits.usdFromMsats(1_500, 100_000.0), 1e-15)
        assertEquals(-50.0, BitcoinUnits.usdFromSats(-100_000, 50_000.0), 1e-12)
        assertEquals(0.0, BitcoinUnits.usdFromSats(100_000, 0.0), 0.0)
    }

    @Test
    fun dollarsBecomeSatsWithoutRounding() {
        assertEquals(10_000.0, BitcoinUnits.satsFromUsd(10.0, 100_000.0), 1e-9)
        assertEquals(100_000_000.0 / 3.0, BitcoinUnits.satsFromUsd(1.0, 3.0), 1e-6)
    }

    @Test
    fun theModelsUseTheSameNumbers() {
        val price = 87_654.32
        assertEquals(
            BitcoinUnits.usdFromSats(12_345, price),
            USD.fromBitcoin(Bitcoin(12_345), price).amount,
            0.0,
        )
        // Whole msats, rounded down, whichever way the money moves.
        assertEquals(100_000_000L, USD(100.0).toMsats(100_000.0))
        assertEquals(33_333L, USD(1.0).toMsats(3_000_000.0))
        assertEquals(33_333L, USD(-1.0).toMsats(3_000_000.0))
    }
}
