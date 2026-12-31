package com.stablechannels.app.services

import android.content.ContentValues
import android.content.Context
import android.database.Cursor
import android.database.sqlite.SQLiteDatabase
import android.database.sqlite.SQLiteException
import android.database.sqlite.SQLiteOpenHelper
import androidx.core.database.sqlite.transaction
import com.stablechannels.app.models.*
import com.stablechannels.app.util.Constants
import com.stablechannels.app.util.HistoricalPrices
import java.io.File

data class PaymentPersistenceResult(
    val insertedRowId: Long?,
    val backingSats: Long?,
) {
    val isNewPayment: Boolean
        get() = insertedRowId != null
}

enum class TradeControlApplyStatus {
    APPLIED,
    DUPLICATE,
    INVALID,
    RETRY,
}

data class TradeControlApplyResult(
    val status: TradeControlApplyStatus,
    val localBackingSats: Long? = null,
    val peerBackingSats: Long? = null,
    val paymentId: String? = null,
    val action: String? = null,
    val allocationApplied: Boolean? = null,
)

/**
 * A backing update targeted a user_channel_id with no channels row. Callers can recreate the row
 * from in-memory state and retry, unlike generic persistence failures.
 */
class MissingChannelRowException(userChannelId: String) :
    IllegalStateException("No channel row for user_channel_id=$userChannelId")

/**
 * Rollback signal for [DatabaseService.assignPendingSpliceTxid]: thrown to roll back the whole
 * transaction (including any conflicting-row delete) if the final txid assignment doesn't land.
 * Never escapes the function — always caught internally.
 */
private object SpliceTxidAssignmentAbortedException : Exception()

/**
 * Durable marker for an in-flight outgoing stability payment (single row, id = 1). An empty
 * paymentId means the keysend outcome is not yet known. plannedPaymentId is the id the keysend
 * gets, saved before it is sent; userChannelId is the channel whose books it settles. Both are null
 * on a marker saved by an older build.
 */
data class PendingStabilitySend(
    val paymentId: String,
    val amountMsat: Long,
    val price: Double,
    val createdAt: Long,
    val plannedPaymentId: String? = null,
    val userChannelId: String? = null,
)

/** A verified SYNC_V1 the app kept because it arrived without a trusted price. */
data class DeferredSyncMessage(val paymentHash: String, val sync: TradeControlMessage.Sync)

/** [restored]: the debit was put back; false when a newer change to the backing was kept. */
data class StabilityPaymentRollback(val restored: Boolean)

private data class BookedStabilityDebit(
    val id: Long,
    val userChannelId: String?,
    val backingBefore: Long?,
    val backingAfter: Long?,
)

