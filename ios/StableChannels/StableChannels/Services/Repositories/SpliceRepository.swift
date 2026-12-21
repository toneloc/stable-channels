import Foundation
import SQLite3

struct PendingSpliceFailureCheck {
    let txid: String
    let channelId: String
    let userChannelId: String
}

final class SpliceRepository {
    private let rawSQL: RawSQL

    init(rawSQL: RawSQL) {
        self.rawSQL = rawSQL
    }

    func deferFailureCheck(txid: String, channelId: String, userChannelId: String) throws {
        try rawSQL.execute(
            """
            INSERT INTO pending_splice_failure_checks (txid, channel_id, user_channel_id)
            VALUES (?, ?, ?) ON CONFLICT(txid) DO NOTHING
            """,
            params: [.text(txid), .text(channelId), .text(userChannelId)]
        )
    }

    /// The extension may have recorded the channel close without queueing the broadcast check.
    func recoverClosedSpliceFailureChecks() throws {
        try rawSQL.execute(
            """
            INSERT INTO pending_splice_failure_checks (txid, channel_id, user_channel_id)
            SELECT p.txid, o.channel_id, o.user_channel_id
            FROM payments p JOIN splice_operations o ON o.payment_row_id = p.id
            WHERE p.status = 'pending' AND p.txid IS NOT NULL
              AND p.payment_type IN \(SpliceEventRecorder.spliceTypesSQL)
              AND \(Self.operationClosedSQL)
            ON CONFLICT(txid) DO NOTHING
            """
        )
    }

    func pendingFailureChecks() throws -> [PendingSpliceFailureCheck] {
        try rawSQL.query(
            "SELECT txid, channel_id, user_channel_id FROM pending_splice_failure_checks ORDER BY created_at, rowid"
        ).map { PendingSpliceFailureCheck(txid: $0.string(0), channelId: $0.string(1), userChannelId: $0.string(2)) }
    }

    func clearFailureCheck(txid: String) throws {
        try rawSQL.execute("DELETE FROM pending_splice_failure_checks WHERE txid = ?", params: [.text(txid)])
    }

    /// Never target the newest initiation row: an asynchronous check owns one exact txid.
    /// Retire its recovery obligation only if the final status write also commits.
    @discardableResult
    func failUnbroadcastSplice(txid: String) throws -> Bool {
        try rawSQL.inTransaction {
            let changed = try rawSQL.executeReturningChanges(
                """
                UPDATE payments SET status = 'failed'
                WHERE payment_type IN \(SpliceEventRecorder.spliceTypesSQL) AND txid = ? AND status = 'pending'
                """,
                params: [.text(txid)]
            )
            try clearFailureCheck(txid: txid)
            return changed > 0
        }
    }

    /// Bounds one ready-event recovery pass; unresolved events stay for the next pass.
    static let readyEventRecoveryBatchSize = 100

    /// Persists the pending history row and the operation identity in one transaction, before the
    /// native splice call, so every later event can only be matched to this operation.
    /// `selfSend` records, while it is still provable, that the destination is our own address.
    @discardableResult
    func recordPendingSplice(
        paymentType type: SplicePaymentType,
        amountMsat: UInt64,
        amountUSD: Double?,
        btcPrice: Double?,
        address: String? = nil,
        selfSend: Bool = false,
        channel: SpliceChannelIdentity
    ) throws -> Int64 {
        guard !channel.userChannelId.isEmpty, !channel.channelId.isEmpty else {
            throw DatabaseError.executeFailed("Splice operation identity is incomplete")
        }
        return try rawSQL.inTransaction {
            let rowId = try rawSQL.executeReturningRowId(
                """
                INSERT INTO payments (payment_type, direction, amount_msat, amount_usd, btc_price, status, address)
                VALUES (?, ?, ?, ?, ?, 'pending', ?)
                """,
                params: [
                    .text(type.rawValue), .text(type.direction),
                    .integer(Int64(amountMsat)), amountUSD.map { .real($0) } ?? .null,
                    btcPrice.map { .real($0) } ?? .null, address.map { .text($0) } ?? .null
                ]
            )
            try rawSQL.execute(
                """
                INSERT INTO splice_operations (payment_row_id, user_channel_id, channel_id, previous_funding_txid, self_send)
                VALUES (?, ?, ?, ?, ?)
                """,
                params: [
                    .integer(rowId), .text(channel.userChannelId), .text(channel.channelId),
                    channel.previousFundingTxid.map { .text($0) } ?? .null, .integer(selfSend ? 1 : 0)
                ]
            )
            return rowId
        }
    }

