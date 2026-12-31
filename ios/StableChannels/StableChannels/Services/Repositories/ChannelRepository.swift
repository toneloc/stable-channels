import Foundation
import SQLite3

/// Defines a contract for determining whether a channel has permanently closed on-chain.
protocol ChannelCloseChecking: Sendable {
    func isChannelClosed(channelId: String, userChannelId: String?) -> Bool
}

/// Verifies whether payments or pending_operations indicate a channel is permanently closed.
struct DefaultChannelCloseChecker: ChannelCloseChecking {
    private let rawSQL: RawSQL

    init(rawSQL: RawSQL) {
        self.rawSQL = rawSQL
    }

    func isChannelClosed(channelId: String, userChannelId: String? = nil) -> Bool {
        do {
            var paymentIds = [channelId, "close-\(channelId)"]
            if let userChannelId, !userChannelId.isEmpty {
                paymentIds.append(userChannelId)
                paymentIds.append("close-\(userChannelId)")
            }
            let placeholders = paymentIds.map { _ in "?" }.joined(separator: ", ")
            let paymentParams: [SQLValue] = paymentIds.map { .text($0) }
            let paymentRows = try rawSQL.query(
                "SELECT 1 FROM payments WHERE payment_type = 'channel_close' AND payment_id IN (\(placeholders)) LIMIT 1",
                params: paymentParams
            )
            if !paymentRows.isEmpty {
                return true
            }

            var opIds = [channelId, "close-\(channelId)"]
            if let userChannelId, !userChannelId.isEmpty {
                opIds.append(userChannelId)
                opIds.append("close-\(userChannelId)")
            }
            let opPlaceholders = opIds.map { _ in "?" }.joined(separator: ", ")
            let opParams: [SQLValue] = opIds.map { .text($0) }
            let opRows = try rawSQL.query(
                "SELECT 1 FROM pending_operations WHERE op_type = 'channel_close' AND op_id IN (\(opPlaceholders)) LIMIT 1",
                params: opParams
            )
            return !opRows.isEmpty
        } catch {
            return false
        }
    }
}

struct DeferredTradeResponse {
    let paymentHash: String
    let signedRecord: Data
    let counterparty: String
}

/// The stored stable books after an outgoing reconcile, plus the repair when one was applied.
struct StoredBooksReconcile: Equatable {
    let repair: StabilityService.RepairResult?
    let expectedUSD: Double
    let backingSats: UInt64
}

final class ChannelRepository {
    private let rawSQL: RawSQL
    private let channelCloseChecker: ChannelCloseChecking

    init(
        rawSQL: RawSQL,
        channelCloseChecker: ChannelCloseChecking? = nil
    ) {
        self.rawSQL = rawSQL
        self.channelCloseChecker = channelCloseChecker ?? DefaultChannelCloseChecker(rawSQL: rawSQL)
    }

    /// Transfer custody from LDK only after the original signed envelope is durable.
    /// Keep the first envelope and its authenticated peer on redelivery.
    func deferTradeResponse(paymentHash: String, signedRecord: Data, counterparty: String) throws {
        try rawSQL.execute(
            """
            INSERT INTO deferred_trade_responses (payment_hash, signed_record, counterparty)
            VALUES (?, ?, ?) ON CONFLICT(payment_hash) DO NOTHING
            """,
            params: [.text(paymentHash), .text(signedRecord.base64EncodedString()), .text(counterparty)]
        )
    }

    func deferredTradeResponses() throws -> [DeferredTradeResponse] {
        try rawSQL.query(
            "SELECT payment_hash, signed_record, counterparty FROM deferred_trade_responses ORDER BY created_at, rowid"
        ).map { row in
            guard let data = Data(base64Encoded: row.string(1)) else {
                throw DatabaseError.executeFailed("Unreadable deferred trade response")
            }
            return DeferredTradeResponse(paymentHash: row.string(0), signedRecord: data, counterparty: row.string(2))
        }
    }

    func removeDeferredTradeResponse(paymentHash: String) throws {
        try rawSQL.execute("DELETE FROM deferred_trade_responses WHERE payment_hash = ?", params: [.text(paymentHash)])
    }

    /// Marks a send's deduction as waiting for the LSP's books, at the channel's sync version.
    func markAwaitingLspBooks(paymentId: String, userChannelId: String, now: Date = Date()) throws {
        try rawSQL.execute(SharedPaymentSQL.markAwaitingLspBooks, params: [
            .text(paymentId), .integer(Int64(now.timeIntervalSince1970)), .text(userChannelId)
        ])
    }

