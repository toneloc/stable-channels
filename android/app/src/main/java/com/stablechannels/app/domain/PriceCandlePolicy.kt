package com.stablechannels.app.domain

/** Rules for exchange price candles before they are stored. */
object PriceCandlePolicy {
    /**
     * 2100-01-01 UTC. A candle stamped later is bad data, and the cap keeps the 30 minute duplicate
     * window in the backfill far from Long overflow.
     */
    const val LATEST_TIMESTAMP = 4_102_444_800L

    fun isStorable(timestamp: Long): Boolean = timestamp in 1..LATEST_TIMESTAMP

    /** Prices are positive, and the day opens and closes inside its own low and high. */
    fun isConsistentDay(open: Double, high: Double, low: Double, close: Double): Boolean =
        low > 0 && high >= low && open in low..high && close in low..high
}