    /// Once the node accepted the splice recorded as `rowId`, older overdue attempts on the same
    /// channel can no longer negotiate; make them terminal so they stop competing for its events.
    /// Only call after the native call succeeded: before it, an older negotiation may still be live.
    func retireSupersededSplices(byRowId rowId: Int64) throws {
        try rawSQL.execute(
            """
            UPDATE payments SET status = 'failed'
            WHERE status = 'expired' AND txid IS NULL AND id < ?1 AND id IN (
                SELECT o.payment_row_id FROM splice_operations o
                JOIN splice_operations n ON n.user_channel_id = o.user_channel_id AND n.channel_id = o.channel_id
                WHERE n.payment_row_id = ?1
            )
            """,
            params: [.integer(rowId)]
        )
    }

    /// Whether the splice row carrying `txid` was recorded as paying our own address; nil for a row
    /// saved without its operation (before the flag existed).
    func isSelfSendSplice(txid: String) throws -> Bool? {
        try rawSQL.query(
            """
            SELECT MAX(s.self_send) FROM payments p JOIN splice_operations s ON s.payment_row_id = p.id
            WHERE p.txid = ? AND p.payment_type IN \(SpliceEventRecorder.spliceTypesSQL)
            """,
            params: [.text(txid)]
        ).first?.optInt64(0).map { $0 != 0 }
    }

    /// One block proves broadcast, not that the peers activated the splice. The live outpoint
    /// or a durable ChannelReady must match this operation's funding. A channel that explicitly
    /// closed may finish its already-confirmed transaction even when no live listing remains.
    /// Missing channels or unreadable evidence never release the move lock.
    func canCompleteConfirmedSplice(
        txid: String,
        liveFunding: (_ userChannelId: String, _ channelId: String) -> (txid: String, vout: UInt32)?
    ) throws -> Bool {
        let rows = try rawSQL.query(
            """
            SELECT o.user_channel_id, o.channel_id,
                EXISTS (SELECT 1 FROM splice_events e
                    WHERE e.event_type = 'ready' AND e.payment_row_id = p.id AND e.txid = p.txid
                      AND (o.payment_row_id IS NULL OR
                           (e.user_channel_id = o.user_channel_id AND e.channel_id = o.channel_id))),
                \(SpliceRepository.operationClosedSQL),
                (SELECT e.vout FROM splice_events e
                    WHERE e.payment_row_id = p.id AND e.txid = p.txid AND e.vout IS NOT NULL
                      AND e.user_channel_id = o.user_channel_id AND e.channel_id = o.channel_id
                    ORDER BY e.rowid DESC LIMIT 1)
            FROM payments p LEFT JOIN splice_operations o ON o.payment_row_id = p.id
            WHERE p.txid = ? AND p.payment_type IN \(SpliceEventRecorder.spliceTypesSQL)
            """,
            params: [.text(txid)]
        )
        return rows.contains { row in
            if row.int64(2) != 0 || row.int64(3) != 0 { return true }
            guard let userChannelId = row.optString(0), let channelId = row.optString(1),
                  let vout = row.optInt64(4),
                  let live = liveFunding(userChannelId, channelId) else { return false }
            return live.txid == txid && Int64(live.vout) == vout
        }
    }

    /// Closure evidence for the operation aliased `o`: the `closed` receipt this version records, or
    /// the close an earlier version booked under the channel's id once its transaction was found
    /// (`close-<user channel id>`, as `DefaultChannelCloseChecker` reads it). A close that was only asked
    /// for is not evidence. Without an operation every id is NULL and neither matches.
    static let operationClosedSQL = """
    (EXISTS (SELECT 1 FROM splice_events e
             WHERE e.event_type = 'closed' AND e.user_channel_id = o.user_channel_id
               AND e.channel_id = o.channel_id)
     OR EXISTS (SELECT 1 FROM payments c
                WHERE c.payment_type = 'channel_close'
                  AND c.payment_id IN (o.channel_id, 'close-' || o.channel_id,
                                       o.user_channel_id, 'close-' || o.user_channel_id)))
    """