    /// True while a send's deduction still waits for the LSP's books: no newer sync or trade result
    /// has reached its channel, and the wait has not run out. Answered, expired and orphaned marks
    /// are dropped. An expired one is audited, and payments to the LSP then go ahead on the
    /// repaired books, as before.
    func awaitsLspBooks(now: Date = Date()) throws -> Bool {
        let nowSecs = Int64(now.timeIntervalSince1970)
        let times: [SQLValue] = [.integer(nowSecs - SharedPaymentSQL.awaitLspBooksMaxSecs), .integer(nowSecs)]
        let (expired, waiting) = try rawSQL.inTransaction {
            let expired = try rawSQL.query(SharedPaymentSQL.expiredAwaitingLspBooks, params: times)
                .compactMap { $0.first as? String }
            try rawSQL.execute(SharedPaymentSQL.dropSettledAwaitingLspBooks, params: times)
            let waiting = try !rawSQL.query(SharedPaymentSQL.anyAwaitingLspBooks, params: times).isEmpty
            return (expired, waiting)
        }
        for paymentId in expired {
            AuditService.log("LSP_BOOKS_WAIT_EXPIRED", data: ["payment_id": paymentId])
        }
        return waiting
    }

    /// Refresh the live capacity constraint without overwriting a concurrently settled allocation.
    func updateReceiverBalance(channelId: String, receiverSats: UInt64) throws {
        guard receiverSats <= UInt64(Int64.max) else {
            throw DatabaseError.executeFailed("Receiver balance exceeds SQLite integer range")
        }
        try rawSQL.execute(
            "UPDATE channels SET receiver_sats = ? WHERE channel_id = ?",
            params: [.integer(Int64(receiverSats)), .text(channelId)]
        )
    }

    func saveChannel(
        channelId: String,
        userChannelId: String,
        expectedUSD: Double,
        backingSats: UInt64,
        nativeSats: UInt64 = 0,
        note: String?,
        receiverSats: UInt64 = 0,
        latestPrice: Double = 0.0
    ) throws {
        let updateSQL = """
            UPDATE channels SET channel_id = ?, expected_usd = ?, stable_sats = ?,
                native_sats = ?, note = ?, receiver_sats = ?, latest_price = ?, updated_at = strftime('%s', 'now')
            WHERE user_channel_id = ?
        """
        let updated = try rawSQL.executeReturningChanges(updateSQL, params: [
            .text(channelId), .real(expectedUSD), .integer(Int64(backingSats)),
            .integer(Int64(nativeSats)),
            note.map { .text($0) } ?? .null, .integer(Int64(receiverSats)), .real(latestPrice),
            .text(userChannelId)
        ])

        if updated == 0 {
            let insertSQL = """
                INSERT INTO channels (channel_id, user_channel_id, expected_usd, stable_sats, native_sats, note, receiver_sats, latest_price)
                VALUES (?, ?, ?, ?, ?, ?, ?, ?)
                ON CONFLICT(channel_id) DO UPDATE SET
                    user_channel_id = excluded.user_channel_id,
                    expected_usd = excluded.expected_usd,
                    stable_sats = excluded.stable_sats,
                    native_sats = excluded.native_sats,
                    note = excluded.note,
                    receiver_sats = excluded.receiver_sats,
                    latest_price = excluded.latest_price,
                    updated_at = strftime('%s', 'now')
            """
            try rawSQL.execute(insertSQL, params: [
                .text(channelId), .text(userChannelId), .real(expectedUSD),
                .integer(Int64(backingSats)), .integer(Int64(nativeSats)),
                note.map { .text($0) } ?? .null,
                .integer(Int64(receiverSats)), .real(latestPrice)
            ])
        }
    }

    /// Persist channel metadata without touching stable_sats.
    func saveChannelPreservingBacking(
        channelId: String,
        userChannelId: String,
        expectedUSD: Double,
        nativeSats: UInt64 = 0,
        note: String?,
        receiverSats: UInt64 = 0,
        latestPrice: Double = 0.0
    ) throws {
        let sql = """
            UPDATE channels SET channel_id = ?, expected_usd = ?, native_sats = ?, note = ?,
                receiver_sats = ?, latest_price = ?, updated_at = strftime('%s', 'now')
            WHERE user_channel_id = ?
        """
        let changedRows = try rawSQL.executeReturningChanges(sql, params: [
            .text(channelId), .real(expectedUSD), .integer(Int64(nativeSats)),
            note.map { .text($0) } ?? .null, .integer(Int64(receiverSats)),
            .real(latestPrice), .text(userChannelId)
        ])
        guard changedRows == 1 else {
            throw DatabaseError.executeFailed(
                "channel metadata UPDATE affected \(changedRows) rows for user_channel_id=\(userChannelId)"
            )
        }
    }

