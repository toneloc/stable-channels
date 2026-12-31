package com.stablechannels.app.services

import android.database.sqlite.SQLiteDatabase
import androidx.core.database.sqlite.transaction
import com.stablechannels.app.domain.PriceCandlePolicy
import com.stablechannels.app.models.DailyPriceRecord
import com.stablechannels.app.util.lowerBound

/** Batched price backfill helpers that check existing rows once per transaction. */
internal object PriceBackfill {
    private const val HOURLY_DEDUP_WINDOW_SECS = 1800L

    fun ensureIndexes(db: SQLiteDatabase) {
        val hasTable =
            db.rawQuery(
                    "SELECT 1 FROM sqlite_master WHERE type='table' AND name='price_history' LIMIT 1",
                    null,
                )
                .use { it.moveToFirst() }
        if (hasTable) {
            db.execSQL(
                "CREATE INDEX IF NOT EXISTS idx_price_history_timestamp ON price_history(timestamp)"
            )
        }
    }

    fun backfillHourlyPrices(db: SQLiteDatabase, input: List<Pair<Long, Double>>): Int {
        // Out-of-range stamps are dropped here too, so the window math below cannot overflow.
        val candles = input.filter { PriceCandlePolicy.isStorable(it.first) }
        if (candles.isEmpty()) return 0
        var minTs = Long.MAX_VALUE
        var maxTs = Long.MIN_VALUE
        for ((ts, _) in candles) {
            if (ts < minTs) minTs = ts
            if (ts > maxTs) maxTs = ts
        }
        var count = 0
        db.transaction {
            val known =
                rawQuery(
                        "SELECT timestamp FROM price_history WHERE timestamp BETWEEN ? AND ? ORDER BY timestamp ASC",
                        arrayOf(
                            (minTs - HOURLY_DEDUP_WINDOW_SECS).toString(),
                            (maxTs + HOURLY_DEDUP_WINDOW_SECS).toString(),
                        ),
                    )
                    .use { c ->
                        ArrayList<Long>(c.count).apply {
                            while (c.moveToNext()) add(c.getLong(0))
                        }
                    }
            compileStatement(
                    "INSERT OR IGNORE INTO price_history (price, source, timestamp) VALUES (?, 'kraken_ohlc', ?)"
                )
                .use { insertStmt ->
                    for ((ts, price) in candles) {
                        val nearest = known.lowerBound(ts - HOURLY_DEDUP_WINDOW_SECS)
                        if (
                            nearest < known.size && known[nearest] <= ts + HOURLY_DEDUP_WINDOW_SECS
                        ) {
                            continue
                        }
                        insertStmt.clearBindings()
                        insertStmt.bindDouble(1, price)
                        insertStmt.bindLong(2, ts)
                        if (insertStmt.executeInsert() != -1L) {
                            known.add(known.lowerBound(ts), ts)
                            count++
                        }
                    }
                }
        }
        return count
    }

    fun backfillDailyPrices(db: SQLiteDatabase, prices: List<DailyPriceRecord>): Int {
        if (prices.isEmpty()) return 0
        var minDate = prices[0].date
        var maxDate = prices[0].date
        for (i in 1 until prices.size) {
            val date = prices[i].date
            if (date < minDate) minDate = date
            if (date > maxDate) maxDate = date
        }
        var count = 0
        db.transaction {
            val known =
                rawQuery(
                        "SELECT date FROM daily_prices WHERE date BETWEEN ? AND ?",
                        arrayOf(minDate, maxDate),
                    )
                    .use { c ->
                        HashSet<String>(c.count * 2 + 1).apply {
                            while (c.moveToNext()) add(c.getString(0))
                        }
                    }
            compileStatement(
                    "INSERT OR REPLACE INTO daily_prices (date, open, high, low, close, volume, source) VALUES (?, ?, ?, ?, ?, ?, 'kraken_ohlc')"
                )
                .use { stmt ->
                    for (p in prices) {
                        if (known.add(p.date)) count++
                        stmt.clearBindings()
                        stmt.bindString(1, p.date)
                        stmt.bindDouble(2, p.open)
                        stmt.bindDouble(3, p.high)
                        stmt.bindDouble(4, p.low)
                        stmt.bindDouble(5, p.close)
                        if (p.volume != null) {
                            stmt.bindDouble(6, p.volume)
                        } else {
                            stmt.bindNull(6)
                        }
                        stmt.executeInsert()
                    }
                }
        }
        return count
    }
}