    /// A closed operation must not reconcile the books of a replacement channel.
    func channelExplicitlyClosed(forSplice txid: String) throws -> Bool {
        try !rawSQL.query(
            """
            SELECT 1 FROM payments p JOIN splice_operations o ON o.payment_row_id = p.id
            WHERE p.txid = ? AND p.payment_type IN \(SpliceEventRecorder.spliceTypesSQL)
              AND \(SpliceRepository.operationClosedSQL) LIMIT 1
            """,
            params: [.text(txid)]
        ).isEmpty
    }

    /// Whether a pending splice is still waiting for its negotiated txid.
    func hasPendingSpliceWithoutTxid() throws -> Bool {
        try !rawSQL.query(SpliceEventRecorder.hasPendingSpliceWithoutTxidSQL).isEmpty
    }

    /// Commits the event receipt and any txid it lets an operation claim; once this returns the
    /// event is safe to acknowledge.
    ///
    /// With `lspSplice` the caller knows the splice is the LSP's, so a Move still waiting for its
    /// transaction is not given this one. A negotiation no operation claims is recorded as the
    /// LSP's splice and the ready event on its funding locks it, or gives it back to the splice-out
    /// it turns out to be (`SpliceEventRecorder.settleSpliceOutStatements`); the result says when
    /// this event did any of these, nil otherwise.
    @discardableResult
    func recordEvent(
        _ receipt: SpliceEventReceipt,
        lspSplice: Bool = false,
        now: Date = Date()
    ) throws -> LspSpliceChange? {
        let params: [SQLValue] = [
            .text(receipt.eventKey), .text(receipt.kind.rawValue), .text(receipt.userChannelId),
            .text(receipt.channelId), receipt.fundingTxid.map { .text($0) } ?? .null,
            receipt.fundingVout.map { .integer(Int64($0)) } ?? .null
        ]
        let lspParams = params + [
            .integer(lspSplice ? 1 : 0), .integer(Int64(now.timeIntervalSince1970)),
            receipt.channelValueSats.map { .integer(Int64(clamping: $0)) } ?? .null
        ]
        let replacementParams = lspParams + [receipt.liveFundingTxid.map { SQLValue.text($0) } ?? .null]
        var change: LspSpliceChange?
        try rawSQL.inTransaction {
            for sql in SpliceEventRecorder.settleSpliceOutStatements {
                if try rawSQL.executeReturningChanges(sql, params: lspParams) > 0 { change = .wasSpliceOut }
            }
            let firstReceipt = try rawSQL.executeReturningChanges(
                SpliceEventRecorder.insertEventSQL, params: Array(lspParams.prefix(7))
            ) > 0
            if firstReceipt {
                try rawSQL.execute(SpliceEventRecorder.captureReplacementSQL, params: replacementParams)
                try rawSQL.execute(SpliceEventRecorder.replaceFundingSQL, params: params)
            }
            if try rawSQL.executeReturningChanges(SpliceEventRecorder.attachFundingSQL, params: params) > 0 {
                try rawSQL.execute(SpliceEventRecorder.replaceFundingSQL, params: params)
            }
            if firstReceipt,
               try rawSQL.executeReturningChanges(SpliceEventRecorder.recordLspSpliceSQL, params: lspParams) > 0 {
                change = .negotiated
            }
            if try rawSQL.executeReturningChanges(SpliceEventRecorder.lockLspSpliceSQL, params: lspParams) > 0 {
                change = .locked
            }
            try recoverAssignments()
        }
        return change
    }

    /// Whether `txid` funds a splice the LSP made into the channel.
    func isLspSplice(txid: String) throws -> Bool {
        try !rawSQL.query(SpliceEventRecorder.lspSpliceStatusSQL, params: [.text(txid)]).isEmpty
    }