    /// Reconcile a confirmed outgoing move against the stored row, not an in-memory snapshot
    /// that may predate a signed correction or a background settlement (#318). The backing
    /// becomes `receiverSats`, so a retry removes no more once the row fits the channel balance.
    /// Returns the committed books, read in the same transaction, for the caller to adopt.
    func reconcileOutgoingBacking(
        userChannelId: String,
        receiverSats: UInt64,
        price: Double
    ) throws -> StoredBooksReconcile {
        try rawSQL.inTransaction(mode: "IMMEDIATE") {
            let rows = try rawSQL.query(SharedPaymentSQL.selectChannelBooks, params: [.text(userChannelId)])
            guard let row = rows.first else { throw DatabaseError.missingChannelRow(userChannelId) }
            let backingSigned = row.int64(0)
            let expectedUSD = row.double(1)
            guard backingSigned >= 0 else {
                throw DatabaseError.executeFailed("Negative backing for user_channel_id=\(userChannelId)")
            }
            guard let repair = StabilityService.overflowRepair(
                expectedUSD: expectedUSD,
                backingSats: UInt64(backingSigned),
                receiverSats: receiverSats,
                price: price
            ) else {
                return StoredBooksReconcile(
                    repair: nil, expectedUSD: expectedUSD, backingSats: UInt64(backingSigned)
                )
            }
            let changes = try rawSQL.executeReturningChanges(
                """
                UPDATE channels
                SET expected_usd = ?, stable_sats = ?, receiver_sats = ?, native_sats = 0,
                    updated_at = strftime('%s', 'now')
                WHERE user_channel_id = ?
                """,
                params: [
                    .real(repair.newExpectedUSD), .integer(Int64(receiverSats)),
                    .integer(Int64(receiverSats)), .text(userChannelId)
                ]
            )
            guard changes == 1 else {
                throw DatabaseError.executeFailed(
                    "outgoing reconcile UPDATE affected \(changes) rows for user_channel_id=\(userChannelId)"
                )
            }
            return StoredBooksReconcile(repair: repair, expectedUSD: repair.newExpectedUSD, backingSats: receiverSats)
        }
    }

    func loadChannel(userChannelId: String? = nil) throws -> ChannelRecord? {
        let sql: String
        let params: [SQLValue]
        if let id = userChannelId, !id.isEmpty {
            sql = "SELECT channel_id, expected_usd, note, stable_sats, user_channel_id, receiver_sats, latest_price, native_sats, sync_version FROM channels WHERE user_channel_id = ?"
            params = [.text(id)]
        } else {
            sql = """
                SELECT channel_id, expected_usd, note, stable_sats, user_channel_id,
                       receiver_sats, latest_price, native_sats, sync_version
                FROM channels
                ORDER BY updated_at DESC, channel_id DESC
                LIMIT 1
            """
            params = []
        }
        let rows = try rawSQL.query(sql, params: params)
        guard let row = rows.first else { return nil }

        return ChannelRecord(
            channelId: row.string(0),
            userChannelId: row.string(4),
            expectedUSD: row.double(1),
            note: row.optString(2),
            backingSats: row.uInt64(3),
            nativeSats: row.uInt64(7),
            receiverSats: row.uInt64(5),
            latestPrice: row.double(6),
            syncVersion: row.uInt64(8)
        )
    }

    func deleteChannel(userChannelId: String) throws {
        try rawSQL.execute("DELETE FROM channels WHERE user_channel_id = ?", params: [.text(userChannelId)])
    }

    func reconcileChannels(liveUserChannelIds: [String], liveChannelIds: [String]) throws {
        if liveUserChannelIds.isEmpty && liveChannelIds.isEmpty {
            try rawSQL.execute("DELETE FROM channels", params: [])
        } else {
            let userPlaceholders = liveUserChannelIds.map { _ in "?" }.joined(separator: ",")
            let channelPlaceholders = liveChannelIds.map { _ in "?" }.joined(separator: ",")
            let params = (liveUserChannelIds + liveChannelIds).map { SQLValue.text($0) }
            try rawSQL.execute(
                "DELETE FROM channels WHERE user_channel_id NOT IN (\(userPlaceholders)) AND channel_id NOT IN (\(channelPlaceholders))",
                params: params
            )
        }
    }

    /// The channel's user id when the wallet has a row or a close record for it (close records carry the user
    /// channel id too); empty otherwise.
    func recordedIds(_ userChannelId: String) -> Set<String> {
        // A failed read counts as recorded: logging a refusal as a close is safer than dropping a real close.
        let row: ChannelRecord?
        do { row = try loadChannel(userChannelId: userChannelId) } catch { return [userChannelId] }
        let closed = isChannelClosed(channelId: userChannelId, userChannelId: userChannelId)
        return row != nil || closed ? [userChannelId] : []
    }