class DatabaseService(context: Context) :
    SQLiteOpenHelper(
        context,
        File(Constants.userDataDir(context), DB_FILENAME).absolutePath,
        null,
        DB_VERSION,
    ) {
    companion object {
        /** No newer sync or trade result has reached the mark's channel (table alias `a`). */
        private const val LSP_BOOKS_UNANSWERED =
            "EXISTS (SELECT 1 FROM channels c WHERE c.user_channel_id = a.user_channel_id " +
                "AND c.sync_version <= a.sync_version)"

        private const val DB_FILENAME = "stablechannels.db"
        internal const val DB_VERSION = 4
        internal const val PENDING_SPLICE_WITHOUT_TXID_TIMEOUT_SECS = 10 * 60L

        /**
         * Whether a negotiated LSP splice names the Move [row] and none named it at or before the
         * one `?` cutoff: the Move waits for that splice for at most a day from the first one that
         * named it, so a later one (an RBF of it, or a new splice) cannot extend it.
         */
        internal fun heldByLspSpliceSql(row: String) =
            "EXISTS (SELECT 1 FROM lsp_splices l WHERE l.move_row_id = $row AND l.status = 'negotiated' " +
                "AND NOT EXISTS (SELECT 1 FROM lsp_splices f WHERE f.move_row_id = $row AND f.created_at <= ?))"

        // Nodes drop unconfirmed transactions after about two weeks.
        internal const val STALE_PENDING_ONCHAIN_SECS = 14 * 86400L

        /**
         * How far before a placeholder's creation the wallet may first have seen its deposit: the
         * wallet learns of a transaction, then the balance change creates the placeholder.
         */
        internal const val RECEIVE_ADOPTION_SLACK_SECS = 600L

        /**
         * How long after a merged placeholder its deposits' own rows may be recorded. Recovery runs
         * every 5 minutes, so this allows a retry; later rows are other deposits.
         */
        internal const val MERGED_RECEIVE_WINDOW_SECS = 600L
        internal const val PRICE_HISTORY_RETENTION_SECONDS = 90 * 86400L

        /**
         * The send marker row [marker] was read from. A newer send's row has its own planned id and
         * claim time; a marker saved by an older build has no planned id.
         */
        internal fun samePendingSend(marker: PendingStabilitySend): Pair<String, Array<String>> {
            val where = "id = 1 AND created_at = ? AND amount_msat = ?"
            val args = arrayOf(marker.createdAt.toString(), marker.amountMsat.toString())
            val planned = marker.plannedPaymentId
            return if (planned == null) "$where AND planned_payment_id IS NULL" to args
            else "$where AND planned_payment_id = ?" to args + planned
        }

        /**
         * IF NOT EXISTS, and the column added on open, so either process (main app or background
         * service) can set it up, including on databases created before either existed.
         */
        internal fun createPendingStabilitySendTable(db: SQLiteDatabase) {
            db.execSQL(
                """
                CREATE TABLE IF NOT EXISTS pending_stability_send (
                    id INTEGER PRIMARY KEY CHECK (id = 1),
                    payment_id TEXT NOT NULL,
                    amount_msat INTEGER NOT NULL,
                    price REAL NOT NULL,
                    created_at INTEGER NOT NULL,
                    planned_payment_id TEXT,
                    user_channel_id TEXT
                )
            """
            )
            for (column in listOf("planned_payment_id", "user_channel_id")) {
                if (pendingSendHasColumn(db, column)) continue
                try {
                    db.execSQL("ALTER TABLE pending_stability_send ADD COLUMN $column TEXT")
                } catch (e: SQLiteException) {
                    // Another open of this database added it first.
                    if (!pendingSendHasColumn(db, column)) throw e
                }
            }
        }

        /** Saves on payment row [rowId] the backing a sent stability payment debited. */
        internal fun saveStabilityDebit(
            db: SQLiteDatabase,
            rowId: Long,
            userChannelId: String,
            backingBefore: Long,
            backingAfter: Long,
        ) {
            db.execSQL(
                "UPDATE payments SET user_channel_id = ?, backing_sats_before = ?, backing_sats_after = ? WHERE id = ?",
                arrayOf<Any>(userChannelId, backingBefore, backingAfter, rowId),
            )
        }

        /**
         * A sent stability payment's channel and its backing before and after the debit, so a later
         * failure can put the debit back. Added on open, like the other new columns, so either
         * process can add them and an older build still opens the database.
         */
        internal fun addPaymentBackingColumns(db: SQLiteDatabase) {
            val have =
                db.rawQuery("PRAGMA table_info(payments)", null).use { c ->
                    buildSet { while (c.moveToNext()) add(c.getString(1)) }
                }
            // No payments table: nothing can be booked into it either.
            if (have.isEmpty()) return
            for (column in
                listOf(
                    "user_channel_id TEXT",
                    "backing_sats_before INTEGER",
                    "backing_sats_after INTEGER",
                )) {
                if (column.substringBefore(' ') in have) continue
                try {
                    db.execSQL("ALTER TABLE payments ADD COLUMN $column")
                } catch (e: SQLiteException) {
                    // Another open of this database added it first.
                    val now =
                        db.rawQuery("PRAGMA table_info(payments)", null).use { c ->
                            buildSet { while (c.moveToNext()) add(c.getString(1)) }
                        }
                    if (column.substringBefore(' ') !in now) throw e
                }
            }
        }

        private fun pendingSendHasColumn(db: SQLiteDatabase, column: String): Boolean =
            db.rawQuery("PRAGMA table_info(pending_stability_send)", null).use { c ->
                var found = false
                while (!found && c.moveToNext()) found = c.getString(1) == column
                found
            }
    }

    override fun onCreate(db: SQLiteDatabase) {
        SpliceEventRecorder.createTables(db)
        db.execSQL(
            """
            CREATE TABLE IF NOT EXISTS channels (
                channel_id TEXT PRIMARY KEY,
                user_channel_id TEXT UNIQUE,
                expected_usd REAL DEFAULT 0,
                stable_sats INTEGER DEFAULT 0,
                note TEXT,
                receiver_sats INTEGER NOT NULL DEFAULT 0,
                latest_price REAL NOT NULL DEFAULT 0.0,
                sync_version INTEGER NOT NULL DEFAULT 0,
                created_at INTEGER DEFAULT (strftime('%s','now')),
                updated_at INTEGER DEFAULT (strftime('%s','now'))
            )
        """
        )

        db.execSQL(
            """
            CREATE TABLE IF NOT EXISTS trades (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                channel_id TEXT,
                action TEXT NOT NULL,
                amount_usd REAL NOT NULL,
                amount_btc REAL NOT NULL,
                btc_price REAL NOT NULL,
                fee_usd REAL DEFAULT 0,
                payment_id TEXT,
                status TEXT DEFAULT 'pending',
                user_channel_id TEXT,
                trade_id TEXT,
                request_hash TEXT,
                request_payload TEXT,
                trade_payment_id TEXT,
                old_expected_usd REAL,
                new_expected_usd REAL,
                old_backing_sats INTEGER,
                new_backing_sats INTEGER,
                quote_price REAL,
                fee_msat INTEGER NOT NULL DEFAULT 0,
                expires_at INTEGER,
                outcome TEXT,
                reason_code TEXT,
                uncertainty_reason TEXT,
                resolved_at INTEGER,
                created_at INTEGER DEFAULT (strftime('%s','now'))
            )
        """
        )

        db.execSQL(
            """
            CREATE TABLE IF NOT EXISTS payments (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                payment_id TEXT,
                payment_type TEXT NOT NULL,
                direction TEXT NOT NULL,
                amount_msat INTEGER NOT NULL,
                amount_usd REAL,
                btc_price REAL,
                counterparty TEXT,
                status TEXT DEFAULT 'pending',
                fee_msat INTEGER DEFAULT 0,
                txid TEXT,
                address TEXT,
                confirmations INTEGER DEFAULT 0,
                created_at INTEGER DEFAULT (strftime('%s','now'))
            )
        """
        )

        db.execSQL(
            """
            CREATE TABLE IF NOT EXISTS price_history (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                price REAL NOT NULL,
                source TEXT,
                timestamp INTEGER DEFAULT (strftime('%s','now'))
            )
        """
        )

        db.execSQL(
            """
            CREATE TABLE IF NOT EXISTS daily_prices (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                date TEXT UNIQUE,
                open REAL, high REAL, low REAL, close REAL,
                volume REAL,
                source TEXT
            )
        """
        )

        db.execSQL(
            """
            CREATE TABLE IF NOT EXISTS onchain_txs (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                txid TEXT, direction TEXT, amount_sats INTEGER,
                address TEXT, btc_price REAL, status TEXT DEFAULT 'pending',
                confirmations INTEGER DEFAULT 0,
                created_at INTEGER DEFAULT (strftime('%s','now'))
            )
        """
        )

        createPendingStabilitySendTable(db)
        createStabilitySettlementsTable(db)

        db.execSQL(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_price_history_ts ON price_history(timestamp)"
        )
        db.execSQL("CREATE INDEX IF NOT EXISTS idx_payments_created ON payments(created_at)")
        db.execSQL("CREATE INDEX IF NOT EXISTS idx_trades_created ON trades(created_at)")
        createTradeIndexes(db)
        PriceBackfill.ensureIndexes(db)
        db.execSQL("CREATE INDEX IF NOT EXISTS idx_onchain_txs_created ON onchain_txs(created_at)")
        PriceBackfill.ensureIndexes(db)
        pruneHistoricalData(db)
    }

    override fun onUpgrade(db: SQLiteDatabase, oldVersion: Int, newVersion: Int) {
        if (oldVersion < 2) {
            db.execSQL("ALTER TABLE channels ADD COLUMN receiver_sats INTEGER NOT NULL DEFAULT 0")
            db.execSQL("ALTER TABLE channels ADD COLUMN latest_price REAL NOT NULL DEFAULT 0.0")
        }
        if (oldVersion < 3) {
            db.execSQL("ALTER TABLE channels ADD COLUMN sync_version INTEGER NOT NULL DEFAULT 0")
            listOf(
                    "user_channel_id TEXT",
                    "trade_id TEXT",
                    "request_hash TEXT",
                    "request_payload TEXT",
                    "trade_payment_id TEXT",
                    "old_expected_usd REAL",
                    "new_expected_usd REAL",
                    "new_backing_sats INTEGER",
                    "quote_price REAL",
                    "fee_msat INTEGER NOT NULL DEFAULT 0",
                    "expires_at INTEGER",
                    "outcome TEXT",
                    "reason_code TEXT",
                    "uncertainty_reason TEXT",
                    "resolved_at INTEGER",
                )
                .forEach { column -> db.execSQL("ALTER TABLE trades ADD COLUMN $column") }
            createTradeIndexes(db)
        }
        if (oldVersion < 4) {
            db.execSQL(
                """
                CREATE TABLE IF NOT EXISTS price_history (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    price REAL NOT NULL,
                    source TEXT,
                    timestamp INTEGER DEFAULT (strftime('%s','now'))
                )
            """
            )
            db.execSQL(
                "DELETE FROM price_history WHERE id NOT IN (SELECT MIN(id) FROM price_history GROUP BY timestamp)"
            )
            db.execSQL("DROP INDEX IF EXISTS idx_price_history_ts")
            db.execSQL(
                "CREATE UNIQUE INDEX IF NOT EXISTS idx_price_history_ts ON price_history(timestamp)"
            )
        }
    }

    override fun onOpen(db: SQLiteDatabase) {
        super.onOpen(db)
        SpliceEventRecorder.createTables(db)
        // IF NOT EXISTS so either process (main app or background service) can create it,
        // including on databases created before this table existed.
        createPendingStabilitySendTable(db)
        createStabilitySettlementsTable(db)
        createDeferredSyncTable(db)
        createAwaitingLspBooksTable(db)
        createTradeIndexes(db)
        PriceBackfill.ensureIndexes(db)
        addTradeOldBackingColumn(db)
        addPaymentBackingColumns(db)
        pruneHistoricalData(db)
    }

    /**
     * Verified, uncorrelated SYNC_V1 messages waiting for a trusted price, kept here rather than in
     * LDK's event queue, which a long price outage would hold up and then give up on.
     */
    private fun createDeferredSyncTable(db: SQLiteDatabase) {
        db.execSQL(
            """
            CREATE TABLE IF NOT EXISTS deferred_sync_messages (
                payment_hash TEXT PRIMARY KEY NOT NULL,
                channel_id TEXT NOT NULL,
                user_channel_id TEXT NOT NULL,
                expected_usd REAL NOT NULL,
                backing_sats INTEGER NOT NULL,
                sync_version INTEGER NOT NULL,
                created_at INTEGER NOT NULL DEFAULT (strftime('%s','now'))
            )
        """
        )
    }

    /** Keeps the first copy when LDK delivers the same message again. */
    fun deferSyncMessage(paymentHash: String, sync: TradeControlMessage.Sync) {
        require(sync.correlation == null) { "Only an uncorrelated sync waits for a price" }
        val cv =
            ContentValues().apply {
                put("payment_hash", paymentHash)
                put("channel_id", sync.channelId)
                put("user_channel_id", sync.userChannelId)
                put("expected_usd", sync.expectedUsd)
                put("backing_sats", sync.backingSats)
                put("sync_version", sync.syncVersion)
            }
        val row =
            writableDatabase.insertWithOnConflict(
                "deferred_sync_messages",
                null,
                cv,
                SQLiteDatabase.CONFLICT_IGNORE,
            )
        if (row == -1L && !hasDeferredSyncMessage(paymentHash)) {
            throw SQLiteException("Could not keep the sync message $paymentHash")
        }
    }

    private fun hasDeferredSyncMessage(paymentHash: String): Boolean =
        readableDatabase
            .rawQuery(
                "SELECT 1 FROM deferred_sync_messages WHERE payment_hash = ?",
                arrayOf(paymentHash),
            )
            .use { it.moveToFirst() }

    /** In arrival order. */
    fun deferredSyncMessages(): List<DeferredSyncMessage> =
        readableDatabase
            .rawQuery(
                """
                SELECT payment_hash, channel_id, user_channel_id, expected_usd, backing_sats,
                       sync_version
                FROM deferred_sync_messages ORDER BY created_at, rowid
                """
                    .trimIndent(),
                null,
            )
            .use { c ->
                buildList {
                    while (c.moveToNext()) {
                        val sync =
                            TradeControlMessage.Sync(
                                channelId = c.getString(1),
                                userChannelId = c.getString(2),
                                expectedUsd = c.getDouble(3),
                                backingSats = c.getLong(4),
                                syncVersion = c.getLong(5),
                                correlation = null,
                            )
                        add(DeferredSyncMessage(c.getString(0), sync))
                    }
                }
            }

    fun removeDeferredSyncMessage(paymentHash: String) {
        writableDatabase.delete(
            "deferred_sync_messages",
            "payment_hash = ?",
            arrayOf(paymentHash),
        )
    }

    /**
     * Applies the syncs kept for a trusted price at [price], in arrival order. Each carries its
     * version, so one older than the books is a duplicate and a replay after a crash changes
     * nothing. One that cannot be applied yet stays. Returns true when one changed the books.
     */
    fun applyKeptSyncs(price: Double): Boolean {
        var changed = false
        for (entry in deferredSyncMessages()) {
            try {
                val result = applyUncorrelatedSyncIfNewer(entry.sync, price)
                if (result.status == TradeControlApplyStatus.RETRY) continue
                removeDeferredSyncMessage(entry.paymentHash)
                changed = changed || result.status == TradeControlApplyStatus.APPLIED
                AuditService.log(
                    "SYNC_KEPT_APPLIED",
                    mapOf(
                        "payment_hash" to entry.paymentHash,
                        "status" to result.status.name,
                        "local_backing_sats" to (result.localBackingSats ?: -1L),
                        "peer_backing_sats" to (result.peerBackingSats ?: -1L),
                        "btc_price" to price,
                    ),
                )
            } catch (e: Exception) {
                AuditService.log(
                    "SYNC_KEPT_APPLY_FAILED",
                    mapOf("payment_hash" to entry.paymentHash, "error" to (e.message ?: "")),
                )
            }
        }
        return changed
    }

    /**
     * Sends whose stable deduction waits for a trusted price. The LSP books such a send at its own
     * price and syncs. Until a newer sync or trade result lands, a payment to the LSP would pay the
     * gap between the two prices.
     */
    private fun createAwaitingLspBooksTable(db: SQLiteDatabase) {
        db.execSQL(
            """
            CREATE TABLE IF NOT EXISTS awaiting_lsp_books (
                payment_id TEXT PRIMARY KEY NOT NULL,
                user_channel_id TEXT NOT NULL,
                sync_version INTEGER NOT NULL,
                created_at INTEGER NOT NULL
            )
        """
        )
    }

    /** Marks [paymentId]'s deduction as waiting for the LSP's books, at the channel's version. */
    fun markAwaitingLspBooks(
        paymentId: String,
        userChannelId: String,
        nowSecs: Long = System.currentTimeMillis() / 1000,
    ) {
        writableDatabase.execSQL(
            """
            INSERT OR IGNORE INTO awaiting_lsp_books
                (payment_id, user_channel_id, sync_version, created_at)
            SELECT ?, user_channel_id, sync_version, ? FROM channels WHERE user_channel_id = ?
            """
                .trimIndent(),
            arrayOf<Any>(paymentId, nowSecs, userChannelId),
        )
    }

    /**
     * True while a send's deduction still waits for the LSP's books: no newer sync or trade result
     * has reached its channel, and the wait is younger than [maxAgeSecs]. Answered, expired and
     * orphaned marks are dropped. An expired one is audited, and payments to the LSP then go ahead
     * on the repaired books, as before.
     */
    fun awaitsLspBooks(
        nowSecs: Long = System.currentTimeMillis() / 1000,
        maxAgeSecs: Long = Constants.AWAIT_LSP_BOOKS_MAX_SECS,
    ): Boolean {
        val cutoff = (nowSecs - maxAgeSecs).toString()
        // A mark stamped while the clock ran ahead counts as run out, not as waiting longer.
        val outOfTime = "(a.created_at < ? OR a.created_at > ?)"
        val times = arrayOf(cutoff, nowSecs.toString())
        val unanswered = LSP_BOOKS_UNANSWERED
        val db = writableDatabase
        db.execSQL("BEGIN IMMEDIATE")
        try {
            val expired =
                db.rawQuery(
                        "SELECT payment_id FROM awaiting_lsp_books a " +
                            "WHERE $outOfTime AND $unanswered",
                        times,
                    )
                    .use { c -> buildList { while (c.moveToNext()) add(c.getString(0)) } }
            db.execSQL(
                "DELETE FROM awaiting_lsp_books WHERE payment_id IN " +
                    "(SELECT payment_id FROM awaiting_lsp_books a " +
                    "WHERE $outOfTime OR NOT $unanswered)",
                arrayOf<Any>(*times),
            )
            val waiting =
                db.rawQuery("SELECT 1 FROM awaiting_lsp_books LIMIT 1", null).use {
                    it.moveToFirst()
                }
            db.execSQL("COMMIT")
            for (paymentId in expired) {
                AuditService.log("LSP_BOOKS_WAIT_EXPIRED", mapOf("payment_id" to paymentId))
            }
            return waiting
        } catch (e: Exception) {
            try {
                db.execSQL("ROLLBACK")
            } catch (_: Exception) {}
            throw e
        }
    }

    /**
     * Whether a mark still waits on [userChannelId] from before [syncVersion]: unanswered (no sync
     * or trade result has moved the channel past it) and inside its hour, as [awaitsLspBooks]
     * counts.
     */
    private fun syncAnswersWaitingSend(
        db: SQLiteDatabase,
        userChannelId: String,
        syncVersion: Long,
        nowSecs: Long = System.currentTimeMillis() / 1000,
    ): Boolean =
        db.rawQuery(
                "SELECT 1 FROM awaiting_lsp_books a WHERE a.user_channel_id = ? " +
                    "AND a.sync_version < ? AND a.created_at >= ? AND a.created_at <= ? " +
                    "AND $LSP_BOOKS_UNANSWERED LIMIT 1",
                arrayOf(
                    userChannelId,
                    syncVersion.toString(),
                    (nowSecs - Constants.AWAIT_LSP_BOOKS_MAX_SECS).toString(),
                    nowSecs.toString(),
                ),
            )
            .use { it.moveToFirst() }

    /** Refreshes a channel's saved balance without touching its books. */
    fun updateReceiverSats(channelId: String, receiverSats: Long) {
        writableDatabase.update(
            "channels",
            ContentValues().apply { put("receiver_sats", receiverSats) },
            "channel_id = ?",
            arrayOf(channelId),
        )
    }

    /**
     * Added on open instead of with a version bump: SQLiteOpenHelper refuses to open a database
     * whose version is newer than the build's, so a bump would lock out any older build.
     */
    private fun addTradeOldBackingColumn(db: SQLiteDatabase) {
        if (tradesHaveOldBackingColumn(db)) return
        try {
            db.execSQL("ALTER TABLE trades ADD COLUMN old_backing_sats INTEGER")
        } catch (e: SQLiteException) {
            // Another open of this database added it first.
            if (!tradesHaveOldBackingColumn(db)) throw e
        }
    }

    private fun tradesHaveOldBackingColumn(db: SQLiteDatabase): Boolean =
        db.rawQuery("PRAGMA table_info(trades)", null).use { c ->
            var found = false
            while (!found && c.moveToNext()) found = c.getString(1) == "old_backing_sats"
            found
        }

    /**
     * Applied inbound STABILITY_PAYMENT_V1 settlement ids — replay guard so a signed settlement can
     * never credit backing twice, even under a re-sent keysend.
     */
    private fun createStabilitySettlementsTable(db: SQLiteDatabase) {
        db.execSQL(
            """
            CREATE TABLE IF NOT EXISTS stability_settlements (
                settlement_id TEXT PRIMARY KEY,
                created_at INTEGER DEFAULT (strftime('%s','now'))
            )
        """
        )
    }

    private fun createTradeIndexes(db: SQLiteDatabase) {
        db.execSQL(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_trades_trade_id_unique ON trades(trade_id) WHERE trade_id IS NOT NULL"
        )
        db.execSQL(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_trades_request_hash_unique ON trades(request_hash) WHERE request_hash IS NOT NULL"
        )
        db.execSQL(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_trades_payment_id_unique ON trades(trade_payment_id) WHERE trade_payment_id IS NOT NULL"
        )
        db.execSQL(
            "CREATE INDEX IF NOT EXISTS idx_trades_unresolved_channel ON trades(channel_id, status)"
        )
    }

    // --- Channels ---

    fun saveChannel(
        channelId: String,
        userChannelId: String,
        expectedUSD: Double,
        backingSats: Long,
        note: String?,
        receiverSats: Long = 0,
        latestPrice: Double = 0.0,
    ) {
        val db = writableDatabase
        val now = System.currentTimeMillis() / 1000
        val cv =
            ContentValues().apply {
                put("channel_id", channelId)
                put("user_channel_id", userChannelId)
                put("expected_usd", expectedUSD)
                put("stable_sats", backingSats)
                put("note", note)
                put("receiver_sats", receiverSats)
                put("latest_price", latestPrice)
                put("updated_at", now)
            }
        val updated = db.update("channels", cv, "user_channel_id = ?", arrayOf(userChannelId))
        if (updated == 0) {
            cv.put("created_at", now)
            db.insertWithOnConflict("channels", null, cv, SQLiteDatabase.CONFLICT_REPLACE)
        }
    }

    /** Result of [clampBackingToLiveReceiver]. */
    data class BackingClampResult(
        val overflowSats: Long,
        val usdDeducted: Double,
        val oldExpectedUSD: Double,
        val newExpectedUSD: Double,
        val newBackingSats: Long,
    )

    /**
     * Repair books that claim more backing than the channel actually holds.
     *
     * backing > live receiver balance is an impossible state: it means a withdrawal left the
     * channel without its stable-books deduction (issue #311). Deduct the excess in USD once and
     * pin backing to the live balance — the LSP's convention of preserving sats, not re-pegging
     * sats from the USD target, so this converges instead of oscillating. Idempotent by
     * construction: afterwards backing == receiver, so a second call finds nothing to do.
     *
     * The caller must only pass a [receiverSats] that reflects settled channel state — an in-flight
     * HTLC lowers the receiver balance temporarily and would look like an overflow.
     *
     * Returns null when the books are already consistent.
     */
    fun clampBackingToLiveReceiver(
        userChannelId: String,
        receiverSats: Long,
        price: Double,
    ): BackingClampResult? {
        // receiverSats == 0 is legitimate — a full splice-out empties the channel and the
        // position must be allowed to close. Only a negative balance is nonsense.
        if (price <= 0.0 || receiverSats < 0) return null
        val db = writableDatabase
        db.execSQL("BEGIN IMMEDIATE")
        try {
            // An unreconciled stability send means sats have already left the channel whose
            // backing debit is still owed. The balance looks like an overflow, but
            // reconcilePendingOutgoingStabilityPayment() is about to debit it — repairing here
            // would take it twice. Defer; the retry after recovery picks it up. Checked inside
            // the write lock so the stability timer cannot claim a send in between.
            val pending = db.rawQuery("SELECT 1 FROM pending_stability_send WHERE id = 1", null)
            if (pending.use { it.moveToFirst() }) {
                db.execSQL("ROLLBACK")
                return null
            }
            val cursor =
                db.rawQuery(
                    "SELECT expected_usd, stable_sats FROM channels WHERE user_channel_id = ?",
                    arrayOf(userChannelId),
                )
            val (currentExpected, currentBacking) =
                cursor.use {
                    if (!it.moveToFirst()) throw MissingChannelRowException(userChannelId)
                    it.getDouble(0) to it.getLong(1)
                }
            if (currentBacking <= receiverSats) {
                db.execSQL("ROLLBACK")
                return null
            }
            val overflowSats = currentBacking - receiverSats
            val usdOverflow = (overflowSats.toDouble() / Constants.SATS_IN_BTC) * price
            val newExpected = maxOf(currentExpected - usdOverflow, 0.0)
            // Report only the target drop; past the zero boundary the overflow is surplus.
            val usdDeducted = currentExpected - newExpected
            // Even when the repair exhausts the target, the remaining sats stay backing: a $0
            // target with residue is an unsettled LSP surplus (#322), not native BTC.
            val newBacking = receiverSats
            val cv =
                ContentValues().apply {
                    put("expected_usd", newExpected)
                    put("stable_sats", newBacking)
                    put("receiver_sats", receiverSats)
                    put("latest_price", price)
                    put("updated_at", System.currentTimeMillis() / 1000)
                }
            val rows = db.update("channels", cv, "user_channel_id = ?", arrayOf(userChannelId))
            if (rows != 1) {
                throw IllegalStateException(
                    "channel UPDATE affected $rows rows for user_channel_id=$userChannelId"
                )
            }
            db.execSQL("COMMIT")
            return BackingClampResult(
                overflowSats,
                usdDeducted,
                currentExpected,
                newExpected,
                newBacking,
            )
        } catch (e: Exception) {
            try {
                db.execSQL("ROLLBACK")
            } catch (_: Exception) {}
            throw e
        }
    }

    /** Result of [reconcileOutgoingBacking]: the USD/backing values it actually wrote. */
    data class OutgoingReconcileResult(
        val usdDeducted: Double,
        val oldExpectedUSD: Double,
        val newExpectedUSD: Double,
        val newBackingSats: Long,
    )

    /**
     * Atomically reconciles an ordinary outgoing send against the row's *current, freshly-read*
     * expected_usd/stable_sats — mirroring StabilityService.reconcileOutgoing()'s math exactly, but
     * performed entirely inside one BEGIN IMMEDIATE transaction instead of being computed ahead of
     * time against an in-memory snapshot.
     *
     * This has to read-and-compute in one transaction, not read-precompute-then-apply-a-delta:
     * reconcileOutgoing()'s result (both the USD deducted and the resulting backing) is a function
     * of the backing value it's given. If that input is a snapshot taken before the stability
     * timer's own concurrent debit (runStabilityCheck(), a separate in-process coroutine that
     * commits its debit straight to this table via recordPaymentAndMaybeUpdateBacking()), the
     * computed reduction implicitly assumes the old, pre-debit backing — so applying it as a delta
     * on top of the DB's already-debited row double-counts the difference. Recomputing fresh,
     * inside the same transaction that writes the result, uses only one read of backing and
     * composes correctly with whatever the timer already committed.
     *
     * [receiverSats] must be the live, already-fresh post-send receiver balance (from
     * refreshBalances()/updateStableBalances()) — that value reflects real channel state directly
     * and isn't subject to the same race as the in-memory backingSats copy.
     *
     * Returns null if there was nothing to reconcile at the DB's current state (no overflow).
     */
    fun reconcileOutgoingBacking(
        channelId: String,
        userChannelId: String,
        note: String?,
        receiverSats: Long,
        latestPrice: Double,
        price: Double,
    ): OutgoingReconcileResult? {
        if (price <= 0.0) return null
        val db = writableDatabase
        db.execSQL("BEGIN IMMEDIATE")
        try {
            val cursor =
                db.rawQuery(
                    "SELECT expected_usd, stable_sats FROM channels WHERE user_channel_id = ?",
                    arrayOf(userChannelId),
                )
            val (currentExpected, currentBacking) =
                cursor.use {
                    if (!it.moveToFirst()) throw MissingChannelRowException(userChannelId)
                    it.getDouble(0) to it.getLong(1)
                }
            if (currentBacking == 0L || currentBacking <= receiverSats) {
                db.execSQL("ROLLBACK")
                return null
            }
            val overflowSats = currentBacking - receiverSats
            val usdToDeduct = (overflowSats.toDouble() / Constants.SATS_IN_BTC) * price
            val newExpected = maxOf(currentExpected - usdToDeduct, 0.0)
            // Preserve sats: the overflow left the channel, so what remains IS the backing.
            // Re-pegging backing to newExpected/price (the old behaviour) left backing above the
            // live balance whenever the position was below par, which made a retry deduct a
            // SECOND time ($100 -> $92 -> $82) and hid a genuine below-par claim from the
            // stability check. Pinning backing to the live balance matches the LSP's own
            // convention and makes this idempotent: a re-run sees backing <= receiver and stops.
            // At the zero boundary the residue stays backing: a $0 target with sats still backing
            // it is an unsettled LSP surplus (#322), which the stability machinery settles as a
            // normal above-par payment — see StabilityService.reconcileOutgoing().
            val newBacking = receiverSats
            val cv =
                ContentValues().apply {
                    put("channel_id", channelId)
                    put("expected_usd", newExpected)
                    put("stable_sats", newBacking)
                    put("note", note)
                    put("receiver_sats", receiverSats)
                    put("latest_price", latestPrice)
                    put("updated_at", System.currentTimeMillis() / 1000)
                }
            val rows = db.update("channels", cv, "user_channel_id = ?", arrayOf(userChannelId))
            if (rows != 1) {
                throw IllegalStateException(
                    "channel UPDATE affected $rows rows for user_channel_id=$userChannelId"
                )
            }
            db.execSQL("COMMIT")
            // Report only the target drop; past the zero boundary the overflow is surplus.
            return OutgoingReconcileResult(
                currentExpected - newExpected,
                currentExpected,
                newExpected,
                newBacking,
            )
        } catch (e: Exception) {
            try {
                db.execSQL("ROLLBACK")
            } catch (_: Exception) {}
            throw e
        }
    }

    /**
     * Persist channel metadata without touching stable_sats.
     *
     * Incoming stability payments update stable_sats transactionally. Keeping that column out of
     * this follow-up write prevents stale in-memory state from undoing a concurrent DB increment.
     */
    fun saveChannelPreservingBacking(
        channelId: String,
        userChannelId: String,
        expectedUSD: Double,
        note: String?,
        receiverSats: Long = 0,
        latestPrice: Double = 0.0,
    ) {
        val cv =
            ContentValues().apply {
                put("channel_id", channelId)
                put("expected_usd", expectedUSD)
                put("note", note)
                put("receiver_sats", receiverSats)
                put("latest_price", latestPrice)
                put("updated_at", System.currentTimeMillis() / 1000)
            }
        val rows =
            writableDatabase.update(
                "channels",
                cv,
                "user_channel_id = ?",
                arrayOf(userChannelId),
            )
        if (rows != 1) {
            throw IllegalStateException(
                "channel metadata UPDATE affected $rows rows for user_channel_id=$userChannelId"
            )
        }
    }

    fun loadChannel(userChannelId: String): ChannelRecord? {
        val db = readableDatabase
        val cursor =
            db.rawQuery(
                "SELECT channel_id, user_channel_id, expected_usd, note, stable_sats, receiver_sats, latest_price, sync_version FROM channels WHERE user_channel_id = ?",
                arrayOf(userChannelId),
            )
        return cursor.use {
            if (it.moveToFirst()) {
                ChannelRecord(
                    channelId = it.getString(0),
                    userChannelId = it.getString(1),
                    expectedUSD = it.getDouble(2),
                    note = it.getStringOrNull(3),
                    backingSats = it.getLong(4),
                    receiverSats = it.getLong(5),
                    latestPrice = it.getDouble(6),
                    syncVersion = it.getLong(7),
                )
            } else null
        }
    }

    fun deleteChannel(userChannelId: String) {
        writableDatabase.delete("channels", "user_channel_id = ?", arrayOf(userChannelId))
    }

    fun reconcileChannels(liveUserChannelIds: List<String>, liveChannelIds: List<String>) {
        if (liveUserChannelIds.isEmpty() && liveChannelIds.isEmpty()) {
            writableDatabase.delete("channels", null, null)
        } else {
            val userPlaceholders = liveUserChannelIds.joinToString(",") { "?" }
            val channelPlaceholders = liveChannelIds.joinToString(",") { "?" }
            val args = (liveUserChannelIds + liveChannelIds).toTypedArray()

            // Delete any row that does not match any live user_channel_id AND does not match any
            // live channel_id.
            // If it matches either, it belongs to a live channel and should be spared.
            writableDatabase.delete(
                "channels",
                "user_channel_id NOT IN ($userPlaceholders) AND channel_id NOT IN ($channelPlaceholders)",
                args,
            )
        }
    }

    /** Persisted second source of truth for the LSP-switch gate: true if any channel row exists. */
    fun hasAnyChannel(): Boolean {
        val cursor = readableDatabase.rawQuery("SELECT 1 FROM channels LIMIT 1", null)
        return cursor.use { it.moveToFirst() }
    }

    // --- Trades ---

    fun recordTrade(
        channelId: String,
        action: String,
        amountUSD: Double,
        amountBTC: Double,
        btcPrice: Double,
        feeUSD: Double,
        paymentId: String?,
        status: String = "pending",
    ): Long {
        val cv =
            ContentValues().apply {
                put("channel_id", channelId)
                put("action", action)
                put("amount_usd", amountUSD)
                put("amount_btc", amountBTC)
                put("btc_price", btcPrice)
                put("fee_usd", feeUSD)
                put("payment_id", paymentId)
                put("status", status)
            }
        return writableDatabase.insert("trades", null, cv)
    }

    fun getRecentTrades(limit: Int = 50): List<TradeRecord> {
        val cursor =
            readableDatabase.rawQuery(
                "SELECT id, channel_id, action, amount_usd, amount_btc, btc_price, fee_usd, payment_id, status, created_at, reason_code FROM trades ORDER BY created_at DESC LIMIT ?",
                arrayOf(limit.toString()),
            )
        return readTradeRecords(cursor)
    }

    fun getTradesInRange(
        startTimestamp: Long? = null,
        endTimestamp: Long? = null,
    ): List<TradeRecord> {
        val clauses = mutableListOf<String>()
        val args = mutableListOf<String>()
        if (startTimestamp != null) {
            clauses.add("created_at >= ?")
            args.add(startTimestamp.toString())
        }
        if (endTimestamp != null) {
            clauses.add("created_at <= ?")
            args.add(endTimestamp.toString())
        }
        val where = if (clauses.isEmpty()) "" else "WHERE ${clauses.joinToString(" AND ")} "
        val cursor =
            readableDatabase.rawQuery(
                "SELECT id, channel_id, action, amount_usd, amount_btc, btc_price, fee_usd, payment_id, status, created_at, reason_code FROM trades ${where}ORDER BY created_at DESC, id DESC",
                args.toTypedArray(),
            )
        return readTradeRecords(cursor)
    }

    private fun readTradeRecords(cursor: Cursor): List<TradeRecord> {
        return cursor.use { c ->
            val list = mutableListOf<TradeRecord>()
            while (c.moveToNext()) {
                list.add(
                    TradeRecord(
                        id = c.getLong(0),
                        channelId = c.getString(1),
                        action = c.getString(2),
                        amountUSD = c.getDouble(3),
                        amountBTC = c.getDouble(4),
                        btcPrice = c.getDouble(5),
                        feeUSD = c.getDouble(6),
                        paymentId = c.getStringOrNull(7),
                        status = c.getString(8),
                        createdAt = c.getLong(9),
                        reasonCode = c.getStringOrNull(10),
                    )
                )
            }
            list
        }
    }

    fun updateTradeStatus(tradeId: Long, status: String) {
        val cv = ContentValues().apply { put("status", status) }
        writableDatabase.update("trades", cv, "id = ?", arrayOf(tradeId.toString()))
    }

    /**
     * [tradePaymentId] is the id the fee keysend will get, saved before it is sent so its events
     * and the signed result match by id. Null only stands for a row saved by an older build.
     */
    fun recordPreparedTrade(trade: PreparedTrade, tradePaymentId: String?): Long {
        val db = writableDatabase
        db.execSQL("BEGIN IMMEDIATE")
        try {
            val unresolved =
                db.rawQuery(
                        "SELECT 1 FROM trades WHERE channel_id = ? AND status IN ('prepared','sent','fee_paid','uncertain') LIMIT 1",
                        arrayOf(trade.channelId),
                    )
                    .use { it.moveToFirst() }
            if (unresolved)
                throw IllegalStateException("A previous trade is still awaiting its signed result")
            val cv =
                ContentValues().apply {
                    put("channel_id", trade.channelId)
                    put("user_channel_id", trade.userChannelId)
                    put("action", trade.action)
                    put("amount_usd", trade.amountUsd)
                    put("amount_btc", trade.amountBtc)
                    put("btc_price", trade.quotePrice)
                    put("fee_usd", trade.feeUsd)
                    put("status", "prepared")
                    put("trade_id", trade.tradeId)
                    put("request_hash", trade.requestHash)
                    put("request_payload", trade.requestPayload)
                    put("old_expected_usd", trade.oldExpectedUsd)
                    put("new_expected_usd", trade.newExpectedUsd)
                    put("old_backing_sats", trade.oldBackingSats)
                    put("new_backing_sats", trade.newBackingSats)
                    put("quote_price", trade.quotePrice)
                    put("fee_msat", trade.feeMsat)
                    put("expires_at", trade.expiresAt)
                    put("created_at", trade.createdAt)
                    if (tradePaymentId != null) {
                        require(TradeProtocol.isCanonicalIdentifier(tradePaymentId))
                        put("trade_payment_id", tradePaymentId)
                    }
                }
            val id = db.insertOrThrow("trades", null, cv)
            db.execSQL("COMMIT")
            return id
        } catch (e: Exception) {
            try {
                db.execSQL("ROLLBACK")
            } catch (_: Exception) {}
            throw e
        }
    }

    /**
     * Records that the fee keysend left. The row's saved id must match; a success event that
     * already moved the row past 'prepared' keeps its status.
     */
    fun attachTradePaymentId(tradeDbId: Long, paymentId: String): Boolean {
        if (!TradeProtocol.isCanonicalIdentifier(paymentId)) return false
        writableDatabase.execSQL(
            """
            UPDATE trades
            SET payment_id = ?1, trade_payment_id = ?1,
                status = CASE status WHEN 'prepared' THEN 'sent' ELSE status END
            WHERE id = ?2 AND (trade_payment_id = ?1 OR (trade_payment_id IS NULL AND status = 'prepared'))
            """
                .trimIndent(),
            arrayOf<Any>(paymentId, tradeDbId),
        )
        return readableDatabase
            .rawQuery(
                "SELECT 1 FROM trades WHERE id = ? AND trade_payment_id = ?",
                arrayOf(tradeDbId.toString(), paymentId),
            )
            .use { it.moveToFirst() }
    }

    fun markTradeFeePaid(paymentId: String): Boolean {
        val cv = ContentValues().apply { put("status", "fee_paid") }
        return writableDatabase.update(
            "trades",
            cv,
            "trade_payment_id = ? AND status IN ('prepared','sent','uncertain')",
            arrayOf(paymentId),
        ) == 1
    }

    fun markKnownTradeFeePaid(tradeDbId: Long, paymentId: String): Boolean {
        if (!TradeProtocol.isCanonicalIdentifier(paymentId)) return false
        val cv =
            ContentValues().apply {
                put("payment_id", paymentId)
                put("trade_payment_id", paymentId)
                put("status", "fee_paid")
            }
        return writableDatabase.update(
            "trades",
            cv,
            "id = ? AND status IN ('prepared','sent','uncertain') AND (trade_payment_id IS NULL OR trade_payment_id = ?)",
            arrayOf(tradeDbId.toString(), paymentId),
        ) == 1
    }

    fun tradePaymentExists(paymentId: String): Boolean =
        readableDatabase
            .rawQuery(
                "SELECT 1 FROM trades WHERE trade_payment_id = ? LIMIT 1",
                arrayOf(paymentId),
            )
            .use { it.moveToFirst() }

    fun tradeIsUnresolved(tradeDbId: Long): Boolean =
        readableDatabase
            .rawQuery(
                "SELECT 1 FROM trades WHERE id = ? AND status IN ('prepared','sent','fee_paid','uncertain') LIMIT 1",
                arrayOf(tradeDbId.toString()),
            )
            .use { it.moveToFirst() }

    /**
     * A prepared trade with no saved fee id. Only an older build saves one, since the id is now
     * saved before the fee is sent; the adopt and fail helpers below match these rows by amount and
     * skip payments already booked as something else.
     */
    fun hasUnattachedPreparedTrade(): Boolean =
        readableDatabase
            .rawQuery(
                "SELECT 1 FROM trades WHERE trade_payment_id IS NULL AND status = 'prepared' LIMIT 1",
                null,
            )
            .use { it.moveToFirst() }

    fun adoptUnattachedPreparedTrade(paymentId: String, amountMsat: Long): PendingTradePayment? {
        if (!TradeProtocol.isCanonicalIdentifier(paymentId) || amountMsat < 0L) return null
        val db = writableDatabase
        db.execSQL("BEGIN IMMEDIATE")
        try {
            val cutoff =
                System.currentTimeMillis() / 1000L - TradeProtocol.RESPONSE_RETRY_WINDOW_SECS
            val rows = mutableListOf<Array<Any>>()
            db.rawQuery(
                    """
                    SELECT id, new_expected_usd, quote_price, action
                    FROM trades
                    WHERE trade_payment_id IS NULL AND status = 'prepared'
                      AND fee_msat = ?1 AND created_at >= ?2
                      AND NOT EXISTS (SELECT 1 FROM payments WHERE payment_id = ?3)
                      AND NOT EXISTS (
                        SELECT 1 FROM pending_stability_send
                        WHERE planned_payment_id = ?3 OR payment_id = ?3
                      )
                    ORDER BY id DESC LIMIT 2
                    """
                        .trimIndent(),
                    arrayOf(amountMsat.toString(), cutoff.toString(), paymentId),
                )
                .use { cursor ->
                    while (cursor.moveToNext()) {
                        rows.add(
                            arrayOf(
                                cursor.getLong(0),
                                cursor.getDouble(1),
                                cursor.getDouble(2),
                                cursor.getString(3),
                            )
                        )
                    }
                }
            if (rows.size != 1) {
                db.execSQL("ROLLBACK")
                return null
            }
            val row = rows.single()
            val tradeDbId = row[0] as Long
            val cv =
                ContentValues().apply {
                    put("payment_id", paymentId)
                    put("trade_payment_id", paymentId)
                    put("status", "fee_paid")
                }
            if (
                db.update(
                    "trades",
                    cv,
                    "id = ? AND trade_payment_id IS NULL AND status = 'prepared'",
                    arrayOf(tradeDbId.toString()),
                ) != 1
            ) {
                db.execSQL("ROLLBACK")
                return null
            }
            db.execSQL("COMMIT")
            return PendingTradePayment(
                newExpectedUSD = row[1] as Double,
                price = row[2] as Double,
                tradeDbId = tradeDbId,
                action = row[3] as String,
                status = "fee_paid",
            )
        } catch (error: Exception) {
            try {
                db.execSQL("ROLLBACK")
            } catch (_: Exception) {}
            throw error
        }
    }

    fun failUnattachedPreparedTrade(
        paymentId: String,
        amountMsat: Long,
        reasonCode: String? = null,
    ): PendingTradePayment? {
        if (!TradeProtocol.isCanonicalIdentifier(paymentId) || amountMsat < 0L) return null
        val db = writableDatabase
        db.execSQL("BEGIN IMMEDIATE")
        try {
            val cutoff =
                System.currentTimeMillis() / 1000L - TradeProtocol.RESPONSE_RETRY_WINDOW_SECS
            val rows = mutableListOf<Array<Any>>()
            db.rawQuery(
                    """
                    SELECT id, new_expected_usd, quote_price, action
                    FROM trades
                    WHERE trade_payment_id IS NULL AND status = 'prepared'
                      AND fee_msat = ?1 AND created_at >= ?2
                      AND NOT EXISTS (SELECT 1 FROM payments WHERE payment_id = ?3)
                      AND NOT EXISTS (
                        SELECT 1 FROM pending_stability_send
                        WHERE planned_payment_id = ?3 OR payment_id = ?3
                      )
                    ORDER BY id DESC LIMIT 2
                    """
                        .trimIndent(),
                    arrayOf(amountMsat.toString(), cutoff.toString(), paymentId),
                )
                .use { cursor ->
                    while (cursor.moveToNext()) {
                        rows.add(
                            arrayOf(
                                cursor.getLong(0),
                                cursor.getDouble(1),
                                cursor.getDouble(2),
                                cursor.getString(3),
                            )
                        )
                    }
                }
            if (rows.size != 1) {
                db.execSQL("ROLLBACK")
                return null
            }
            val row = rows.single()
            val tradeDbId = row[0] as Long
            val cv =
                ContentValues().apply {
                    put("payment_id", paymentId)
                    put("trade_payment_id", paymentId)
                    put("status", "send_failed")
                    put("outcome", "send_failed")
                    put("reason_code", reasonCode)
                    put("resolved_at", System.currentTimeMillis() / 1000L)
                }
            if (
                db.update(
                    "trades",
                    cv,
                    "id = ? AND trade_payment_id IS NULL AND status = 'prepared'",
                    arrayOf(tradeDbId.toString()),
                ) != 1
            ) {
                db.execSQL("ROLLBACK")
                return null
            }
            db.execSQL("COMMIT")
            return PendingTradePayment(
                newExpectedUSD = row[1] as Double,
                price = row[2] as Double,
                tradeDbId = tradeDbId,
                action = row[3] as String,
                status = "send_failed",
            )
        } catch (error: Exception) {
            try {
                db.execSQL("ROLLBACK")
            } catch (_: Exception) {}
            throw error
        }
    }

    fun markTradeSendFailed(tradeDbId: Long, reasonCode: String? = null): Boolean {
        val cv =
            ContentValues().apply {
                put("status", "send_failed")
                put("outcome", "send_failed")
                put("reason_code", reasonCode)
                put("resolved_at", System.currentTimeMillis() / 1000L)
            }
        return writableDatabase.update(
            "trades",
            cv,
            "id = ? AND status IN ('prepared','sent','uncertain')",
            arrayOf(tradeDbId.toString()),
        ) == 1
    }

    /**
     * Terminal outcome for a trade's fee payment id, straight from SQLite — the source of truth
     * that BOTH the foreground handler and the background service write. The in-memory outcome map
     * alone misses results committed while the app was backgrounded or before a restart. A failed
     * fee send is also terminal.
     */
    /** A terminal trade outcome plus when it resolved, for the startup resurfacing check. */
    data class RecentTradeFailure(
        val paymentId: String,
        val outcome: TradeOutcome,
        val resolvedAt: Long,
    )

    /**
     * The most recent trade FAILURE (rejected or send-failed) resolved within [withinSecs].
     *
     * A rejection that lands while the app is backgrounded is committed here, but the sheet that
     * would have shown it does not survive the cold start that follows — so nothing tells the user
     * their order was refused. AppState resurfaces this once on launch.
     */
    fun mostRecentTradeFailure(withinSecs: Long): RecentTradeFailure? {
        val cutoff = System.currentTimeMillis() / 1000L - withinSecs
        val cursor =
            readableDatabase.rawQuery(
                """
                SELECT trade_payment_id, status, reason_code, resolved_at
                FROM trades
                WHERE status IN ('rejected','send_failed')
                  AND trade_payment_id IS NOT NULL
                  -- payment_id is set once the fee left; a send refused at once was shown then.
                  AND payment_id IS NOT NULL
                  AND resolved_at IS NOT NULL AND resolved_at >= ?
                ORDER BY resolved_at DESC, id DESC
                LIMIT 1
                """
                    .trimIndent(),
                arrayOf(cutoff.toString()),
            )
        return cursor.use { c ->
            if (!c.moveToFirst()) return@use null
            val paymentId = c.getString(0) ?: return@use null
            val outcome =
                TradeOutcome.fromStored(c.getString(1), c.getStringOrNull(2)) ?: return@use null
            RecentTradeFailure(paymentId, outcome, c.getLong(3))
        }
    }

    fun terminalTradeOutcome(paymentId: String): TradeOutcome? {
        val cursor =
            readableDatabase.rawQuery(
                "SELECT status, reason_code FROM trades WHERE trade_payment_id = ? AND status IN ('accepted','rejected','send_failed') ORDER BY id DESC LIMIT 1",
                arrayOf(paymentId),
            )
        return cursor.use { c ->
            if (c.moveToFirst()) TradeOutcome.fromStored(c.getString(0), c.getStringOrNull(1))
            else null
        }
    }

    /** Resolve by durable payment ID even if the event beats the UI or follows a restart. */
    fun markTradePaymentFailed(paymentId: String, reasonCode: String?): Boolean {
        val values =
            ContentValues().apply {
                // Set here too, so the next launch's failure notice includes a fee that left
                // before LDK could save it (see mostRecentTradeFailure).
                put("payment_id", paymentId)
                put("status", "send_failed")
                put("outcome", "send_failed")
                put("reason_code", reasonCode)
                put("resolved_at", System.currentTimeMillis() / 1000L)
            }
        return writableDatabase.update(
            "trades",
            values,
            "trade_payment_id = ? AND status IN ('prepared','sent','uncertain')",
            arrayOf(paymentId),
        ) == 1
    }

    fun unresolvedTradePayments(): Map<String, PendingTradePayment> {
        val cursor =
            readableDatabase.rawQuery(
                """
                SELECT trade_payment_id, new_expected_usd, quote_price, id, action, status
                FROM trades
                WHERE trade_payment_id IS NOT NULL
                  AND status IN ('sent','fee_paid','uncertain')
                ORDER BY id
                """
                    .trimIndent(),
                null,
            )
        return cursor.use { c ->
            buildMap {
                while (c.moveToNext()) {
                    put(
                        c.getString(0),
                        PendingTradePayment(
                            newExpectedUSD = c.getDouble(1),
                            price = c.getDouble(2),
                            tradeDbId = c.getLong(3),
                            action = c.getString(4),
                            status = c.getString(5),
                        ),
                    )
                }
            }
        }
    }

    fun markExpiredTradesUncertain(now: Long = System.currentTimeMillis() / 1000L): Int {
        val cv =
            ContentValues().apply {
                put("status", "uncertain")
                put("uncertainty_reason", "no_response")
            }
        return writableDatabase.update(
            "trades",
            cv,
            "expires_at IS NOT NULL AND expires_at <= ? AND status IN ('prepared','sent','fee_paid')",
            arrayOf(now.toString()),
        )
    }

    fun markTradeResponseNotCommittable(message: TradeControlMessage): Boolean {
        val channelId: String
        val correlation: TradeCorrelation
        when (message) {
            is TradeControlMessage.Sync -> {
                channelId = message.channelId
                correlation = message.correlation ?: return false
            }
            is TradeControlMessage.Rejected -> {
                channelId = message.channelId
                correlation = message.correlation
            }
        }
        val cv =
            ContentValues().apply {
                put("status", "uncertain")
                put("uncertainty_reason", "response_not_committable")
            }
        return writableDatabase.update(
            "trades",
            cv,
            """
            channel_id = ? AND trade_id = ? AND request_hash = ?
              AND (trade_payment_id = ? OR trade_payment_id IS NULL)
              AND status IN ('prepared','sent','fee_paid','uncertain')
            """
                .trimIndent(),
            arrayOf(
                channelId,
                correlation.tradeId,
                correlation.requestHash,
                correlation.tradePaymentId,
            ),
        ) == 1
    }

    fun applyCorrelatedTradeAcceptance(sync: TradeControlMessage.Sync): TradeControlApplyResult {
        val correlation =
            sync.correlation ?: return TradeControlApplyResult(TradeControlApplyStatus.INVALID)
        val db = writableDatabase
        db.execSQL("BEGIN IMMEDIATE")
        try {
            val trade =
                db.rawQuery(
                        """
                        SELECT id, channel_id, user_channel_id, trade_payment_id, new_expected_usd,
                               new_backing_sats, status, action, old_backing_sats,
                               old_expected_usd
                        FROM trades
                        WHERE trade_id = ? AND request_hash = ?
                          AND (trade_payment_id = ? OR trade_payment_id IS NULL)
                        LIMIT 1
                        """
                            .trimIndent(),
                        arrayOf(
                            correlation.tradeId,
                            correlation.requestHash,
                            correlation.tradePaymentId,
                        ),
                    )
                    .use { c ->
                        if (!c.moveToFirst()) null
                        else
                            arrayOf<Any?>(
                                c.getLong(0),
                                c.getString(1),
                                c.getString(2),
                                c.getStringOrNull(3),
                                c.getDouble(4),
                                c.getLong(5),
                                c.getString(6),
                                c.getString(7),
                                c.getLongOrNull(8),
                                c.getDoubleOrNull(9),
                            )
                    } ?: return rollbackResult(db, TradeControlApplyStatus.INVALID)
            val tradeId = trade[0] as Long
            val tradeChannelId = trade[1] as String
            val tradeUserChannelId = trade[2] as String
            val storedPaymentId = trade[3] as String?
            val storedExpected = trade[4] as Double
            val storedBacking = trade[5] as Long
            val status = trade[6] as String
            val action = trade[7] as String
            val storedOldBacking = trade[8] as Long?
            val storedOldExpected = trade[9] as Double?
            if (
                tradeChannelId != sync.channelId ||
                    tradeUserChannelId != sync.userChannelId ||
                    storedPaymentId != null && storedPaymentId != correlation.tradePaymentId ||
                    kotlin.math.abs(storedExpected - sync.expectedUsd) >
                        TradeProtocol.EXPECTED_USD_TOLERANCE
            )
                return rollbackResult(db, TradeControlApplyStatus.INVALID)
            if (status == "accepted") {
                db.execSQL("ROLLBACK")
                return TradeControlApplyResult(
                    TradeControlApplyStatus.DUPLICATE,
                    storedBacking,
                    sync.backingSats,
                    correlation.tradePaymentId,
                    action,
                )
            }
            if (status == "rejected" || status == "send_failed") {
                return rollbackResult(db, TradeControlApplyStatus.INVALID)
            }
            val channel =
                db.rawQuery(
                        "SELECT channel_id, receiver_sats, sync_version, stable_sats, expected_usd FROM channels WHERE user_channel_id = ?",
                        arrayOf(sync.userChannelId),
                    )
                    .use { c ->
                        if (!c.moveToFirst()) null
                        else
                            arrayOf<Any>(
                                c.getString(0),
                                c.getLong(1),
                                c.getLong(2),
                                c.getLong(3),
                                c.getDouble(4),
                            )
                    } // A missing row means the channel has since closed (deleteChannel runs on
                    // close) —
                    // that's permanent, not a transient race, so give up rather than retry forever.
                    ?: return rollbackResult(db, TradeControlApplyStatus.INVALID)
            if (channel[0] as String != sync.channelId) {
                return rollbackResult(db, TradeControlApplyStatus.INVALID)
            }
            val receiverSats = channel[1] as Long
            val currentVersion = channel[2] as Long
            val currentBacking = channel[3] as Long
            val currentExpected = channel[4] as Double
            val allocationApplied = sync.syncVersion > currentVersion
            val acceptedBacking =
                TradeProtocol.acceptedTradeBacking(
                    newBackingSats = storedBacking,
                    oldBackingSats = storedOldBacking,
                    currentBackingSats = currentBacking,
                    oldExpectedUsd = storedOldExpected,
                    currentExpectedUsd = currentExpected,
                )
            if (allocationApplied) {
                if (acceptedBacking < 0L || acceptedBacking > receiverSats) {
                    return rollbackResult(db, TradeControlApplyStatus.RETRY)
                }
                val channelValues =
                    ContentValues().apply {
                        put("expected_usd", sync.expectedUsd)
                        put("stable_sats", acceptedBacking)
                        put("sync_version", sync.syncVersion)
                        put("updated_at", System.currentTimeMillis() / 1000L)
                    }
                if (
                    db.update(
                        "channels",
                        channelValues,
                        "user_channel_id = ? AND channel_id = ? AND sync_version < ?",
                        arrayOf(sync.userChannelId, sync.channelId, sync.syncVersion.toString()),
                    ) != 1
                )
                    return rollbackResult(db, TradeControlApplyStatus.RETRY)
            }
            val tradeValues =
                ContentValues().apply {
                    put("payment_id", correlation.tradePaymentId)
                    put("trade_payment_id", correlation.tradePaymentId)
                    put("status", "accepted")
                    put("outcome", "accepted")
                    put("resolved_at", System.currentTimeMillis() / 1000L)
                    putNull("uncertainty_reason")
                }
            if (db.update("trades", tradeValues, "id = ?", arrayOf(tradeId.toString())) != 1) {
                return rollbackResult(db, TradeControlApplyStatus.RETRY)
            }
            db.execSQL("COMMIT")
            return TradeControlApplyResult(
                TradeControlApplyStatus.APPLIED,
                if (allocationApplied) acceptedBacking else currentBacking,
                sync.backingSats,
                correlation.tradePaymentId,
                action,
                allocationApplied,
            )
        } catch (e: Exception) {
            try {
                db.execSQL("ROLLBACK")
            } catch (_: Exception) {}
            throw e
        }
    }

    fun applyTradeRejection(rejection: TradeControlMessage.Rejected): TradeControlApplyResult {
        val db = writableDatabase
        db.execSQL("BEGIN IMMEDIATE")
        try {
            val row =
                db.rawQuery(
                        """
                        SELECT id, channel_id, trade_payment_id, status, action
                        FROM trades WHERE trade_id = ? AND request_hash = ?
                          AND (trade_payment_id = ? OR trade_payment_id IS NULL) LIMIT 1
                        """
                            .trimIndent(),
                        arrayOf(
                            rejection.correlation.tradeId,
                            rejection.correlation.requestHash,
                            rejection.correlation.tradePaymentId,
                        ),
                    )
                    .use { c ->
                        if (!c.moveToFirst()) null
                        else
                            arrayOf<Any?>(
                                c.getLong(0),
                                c.getString(1),
                                c.getStringOrNull(2),
                                c.getString(3),
                                c.getString(4),
                            )
                    } ?: return rollbackResult(db, TradeControlApplyStatus.INVALID)
            val id = row[0] as Long
            val channelId = row[1] as String
            val storedPayment = row[2] as String?
            val status = row[3] as String
            val action = row[4] as String
            if (
                channelId != rejection.channelId ||
                    storedPayment != null && storedPayment != rejection.correlation.tradePaymentId
            )
                return rollbackResult(db, TradeControlApplyStatus.INVALID)
            if (status == "rejected") {
                db.execSQL("ROLLBACK")
                return TradeControlApplyResult(
                    TradeControlApplyStatus.DUPLICATE,
                    paymentId = rejection.correlation.tradePaymentId,
                    action = action,
                )
            }
            if (status == "accepted" || status == "send_failed") {
                return rollbackResult(db, TradeControlApplyStatus.INVALID)
            }
            val cv =
                ContentValues().apply {
                    put("payment_id", rejection.correlation.tradePaymentId)
                    put("trade_payment_id", rejection.correlation.tradePaymentId)
                    put("status", "rejected")
                    put("outcome", "rejected")
                    put("reason_code", rejection.reasonCode)
                    put("resolved_at", rejection.decidedAt)
                    putNull("uncertainty_reason")
                }
            if (db.update("trades", cv, "id = ?", arrayOf(id.toString())) != 1) {
                return rollbackResult(db, TradeControlApplyStatus.RETRY)
            }
            db.execSQL("COMMIT")
            return TradeControlApplyResult(
                TradeControlApplyStatus.APPLIED,
                paymentId = rejection.correlation.tradePaymentId,
                action = action,
            )
        } catch (e: Exception) {
            try {
                db.execSQL("ROLLBACK")
            } catch (_: Exception) {}
            throw e
        }
    }

    fun applyUncorrelatedSyncIfNewer(
        sync: TradeControlMessage.Sync,
        trustedPrice: Double,
    ): TradeControlApplyResult {
        if (sync.correlation != null || !trustedPrice.isFinite() || trustedPrice <= 0.0) {
            return TradeControlApplyResult(TradeControlApplyStatus.INVALID)
        }
        val db = writableDatabase
        db.execSQL("BEGIN IMMEDIATE")
        try {
            // Keyed on channel_id, NOT user_channel_id: each side of a channel assigns its own
            // user_channel_id, and for an LSP-opened (JIT) channel they never match — the LSP
            // signs the payload with ITS id, so a user_channel_id lookup found nothing and every
            // uncorrelated sync was dropped (or, before the retry bound, redelivered forever).
            // That left the LSP's authoritative state unable to reach the wallet at all, which is
            // what made the #311 books divergence unrecoverable. channel_id is the identifier
            // both sides agree on. iOS fixed the same bug in #303.
            val row =
                db.rawQuery(
                        """
                        SELECT user_channel_id, expected_usd, stable_sats, receiver_sats, sync_version
                        FROM channels WHERE channel_id = ?
                        """
                            .trimIndent(),
                        arrayOf(sync.channelId),
                    )
                    .use { c ->
                        if (!c.moveToFirst()) null
                        else
                            arrayOf<Any>(
                                c.getString(0),
                                c.getDouble(1),
                                c.getLong(2),
                                c.getLong(3),
                                c.getLong(4),
                            )
                    } // A missing row means the channel has since closed (deleteChannel runs on
                    // close) —
                    // that's permanent, not a transient race, so give up rather than retry forever.
                    ?: return rollbackResult(db, TradeControlApplyStatus.INVALID)
            val localUserChannelId = row[0] as String
            val currentVersion = row[4] as Long
            if (sync.syncVersion <= currentVersion) {
                db.execSQL("ROLLBACK")
                return TradeControlApplyResult(TradeControlApplyStatus.DUPLICATE)
            }
            val currentExpected = row[1] as Double
            val currentBacking = row[2] as Long
            val receiverSats = row[3] as Long
            // The LSP serialises its raw target, and its reconcile can leave a sub-cent remainder;
            // that is a zero target, as the desktop's normalize_trade_expected_usd treats it.
            val syncExpected = TradeProtocol.normalizeExpectedUsd(sync.expectedUsd)
            // A sync that answers a send still waiting for the LSP's books carries the backing the
            // LSP booked for that send, at its own price. Worked out from the target change at
            // today's price instead, the backing ends off the LSP's whenever the price moved, and
            // the next stability payment pays or claims the gap. Other corrections keep the
            // wallet's own backing, as before.
            val answersWaitingSend =
                sync.backingSats > 0L &&
                    syncAnswersWaitingSend(db, localUserChannelId, sync.syncVersion)
            val localBacking =
                // A zero-target sync keeps leftover backing only up to what the LSP still
                // books: its signed residue settles via the stability machinery (#322), while
                // a backing of 0 means the LSP already booked the close and the wallet's stale
                // pre-exit allocation must be released, not paid away as phantom surplus.
                if (syncExpected == 0.0) {
                    currentBacking.coerceAtMost(sync.backingSats).coerceAtMost(receiverSats)
                } else if (answersWaitingSend) {
                    // The LSP's figure may lower the backing to what it booked, never raise it
                    // past what the wallet held or the channel holds.
                    minOf(currentBacking, sync.backingSats, receiverSats).takeIf { it > 0L }
                        ?: return rollbackResult(db, TradeControlApplyStatus.RETRY)
                } else if (currentBacking > 0L && sync.expectedUsd == currentExpected) {
                    currentBacking.coerceAtMost(receiverSats)
                } else {
                    TradeProtocol.syncBackingAfterDelta(
                        receiverSats,
                        currentBacking,
                        currentExpected,
                        sync.expectedUsd,
                        trustedPrice,
                    ) ?: return rollbackResult(db, TradeControlApplyStatus.RETRY)
                }
            val cv =
                ContentValues().apply {
                    put("expected_usd", sync.expectedUsd)
                    put("stable_sats", localBacking)
                    put("sync_version", sync.syncVersion)
                    put("latest_price", trustedPrice)
                    put("updated_at", System.currentTimeMillis() / 1000L)
                }
            if (
                db.update(
                    "channels",
                    cv,
                    "user_channel_id = ? AND channel_id = ? AND sync_version < ?",
                    arrayOf(localUserChannelId, sync.channelId, sync.syncVersion.toString()),
                ) != 1
            )
                return rollbackResult(db, TradeControlApplyStatus.RETRY)
            db.execSQL("COMMIT")
            return TradeControlApplyResult(
                TradeControlApplyStatus.APPLIED,
                localBacking,
                sync.backingSats,
            )
        } catch (e: Exception) {
            try {
                db.execSQL("ROLLBACK")
            } catch (_: Exception) {}
            throw e
        }
    }

    private fun rollbackResult(
        db: SQLiteDatabase,
        status: TradeControlApplyStatus,
    ): TradeControlApplyResult {
        try {
            db.execSQL("ROLLBACK")
        } catch (_: Exception) {}
        return TradeControlApplyResult(status)
    }

    // --- Payments ---

    fun recordPayment(
        paymentId: String?,
        paymentType: String,
        direction: String,
        amountMsat: Long,
        amountUSD: Double? = null,
        btcPrice: Double? = null,
        counterparty: String? = null,
        status: String = "completed",
        txid: String? = null,
        address: String? = null,
    ): Long {
        // Dedup: skip if payment_id already exists
        if (!paymentId.isNullOrEmpty()) {
            val cursor =
                readableDatabase.rawQuery(
                    "SELECT id FROM payments WHERE payment_id = ?",
                    arrayOf(paymentId),
                )
            val exists = cursor.use { it.moveToFirst() }
            if (exists) return -1
        }

        val cv =
            ContentValues().apply {
                put("payment_id", paymentId)
                put("payment_type", paymentType)
                put("direction", direction)
                put("amount_msat", amountMsat)
                put("amount_usd", amountUSD)
                put("btc_price", btcPrice)
                put("counterparty", counterparty)
                put("status", status)
                put("txid", txid)
                put("address", address)
            }
        return writableDatabase.insert("payments", null, cv)
    }

    /** Save the operation's channel identity atomically with its history, before calling LDK. */
    fun recordPendingSplice(
        paymentType: String,
        amountMsat: Long,
        amountUSD: Double?,
        btcPrice: Double?,
        userChannelId: String,
        channelId: String,
        address: String? = null,
        previousFundingTxid: String? = null,
    ): Long = writableDatabase.transaction {
        require(paymentType == "splice_in" || paymentType == "splice_out")
        val rowId =
            recordPayment(
                null,
                paymentType,
                if (paymentType == "splice_out") "sent" else "received",
                amountMsat,
                amountUSD,
                btcPrice,
                status = "pending",
                address = address,
            )
        check(rowId > 0) { "Could not persist pending splice" }
        SpliceEventRecorder.track(this, rowId, userChannelId, channelId, previousFundingTxid)
        rowId
    }

    /** The send API returns before settlement. A retry may reuse an existing invoice ID. */
    fun recordPendingLightningPayment(
        paymentId: String,
        paymentType: String,
        amountMsat: Long,
        price: Double,
    ) {
        val values =
            ContentValues().apply {
                put("payment_type", paymentType)
                put("direction", "sent")
                put("amount_msat", amountMsat)
                put("status", "pending")
                put("fee_msat", 0L)
                if (price > 0.0) {
                    put("amount_usd", amountMsat.toDouble() / 1000 / Constants.SATS_IN_BTC * price)
                    put("btc_price", price)
                } else {
                    putNull("amount_usd")
                    putNull("btc_price")
                }
            }
        val db = writableDatabase
        db.beginTransaction()
        try {
            if (db.update("payments", values, "payment_id = ?", arrayOf(paymentId)) == 0) {
                values.put("payment_id", paymentId)
                db.insertOrThrow("payments", null, values)
            }
            db.setTransactionSuccessful()
        } finally {
            db.endTransaction()
        }
    }

    fun getPendingOutgoingLightningPaymentIds(limit: Int = 100): List<String> {
        val cursor =
            readableDatabase.rawQuery(
                """
                SELECT payment_id FROM payments
                WHERE payment_id IS NOT NULL AND payment_id != ''
                  AND payment_type IN ('lightning', 'bolt12')
                  AND direction = 'sent' AND status = 'pending'
                ORDER BY created_at ASC LIMIT ?
                """
                    .trimIndent(),
                arrayOf(limit.toString()),
            )
        return cursor.use { c ->
            buildList {
                while (c.moveToNext()) add(c.getString(0))
            }
        }
    }

    /**
     * Insert a payment and atomically update channel backing sats in one SQLite transaction.
     * Returns the inserted row ID (null for replays) and the authoritative backing when applicable.
     */
    fun recordPaymentAndMaybeUpdateBacking(
        paymentId: String?,
        paymentType: String,
        direction: String,
        amountMsat: Long,
        amountUSD: Double? = null,
        btcPrice: Double? = null,
        counterparty: String? = null,
        userChannelId: String? = null,
        backingDeltaSats: Long? = null,
        settlementId: String? = null,
        touchChannelTimestamp: Boolean = true,
    ): PaymentPersistenceResult {
        val db = writableDatabase
        // BEGIN IMMEDIATE acquires the write lock before the dedup SELECT, preventing
        // a TOCTOU race where two processes both read "not exists" then both INSERT.
        db.execSQL("BEGIN IMMEDIATE")
        try {
            // Dedup check inside the write lock
            if (!paymentId.isNullOrEmpty()) {
                val cursor =
                    db.rawQuery("SELECT id FROM payments WHERE payment_id = ?", arrayOf(paymentId))
                val exists = cursor.use { it.moveToFirst() }
                if (exists) {
                    val backing =
                        if (backingDeltaSats != null) {
                            val ucid =
                                userChannelId
                                    ?: throw IllegalStateException(
                                        "userChannelId required for backing update"
                                    )
                            readBackingSats(db, ucid) ?: throw MissingChannelRowException(ucid)
                        } else {
                            null
                        }
                    db.execSQL("ROLLBACK")
                    return PaymentPersistenceResult(null, backing)
                }
            }
            // Replay guard: an already-applied settlement id never credits backing again.
            if (settlementId != null) {
                val cursor =
                    db.rawQuery(
                        "SELECT settlement_id FROM stability_settlements WHERE settlement_id = ?",
                        arrayOf(settlementId),
                    )
                val seen = cursor.use { it.moveToFirst() }
                if (seen) {
                    val backing =
                        if (backingDeltaSats != null) {
                            val ucid =
                                userChannelId
                                    ?: throw IllegalStateException(
                                        "userChannelId required for backing update"
                                    )
                            readBackingSats(db, ucid) ?: throw MissingChannelRowException(ucid)
                        } else {
                            null
                        }
                    db.execSQL("ROLLBACK")
                    return PaymentPersistenceResult(null, backing)
                }
            }
            val cv =
                ContentValues().apply {
                    put("payment_id", paymentId)
                    put("payment_type", paymentType)
                    put("direction", direction)
                    put("amount_msat", amountMsat)
                    put("amount_usd", amountUSD)
                    put("btc_price", btcPrice)
                    put("counterparty", counterparty)
                    put("status", "completed")
                }
            val rowId = db.insertOrThrow("payments", null, cv)
            if (settlementId != null) {
                db.execSQL(
                    "INSERT INTO stability_settlements (settlement_id) VALUES (?)",
                    arrayOf(settlementId),
                )
            }
            var resultingBacking: Long? = null
            if (backingDeltaSats != null) {
                val ucid =
                    userChannelId
                        ?: throw IllegalStateException("userChannelId required for backing update")
                val (current, expectedUSD) =
                    db.rawQuery(
                            "SELECT stable_sats, expected_usd FROM channels WHERE user_channel_id = ?",
                            arrayOf(ucid),
                        )
                        .use {
                            if (!it.moveToFirst()) throw MissingChannelRowException(ucid)
                            it.getLong(0) to it.getDouble(1)
                        }
                // Read both books under the same write lock as dedup. Credit the local
                // shortfall without absorbing withdrawals whose accounting is still pending.
                val incomingStability = paymentType == "stability" && direction == "received"
                val newBacking =
                    if (incomingStability) {
                        StabilityService.backingAfterIncomingStability(
                            current,
                            expectedUSD,
                            btcPrice ?: 0.0,
                            backingDeltaSats,
                        )
                            ?: throw IllegalStateException(
                                "Incoming stability allocation unavailable"
                            )
                    } else {
                        // Outgoing sats already moved; retain the existing debit clamp.
                        maxOf(0L, current + backingDeltaSats)
                    }
                if (!incomingStability && current + backingDeltaSats < 0) {
                    AuditService.log(
                        "BACKING_CLAMPED",
                        mapOf(
                            "user_channel_id" to ucid,
                            "current_backing_sats" to current,
                            "delta_sats" to backingDeltaSats,
                            "clamped_to" to newBacking,
                        ),
                    )
                }
                // Only the current channel's writes refresh updated_at; a recovered debit on an
                // older channel must not move the background service's recency selection back to
                // it.
                val updateSql =
                    if (touchChannelTimestamp) {
                        "UPDATE channels SET stable_sats = ?, updated_at = strftime('%s','now') WHERE user_channel_id = ?"
                    } else {
                        "UPDATE channels SET stable_sats = ? WHERE user_channel_id = ?"
                    }
                val stmt = db.compileStatement(updateSql)
                stmt.bindLong(1, newBacking)
                stmt.bindString(2, ucid)
                val rows = stmt.executeUpdateDelete()
                if (rows != 1) {
                    throw IllegalStateException(
                        "backing UPDATE affected $rows rows for user_channel_id=$ucid"
                    )
                }
                if (paymentType == "stability" && direction == "sent") {
                    saveStabilityDebit(db, rowId, ucid, current, newBacking)
                }
                resultingBacking = newBacking
            }
            db.execSQL("COMMIT")
            return PaymentPersistenceResult(rowId, resultingBacking)
        } catch (e: Exception) {
            try {
                db.execSQL("ROLLBACK")
            } catch (_: Exception) {}
            throw e
        }
    }

    /**
     * A sent stability payment failed. If it was booked, marks it failed and puts back the backing
     * it debited, but only while the channel still holds the backing that debit left; a newer
     * change to the backing is kept. If it was not booked yet and [unbooked] is its send marker,
     * saves it as failed, so a booking that comes later is a duplicate and debits nothing. Null
     * when [paymentId] is neither, or was already marked failed.
     */
    fun failStabilityPayment(
        paymentId: String,
        unbooked: PendingStabilitySend? = null,
    ): StabilityPaymentRollback? {
        val db = writableDatabase
        db.execSQL("BEGIN IMMEDIATE")
        try {
            val row =
                db.rawQuery(
                        """
                        SELECT id, user_channel_id, backing_sats_before, backing_sats_after
                        FROM payments
                        WHERE payment_id = ? AND payment_type = 'stability' AND direction = 'sent'
                          AND status != 'failed'
                        ORDER BY id DESC LIMIT 1
                        """
                            .trimIndent(),
                        arrayOf(paymentId),
                    )
                    .use { c ->
                        if (!c.moveToFirst()) null
                        else
                            BookedStabilityDebit(
                                c.getLong(0),
                                c.getStringOrNull(1),
                                c.getLongOrNull(2),
                                c.getLongOrNull(3),
                            )
                    }
            if (row == null) {
                val booked =
                    db.rawQuery(
                            "SELECT 1 FROM payments WHERE payment_id = ? LIMIT 1",
                            arrayOf(paymentId),
                        )
                        .use { it.moveToFirst() }
                if (unbooked == null || booked) {
                    db.execSQL("ROLLBACK")
                    return null
                }
                val cv =
                    ContentValues().apply {
                        put("payment_id", paymentId)
                        put("payment_type", "stability")
                        put("direction", "sent")
                        put("amount_msat", unbooked.amountMsat)
                        put(
                            "amount_usd",
                            unbooked.amountMsat.toDouble() / 1000 / Constants.SATS_IN_BTC *
                                unbooked.price,
                        )
                        put("btc_price", unbooked.price)
                        put("status", "failed")
                    }
                db.insertOrThrow("payments", null, cv)
                db.execSQL("COMMIT")
                return StabilityPaymentRollback(restored = false)
            }
            db.execSQL("UPDATE payments SET status = 'failed' WHERE id = ?", arrayOf(row.id))
            val ucid = row.userChannelId
            val before = row.backingBefore
            val after = row.backingAfter
            // Saved by an older build without these: only the status changes, as before.
            val restored =
                ucid != null &&
                    before != null &&
                    after != null &&
                    db.compileStatement(
                            "UPDATE channels SET stable_sats = ? WHERE user_channel_id = ? AND stable_sats = ?"
                        )
                        .use {
                            it.bindLong(1, before)
                            it.bindString(2, ucid)
                            it.bindLong(3, after)
                            it.executeUpdateDelete()
                        } == 1
            db.execSQL("COMMIT")
            return StabilityPaymentRollback(restored)
        } catch (e: Exception) {
            try {
                db.execSQL("ROLLBACK")
            } catch (_: Exception) {}
            throw e
        }
    }

    private fun readBackingSats(db: SQLiteDatabase, userChannelId: String): Long? {
        val cursor =
            db.rawQuery(
                "SELECT stable_sats FROM channels WHERE user_channel_id = ?",
                arrayOf(userChannelId),
            )
        return cursor.use { if (it.moveToFirst()) it.getLong(0) else null }
    }

    // --- Pending outgoing stability send marker (single row, id = 1) ---

    /**
     * Atomically claim the right to send an outgoing stability payment. Returns false when a marker
     * already exists (another sender owns the send). BEGIN IMMEDIATE makes the check-and-insert a
     * single atomic step across processes. [plannedPaymentId] is the id the keysend will get, so a
     * sender that stops before saving the outcome leaves an exact id to recover by.
     */
    fun claimPendingSend(
        amountMsat: Long,
        price: Double,
        plannedPaymentId: String,
        userChannelId: String? = null,
    ): Boolean {
        val db = writableDatabase
        db.execSQL("BEGIN IMMEDIATE")
        try {
            val cursor = db.rawQuery("SELECT id FROM pending_stability_send WHERE id = 1", null)
            val exists = cursor.use { it.moveToFirst() }
            if (exists) {
                db.execSQL("ROLLBACK")
                return false
            }
            db.execSQL(
                "INSERT INTO pending_stability_send (id, payment_id, amount_msat, price, created_at, planned_payment_id, user_channel_id) VALUES (1, '', ?, ?, ?, ?, ?)",
                arrayOf<Any?>(
                    amountMsat,
                    price,
                    System.currentTimeMillis() / 1000,
                    plannedPaymentId,
                    userChannelId,
                ),
            )
            db.execSQL("COMMIT")
            return true
        } catch (e: Exception) {
            try {
                db.execSQL("ROLLBACK")
            } catch (_: Exception) {}
            throw e
        }
    }

    /** Saves [paymentId] on the marker only while it is still the row [marker] was read from. */
    fun setPendingSendPaymentIdIfSame(marker: PendingStabilitySend, paymentId: String): Boolean {
        val (where, args) = samePendingSend(marker)
        val values = ContentValues().apply { put("payment_id", paymentId) }
        return writableDatabase.update("pending_stability_send", values, where, args) > 0
    }

    /** Deletes the marker only while it is still the row [marker] was read from. */
    fun clearPendingSendIfSame(marker: PendingStabilitySend): Boolean {
        val (where, args) = samePendingSend(marker)
        return writableDatabase.delete("pending_stability_send", where, args) > 0
    }

    fun setPendingSendPaymentId(paymentId: String) {
        writableDatabase.execSQL(
            "UPDATE pending_stability_send SET payment_id = ? WHERE id = 1",
            arrayOf(paymentId),
        )
    }

    fun loadPendingSend(): PendingStabilitySend? {
        val cursor =
            readableDatabase.rawQuery(
                "SELECT payment_id, amount_msat, price, created_at, planned_payment_id, user_channel_id FROM pending_stability_send WHERE id = 1",
                null,
            )
        return cursor.use {
            if (it.moveToFirst()) {
                PendingStabilitySend(
                    paymentId = it.getString(0),
                    amountMsat = it.getLong(1),
                    price = it.getDouble(2),
                    createdAt = it.getLong(3),
                    plannedPaymentId = it.getStringOrNull(4),
                    userChannelId = it.getStringOrNull(5),
                )
            } else null
        }
    }

    fun clearPendingSend() {
        writableDatabase.execSQL("DELETE FROM pending_stability_send WHERE id = 1")
    }

    /**
     * Deletes the marker only while it is still [paymentId]'s (its saved or planned id). A failure
     * event read before another sender claimed the marker then can't delete the new one.
     */
    fun clearPendingSend(paymentId: String): Boolean =
        writableDatabase.delete(
            "pending_stability_send",
            "id = 1 AND (payment_id = ? OR planned_payment_id = ?)",
            arrayOf(paymentId, paymentId),
        ) > 0

    fun getRecentPayments(limit: Int = 50): List<PaymentRecord> {
        val cursor =
            readableDatabase.rawQuery(
                "SELECT id, payment_id, payment_type, direction, amount_msat, amount_usd, btc_price, counterparty, status, created_at, fee_msat, txid, address, confirmations FROM payments WHERE NOT (payment_type = 'lightning' AND amount_msat < 1000) ORDER BY created_at DESC LIMIT ?",
                arrayOf(limit.toString()),
            )
        return readPaymentRecords(cursor)
    }

    fun getPaymentsInRange(
        startTimestamp: Long? = null,
        endTimestamp: Long? = null,
    ): List<PaymentRecord> {
        val clauses = mutableListOf("NOT (payment_type = 'lightning' AND amount_msat < 1000)")
        val args = mutableListOf<String>()
        if (startTimestamp != null) {
            clauses.add("created_at >= ?")
            args.add(startTimestamp.toString())
        }
        if (endTimestamp != null) {
            clauses.add("created_at <= ?")
            args.add(endTimestamp.toString())
        }
        val cursor =
            readableDatabase.rawQuery(
                "SELECT id, payment_id, payment_type, direction, amount_msat, amount_usd, btc_price, counterparty, status, created_at, fee_msat, txid, address, confirmations FROM payments WHERE ${clauses.joinToString(" AND ")} ORDER BY created_at DESC, id DESC",
                args.toTypedArray(),
            )
        return readPaymentRecords(cursor)
    }

    private fun readPaymentRecords(cursor: Cursor): List<PaymentRecord> {
        return cursor.use { c ->
            val list = mutableListOf<PaymentRecord>()
            while (c.moveToNext()) {
                list.add(
                    PaymentRecord(
                        id = c.getLong(0),
                        paymentId = c.getStringOrNull(1),
                        paymentType = c.getString(2),
                        direction = c.getString(3),
                        amountMsat = c.getLong(4),
                        amountUSD = c.getDoubleOrNull(5),
                        btcPrice = c.getDoubleOrNull(6),
                        counterparty = c.getStringOrNull(7),
                        status = c.getString(8),
                        createdAt = c.getLong(9),
                        feeMsat = c.getLong(10),
                        txid = c.getStringOrNull(11),
                        address = c.getStringOrNull(12),
                        confirmations = c.getInt(13),
                    )
                )
            }
            list
        }
    }

    /**
     * Confirmations for a specific channel-close txid, so a caller can check whether THIS close's
     * funds are settled instead of inferring it from aggregate spendable balance.
     */
    fun getConfirmationsForCloseTxid(txid: String): Int? {
        return readableDatabase
            .rawQuery(
                "SELECT confirmations FROM payments WHERE txid = ? AND payment_type = 'channel_close' LIMIT 1",
                arrayOf(txid),
            )
            .use { c -> if (c.moveToFirst()) c.getInt(0) else null }
    }

    /**
     * Kept for other callers — returns the single most-recently-created pending receive, matching
     * this function's original (pre-list) semantics.
     */
    fun latestPendingOnchainReceive(): PaymentRecord? {
        val cursor =
            readableDatabase.rawQuery(
                """
                SELECT id, payment_id, payment_type, direction, amount_msat, amount_usd, btc_price, counterparty, status, created_at, fee_msat, txid, address, confirmations
                FROM payments
                WHERE payment_type = 'onchain'
                  AND direction = 'received'
                  AND status = 'pending'
                ORDER BY created_at DESC
                LIMIT 1
                """
                    .trimIndent(),
                null,
            )
        return cursor.use { c ->
            if (!c.moveToFirst()) return@use null
            PaymentRecord(
                id = c.getLong(0),
                paymentId = c.getStringOrNull(1),
                paymentType = c.getString(2),
                direction = c.getString(3),
                amountMsat = c.getLong(4),
                amountUSD = c.getDoubleOrNull(5),
                btcPrice = c.getDoubleOrNull(6),
                counterparty = c.getStringOrNull(7),
                status = c.getString(8),
                createdAt = c.getLong(9),
                feeMsat = c.getLong(10),
                txid = c.getStringOrNull(11),
                address = c.getStringOrNull(12),
                confirmations = c.getInt(13),
            )
        }
    }

    /**
     * All pending on-chain receives, oldest first — more than one can exist if a deposit arrives
     * while another is confirming or a splice/close is in flight. Inner query keeps the newest rows
     * (old stuck ones can't starve out a new deposit); outer query re-sorts them oldest-first for
     * display.
     */
    fun getPendingOnchainReceives(limit: Int = 25): List<PaymentRecord> =
        getPendingOnchainRows("received", limit)

    /** Onchain sends still confirming, oldest-first. Home shows them as "-" rows. */
    fun getPendingOnchainSends(limit: Int = 10): List<PaymentRecord> =
        getPendingOnchainRows("sent", limit)

    private fun getPendingOnchainRows(direction: String, limit: Int): List<PaymentRecord> {
        val cursor =
            readableDatabase.rawQuery(
                """
                SELECT * FROM (
                    SELECT id, payment_id, payment_type, direction, amount_msat, amount_usd, btc_price, counterparty, status, created_at, fee_msat, txid, address, confirmations
                    FROM payments
                    WHERE payment_type = 'onchain'
                      AND direction = ?
                      AND status = 'pending'
                    ORDER BY created_at DESC, id DESC
                    LIMIT ?
                ) ORDER BY created_at ASC, id ASC
                """
                    .trimIndent(),
                arrayOf(direction, limit.toString()),
            )
        return cursor.use { c ->
            buildList {
                while (c.moveToNext()) {
                    add(
                        PaymentRecord(
                            id = c.getLong(0),
                            paymentId = c.getStringOrNull(1),
                            paymentType = c.getString(2),
                            direction = c.getString(3),
                            amountMsat = c.getLong(4),
                            amountUSD = c.getDoubleOrNull(5),
                            btcPrice = c.getDoubleOrNull(6),
                            counterparty = c.getStringOrNull(7),
                            status = c.getString(8),
                            createdAt = c.getLong(9),
                            feeMsat = c.getLong(10),
                            txid = c.getStringOrNull(11),
                            address = c.getStringOrNull(12),
                            confirmations = c.getInt(13),
                        )
                    )
                }
            }
        }
    }

    /**
     * Rows the confirmation poller advances. Splices are deliberately NOT here.
     *
     * A splice row's completion is what triggers the stable-books reconcile in
     * AppState.completeConfirmedSplice(), and completeSplice() only matches a row that is still
     * 'pending'. When the poller also completed splice rows (at 1 conf) it raced the splice
     * monitor: whoever got there first won, and if the poller won the reconcile never ran — the
     * withdrawal stayed absent from Stable USD, and recovery could not repair it either, because
     * hasPendingSplice()/getPendingSpliceTxid() only look at 'pending' rows (issue #311, mainnet
     * 2026-09-12). The poller runs far more often than the monitor on a real device — it is
     * force-run on every mempool websocket block header, on foreground resume and whenever History
     * is opened — so it usually won. One writer owns splice completion: the monitor.
     */
    fun getPaymentsNeedingConfirmation(limit: Int = 50): List<PaymentRecord> {
        // Each kind is followed up to its own target, so a row that reached it is not asked again.
        // A row that is still pending is always followed: a build that counted onchain payments
        // to 6 left rows pending at 3 to 5, and after an update they must still be completed.
        val onchainTarget = Constants.ONCHAIN_PAYMENT_CONFIRMATIONS
        val closeTarget = Constants.CHANNEL_CLOSE_CONFIRMATIONS
        val cursor =
            readableDatabase.rawQuery(
                """
                SELECT id, payment_id, payment_type, direction, amount_msat, amount_usd, btc_price, counterparty, status, created_at, fee_msat, txid, address, confirmations
                FROM payments
                WHERE txid IS NOT NULL AND txid != ''
                  AND payment_type IN ('onchain', 'channel_close')
                  AND status != 'failed'
                  AND (
                      status = 'pending'
                      OR confirmations <
                          CASE payment_type WHEN 'onchain' THEN $onchainTarget ELSE $closeTarget END
                  )
                ORDER BY created_at DESC
                LIMIT ?
                """
                    .trimIndent(),
                arrayOf(limit.toString()),
            )
        return cursor.use { c ->
            val list = mutableListOf<PaymentRecord>()
            while (c.moveToNext()) {
                list.add(
                    PaymentRecord(
                        id = c.getLong(0),
                        paymentId = c.getStringOrNull(1),
                        paymentType = c.getString(2),
                        direction = c.getString(3),
                        amountMsat = c.getLong(4),
                        amountUSD = c.getDoubleOrNull(5),
                        btcPrice = c.getDoubleOrNull(6),
                        counterparty = c.getStringOrNull(7),
                        status = c.getString(8),
                        createdAt = c.getLong(9),
                        feeMsat = c.getLong(10),
                        txid = c.getStringOrNull(11),
                        address = c.getStringOrNull(12),
                        confirmations = c.getInt(13),
                    )
                )
            }
            list
        }
    }

    fun updatePaymentConfirmationState(
        paymentRowId: Long,
        confirmations: Int,
        status: String,
    ): Boolean {
        val cv =
            ContentValues().apply {
                put("confirmations", confirmations)
                put("status", status)
            }
        return writableDatabase.update(
            "payments",
            cv,
            "id = ?",
            arrayOf(paymentRowId.toString()),
        ) > 0
    }

    fun clearPaymentTxidForRow(paymentRowId: Long): Boolean {
        val cv =
            ContentValues().apply {
                putNull("txid")
                put("confirmations", 0)
                put("status", "pending")
            }
        return writableDatabase.update(
            "payments",
            cv,
            "id = ?",
            arrayOf(paymentRowId.toString()),
        ) > 0
    }

    /**
     * Points a channel close row at the close that confirmed, when another close replaced the one
     * it recorded (#456). Explorers report any txid they don't know as unconfirmed, so the row
     * would stay at 0 confirmations. Returns whether it wrote.
     */
    fun replaceChannelCloseTxid(paymentId: String, txid: String): Boolean {
        val cv =
            ContentValues().apply {
                put("txid", txid)
                put("confirmations", 0)
            }
        return writableDatabase.update(
            "payments",
            cv,
            "payment_id = ? AND payment_type = 'channel_close' AND (txid IS NULL OR txid != ?) " +
                "AND NOT EXISTS (SELECT 1 FROM payments p WHERE p.txid = ?)",
            arrayOf(paymentId, txid, txid),
        ) > 0
    }

    fun updatePaymentStatus(paymentId: String, status: String, feeMsat: Long = 0) {
        val cv =
            ContentValues().apply {
                put("status", status)
                if (feeMsat > 0) put("fee_msat", feeMsat)
            }
        writableDatabase.update("payments", cv, "payment_id = ?", arrayOf(paymentId))
    }

    fun paymentRecorded(paymentId: String): Boolean =
        readableDatabase
            .rawQuery("SELECT 1 FROM payments WHERE payment_id = ? LIMIT 1", arrayOf(paymentId))
            .use { it.moveToFirst() }

    fun isOutgoingStabilityPayment(paymentId: String): Boolean {
        val cursor =
            readableDatabase.rawQuery(
                "SELECT 1 FROM payments WHERE payment_id = ? AND payment_type = 'stability' AND direction = 'sent' LIMIT 1",
                arrayOf(paymentId),
            )
        return cursor.use { it.moveToFirst() }
    }

    /**
     * Only writes if the row is still txid-less and no other row already claims this txid — txid is
     * the unique identity for a payment, so a stale/racing caller must never overwrite an
     * already-resolved row nor attach the same txid to two rows. Returns whether it wrote.
     *
     * The uniqueness guard is keyed on the row's own primary key (`id`), not `payment_id`:
     * `payment_id` can be NULL on other rows (e.g. some channel-close bookkeeping paths), and
     * `payment_id != ?` evaluates to NULL/unknown for a NULL `payment_id` — SQLite then excludes
     * that row from the `NOT EXISTS` subquery, silently defeating the duplicate-txid check for
     * exactly the rows that most need it. `id` is never NULL, so this can't happen.
     */
    fun updatePaymentTxid(paymentId: String, txid: String): Boolean {
        val db = writableDatabase
        db.execSQL("BEGIN IMMEDIATE")
        try {
            val rowId =
                db.rawQuery(
                        "SELECT id FROM payments WHERE payment_id = ? AND (txid IS NULL OR txid = '') LIMIT 1",
                        arrayOf(paymentId),
                    )
                    .use { c -> if (c.moveToFirst()) c.getLong(0) else null }
            if (rowId == null) {
                db.execSQL("ROLLBACK")
                return false
            }
            val cv =
                ContentValues().apply {
                    put("txid", txid)
                }
            val updated =
                db.update(
                    "payments",
                    cv,
                    "id = ? AND NOT EXISTS (SELECT 1 FROM payments WHERE txid = ? AND id != ?)",
                    arrayOf(rowId.toString(), txid, rowId.toString()),
                )
            db.execSQL("COMMIT")
            return updated > 0
        } catch (e: Exception) {
            try {
                db.execSQL("ROLLBACK")
            } catch (_: Exception) {}
            throw e
        }
    }

    private data class PendingPlaceholder(val id: Long, val amountMsat: Long)

    /**
     * The newest txid-less pending receive placeholder for an address with exactly `amountMsat` —
     * the row the balance-delta path writes before the txid is known. Several deposits to the same
     * (reused) address can be pending at once, and amount is what tells their placeholders apart.
     */
    private fun findPendingPlaceholder(
        db: SQLiteDatabase,
        address: String,
        amountMsat: Long,
    ): PendingPlaceholder? {
        return db.rawQuery(
                "SELECT id, amount_msat FROM payments WHERE payment_type = 'onchain' AND direction = 'received' AND address = ? AND (txid IS NULL OR txid = '') AND status = 'pending' AND amount_msat = ? " +
                    "ORDER BY created_at DESC LIMIT 1",
                arrayOf(address, amountMsat.toString()),
            )
            .use { c ->
                if (c.moveToFirst()) PendingPlaceholder(c.getLong(0), c.getLong(1)) else null
            }
    }

    /**
     * Record a websocket-detected receive unless its txid is already tracked. Check and write run
     * in one transaction so a concurrent balance-delta detection can't double-insert. If the
     * balance-delta path already wrote a txid-less placeholder for this address, that row is
     * adopted (txid + exact websocket amount attached) instead of inserting a second row. Returns
     * the row id, or -1 when the txid is already on any row.
     */
    fun recordWebSocketReceive(
        paymentId: String,
        amountMsat: Long,
        amountUSD: Double?,
        btcPrice: Double?,
        txid: String,
        address: String,
    ): Long {
        val db = writableDatabase
        db.beginTransaction()
        try {
            val alreadyTracked =
                db.rawQuery(
                        "SELECT 1 FROM payments WHERE txid = ? OR payment_id = ? LIMIT 1",
                        arrayOf(txid, paymentId),
                    )
                    .use { it.moveToFirst() }
            if (alreadyTracked) {
                db.setTransactionSuccessful()
                return -1L
            }

            // Adopt only on an exact amount match: for a single deposit the balance delta
            // equals the vout sum, so a placeholder with a different amount is a DIFFERENT
            // deposit still awaiting its own txid — adopting it would erase that deposit
            // from history. The amount is part of the lookup (not a post-check on the newest
            // row) so the right placeholder is found even when several are pending.
            val placeholder = findPendingPlaceholder(db, address, amountMsat)

            val rowId: Long
            if (placeholder != null) {
                val cv =
                    ContentValues().apply {
                        put("payment_id", paymentId)
                        put("txid", txid)
                        put("amount_msat", amountMsat)
                        amountUSD?.let { put("amount_usd", it) }
                        btcPrice?.let { put("btc_price", it) }
                    }
                db.update("payments", cv, "id = ?", arrayOf(placeholder.id.toString()))
                rowId = placeholder.id
            } else {
                val cv =
                    ContentValues().apply {
                        put("payment_id", paymentId)
                        put("payment_type", "onchain")
                        put("direction", "received")
                        put("amount_msat", amountMsat)
                        put("amount_usd", amountUSD)
                        put("btc_price", btcPrice)
                        put("status", "pending")
                        put("txid", txid)
                        put("address", address)
                    }
                rowId = db.insert("payments", null, cv)
                dropMergedPlaceholders(db, address)
            }
            db.setTransactionSuccessful()
            return rowId
        } finally {
            db.endTransaction()
        }
    }

    /**
     * Deletes txid-less pending placeholders on [address] when two or more receive rows recorded
     * within [MERGED_RECEIVE_WINDOW_SECS] after them add up to exactly their amount. The
     * balance-delta path writes one placeholder for everything that arrived between two checks, so
     * two deposits landing together share one row until each gets its own txid row (#317). A single
     * later row never matches: that is a separate deposit. Other deposits recorded after the
     * placeholder are left out of the sum.
     */
    private fun dropMergedPlaceholders(db: SQLiteDatabase, address: String) {
        val placeholders =
            db.rawQuery(
                    "SELECT id, amount_msat, created_at FROM payments WHERE payment_type = 'onchain' AND direction = 'received' AND address = ? AND status = 'pending' AND (txid IS NULL OR txid = '')",
                    arrayOf(address),
                )
                .use { c ->
                    buildList {
                        while (c.moveToNext()) add(Triple(c.getLong(0), c.getLong(1), c.getLong(2)))
                    }
                }
        for ((id, amountMsat, createdAt) in placeholders) {
            // The rows that split a placeholder are recorded soon after it, so the earliest few
            // are enough and keep the subset search small.
            val later =
                db.rawQuery(
                        "SELECT amount_msat FROM payments WHERE payment_type = 'onchain' AND direction = 'received' AND address = ? AND txid IS NOT NULL AND txid != '' AND status != 'failed' AND created_at >= ? AND created_at <= ? ORDER BY created_at ASC, id ASC LIMIT 16",
                        arrayOf(
                            address,
                            createdAt.toString(),
                            (createdAt + MERGED_RECEIVE_WINDOW_SECS).toString(),
                        ),
                    )
                    .use { c -> buildList { while (c.moveToNext()) add(c.getLong(0)) } }
            if (twoOrMoreSumTo(later, amountMsat)) {
                db.delete("payments", "id = ?", arrayOf(id.toString()))
            }
        }
    }

    /** Whether two or more of [amounts] add up to exactly [target]. */
    private fun twoOrMoreSumTo(amounts: List<Long>, target: Long): Boolean {
        var single = emptySet<Long>()
        var multiple = emptySet<Long>()
        for (amount in amounts) {
            multiple = multiple + (single + multiple).map { it + amount }.filter { it <= target }
            if (amount <= target) single = single + amount
        }
        return target in multiple
    }

    /**
     * Records a deposit found by an on-chain address lookup. Skipped when a resolved receive row
     * for this txid, or a txid-less one with the same amount, already exists in the window (older
     * rows may lack a txid, so the txid check alone would duplicate them). Txid-less pending
     * placeholders are adopted instead.
     */
    fun recordMissedReceive(
        txid: String,
        amountSats: Long,
        amountUSD: Double?,
        btcPrice: Double?,
        address: String,
        sinceSecs: Long,
    ): Long = writableDatabase.transaction {
        if (hasPendingSpliceWithoutTxid(this)) return@transaction -1L
        insertMissedReceiveIfNew(this, txid, amountSats, amountUSD, btcPrice, address, sinceSecs)
    }

    /**
     * Records recovered missed receives in one transaction; see [MissedReceiveRecovery.recordEach].
     */
    fun recordMissedReceives(
        receives: List<MissedReceiveRecovery.Receive>,
        btcPrice: Double,
        address: String,
        sinceSecs: Long,
    ): List<MissedReceiveRecovery.Receive> = writableDatabase.transaction {
        MissedReceiveRecovery.recordEach(
            receives,
            btcPrice,
            spliceWithoutTxid = { hasPendingSpliceWithoutTxid(this) },
        ) { receive, amountUsd, price ->
            insertMissedReceiveIfNew(
                this,
                receive.txid,
                receive.sats,
                amountUsd,
                price,
                address,
                sinceSecs,
            )
        }
    }

    private fun hasPendingSpliceWithoutTxid(db: SQLiteDatabase): Boolean =
        db.rawQuery(
                "SELECT 1 FROM payments WHERE status = 'pending' AND payment_type IN ('splice_in','splice_out') AND (txid IS NULL OR txid = '') LIMIT 1",
                null,
            )
            .use { it.moveToFirst() }

    private fun insertMissedReceiveIfNew(
        db: SQLiteDatabase,
        txid: String,
        amountSats: Long,
        amountUSD: Double?,
        btcPrice: Double?,
        address: String,
        sinceSecs: Long,
    ): Long {
        val duplicate =
            db.rawQuery(
                    """
                    SELECT 1 FROM payments
                    WHERE payment_type = 'onchain' AND direction = 'received'
                      AND amount_msat = ? AND created_at >= ?
                      AND status != 'failed' AND (txid IS NULL OR txid = ?)
                      AND NOT (status = 'pending' AND txid IS NULL)
                    LIMIT 1
                    """
                        .trimIndent(),
                    arrayOf((amountSats * 1000).toString(), sinceSecs.toString(), txid),
                )
                .use { it.moveToFirst() }
        if (duplicate) return -1L
        return recordWebSocketReceive(
            paymentId = "onchain_receive_$txid",
            amountMsat = amountSats * 1000,
            amountUSD = amountUSD,
            btcPrice = btcPrice,
            txid = txid,
            address = address,
        )
    }

    /**
     * Whether a txid-less pending receive could adopt a txid. Rows without an address never can: an
     * amount match alone doesn't prove which transaction paid them.
     */
    fun hasTxidlessPendingReceive(): Boolean =
        readableDatabase
            .rawQuery(
                """
                SELECT 1 FROM payments
                WHERE payment_type = 'onchain' AND direction = 'received'
                  AND status = 'pending' AND (txid IS NULL OR txid = '')
                  AND address IS NOT NULL AND address != ''
                LIMIT 1
                """
                    .trimIndent(),
                null,
            )
            .use { it.moveToFirst() }

    data class TxidlessReceive(val id: Long, val address: String)

    /**
     * Txid-less pending receives that have an address and exactly [amountMsat], oldest first. Empty
     * when a row already carries [txid]. [seenAtSecs] is when the wallet last updated that
     * transaction; a row created more than [RECEIVE_ADOPTION_SLACK_SECS] after that cannot be this
     * deposit (an older payment to a reused address), so it is skipped. The caller checks that
     * [txid] pays the address before calling [adoptTxidForRow].
     */
    fun findTxidlessReceives(
        txid: String,
        amountMsat: Long,
        seenAtSecs: Long,
    ): List<TxidlessReceive> {
        val db = readableDatabase
        val tracked =
            db.rawQuery("SELECT 1 FROM payments WHERE txid = ? LIMIT 1", arrayOf(txid)).use {
                it.moveToFirst()
            }
        if (tracked) return emptyList()
        return db.rawQuery(
                """
                SELECT id, address FROM payments
                WHERE payment_type = 'onchain' AND direction = 'received'
                  AND status = 'pending' AND (txid IS NULL OR txid = '')
                  AND address IS NOT NULL AND address != ''
                  AND amount_msat = ?
                  AND created_at <= ?
                ORDER BY created_at ASC
                """
                    .trimIndent(),
                arrayOf(
                    amountMsat.toString(),
                    (seenAtSecs + RECEIVE_ADOPTION_SLACK_SECS).toString(),
                ),
            )
            .use {
                buildList {
                    while (it.moveToNext()) {
                        add(TxidlessReceive(it.getLong(0), it.getString(1)))
                    }
                }
            }
    }

    /**
     * Attaches [txid] to the txid-less pending receive [rowId]. Does nothing if the row got a txid
     * meanwhile or any row already carries [txid]. Returns true when the row was updated.
     */
    fun adoptTxidForRow(rowId: Long, txid: String): Boolean {
        val db = writableDatabase
        db.beginTransaction()
        try {
            val tracked =
                db.rawQuery("SELECT 1 FROM payments WHERE txid = ? LIMIT 1", arrayOf(txid)).use {
                    it.moveToFirst()
                }
            if (tracked) return false
            val cv =
                ContentValues().apply {
                    put("payment_id", "onchain_receive_$txid")
                    put("txid", txid)
                }
            val updated =
                db.update(
                    "payments",
                    cv,
                    "id = ? AND status = 'pending' AND (txid IS NULL OR txid = '')",
                    arrayOf(rowId.toString()),
                ) > 0
            db.setTransactionSuccessful()
            return updated
        } finally {
            db.endTransaction()
        }
    }

    /**
     * Reconcile an HTTP-resolver-resolved txid against the receive rows, in one transaction. If a
     * row already carries the txid AND its amount matches the placeholder's, the websocket recorded
     * this same deposit first — the placeholder is a duplicate, delete it. On an amount mismatch
     * the placeholder is a different deposit whose txid the resolver couldn't tell apart (the
     * resolver looks up by address, not per-deposit), so it is left alone rather than deleted or
     * mislabeled. With no websocket row, attach the txid to the placeholder with the same amount.
     */
    fun reconcileResolvedReceiveTxid(txid: String, address: String, amountMsat: Long): Boolean {
        val db = writableDatabase
        db.beginTransaction()
        try {
            val websocketRowAmountMsat =
                db.rawQuery(
                        "SELECT amount_msat FROM payments WHERE txid = ? LIMIT 1",
                        arrayOf(txid),
                    )
                    .use { c -> if (c.moveToFirst()) c.getLong(0) else null }

            val changed =
                if (websocketRowAmountMsat != null) {
                    // The websocket already recorded this deposit; only the placeholder with the
                    // SAME amount is its duplicate — a different-amount placeholder belongs to
                    // another deposit and must survive.
                    findPendingPlaceholder(db, address, websocketRowAmountMsat)?.let {
                        db.delete("payments", "id = ?", arrayOf(it.id.toString())) > 0
                    } ?: false
                } else {
                    // A placeholder with a different amount is another deposit, or several
                    // deposits merged into one row (#317), so it must not take this txid.
                    findPendingPlaceholder(db, address, amountMsat)?.let {
                        val cv = ContentValues().apply { put("txid", txid) }
                        db.update("payments", cv, "id = ?", arrayOf(it.id.toString())) > 0
                    } ?: false
                }
            db.setTransactionSuccessful()
            return changed
        } finally {
            db.endTransaction()
        }
    }

    fun failPaymentByTxid(txid: String) {
        writableDatabase.execSQL(
            "UPDATE payments SET status = 'failed' WHERE txid = ? AND status = 'pending'",
            arrayOf(txid),
        )
    }

    fun getPendingChannelClosePaymentId(): String? {
        val cursor =
            readableDatabase.rawQuery(
                "SELECT payment_id FROM payments WHERE payment_type = 'channel_close' AND status = 'pending' ORDER BY created_at DESC LIMIT 1",
                null,
            )
        return cursor.use { if (it.moveToFirst()) it.getString(0) else null }
    }

    fun getPaymentTxid(paymentId: String): String? {
        val cursor =
            readableDatabase.rawQuery(
                "SELECT txid FROM payments WHERE payment_id = ?",
                arrayOf(paymentId),
            )
        return cursor.use { if (it.moveToFirst()) it.getString(0) else null }
    }

    /**
     * payment_type, direction, amount_msat, and destination address for a row by id — used to check
     * whether a just-completed row was a splice-out (which can raise the on-chain balance if
     * self-sent) without relying on possibly-stale in-memory splice state.
     */
    data class PaymentAccountingInfo(
        val paymentType: String,
        val direction: String,
        val amountMsat: Long,
        val address: String?,
    )

    fun getPaymentTypeDirectionAmountMsat(id: Long): PaymentAccountingInfo? {
        return readableDatabase
            .rawQuery(
                "SELECT payment_type, direction, amount_msat, address FROM payments WHERE id = ? LIMIT 1",
                arrayOf(id.toString()),
            )
            .use { c ->
                if (c.moveToFirst()) {
                    PaymentAccountingInfo(
                        c.getString(0),
                        c.getString(1),
                        c.getLong(2),
                        c.getStringOrNull(3),
                    )
                } else {
                    null
                }
            }
    }

    /**
     * True if any row (of any payment_type/status) already claims this txid — used to avoid
     * inserting a duplicate deposit row for a txid that a splice/close has already reconciled onto
     * its own row (e.g. a self-send whose original receive row was deleted and replaced).
     */
    fun paymentExistsForTxid(txid: String): Boolean {
        return readableDatabase
            .rawQuery(
                "SELECT 1 FROM payments WHERE txid = ? LIMIT 1",
                arrayOf(txid),
            )
            .use { it.moveToFirst() }
    }

    /**
     * True if this address has ever received an on-chain deposit we recorded — i.e. it is one of
     * our own wallet's addresses, not an arbitrary external destination. Used to gate the
     * splice-completion baseline advance to genuine self-sends only (#316 review): an external
     * splice-out never raises our own balance, so advancing the baseline for one anyway would
     * wrongly consume a concurrent, unrelated deposit's sats instead of surfacing them.
     */
    fun isKnownReceiveAddress(address: String): Boolean {
        return readableDatabase
            .rawQuery(
                "SELECT 1 FROM payments WHERE payment_type = 'onchain' AND direction = 'received' AND address = ? LIMIT 1",
                arrayOf(address),
            )
            .use { it.moveToFirst() }
    }

    private fun SQLiteDatabase.queryIds(sql: String, args: Array<String>): List<Long> =
        rawQuery(sql, args).use { cursor ->
            buildList { while (cursor.moveToNext()) add(cursor.getLong(0)) }
        }

    private fun SQLiteDatabase.recentPendingSpliceIds(
        paymentRowId: Long?,
        cutoff: Long,
    ): List<Long> {
        val idClause = if (paymentRowId == null) "" else "AND id = ?"
        val args = buildList {
            if (paymentRowId != null) add(paymentRowId.toString())
            add(cutoff.toString())
        }
            .toTypedArray()
        return queryIds(
            """
            SELECT id FROM payments
            WHERE payment_type IN ('splice_in','splice_out')
              AND status = 'pending' AND txid IS NULL
              $idClause AND created_at >= ?
            LIMIT 2
            """
                .trimIndent(),
            args,
        )
    }

    /**
     * Assigns a negotiated txid to one pending splice without guessing from payment history. The
     * exact row is preferred. After a process restart, where that in-memory id is gone, exactly one
     * recent pending NULL-txid splice must exist or no row is changed.
     */
    fun assignPendingSpliceTxid(
        txid: String,
        paymentRowId: Long? = null,
        nowEpochSecs: Long = System.currentTimeMillis() / 1000L,
    ): Long? {
        val normalizedTxid = txid.trim()
        if (normalizedTxid.isEmpty()) return null

        return try {
            writableDatabase.transaction {
                val existing =
                    queryIds(
                        "SELECT id FROM payments WHERE txid = ? AND payment_type IN ('splice_in','splice_out') AND status = 'pending' LIMIT 2",
                        arrayOf(normalizedTxid),
                    )
                if (existing.isNotEmpty()) {
                    return@transaction existing.singleOrNull()?.takeIf {
                        paymentRowId == null || it == paymentRowId
                    }
                }

                // Resolve the splice candidate before touching any conflicting row: if this txid
                // can't be assigned to a single, unambiguous, non-expired splice, nothing here
                // may mutate the DB — a conflicting row found below must survive intact.
                val cutoff = nowEpochSecs - PENDING_SPLICE_WITHOUT_TXID_TIMEOUT_SECS
                val candidateId =
                    recentPendingSpliceIds(paymentRowId, cutoff).singleOrNull()
                        ?: return@transaction null

                val txidInUse =
                    rawQuery(
                            "SELECT id, payment_type, direction FROM payments WHERE txid = ? LIMIT 1",
                            arrayOf(normalizedTxid),
                        )
                        .use { c ->
                            if (c.moveToFirst())
                                Triple(c.getLong(0), c.getString(1), c.getString(2))
                            else null
                        }
                if (txidInUse != null) {
                    val (conflictingId, conflictingType, conflictingDirection) = txidInUse
                    // Callers always pass the splice's own observed txid, so a collision here
                    // means the conflicting row describes the SAME transaction — a splice-out
                    // paying our own tracked receive address, recorded as a plain onchain deposit
                    // by the unconditional websocket receive handler (#316) before this splice's
                    // txid could be assigned. Reclaim it for the splice row and drop the
                    // now-redundant duplicate.
                    if (conflictingType != "onchain" || conflictingDirection != "received") {
                        return@transaction null
                    }
                    delete("payments", "id = ?", arrayOf(conflictingId.toString()))
                }

                val values = ContentValues().apply { put("txid", normalizedTxid) }
                val updated =
                    update(
                        "payments",
                        values,
                        """
                        id = ? AND status = 'pending' AND txid IS NULL
                          AND NOT EXISTS (SELECT 1 FROM payments WHERE txid = ? AND id != ?)
                        """
                            .trimIndent(),
                        arrayOf(candidateId.toString(), normalizedTxid, candidateId.toString()),
                    )
                // If the update didn't land, roll back so a just-deleted conflicting row isn't
                // lost for an assignment that ultimately failed.
                if (updated == 1) candidateId else throw SpliceTxidAssignmentAbortedException
            }
        } catch (_: SpliceTxidAssignmentAbortedException) {
            null
        }
    }

    /**
     * Fails txid-less on-chain rows still pending after [STALE_PENDING_ONCHAIN_SECS]: nothing can
     * ever resolve them. Returns how many rows changed.
     */
    fun failStaleTxidlessOnchain(nowEpochSecs: Long = System.currentTimeMillis() / 1000L): Int =
        writableDatabase.update(
            "payments",
            ContentValues().apply { put("status", "failed") },
            "payment_type = 'onchain' AND status = 'pending' AND (txid IS NULL OR txid = '') " +
                "AND created_at < ?",
            arrayOf((nowEpochSecs - STALE_PENDING_ONCHAIN_SECS).toString()),
        )

    /**
     * Fails one on-chain row that is still unconfirmed after [STALE_PENDING_ONCHAIN_SECS]. Call it
     * only after the block explorer failed to find the row's transaction, so a dropped send doesn't
     * read "Sending onchain…" forever while a confirmed one is never failed.
     */
    fun failStaleOnchainRow(
        rowId: Long,
        nowEpochSecs: Long = System.currentTimeMillis() / 1000L,
    ): Boolean =
        writableDatabase.update(
            "payments",
            ContentValues().apply { put("status", "failed") },
            "id = ? AND payment_type = 'onchain' AND status = 'pending' AND confirmations = 0 " +
                "AND created_at < ?",
            arrayOf(rowId.toString(), (nowEpochSecs - STALE_PENDING_ONCHAIN_SECS).toString()),
        ) > 0

    /** Marks one pre-negotiation splice failed. Failed rows are terminal. */
    fun failPendingSplice(
        paymentRowId: Long? = null,
        nowEpochSecs: Long = System.currentTimeMillis() / 1000L,
    ): Boolean {
        return writableDatabase.transaction {
            val cutoff = nowEpochSecs - PENDING_SPLICE_WITHOUT_TXID_TIMEOUT_SECS
            val candidates = recentPendingSpliceIds(paymentRowId, cutoff)
            val candidateId = candidates.singleOrNull() ?: return@transaction false
            val values = ContentValues().apply { put("status", "failed") }
            update(
                "payments",
                values,
                "id = ? AND status = 'pending' AND txid IS NULL",
                arrayOf(candidateId.toString()),
            ) == 1
        }
    }

    /**
     * Removes an un-started pre-negotiation row saved before a native splice call that threw
     * synchronously. Rows already bound to a txid, claimed by a splice event, or held by a
     * negotiated LSP splice are kept intact.
     */
    fun discardPendingSpliceStart(
        paymentRowId: Long?,
        nowEpochSecs: Long = System.currentTimeMillis() / 1000L,
    ): Boolean {
        paymentRowId ?: return false
        val lspSpliceCutoff = nowEpochSecs - SpliceEventRecorder.LSP_SPLICE_PENDING_MAX_AGE_SECS
        return writableDatabase.transaction {
            val deleted =
                delete(
                    "payments",
                    "id = ? AND payment_type IN ('splice_in','splice_out') " +
                        "AND status = 'pending' AND txid IS NULL " +
                        "AND NOT EXISTS (SELECT 1 FROM splice_events e WHERE e.payment_row_id = payments.id) " +
                        "AND NOT ${heldByLspSpliceSql("payments.id")}",
                    arrayOf(paymentRowId.toString(), lspSpliceCutoff.toString()),
                ) == 1
            if (deleted) {
                delete("splice_operations", "payment_row_id = ?", arrayOf(paymentRowId.toString()))
            }
            deleted
        }
    }

    /**
     * Marks the negotiated splice carrying this exact txid failed once esplora proved it was never
     * broadcast.
     */
    fun failNegotiatedSplice(txid: String, paymentRowId: Long?): Boolean {
        val values = ContentValues().apply { put("status", "failed") }
        val rowClause = if (paymentRowId == null) "" else " AND id = ?"
        val args = listOfNotNull(txid, paymentRowId?.toString()).toTypedArray()
        return writableDatabase.update(
            "payments",
            values,
            "txid = ? AND status = 'pending' AND payment_type IN ('splice_in','splice_out')$rowClause",
            args,
        ) == 1
    }

    /** Checking and completing use the same pending, exact-txid operation. */
    fun hasPendingSpliceFor(txid: String): Boolean = getSplice(txid)?.status == "pending"

    fun getSplice(txid: String): PaymentRecord? {
        val ids =
            readableDatabase.queryIds(
                "SELECT id FROM payments WHERE payment_type IN ('splice_in','splice_out') AND txid = ? LIMIT 2",
                arrayOf(txid),
            )
        val rowId = ids.singleOrNull() ?: return null
        return getPaymentByRowId(rowId)
    }

    fun getPaymentByRowId(rowId: Long): PaymentRecord? =
        readableDatabase
            .rawQuery(
                "SELECT id, payment_id, payment_type, direction, amount_msat, amount_usd, btc_price, counterparty, status, created_at, fee_msat, txid, address, confirmations FROM payments WHERE id = ?",
                arrayOf(rowId.toString()),
            )
            .use { c ->
                if (!c.moveToFirst()) null
                else
                    PaymentRecord(
                        id = c.getLong(0),
                        paymentId = c.getStringOrNull(1),
                        paymentType = c.getString(2),
                        direction = c.getString(3),
                        amountMsat = c.getLong(4),
                        amountUSD = c.getDoubleOrNull(5),
                        btcPrice = c.getDoubleOrNull(6),
                        counterparty = c.getStringOrNull(7),
                        status = c.getString(8),
                        createdAt = c.getLong(9),
                        feeMsat = c.getLong(10),
                        txid = c.getStringOrNull(11),
                        address = c.getStringOrNull(12),
                        confirmations = c.getInt(13),
                    )
            }

    fun completeSplice(txid: String): Boolean = writableDatabase.transaction {
        val row = getSplice(txid)?.takeIf { it.status == "pending" } ?: return@transaction false
        update(
            "payments",
            ContentValues().apply {
                put("status", "completed")
                put("confirmations", 1)
            },
            "id = ? AND txid = ? AND status = 'pending'",
            arrayOf(row.id.toString(), txid),
        ) == 1
    }

    fun getPendingSpliceTxid(): String? {
        val txids =
            readableDatabase
                .rawQuery(
                    "SELECT txid FROM payments WHERE status = 'pending' AND payment_type IN ('splice_in','splice_out') AND txid IS NOT NULL LIMIT 2",
                    null,
                )
                .use { cursor ->
                    buildList { while (cursor.moveToNext()) add(cursor.getString(0)) }
                }
        return txids.singleOrNull()
    }

    /** The LSP's splice on [txid], if the app saw it negotiated. */
    fun getLspSplice(txid: String): LspSplice? = SpliceEventRecorder.lspSplice(this, txid)

    /** Whether the LSP has a splice negotiated on the channel that has not locked yet. */
    fun hasPendingLspSplice(nowEpochSecs: Long = System.currentTimeMillis() / 1000L): Boolean =
        SpliceEventRecorder.hasPendingLspSplice(this, nowEpochSecs)

    /** The txid of the pending splice on this channel, if there is exactly one. */
    fun getPendingSpliceTxid(userChannelId: String, channelId: String): String? {
        val txids =
            readableDatabase
                .rawQuery(
                    "SELECT p.txid FROM payments p " +
                        "JOIN splice_operations s ON s.payment_row_id = p.id " +
                        "WHERE p.status = 'pending' AND p.txid IS NOT NULL " +
                        "AND p.payment_type IN ('splice_in','splice_out') " +
                        "AND s.user_channel_id = ? AND s.channel_id = ? LIMIT 2",
                    arrayOf(userChannelId, channelId),
                )
                .use { cursor ->
                    buildList { while (cursor.moveToNext()) add(cursor.getString(0)) }
                }
        return txids.singleOrNull()
    }

    fun hasPendingSplice(): Boolean {
        // If the app died before SpliceNegotiated delivered a txid, there is no
        // durable in-flight splice to wait for. Let that pre-negotiation lock heal.
        // Keep with-txid rows pending: confirmation can outlive the app process,
        // and the splice confirmation monitor completes them after 1 conf.
        SpliceEventRecorder.recoverAssignments(this)
        val noTxidCutoff =
            System.currentTimeMillis() / 1000 - PENDING_SPLICE_WITHOUT_TXID_TIMEOUT_SECS
        // Only an event whose txid can still be assigned proves negotiation; if assignment keeps
        // refusing the txid, that operation must still expire. A splice-out whose negotiation may
        // have been recorded as the LSP's splice waits for the ready event to settle which it was,
        // for at most a day from the first LSP splice that named it, so a later one (an RBF of it,
        // or a new splice) cannot extend it.
        val lspSpliceCutoff =
            System.currentTimeMillis() / 1000 - SpliceEventRecorder.LSP_SPLICE_PENDING_MAX_AGE_SECS
        writableDatabase.execSQL(
            "UPDATE payments SET status = 'failed' WHERE status = 'pending' AND payment_type IN ('splice_in','splice_out') AND txid IS NULL AND created_at < ? AND NOT EXISTS (SELECT 1 FROM splice_events e WHERE e.payment_row_id = payments.id AND e.txid IS NOT NULL AND NOT EXISTS (SELECT 1 FROM payments o WHERE o.txid = e.txid AND o.id != payments.id)) AND NOT ${heldByLspSpliceSql("payments.id")}",
            arrayOf(noTxidCutoff, lspSpliceCutoff),
        )
        val cursor =
            readableDatabase.rawQuery(
                "SELECT 1 FROM payments WHERE status = 'pending' AND payment_type IN ('splice_in','splice_out') LIMIT 1",
                null,
            )
        return cursor.use { it.moveToFirst() }
    }

    /**
     * Whether a Move still waiting for its transaction is held by an LSP splice that named it
     * ([heldByLspSpliceSql]): a failed negotiation is then not taken as the Move's.
     */
    fun lspSpliceHoldsAMove(nowEpochSecs: Long = System.currentTimeMillis() / 1000L): Boolean =
        readableDatabase
            .rawQuery(
                "SELECT 1 FROM payments WHERE payment_type IN ('splice_in','splice_out') " +
                    "AND status = 'pending' AND txid IS NULL " +
                    "AND ${heldByLspSpliceSql("payments.id")} LIMIT 1",
                arrayOf(
                    (nowEpochSecs - SpliceEventRecorder.LSP_SPLICE_PENDING_MAX_AGE_SECS).toString()
                ),
            )
            .use { it.moveToFirst() }

    /**
     * Whether a move of ours that has not failed or expired spends [fundingTxid], the channel's
     * funding output as LDK reports it. LDK reports the pre-splice output until the splice locks,
     * which comes after it confirms (#456).
     */
    fun moveSpends(userChannelId: String, fundingTxid: String): Boolean =
        readableDatabase
            .rawQuery(
                "SELECT 1 FROM splice_operations s JOIN payments p ON p.id = s.payment_row_id WHERE s.user_channel_id = ? AND s.previous_funding_txid = ? AND p.status IN ('pending', 'completed') LIMIT 1",
                arrayOf(userChannelId, fundingTxid),
            )
            .use { it.moveToFirst() }

    // --- Prices ---

    fun pruneHistoricalData(db: SQLiteDatabase = writableDatabase) {
        db.execSQL(
            "DELETE FROM price_history WHERE timestamp < strftime('%s', 'now') - $PRICE_HISTORY_RETENTION_SECONDS"
        )
    }

    fun recordPrice(price: Double, source: String?) {
        val cv =
            ContentValues().apply {
                put("price", price)
                put("source", source)
            }
        writableDatabase.insert("price_history", null, cv)
    }

    fun getPriceHistory(hours: Int = 24): List<PriceRecord> {
        val cutoff = System.currentTimeMillis() / 1000 - hours * 3600
        val cursor =
            readableDatabase.rawQuery(
                "SELECT id, price, source, timestamp FROM price_history WHERE timestamp >= ? ORDER BY timestamp ASC",
                arrayOf(cutoff.toString()),
            )
        return cursor.use { c ->
            val list = mutableListOf<PriceRecord>()
            while (c.moveToNext()) {
                list.add(
                    PriceRecord(
                        id = c.getLong(0),
                        price = c.getDouble(1),
                        source = c.getStringOrNull(2),
                        timestamp = c.getLong(3),
                    )
                )
            }
            list
        }
    }

    fun getDailyPrices(days: Int = 365): List<DailyPriceRecord> {
        val cursor =
            readableDatabase.rawQuery(
                "SELECT date, open, high, low, close, volume FROM daily_prices ORDER BY date DESC LIMIT ?",
                arrayOf(days.toString()),
            )
        return cursor.use { c ->
            val list = mutableListOf<DailyPriceRecord>()
            while (c.moveToNext()) {
                list.add(
                    DailyPriceRecord(
                        date = c.getString(0),
                        open = c.getDouble(1),
                        high = c.getDouble(2),
                        low = c.getDouble(3),
                        close = c.getDouble(4),
                        volume = c.getDoubleOrNull(5),
                    )
                )
            }
            list
        }
    }

    fun seedHistoricalPrices() {
        val db = writableDatabase
        // Check if already seeded
        val cursor = db.rawQuery("SELECT COUNT(*) FROM daily_prices", null)
        val count = cursor.use { if (it.moveToFirst()) it.getInt(0) else 0 }
        if (count >= 100) return // already seeded

        db.beginTransaction()
        try {
            db.compileStatement(
                    "INSERT OR IGNORE INTO daily_prices (date, open, high, low, close, source) VALUES (?, ?, ?, ?, ?, 'seed')"
                )
                .use { stmt ->
                    for (p in HistoricalPrices.seedPrices) {
                        stmt.clearBindings()
                        stmt.bindString(1, p.date)
                        stmt.bindDouble(2, p.open)
                        stmt.bindDouble(3, p.high)
                        stmt.bindDouble(4, p.low)
                        stmt.bindDouble(5, p.close)
                        stmt.executeInsert()
                    }
                }
            db.setTransactionSuccessful()
        } finally {
            db.endTransaction()
        }
    }

    fun getOldestPriceHistoryTimestamp(): Long? {
        val cursor =
            readableDatabase.rawQuery(
                "SELECT MIN(timestamp) FROM price_history",
                null,
            )
        return cursor.use { if (it.moveToFirst() && !it.isNull(0)) it.getLong(0) else null }
    }

    fun getLatestPriceHistoryTimestamp(): Long? {
        val cursor =
            readableDatabase.rawQuery(
                "SELECT MAX(timestamp) FROM price_history",
                null,
            )
        return cursor.use { if (it.moveToFirst() && !it.isNull(0)) it.getLong(0) else null }
    }

    fun backfillHourlyPrices(candles: List<Pair<Long, Double>>): Int =
        PriceBackfill.backfillHourlyPrices(writableDatabase, candles)

    fun recordDailyPrice(
        date: String,
        open: Double,
        high: Double,
        low: Double,
        close: Double,
        volume: Double?,
        source: String?,
    ) {
        val cv =
            ContentValues().apply {
                put("date", date)
                put("open", open)
                put("high", high)
                put("low", low)
                put("close", close)
                put("volume", volume)
                put("source", source)
            }
        writableDatabase.insertWithOnConflict(
            "daily_prices",
            null,
            cv,
            SQLiteDatabase.CONFLICT_REPLACE,
        )
    }

    fun getLatestDailyPriceDate(): String? {
        val cursor =
            readableDatabase.rawQuery(
                "SELECT date FROM daily_prices ORDER BY date DESC LIMIT 1",
                null,
            )
        return cursor.use { if (it.moveToFirst() && !it.isNull(0)) it.getString(0) else null }
    }

    fun backfillDailyPrices(prices: List<DailyPriceRecord>): Int =
        PriceBackfill.backfillDailyPrices(writableDatabase, prices)
}

// Cursor extension helpers
private fun Cursor.getStringOrNull(index: Int): String? =
    if (isNull(index)) null else getString(index)

private fun Cursor.getDoubleOrNull(index: Int): Double? =
    if (isNull(index)) null else getDouble(index)

private fun Cursor.getLongOrNull(index: Int): Long? = if (isNull(index)) null else getLong(index)