    /// Whether the LSP negotiated a splice in the last day that has not locked.
    func hasPendingLspSplice(now: Date = Date()) throws -> Bool {
        let since = Int64(now.timeIntervalSince1970) - SpliceEventRecorder.lspSplicePendingMaxAgeSecs
        return try !rawSQL.query(SpliceEventRecorder.hasPendingLspSpliceSQL, params: [.integer(since)]).isEmpty
    }

    /// Resolves saved ready events that arrived without funding, against the live channel, and
    /// releases any whose funding turned out to be the operation's starting outpoint.
    func recoverReadyEvents(
        liveFunding: (_ userChannelId: String, _ channelId: String) -> (txid: String, vout: UInt32)?
    ) throws {
        try rawSQL.inTransaction {
            let events = try rawSQL.query(
                """
                SELECT event_key, user_channel_id, channel_id FROM splice_events
                WHERE event_type = 'ready' AND txid IS NULL ORDER BY rowid LIMIT ?
                """,
                params: [.integer(Int64(Self.readyEventRecoveryBatchSize))]
            )
            for event in events {
                guard let funding = liveFunding(event.string(1), event.string(2)) else { continue }
                let params: [SQLValue] = [
                    .text(event.string(0)), .text(SpliceEventReceipt.Kind.ready.rawValue),
                    .text(event.string(1)), .text(event.string(2)),
                    .text(funding.txid), .integer(Int64(funding.vout))
                ]
                try rawSQL.execute(SpliceEventRecorder.attachFundingSQL, params: params)
                try rawSQL.execute(SpliceEventRecorder.replaceFundingSQL, params: params)
            }
            try rawSQL.execute(
                """
                UPDATE splice_events SET payment_row_id = NULL
                WHERE event_type = 'ready' AND EXISTS (
                    SELECT 1 FROM splice_operations s WHERE s.payment_row_id = splice_events.payment_row_id
                      AND s.previous_funding_txid = splice_events.txid
                )
                """
            )
            try recoverAssignments()
        }
    }

    /// Binds a negotiated event that matched no single operation when it arrived (it was still
    /// acknowledged, since LDK's event queue must keep moving). The node proves the splice once the
    /// channel's live funding is the event's txid; it is then bound only when exactly one operation
    /// on that channel still waits for a txid. One started after the lock saved that txid as its
    /// previous funding, so it never qualifies. A negotiation recorded as the LSP's splice is never
    /// bound: the live funding proves the LSP's splice, not a Move.
    func recoverUnboundNegotiations(
        liveFunding: (_ userChannelId: String, _ channelId: String) -> (txid: String, vout: UInt32)?
    ) throws {
        try rawSQL.inTransaction {
            let events = try rawSQL.query(
                """
                SELECT e.event_key, e.user_channel_id, e.channel_id, e.txid FROM splice_events e
                WHERE e.event_type = 'negotiated' AND e.payment_row_id IS NULL AND e.txid IS NOT NULL
                  AND NOT EXISTS (
                      SELECT 1 FROM payments p
                      WHERE p.txid = e.txid AND p.payment_type IN \(SpliceEventRecorder.spliceTypesSQL)
                  )
                  AND NOT EXISTS (SELECT 1 FROM lsp_splices l WHERE l.txid = e.txid)
                ORDER BY e.rowid LIMIT ?
                """,
                params: [.integer(Int64(Self.readyEventRecoveryBatchSize))]
            )
            for event in events where liveFunding(event.string(1), event.string(2))?.txid == event.string(3) {
                try rawSQL.execute(
                    """
                    UPDATE splice_events SET payment_row_id = (
                        SELECT CASE WHEN COUNT(*) = 1 THEN MAX(p.id) END
                        FROM payments p JOIN splice_operations s ON s.payment_row_id = p.id
                        WHERE p.status IN ('pending', 'expired') AND p.txid IS NULL
                          AND s.user_channel_id = ?2 AND s.channel_id = ?3
                          AND (s.previous_funding_txid IS NULL OR s.previous_funding_txid != ?4)
                    )
                    WHERE event_key = ?1 AND payment_row_id IS NULL
                    """,
                    params: [
                        .text(event.string(0)),
                        .text(event.string(1)),
                        .text(event.string(2)),
                        .text(event.string(3))
                    ]
                )
            }
            try recoverAssignments()
        }
    }