    /// True if a channel_close payment record already exists for this channel_id/user_channel_id — i.e. the
    /// channel is gone for good and will never reappear in the channels table.
    func isChannelClosed(channelId: String, userChannelId: String? = nil) -> Bool {
        channelCloseChecker.isChannelClosed(channelId: channelId, userChannelId: userChannelId)
    }

    func recordTrade(
        channelId: String,
        action: String,
        amountUSD: Double,
        amountBTC: Double,
        btcPrice: Double,
        feeUSD: Double,
        paymentId: String?,
        status: String
    ) throws -> Int64 {
        let sql = """
            INSERT INTO trades (channel_id, action, amount_usd, amount_btc, btc_price, fee_usd, payment_id, status)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?)
        """
        return try rawSQL.executeReturningRowId(sql, params: [
            .text(channelId), .text(action), .real(amountUSD), .real(amountBTC),
            .real(btcPrice), .real(feeUSD),
            paymentId.map { .text($0) } ?? .null, .text(status)
        ])
    }

    func recordPreparedTrade(_ trade: PreparedMobileTrade) throws -> Int64 {
        guard trade.feeMsat <= UInt64(Int64.max),
              trade.newBackingSats <= UInt64(Int64.max),
              trade.createdAt <= UInt64(Int64.max),
              trade.expiresAt <= UInt64(Int64.max) else {
            throw DatabaseError.executeFailed("Prepared trade values exceed SQLite integer range")
        }
        return try rawSQL.inTransaction {
            let unresolved = try rawSQL.query(
                "SELECT 1 FROM trades WHERE channel_id = ? AND status IN ('prepared','sent','fee_paid','uncertain') LIMIT 1",
                params: [.text(trade.channelId)]
            )
            guard unresolved.isEmpty else {
                throw DatabaseError.executeFailed("A previous trade is still awaiting its signed result")
            }
            return try rawSQL.executeReturningRowId(
                """
                INSERT INTO trades (
                    channel_id, user_channel_id, action, amount_usd, amount_btc, btc_price,
                    fee_usd, status, trade_id, request_hash, request_payload,
                    old_expected_usd, new_expected_usd, new_backing_sats, quote_price,
                    fee_msat, expires_at, created_at
                ) VALUES (?, ?, ?, ?, ?, ?, ?, 'prepared', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                """,
                params: [
                    .text(trade.channelId), .text(trade.userChannelId), .text(trade.action),
                    .real(trade.amountUSD), .real(trade.amountBTC), .real(trade.quotePrice),
                    .real(trade.feeUSD), .text(trade.tradeId), .text(trade.requestHash),
                    .text(trade.requestPayload), .real(trade.oldExpectedUSD),
                    .real(trade.newExpectedUSD), .integer(Int64(trade.newBackingSats)),
                    .real(trade.quotePrice), .integer(Int64(trade.feeMsat)),
                    .integer(Int64(trade.expiresAt)), .integer(Int64(trade.createdAt))
                ]
            )
        }
    }

    func attachTradePaymentId(tradeDbId: Int64, paymentId: String) throws -> Bool {
        guard TradeProtocol.isCanonicalIdentifier(paymentId) else { return false }
        return try rawSQL.executeReturningChanges(
            """
            UPDATE trades SET payment_id = ?, trade_payment_id = ?, status = 'sent'
            WHERE id = ? AND status = 'prepared'
            """,
            params: [.text(paymentId), .text(paymentId), .integer(tradeDbId)]
        ) == 1
    }

    func markTradeFeePaid(paymentId: String) throws -> Bool {
        try rawSQL.executeReturningChanges(SharedPaymentSQL.markTradeFeePaid, params: [.text(paymentId)]) == 1
    }

    func markKnownTradeFeePaid(tradeDbId: Int64, paymentId: String) throws -> Bool {
        guard TradeProtocol.isCanonicalIdentifier(paymentId) else { return false }
        return try rawSQL.executeReturningChanges(
            """
            UPDATE trades
            SET payment_id = ?, trade_payment_id = ?, status = 'fee_paid'
            WHERE id = ? AND status IN \(SharedPaymentSQL.unresolvedTradeStatuses)
              AND (trade_payment_id IS NULL OR trade_payment_id = ?)
            """,
            params: [
                .text(paymentId), .text(paymentId), .integer(tradeDbId), .text(paymentId)
            ]
        ) == 1
    }

    func tradePaymentExists(paymentId: String) throws -> Bool {
        try !rawSQL.query(SharedPaymentSQL.tradeWithPaymentId, params: [.text(paymentId)]).isEmpty
    }

    func hasUnattachedPreparedTrade() throws -> Bool {
        try !rawSQL.query(SharedPaymentSQL.anyUnattachedPreparedTrade).isEmpty
    }

