import Foundation

/// SQL both writers run against the shared database: the app's repositories and the
/// notification extension's raw sqlite3 layer. One text per rule keeps the two processes from
/// drifting; each side binds the `?` parameters in the order documented here.
enum SharedPaymentSQL {
    // MARK: - Payments

    /// [column] holds no txid (NULL or empty): a row no transaction is attached to yet.
    static func lacksTxid(_ column: String = "txid") -> String {
        "(\(column) IS NULL OR \(column) = '')"
    }

    /// ?1 status, ?2 fee msat, ?3 payment id. Only a pending row moves.
    static let resolvePendingPaymentWithFee =
        "UPDATE payments SET status = ?, fee_msat = ? WHERE payment_id = ? AND status = 'pending'"

    /// ?1 status, ?2 payment id. Only a pending row moves.
    static let resolvePendingPayment =
        "UPDATE payments SET status = ? WHERE payment_id = ? AND status = 'pending'"

    // MARK: - Stability send

    /// Releases the in-flight stability send marker, unblocking the next send.
    static let clearPendingStabilitySend = "DELETE FROM pending_stability_send WHERE id = 1"

    // MARK: - Sends waiting for the LSP's books

    /// A send whose stable deduction waits for a trusted price. The LSP books such a send at its
    /// own price and syncs. Until a newer sync or trade result lands, a payment to the LSP would
    /// pay the gap between the two prices.
    static let createAwaitingLspBooks = """
    CREATE TABLE IF NOT EXISTS awaiting_lsp_books (
        payment_id TEXT PRIMARY KEY NOT NULL,
        user_channel_id TEXT NOT NULL,
        sync_version INTEGER NOT NULL,
        created_at INTEGER NOT NULL
    )
    """

    /// How long a payment to the LSP waits for those books. The LSP syncs a send it forwards
    /// within seconds; an hour leaves room for its retries.
    static let awaitLspBooksMaxSecs: Int64 = 3600

    /// ?1 payment id, ?2 now, ?3 user channel id. Keeps the channel's current sync version.
    static let markAwaitingLspBooks = """
    INSERT OR IGNORE INTO awaiting_lsp_books (payment_id, user_channel_id, sync_version, created_at)
    SELECT ?1, user_channel_id, sync_version, ?2 FROM channels WHERE user_channel_id = ?3
    """

    /// No newer sync or trade result has reached the mark's channel.
    private static let lspBooksUnanswered = """
    EXISTS (SELECT 1 FROM channels c WHERE c.user_channel_id = a.user_channel_id \
    AND c.sync_version <= a.sync_version)
    """

    /// ?1 the oldest mark still waiting (now minus the wait), ?2 now. A mark stamped while the
    /// clock ran ahead counts as run out, not as waiting longer.
    private static let lspBooksOutOfTime = "(a.created_at < ?1 OR a.created_at > ?2)"

    /// ?1, ?2 as above. Whether a send still waits.
    static let anyAwaitingLspBooks = """
    SELECT 1 FROM awaiting_lsp_books a WHERE NOT \(lspBooksOutOfTime) AND \(lspBooksUnanswered) LIMIT 1
    """

    /// ?1, ?2 as above. Marks that ran out of time unanswered.
    static let expiredAwaitingLspBooks =
        "SELECT payment_id FROM awaiting_lsp_books a WHERE \(lspBooksOutOfTime) AND \(lspBooksUnanswered)"

    /// ?1, ?2 as above. Drops answered, expired and orphaned marks.
    static let dropSettledAwaitingLspBooks = """
    DELETE FROM awaiting_lsp_books WHERE payment_id IN \
    (SELECT payment_id FROM awaiting_lsp_books a WHERE \(lspBooksOutOfTime) OR NOT \(lspBooksUnanswered))
    """

    /// ?1 user channel id, ?2 the sync's version, ?3 the oldest mark still waiting, ?4 now. Whether
    /// a sync answers a send on that channel still waiting for the LSP's books: a mark from before
    /// the sync's version, unanswered and inside its hour, as `anyAwaitingLspBooks` counts.
    static let syncAnswersWaitingSend = """
    SELECT 1 FROM awaiting_lsp_books a WHERE a.user_channel_id = ?1 AND a.sync_version < ?2 \
    AND a.created_at >= ?3 AND a.created_at <= ?4 AND \(lspBooksUnanswered) LIMIT 1
    """

    // MARK: - Channels

    /// ?1 user channel id. The books a payment's backing change is applied to.
    static let selectChannelBooks = "SELECT stable_sats, expected_usd FROM channels WHERE user_channel_id = ?"

    /// ?1 new backing sats, ?2 user channel id.
    static let updateChannelBacking =
        "UPDATE channels SET stable_sats = ?, updated_at = strftime('%s', 'now') WHERE user_channel_id = ?"

    // MARK: - Trades

    /// Statuses a fee payment outcome may still move; signed results and paid fees are final.
    static let unresolvedTradeStatuses = "('prepared','sent','uncertain')"

    /// ?1 trade payment id. Whether a trade already carries this fee payment id.
    static let tradeWithPaymentId = "SELECT 1 FROM trades WHERE trade_payment_id = ? LIMIT 1"

    /// Whether any prepared trade still waits for its fee payment id.
    static let anyUnattachedPreparedTrade =
        "SELECT 1 FROM trades WHERE trade_payment_id IS NULL AND status = 'prepared' LIMIT 1"
    /// Binds ?1 reason code.
    private static let sendFailedAssignments =
        "status = 'send_failed', outcome = 'send_failed', reason_code = ?, resolved_at = strftime('%s', 'now')"

    /// ?1 trade payment id. Fee settlement is not trade acceptance: the trade waits for its result.
    static let markTradeFeePaid = """
    UPDATE trades SET status = 'fee_paid'
    WHERE trade_payment_id = ? AND status IN \(unresolvedTradeStatuses)
    """

    /// ?1 reason code, ?2 trade payment id.
    static let markTradeSendFailedByPaymentId = """
    UPDATE trades SET \(sendFailedAssignments)
    WHERE trade_payment_id = ? AND status IN \(unresolvedTradeStatuses)
    """

    /// ?1 reason code, ?2 trade row id.
    static let markTradeSendFailedById = """
    UPDATE trades SET \(sendFailedAssignments)
    WHERE id = ? AND status IN \(unresolvedTradeStatuses)
    """

    /// A recent prepared trade whose fee payment id was never attached, matched by fee amount.
    /// Callers select their own columns; binds ?1 fee msat, ?2 created-at cutoff.
    static let unattachedPreparedTradeMatch = """
    FROM trades
    WHERE trade_payment_id IS NULL AND status = 'prepared' AND fee_msat = ? AND created_at >= ?
    ORDER BY id DESC LIMIT 2
    """

    /// ?1 payment id, ?2 trade payment id, ?3 trade row id. Fee settled, the trade awaits its result.
    static let adoptPaidPaymentForUnattachedTrade = """
    UPDATE trades SET payment_id = ?, trade_payment_id = ?, status = 'fee_paid'
    WHERE id = ? AND trade_payment_id IS NULL AND status = 'prepared'
    """

    /// ?1 payment id, ?2 trade payment id, ?3 reason code, ?4 trade row id.
    static let adoptFailedPaymentForUnattachedTrade = """
    UPDATE trades
    SET payment_id = ?, trade_payment_id = ?, \(sendFailedAssignments)
    WHERE id = ? AND trade_payment_id IS NULL AND status = 'prepared'
    """
}