    /// Retries txid assignment for captured operations (after a restart or a txid collision).
    func recoverAssignments() throws {
        try rawSQL.inTransaction {
            for sql in SpliceEventRecorder.assignmentStatements {
                try rawSQL.execute(sql)
            }
        }
    }

    /// Whether exactly one splice row carries this txid and it is still pending.
    func isPendingSplice(txid: String) throws -> Bool {
        let rows = try rawSQL.query(
            "SELECT status FROM payments WHERE payment_type IN \(SpliceEventRecorder.spliceTypesSQL) AND txid = ? LIMIT 2",
            params: [.text(txid)]
        )
        return rows.count == 1 && rows[0].string(0) == "pending"
    }

    /// Whether a move of ours that has not failed or expired spends `fundingTxid`, the channel's funding
    /// output as LDK reports it. LDK reports the pre-splice output until the splice locks, which comes
    /// after it confirms (#456). An expired Move a negotiated LSP splice named still may.
    func moveSpends(userChannelId: String, fundingTxid: String) throws -> Bool {
        try !rawSQL.query(
            """
            SELECT 1 FROM splice_operations s JOIN payments p ON p.id = s.payment_row_id
            WHERE s.user_channel_id = ?1 AND s.previous_funding_txid = ?2
              AND (p.status IN ('pending', 'completed')
                   OR (p.status = 'expired' AND \(SpliceEventRecorder.heldByLspSpliceSQL("p.id", since: "?3"))))
            LIMIT 1
            """,
            params: [
                .text(userChannelId), .text(fundingTxid),
                .integer(Self.lspSpliceHoldSince(Int64(Date().timeIntervalSince1970)))
            ]
        ).isEmpty
    }

    /// A Move an LSP splice first named before this is no longer held (see `heldByLspSpliceSQL`).
    private static func lspSpliceHoldSince(_ now: Int64) -> Int64 {
        now - SpliceEventRecorder.lspSplicePendingMaxAgeSecs
    }

    func unnegotiatedRowId(userChannelId: String, channelId: String, matching rowId: Int64?) throws -> Int64? {
        try rawSQL.query(
            """
            SELECT p.id FROM payments p JOIN splice_operations o ON o.payment_row_id = p.id
            WHERE o.user_channel_id = ?1 AND o.channel_id = ?2 AND (?3 IS NULL OR p.id = ?3)
              AND p.status IN ('pending', 'expired') AND p.txid IS NULL
            ORDER BY p.id DESC LIMIT 1
            """,
            params: [.text(userChannelId), .text(channelId), rowId.map { .integer($0) } ?? .null]
        ).first?.optInt64(0)
    }

    func getPendingSpliceTxid() throws -> String? {
        let rows = try rawSQL.query(
            "SELECT txid FROM payments WHERE status = 'pending' AND payment_type IN \(SpliceEventRecorder.spliceTypesSQL) AND txid IS NOT NULL ORDER BY id DESC LIMIT 1"
        )
        return rows.first?.optString(0)
    }

    /// The txid of the pending splice on this channel, if any.
    func getPendingSpliceTxid(userChannelId: String, channelId: String) throws -> String? {
        try rawSQL.query(
            """
            SELECT p.txid FROM payments p JOIN splice_operations s ON s.payment_row_id = p.id
            WHERE p.status = 'pending' AND p.payment_type IN \(SpliceEventRecorder.spliceTypesSQL)
              AND p.txid IS NOT NULL AND s.user_channel_id = ? AND s.channel_id = ?
            ORDER BY p.id DESC LIMIT 1
            """,
            params: [.text(userChannelId), .text(channelId)]
        ).first?.optString(0)
    }