    func adoptUnattachedPreparedTrade(
        paymentId: String,
        amountMsat: UInt64,
        now: UInt64 = UInt64(Date().timeIntervalSince1970)
    ) throws -> PendingTradePayment? {
        try attachToUnattachedPreparedTrade(
            paymentId: paymentId,
            amountMsat: amountMsat,
            now: now,
            sql: SharedPaymentSQL.adoptPaidPaymentForUnattachedTrade,
            params: [.text(paymentId), .text(paymentId)],
            resultingStatus: "fee_paid"
        )
    }

    func failUnattachedPreparedTrade(
        paymentId: String,
        amountMsat: UInt64,
        reasonCode: String? = nil,
        now: UInt64 = UInt64(Date().timeIntervalSince1970)
    ) throws -> PendingTradePayment? {
        try attachToUnattachedPreparedTrade(
            paymentId: paymentId,
            amountMsat: amountMsat,
            now: now,
            sql: SharedPaymentSQL.adoptFailedPaymentForUnattachedTrade,
            params: [.text(paymentId), .text(paymentId), reasonCode.map { .text($0) } ?? .null],
            resultingStatus: "send_failed"
        )
    }

    /// The one rule (shared with the notification extension) for a fee payment whose id was never
    /// attached: exactly one recent prepared trade with this fee amount takes it through `sql`,
    /// bound with `params` and then the trade row id.
    private func attachToUnattachedPreparedTrade(
        paymentId: String,
        amountMsat: UInt64,
        now: UInt64,
        sql: String,
        params: [SQLValue],
        resultingStatus: String
    ) throws -> PendingTradePayment? {
        guard TradeProtocol.isCanonicalIdentifier(paymentId), let amount = Int64(exactly: amountMsat),
              let cutoff = TradeProtocol.unattachedTradeCutoff(now: now) else { return nil }
        return try rawSQL.inTransaction {
            let rows = try rawSQL.query(
                "SELECT id, new_expected_usd, quote_price, action \(SharedPaymentSQL.unattachedPreparedTradeMatch)",
                params: [.integer(amount), .integer(cutoff)]
            )
            guard rows.count == 1, let row = rows.first else { return nil }
            let tradeDbId = row.int64(0)
            guard try rawSQL.executeReturningChanges(sql, params: params + [.integer(tradeDbId)]) == 1 else {
                throw DatabaseError.executeFailed("Prepared trade payment adoption lost its race")
            }
            return PendingTradePayment(
                newExpectedUSD: row.double(1),
                price: row.double(2),
                tradeDbId: tradeDbId,
                action: row.string(3),
                status: resultingStatus
            )
        }
    }

    func markTradeSendFailed(paymentId: String, reasonCode: String? = nil) throws -> Bool {
        try rawSQL.executeReturningChanges(
            SharedPaymentSQL.markTradeSendFailedByPaymentId,
            params: [reasonCode.map { .text($0) } ?? .null, .text(paymentId)]
        ) == 1
    }

    func markTradeSendFailed(tradeDbId: Int64, reasonCode: String? = nil) throws -> Bool {
        try rawSQL.executeReturningChanges(
            SharedPaymentSQL.markTradeSendFailedById,
            params: [reasonCode.map { .text($0) } ?? .null, .integer(tradeDbId)]
        ) == 1
    }

    func markExpiredTradesUncertain(now: UInt64 = UInt64(Date().timeIntervalSince1970)) throws -> Int {
        guard now <= UInt64(Int64.max) else { return 0 }
        return try rawSQL.executeReturningChanges(
            """
            UPDATE trades SET status = 'uncertain', uncertainty_reason = 'no_response'
            WHERE expires_at IS NOT NULL AND expires_at <= ?
              AND status IN ('prepared','sent','fee_paid')
            """,
            params: [.integer(Int64(now))]
        )
    }

    func markTradeResponseNotCommittable(_ message: TradeControlMessage) throws -> Bool {
        let channelId: String
        let correlation: TradeCorrelation
        switch message {
        case .sync(let sync):
            guard let syncCorrelation = sync.correlation else { return false }
            channelId = sync.channelId
            correlation = syncCorrelation
        case .rejected(let rejection):
            channelId = rejection.channelId
            correlation = rejection.correlation
        }
        return try rawSQL.executeReturningChanges(
            """
            UPDATE trades SET status = 'uncertain', uncertainty_reason = 'response_not_committable'
            WHERE channel_id = ? AND trade_id = ? AND request_hash = ?
              AND (trade_payment_id = ? OR trade_payment_id IS NULL)
              AND status IN ('prepared','sent','fee_paid','uncertain')
            """,
            params: [
                .text(channelId), .text(correlation.tradeId), .text(correlation.requestHash),
                .text(correlation.tradePaymentId)
            ]
        ) == 1
    }

