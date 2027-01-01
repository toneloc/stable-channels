package com.stablechannels.app.util

/** The one place sats and dollars are converted. Callers check the price and pick the rounding. */
object BitcoinUnits {
    fun usdFromSats(sats: Long, price: Double): Double =
        sats.toDouble() / Constants.SATS_IN_BTC * price

    fun usdFromMsats(msats: Long, price: Double): Double =
        msats.toDouble() / 1000.0 / Constants.SATS_IN_BTC * price

    fun satsFromUsd(usd: Double, price: Double): Double = usd / price * Constants.SATS_IN_BTC
}