    func hasPendingSplice() throws -> Bool {
        // Recover first: a captured event proves negotiation, so its row must not expire.
        try recoverAssignments()
        // Sweep stale NULL-txid initiation rows to 'expired' — NOT 'failed':
        // no failure signal was observed, the negotiation is just overdue.
        // Expired rows no longer count as an active pending splice, but they
        // stay recoverable — a late spliceNegotiated can still stamp its txid
        // via recoverAssignments and return the row to 'pending'.
        // A Move whose negotiation may have been recorded as the LSP's splice waits for the ready
        // event to settle which it was. Until then it may still spend the channel's funding output,
        // so it keeps holding back the emergency close (#456), for as long as that splice holds the
        // books repair back.
        let now = Int64(Date().timeIntervalSince1970)
        try rawSQL.execute(
            """
            UPDATE payments
            SET status = 'expired'
            WHERE status = 'pending'
              AND payment_type IN \(SpliceEventRecorder.spliceTypesSQL)
              AND txid IS NULL
              AND created_at < ?1
              AND NOT \(SpliceEventRecorder.heldByLspSpliceSQL("payments.id", since: "?2"))
            """,
            params: [.integer(now - 600), .integer(Self.lspSpliceHoldSince(now))]
        )
        let rows = try rawSQL.query(SpliceEventRecorder.hasPendingSpliceSQL)
        return !rows.isEmpty
    }

    @discardableResult
    func completeSplice(txid: String) -> Bool {
        do {
            return try rawSQL.executeReturningChanges(
                """
                UPDATE payments
                SET status = 'completed', confirmations = 1
                WHERE payment_type IN \(SpliceEventRecorder.spliceTypesSQL)
                  AND txid = ?
                  AND status IN ('pending', 'failed')
                """,
                params: [.text(txid)]
            ) > 0
        } catch {
            return false
        }
    }

    /// Marks the pre-negotiation (NULL-txid) splice row [rowId] failed, or the latest one when
    /// the row is not known (a negotiation failure after a relaunch). This is an explicit failure
    /// signal (native call threw, or spliceNegotiationFailed arrived), so it also finalizes an
    /// `expired` row: once the failure is known the row must become terminal instead of staying
    /// recoverable. Rows that already carry a txid are left alone: their tx may be on-chain and the
    /// confirmation monitor still owns them, so a failed native call or a stale negotiation-failure
    /// replay must not tear them down.
    @discardableResult
    func failPendingSplice(rowId: Int64? = nil) -> Bool {
        do {
            // A Move a negotiated LSP splice named was negotiated, so the failure is not its.
            try rawSQL.execute(
                """
                UPDATE payments
                SET status = 'failed'
                WHERE id = (\(Self.failableSpliceSQL))
                  AND NOT \(SpliceEventRecorder.heldByLspSpliceSQL("payments.id", since: "?2"))
                """,
                params: Self.failableSpliceParams(rowId)
            )
            return true
        } catch {
            return false
        }
    }

    /// Whether the Move `failPendingSplice(rowId:)` would fail is held by an LSP splice that named
    /// it. The failure is then not the Move's, so the Move stays pending and `failPendingSplice`
    /// leaves it alone.
    func lspSpliceHoldsFailableSplice(rowId: Int64? = nil) throws -> Bool {
        try !rawSQL.query(
            """
            SELECT 1 FROM payments
            WHERE id = (\(Self.failableSpliceSQL))
              AND \(SpliceEventRecorder.heldByLspSpliceSQL("payments.id", since: "?2"))
            """,
            params: Self.failableSpliceParams(rowId)
        ).isEmpty
    }

    /// The pre-negotiation splice row ?1, or the latest one when ?1 is NULL.
    private static let failableSpliceSQL = """
    SELECT id FROM payments
    WHERE payment_type IN \(SpliceEventRecorder.spliceTypesSQL)
      AND status IN ('pending', 'expired')
      AND txid IS NULL
      AND (?1 IS NULL OR id = ?1)
    ORDER BY id DESC LIMIT 1
    """

    private static func failableSpliceParams(_ rowId: Int64?) -> [SQLValue] {
        [
            rowId.map { .integer($0) } ?? .null,
            .integer(lspSpliceHoldSince(Int64(Date().timeIntervalSince1970)))
        ]
    }
}