    func unresolvedTradePayments() throws -> [String: PendingTradePayment] {
        let rows = try rawSQL.query(
            """
            SELECT trade_payment_id, new_expected_usd, quote_price, id, action, status
            FROM trades
            WHERE trade_payment_id IS NOT NULL
              AND status IN ('sent','fee_paid','uncertain')
            ORDER BY id
            """
        )
        return Dictionary(uniqueKeysWithValues: rows.map { row in
            (row.string(0), PendingTradePayment(
                newExpectedUSD: row.double(1),
                price: row.double(2),
                tradeDbId: row.int64(3),
                action: row.string(4),
                status: row.string(5)
            ))
        })
    }

    /// Terminal outcome for a trade's fee payment id, straight from SQLite — the source
    /// of truth that both the foreground handler and the NSE write. The in-memory outcome
    /// map alone misses results committed while the app was backgrounded or before a
    /// restart. Returns nil while the trade is unresolved.
    func terminalTradeOutcome(paymentId: String) throws -> (accepted: Bool, reasonCode: String?)? {
        let rows = try rawSQL.query(
            """
            SELECT status, reason_code FROM trades
            WHERE trade_payment_id = ? AND status IN ('accepted','rejected')
            ORDER BY id DESC LIMIT 1
            """,
            params: [.text(paymentId)]
        )
        guard let row = rows.first else { return nil }
        return (row.string(0) == "accepted", row.optString(1))
    }

    func applyCorrelatedTradeAcceptance(
        _ sync: TradeControlMessage.Sync
    ) -> TradeControlApplyResult {
        guard let correlation = sync.correlation else {
            return TradeControlApplyResult(status: .invalid)
        }
        do {
            return try rawSQL.inTransaction {
                let rows = try rawSQL.query(
                    """
                    SELECT id, channel_id, user_channel_id, trade_payment_id,
                           new_expected_usd, new_backing_sats, status, action
                    FROM trades
                    WHERE trade_id = ? AND request_hash = ?
                      AND (trade_payment_id = ? OR trade_payment_id IS NULL)
                    LIMIT 1
                    """,
                    params: [
                        .text(correlation.tradeId), .text(correlation.requestHash),
                        .text(correlation.tradePaymentId)
                    ]
                )
                guard let trade = rows.first else {
                    return TradeControlApplyResult(status: .invalid)
                }
                let storedPayment = trade.optString(3)
                let storedExpected = trade.double(4)
                guard trade.string(1) == sync.channelId,
                      trade.string(2) == sync.userChannelId,
                      storedPayment == nil || storedPayment == correlation.tradePaymentId,
                      abs(storedExpected - sync.expectedUSD) <= 0.000000001,
                      let storedBackingSigned = trade.optInt64(5), storedBackingSigned >= 0 else {
                    return TradeControlApplyResult(status: .invalid)
                }
                let storedBacking = UInt64(storedBackingSigned)
                let status = trade.string(6)
                let action = trade.string(7)
                if status == "accepted" {
                    return TradeControlApplyResult(
                        status: .duplicate,
                        localBackingSats: storedBacking,
                        peerBackingSats: sync.backingSats,
                        paymentId: correlation.tradePaymentId,
                        action: action
                    )
                }
                guard status != "rejected", status != "send_failed" else {
                    return TradeControlApplyResult(status: .invalid)
                }
                let channels = try rawSQL.query(
                    "SELECT channel_id, receiver_sats, sync_version, stable_sats, user_channel_id FROM channels WHERE channel_id = ?",
                    params: [.text(sync.channelId)]
                )
                guard let channel = channels.first else {
                    if self.isChannelClosed(channelId: sync.channelId, userChannelId: sync.userChannelId) {
                        return TradeControlApplyResult(status: .invalid)
                    }
                    return TradeControlApplyResult(status: .retry)
                }
                if channel.string(4) != sync.userChannelId {
                    AuditService.log("USER_CHANNEL_ID_MISMATCH", data: [
                        "channel_id": sync.channelId,
                        "stored": channel.string(4),
                        "incoming": sync.userChannelId
                    ])
                }
                let receiverSigned = channel.int64(1)
                let currentVersion = channel.int64(2)
                let currentBackingSigned = channel.int64(3)
                guard receiverSigned >= 0, currentBackingSigned >= 0,
                      sync.syncVersion <= UInt64(Int64.max) else {
                    return TradeControlApplyResult(status: .invalid)
                }
                let allocationApplied = Int64(sync.syncVersion) > currentVersion
                if allocationApplied {
                    guard storedBacking <= UInt64(receiverSigned) else {
                        return TradeControlApplyResult(status: .retry)
                    }
                    let native = UInt64(receiverSigned) - storedBacking
                    let channelChanges = try rawSQL.executeReturningChanges(
                        """
                        UPDATE channels
                        SET expected_usd = ?, stable_sats = ?, native_sats = ?, sync_version = ?,
                            updated_at = strftime('%s', 'now')
                        WHERE channel_id = ? AND sync_version < ?
                        """,
                        params: [
                            .real(sync.expectedUSD), .integer(Int64(storedBacking)),
                            .integer(Int64(native)), .integer(Int64(sync.syncVersion)),
                            .text(sync.channelId),
                            .integer(Int64(sync.syncVersion))
                        ]
                    )
                    guard channelChanges == 1 else {
                        throw DatabaseError.executeFailed("Correlated sync channel update did not affect one row")
                    }
                }
                let tradeChanges = try rawSQL.executeReturningChanges(
                    """
                    UPDATE trades
                    SET payment_id = ?, trade_payment_id = ?, status = 'accepted',
                        outcome = 'accepted', resolved_at = strftime('%s', 'now'),
                        uncertainty_reason = NULL
                    WHERE id = ?
                    """,
                    params: [
                        .text(correlation.tradePaymentId), .text(correlation.tradePaymentId),
                        .integer(trade.int64(0))
                    ]
                )
                guard tradeChanges == 1 else {
                    throw DatabaseError.executeFailed("Correlated sync trade update did not affect one row")
                }
                return TradeControlApplyResult(
                    status: .applied,
                    localBackingSats: allocationApplied ? storedBacking : UInt64(currentBackingSigned),
                    peerBackingSats: sync.backingSats,
                    paymentId: correlation.tradePaymentId,
                    action: action,
                    allocationApplied: allocationApplied
                )
            }
        } catch {
            return TradeControlApplyResult(status: .retry)
        }
    }

    func applyTradeRejection(
        _ rejection: TradeControlMessage.Rejected
    ) -> TradeControlApplyResult {
        do {
            return try rawSQL.inTransaction {
                let rows = try rawSQL.query(
                    """
                    SELECT id, channel_id, trade_payment_id, status, action
                    FROM trades
                    WHERE trade_id = ? AND request_hash = ?
                      AND (trade_payment_id = ? OR trade_payment_id IS NULL)
                    LIMIT 1
                    """,
                    params: [
                        .text(rejection.correlation.tradeId),
                        .text(rejection.correlation.requestHash),
                        .text(rejection.correlation.tradePaymentId)
                    ]
                )
                guard let trade = rows.first,
                      trade.string(1) == rejection.channelId,
                      trade.optString(2) == nil || trade.optString(2) == rejection.correlation.tradePaymentId else {
                    return TradeControlApplyResult(status: .invalid)
                }
                if trade.string(3) == "rejected" {
                    return TradeControlApplyResult(
                        status: .duplicate,
                        paymentId: rejection.correlation.tradePaymentId,
                        action: trade.string(4)
                    )
                }
                guard trade.string(3) != "accepted", trade.string(3) != "send_failed",
                      rejection.decidedAt <= UInt64(Int64.max) else {
                    return TradeControlApplyResult(status: .invalid)
                }
                let changes = try rawSQL.executeReturningChanges(
                    """
                    UPDATE trades
                    SET payment_id = ?, trade_payment_id = ?, status = 'rejected',
                        outcome = 'rejected', reason_code = ?, resolved_at = ?,
                        uncertainty_reason = NULL
                    WHERE id = ?
                    """,
                    params: [
                        .text(rejection.correlation.tradePaymentId),
                        .text(rejection.correlation.tradePaymentId),
                        .text(rejection.reasonCode), .integer(Int64(rejection.decidedAt)),
                        .integer(trade.int64(0))
                    ]
                )
                guard changes == 1 else {
                    throw DatabaseError.executeFailed("Trade rejection did not affect one row")
                }
                return TradeControlApplyResult(
                    status: .applied,
                    paymentId: rejection.correlation.tradePaymentId,
                    action: trade.string(4)
                )
            }
        } catch {
            return TradeControlApplyResult(status: .retry)
        }
    }

    func applyUncorrelatedSyncIfNewer(
        _ sync: TradeControlMessage.Sync,
        trustedPrice: Double
    ) -> TradeControlApplyResult {
        guard sync.correlation == nil, trustedPrice.isFinite, trustedPrice > 0,
              sync.syncVersion <= UInt64(Int64.max) else {
            return TradeControlApplyResult(status: .invalid)
        }
        do {
            return try rawSQL.inTransaction {
                let rows = try rawSQL.query(
                    """
                    SELECT channel_id, expected_usd, stable_sats, receiver_sats, sync_version, user_channel_id
                    FROM channels WHERE channel_id = ?
                    """,
                    params: [.text(sync.channelId)]
                )
                guard let channel = rows.first else {
                    if self.isChannelClosed(channelId: sync.channelId, userChannelId: sync.userChannelId) {
                        return TradeControlApplyResult(status: .invalid)
                    }
                    return TradeControlApplyResult(status: .retry)
                }
                if channel.string(5) != sync.userChannelId {
                    AuditService.log("USER_CHANNEL_ID_MISMATCH", data: [
                        "channel_id": sync.channelId,
                        "stored": channel.string(5),
                        "incoming": sync.userChannelId
                    ])
                }
                if Int64(sync.syncVersion) <= channel.int64(4) {
                    return TradeControlApplyResult(status: .duplicate)
                }
                let currentBackingSigned = channel.int64(2)
                let receiverSigned = channel.int64(3)
                guard currentBackingSigned >= 0, receiverSigned >= 0 else {
                    return TradeControlApplyResult(status: .retry)
                }
                let currentBacking = UInt64(currentBackingSigned)
                let receiver = UInt64(receiverSigned)
                let nowSecs = Int64(Date().timeIntervalSince1970)
                let answersWaitingSend = try !rawSQL.query(
                    SharedPaymentSQL.syncAnswersWaitingSend,
                    params: [
                        .text(channel.string(5)), .integer(Int64(sync.syncVersion)),
                        .integer(nowSecs - SharedPaymentSQL.awaitLspBooksMaxSecs), .integer(nowSecs)
                    ]
                ).isEmpty
                guard let localBacking = TradeProtocol.uncorrelatedSyncBacking(
                    receiverSats: receiver,
                    currentBackingSats: currentBacking,
                    currentExpectedUSD: channel.double(1),
                    sync: sync,
                    price: trustedPrice,
                    answersWaitingSend: answersWaitingSend
                ) else { return TradeControlApplyResult(status: .retry) }
                let native = receiver - localBacking
                let changes = try rawSQL.executeReturningChanges(
                    """
                    UPDATE channels
                    SET expected_usd = ?, stable_sats = ?, native_sats = ?, sync_version = ?,
                        latest_price = ?, updated_at = strftime('%s', 'now')
                    WHERE channel_id = ? AND sync_version < ?
                    """,
                    params: [
                        .real(sync.expectedUSD), .integer(Int64(localBacking)),
                        .integer(Int64(native)), .integer(Int64(sync.syncVersion)),
                        .real(trustedPrice), .text(sync.channelId),
                        .integer(Int64(sync.syncVersion))
                    ]
                )
                guard changes == 1 else {
                    throw DatabaseError.executeFailed("Uncorrelated sync did not affect one row")
                }
                return TradeControlApplyResult(
                    status: .applied,
                    localBackingSats: localBacking,
                    peerBackingSats: sync.backingSats
                )
            }
        } catch {
            return TradeControlApplyResult(status: .retry)
        }
    }

    func getRecentTrades(limit: Int) throws -> [TradeRecord] {
        let sql = """
            SELECT id, channel_id, action, amount_usd, amount_btc, btc_price, fee_usd,
                   payment_id, status, created_at
            FROM trades ORDER BY id DESC LIMIT ?
        """
        let rows = try rawSQL.query(sql, params: [.integer(Int64(limit))])
        return rows.map(tradeRecord(from:))
    }

    func getTradesInRange(startTimestamp: Int64? = nil, endTimestamp: Int64? = nil) throws -> [TradeRecord] {
        var clauses: [String] = []
        var params: [SQLiteValue] = []
        if let startTimestamp {
            clauses.append("created_at >= ?")
            params.append(.integer(startTimestamp))
        }
        if let endTimestamp {
            clauses.append("created_at <= ?")
            params.append(.integer(endTimestamp))
        }
        let whereClause = clauses.isEmpty ? "" : "WHERE \(clauses.joined(separator: " AND ")) "
        let sql = """
            SELECT id, channel_id, action, amount_usd, amount_btc, btc_price, fee_usd,
                   payment_id, status, created_at
            FROM trades \(whereClause)ORDER BY created_at DESC, id DESC
        """
        let rows = try rawSQL.query(sql, params: params)
        return rows.map(tradeRecord(from:))
    }

    private func tradeRecord(from row: [Any?]) -> TradeRecord {
        TradeRecord(
            id: row.int64(0),
            channelId: row.string(1),
            action: row.string(2),
            amountUSD: row.double(3),
            amountBTC: row.double(4),
            btcPrice: row.double(5),
            feeUSD: row.double(6),
            paymentId: row.optString(7),
            status: row.string(8),
            createdAt: row.int64(9)
        )
    }
}
