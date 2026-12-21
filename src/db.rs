//! SQLite database layer for Stable Channels user data.
//!
//! This module provides isolated database operations for storing:
//! - Channel settings (expected_usd, notes)
//! - Trade history
//! - Price history (for charts and analytics)

use chrono::{Duration as ChronoDuration, Utc};
use rusqlite::{params, Connection, OptionalExtension, Result as SqliteResult};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::ledger::{
    self, AccountingSnapshot, AppendOutcome, LedgerCompleteness, LedgerEventDraft, LedgerPage,
    LedgerQuery, LedgerRef, LegacyImportReport,
};

mod booked_balance;
mod forward_history;
mod onchain_audit;
mod stream_checkpoint;

pub use booked_balance::{BookChange, BookOutcome, BookReason, BookedBalance, BooksCheck, CheckState, ForwardCursor, GapDirection, GapKind, KeptPayment, PeerCount};
pub use forward_history::fingerprint as forward_detail_fingerprint;

/// Outcome of `record_payment_and_maybe_update_backing`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaymentPersistence {
    /// True if the payment row was newly inserted, false if it was a duplicate.
    pub is_new: bool,
    /// Authoritative `stable_sats` value committed to the DB, when a backing
    /// update was requested and applied. Callers should sync in-memory state
    /// from this rather than re-applying the delta themselves.
    pub new_backing: Option<i64>,
    /// True if `current + delta` went below zero and was clamped to 0.
    pub clamped: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InboundStabilityRegistration {
    New,
    Pending,
    Applied,
    Invalid,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingInboundStabilitySettlement {
    pub settlement_id: String,
    pub payment_id: String,
    /// The channel id the signed payload names, as the wallet wrote it.
    pub channel_id: String,
    pub amount_msat: u64,
    pub envelope: String,
}

/// A stability top-up the LSP has sent whose outcome is not known yet.
#[derive(Debug, Clone, PartialEq)]
pub struct StabilityTopUp {
    pub payment_id: String,
    pub user_channel_id: String,
    pub top_up_sats: u64,
    /// Sats of it the wallet has already paid back, which are left out when it is booked.
    pub offset_sats: u64,
    /// Unix seconds at which the top-up was recorded, which is before its send.
    pub recorded_at: i64,
}

/// A claimed stability top-up and the backing it left. None means its channel row was not found: nothing was written and the top-up is still on the way.
#[derive(Debug, Clone, PartialEq)]
pub struct StabilityTopUpClaim {
    pub user_channel_id: String,
    pub top_up_sats: u64,
    /// Sats added to backing: the top-up less what the wallet had already paid back of it.
    pub booked_sats: u64,
    pub backing_sats_after: Option<u64>,
    /// Unix seconds at which the top-up was recorded as sent.
    pub sent_at: i64,
    /// True when an operator had released it as not arrived before the node reported it claimed.
    pub after_release: bool,
}

/// Result of consuming a failed outbound stability settlement that moved backing when it was sent.
#[derive(Debug, Clone, PartialEq)]
pub struct StabilityRollback {
    pub user_channel_id: String,
    pub backing_sats_before: u64,
    pub backing_sats_after: u64,
    pub native_sats_before: u64,
    pub expected_usd: f64,
    pub last_stability_payment_before: i64,
    /// False means the settlement was marked failed, but a newer allocation had already replaced
    /// the optimistic state, so the channel row was intentionally left untouched.
    pub applied: bool,
}

/// Channel, sats, send time, released flag and paid-back sats of a pending top-up that is booked on claim. With `or_released` one an operator released as not arrived counts too.
fn pending_top_up(conn: &Connection, payment_id: &str, or_released: bool) -> SqliteResult<Option<(String, i64, i64, bool, i64)>> {
    let row: Option<(Option<String>, i64, i64, bool, i64)> = conn
        .query_row(
            "SELECT user_channel_id, top_up_sats, recorded_at, outcome = 'released', COALESCE(top_up_offset_sats, 0) FROM settlement_payments
             WHERE payment_id = ?1 AND kind = 'stability' AND top_up_sats IS NOT NULL
               AND (outcome = 'pending' OR (?2 AND outcome = 'released'))",
            params![payment_id, or_released],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        )
        .optional()?;
    Ok(row.and_then(|(user_channel_id, sats, sent_at, released, offset)| Some((user_channel_id?, sats, sent_at, released, offset)).filter(|(_, sats, ..)| *sats > 0)))
}

/// The wallet paid `sats` to the LSP that backing could not take. They are taken off a top-up still pending for the channel, which arrived unbooked if they were part of it; if they were not, the next stability check sends them back. Returns the sats taken off.
fn offset_pending_top_up(conn: &Connection, user_channel_id: &str, sats: u64) -> SqliteResult<u64> {
    if sats == 0 {
        return Ok(0);
    }
    let wanted = user_channel_id_value(user_channel_id);
    let pending: Vec<(String, Option<String>, i64, i64)> = {
        let mut stmt = conn.prepare(
            "SELECT payment_id, user_channel_id, top_up_sats, COALESCE(top_up_offset_sats, 0) FROM settlement_payments
             WHERE kind = 'stability' AND outcome = 'pending' AND top_up_sats IS NOT NULL
             ORDER BY recorded_at ASC, payment_id ASC",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))?;
        rows.collect::<SqliteResult<_>>()?
    };
    let mut left = sats.min(i64::MAX as u64) as i64;
    for (payment_id, row_channel, top_up_sats, offset) in pending {
        let same_channel = row_channel.as_deref().is_some_and(|id| id == user_channel_id || (wanted.is_some() && user_channel_id_value(id) == wanted));
        let take = left.min(top_up_sats.saturating_sub(offset));
        if !same_channel || take <= 0 {
            continue;
        }
        conn.execute(
            "UPDATE settlement_payments SET top_up_offset_sats = ?1 WHERE payment_id = ?2 AND outcome = 'pending'",
            params![offset + take, payment_id],
        )?;
        left -= take;
    }
    Ok(sats.min(i64::MAX as u64) - left as u64)
}

/// The most payments of money from the LSP the books read for one channel in a pass; a channel with more waits until the oldest are decided.
const LSP_MONEY_PAYMENTS_PER_CHANNEL: usize = 100;

/// Refund claims and top-ups an older daemon added to backing that may still land without the books, the payments of money from the LSP the books ask LDK about, oldest first, at most ?3 a channel. Left out is any whose books key was written before ?1 (unix ms), and, with no key, a refund LDK was found final under, one claimed with no id at or before ?2 (unix seconds), and a top-up whose outcome is in; a channel id not in the books' decimal form keeps every row, past the limit too, as its key is not found here, and the read sifts it by the same rule. Every refund claim is read, as a refund of any age can land, in order through an index narrower than its table; the top-ups are found by their own index, and each key by the ledger's.
const LSP_MONEY_PAYMENTS_SQL: &str = "SELECT user_channel_id, payment_id, trade_payment_id, outcome, since, found_final FROM (
         SELECT *, ROW_NUMBER() OVER (PARTITION BY user_channel_id ORDER BY since, payment_id) AS nth FROM (
             SELECT d.user_channel_id AS user_channel_id, r.refund_payment_id AS payment_id, r.trade_payment_id AS trade_payment_id, s.outcome AS outcome,
                 r.created_at AS since, EXISTS(SELECT 1 FROM books_lsp_payment_final f WHERE f.payment_id = r.refund_payment_id
                     AND f.claimed_at = r.created_at AND f.recorded = (s.payment_id IS NOT NULL)) AS found_final
             FROM trade_fee_refunds r JOIN trade_decisions d ON d.inbound_payment_id = r.trade_payment_id
             LEFT JOIN settlement_payments s ON s.payment_id = r.refund_payment_id
             WHERE r.refund_payment_id IS NOT NULL OR r.created_at > ?2
             UNION ALL
             SELECT user_channel_id, payment_id, NULL, outcome, recorded_at, 0 FROM settlement_payments
             WHERE kind = 'stability' AND top_up_sats IS NULL AND backing_sats_after IS NOT NULL
               AND outcome IN ('pending', 'succeeded') AND user_channel_id IS NOT NULL
         )
         WHERE user_channel_id GLOB '*[^0-9]*' OR user_channel_id GLOB '0?*'
            OR COALESCE((SELECT e.occurred_at_ms >= ?1 FROM ledger_events e WHERE e.dedup_key = 'booked:' || user_channel_id || ':lsp_payment:' || payment_id),
                   NOT found_final AND (trade_payment_id IS NOT NULL OR outcome = 'pending'))
     )
     WHERE nth <= ?3 OR user_channel_id GLOB '*[^0-9]*' OR user_channel_id GLOB '0?*' ORDER BY since, payment_id";

/// The channels with a payment from the LSP whose outcome is still to come, each part read through an index; a trade response's next attempt is set when it is sent, to that time plus its backoff, so it dates the send.
const LSP_PAYMENTS_AWAITED_SQL: &str = "SELECT user_channel_id FROM settlement_payments
     WHERE outcome = 'pending' AND user_channel_id IS NOT NULL AND recorded_at >= ?1
       AND (kind = 'sync' OR (kind = 'stability' AND top_up_sats IS NULL AND backing_sats_after IS NOT NULL))
     UNION
     SELECT d.user_channel_id FROM trade_fee_refunds r JOIN trade_decisions d ON d.inbound_payment_id = r.trade_payment_id
     WHERE r.created_at >= ?1
       AND NOT EXISTS (SELECT 1 FROM settlement_payments s WHERE s.payment_id = r.refund_payment_id AND s.outcome <> 'pending')
     UNION
     SELECT user_channel_id FROM trade_decisions WHERE response_status = 'in_flight' AND next_response_attempt_at >= ?1";

/// The channel of the trade response sent under payment ?1, found by its index.
const LSP_PAYMENT_RESPONSE_SQL: &str = "SELECT user_channel_id FROM trade_decisions WHERE response_payment_id = ?1";

/// The channel of the refund claim holding payment ?1, found by its index.
const LSP_PAYMENT_REFUND_SQL: &str = "SELECT d.user_channel_id FROM trade_fee_refunds r
     JOIN trade_decisions d ON d.inbound_payment_id = r.trade_payment_id WHERE r.refund_payment_id = ?1";

/// The value of a user channel id written in decimal or, for legacy rows, hex.
fn user_channel_id_value(user_channel_id: &str) -> Option<u128> {
    user_channel_id
        .parse::<u128>()
        .ok()
        .or_else(|| u128::from_str_radix(user_channel_id.trim_start_matches("0x"), 16).ok())
}

/// A channel row's key, channel id, target, backing and native sats. A row keyed in the other notation of the same id is found too; an ambiguous match is treated as missing.
fn channel_books(conn: &Connection, user_channel_id: &str) -> SqliteResult<Option<(String, String, f64, i64, i64)>> {
    type Row = (String, String, f64, i64, i64);
    let read = |row: &rusqlite::Row<'_>| -> SqliteResult<Row> {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))
    };
    const COLUMNS: &str = "user_channel_id, channel_id, expected_usd, stable_sats, native_sats";
    let exact = conn
        .query_row(&format!("SELECT {COLUMNS} FROM channels WHERE user_channel_id = ?1"), params![user_channel_id], read)
        .optional()?;
    let Some(wanted) = user_channel_id_value(user_channel_id).filter(|_| exact.is_none()) else {
        return Ok(exact);
    };
    let mut stmt = conn.prepare(&format!("SELECT {COLUMNS} FROM channels WHERE user_channel_id IS NOT NULL"))?;
    let mut same_id = Vec::new();
    for row in stmt.query_map([], read)? {
        let row = row?;
        if user_channel_id_value(&row.0) == Some(wanted) {
            same_id.push(row);
        }
    }
    Ok(if same_id.len() == 1 { same_id.pop() } else { None })
}

fn books_snapshot(row: &(String, String, f64, i64, i64)) -> AccountingSnapshot {
    AccountingSnapshot {
        expected_usd: Some(row.2),
        backing_sats: u64::try_from(row.3).ok(),
        native_sats: u64::try_from(row.4).ok(),
        live_receiver_sats: u64::try_from(row.3.saturating_add(row.4)).ok(),
        ..Default::default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StabilityPaymentRollback {
    pub user_channel_id: Option<String>,
    pub backing_sats_before: Option<u64>,
    pub backing_sats_after: Option<u64>,
    /// True only when the channel still held this payment's optimistic allocation and was restored.
    pub restored: bool,
}

/// Returns true if `err` is the distinct missing-channel-row condition from
/// `record_payment_and_maybe_update_backing` — i.e. a backing update was
/// requested but no `channels` row exists for the user_channel_id. Callers
/// can recreate the row and retry.
pub fn is_missing_channel_row(err: &rusqlite::Error) -> bool {
    matches!(err, rusqlite::Error::QueryReturnedNoRows)
}

const STALE_INBOUND_STABILITY_ALLOCATION: &str = "stale inbound stability allocation";

/// Returns true when an authenticated settlement raced with a newer durable backing allocation.
/// Callers may reload that allocation and retry the same inbox transition once.
pub fn is_stale_inbound_stability_allocation(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::InvalidParameterName(message)
            if message == STALE_INBOUND_STABILITY_ALLOCATION
    )
}

/// Database file name
pub const DB_FILENAME: &str = "stablechannels.db";

const CREATE_TRADE_DECISIONS_TABLE: &str = "CREATE TABLE IF NOT EXISTS trade_decisions (
        inbound_payment_id TEXT PRIMARY KEY,
        trade_id TEXT NOT NULL UNIQUE,
        request_hash TEXT NOT NULL,
        channel_id TEXT NOT NULL,
        user_channel_id TEXT NOT NULL,
        counterparty TEXT NOT NULL,
        outcome TEXT NOT NULL,
        reason_code TEXT,
        expected_usd REAL,
        backing_sats INTEGER,
        sync_version INTEGER,
        decided_at INTEGER NOT NULL,
        response_envelope TEXT,
        response_payment_id TEXT,
        response_status TEXT NOT NULL DEFAULT 'pending',
        response_attempts INTEGER NOT NULL DEFAULT 0,
        next_response_attempt_at INTEGER NOT NULL,
        delivery_deadline INTEGER NOT NULL,
        delivered_at INTEGER,
        details_pruned_at INTEGER
    )";

const CREATE_TRADE_DECISIONS_DUE_INDEX: &str =
    "CREATE INDEX IF NOT EXISTS idx_trade_decisions_response_due
     ON trade_decisions(response_status, next_response_attempt_at)";

fn trade_decision_columns(conn: &Connection) -> SqliteResult<HashSet<String>> {
    let mut stmt = conn.prepare("PRAGMA table_info(trade_decisions)")?;
    let columns = stmt.query_map([], |row| row.get(1))?.collect();
    columns
}

fn init_trade_decisions_schema(conn: &mut Connection) -> SqliteResult<()> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'trade_decisions'
         )",
        [],
        |row| row.get(0),
    )?;
    if !exists {
        conn.execute(CREATE_TRADE_DECISIONS_TABLE, [])?;
        conn.execute(CREATE_TRADE_DECISIONS_DUE_INDEX, [])?;
        return Ok(());
    }

    let columns = trade_decision_columns(conn)?;
    let current_columns = [
        "inbound_payment_id", "trade_id", "request_hash", "channel_id",
        "user_channel_id", "counterparty", "outcome", "reason_code",
        "expected_usd", "backing_sats", "sync_version", "decided_at",
        "response_envelope", "response_payment_id", "response_status",
        "response_attempts", "next_response_attempt_at", "delivery_deadline",
        "delivered_at", "details_pruned_at",
    ];
    if current_columns.iter().all(|column| columns.contains(*column)) {
        conn.execute(CREATE_TRADE_DECISIONS_DUE_INDEX, [])?;
        return Ok(());
    }

    // An earlier correlated-trade prototype used this table name with an incompatible shape.
    // Rebuild it transactionally: its already-sent responses remain terminal dedup tombstones,
    // while new decisions use the request hash and retry lifecycle required by the protocol.
    let legacy_columns = [
        "inbound_payment_id", "trade_id", "channel_id", "user_channel_id",
        "counterparty", "outcome", "reason_code", "expected_usd", "backing_sats",
        "sync_version", "response_envelope", "response_payment_id", "response_status",
        "response_attempts", "next_response_attempt_at", "created_at", "resolved_at",
    ];
    if let Some(missing) = legacy_columns.iter().find(|column| !columns.contains(**column)) {
        return Err(rusqlite::Error::InvalidColumnName(format!(
            "unsupported trade_decisions schema: missing {missing}"
        )));
    }

    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    tx.execute("ALTER TABLE trade_decisions RENAME TO trade_decisions_legacy_v1", [])?;
    tx.execute(CREATE_TRADE_DECISIONS_TABLE, [])?;
    tx.execute(
        "INSERT INTO trade_decisions (
            inbound_payment_id, trade_id, request_hash, channel_id, user_channel_id,
            counterparty, outcome, reason_code, expected_usd, backing_sats, sync_version,
            decided_at, response_envelope, response_payment_id, response_status,
            response_attempts, next_response_attempt_at, delivery_deadline, delivered_at
         )
         SELECT inbound_payment_id, COALESCE(NULLIF(trade_id, ''), inbound_payment_id),
            inbound_payment_id, channel_id, user_channel_id, counterparty, outcome,
            reason_code, expected_usd, backing_sats, sync_version, created_at,
            response_envelope, response_payment_id,
            CASE WHEN response_status IN ('succeeded', 'delivered')
                 THEN 'delivered' ELSE 'abandoned' END,
            response_attempts, next_response_attempt_at, created_at,
            CASE WHEN response_status IN ('succeeded', 'delivered')
                 THEN COALESCE(resolved_at, created_at) ELSE NULL END
         FROM trade_decisions_legacy_v1",
        [],
    )?;
    tx.execute("DROP TABLE trade_decisions_legacy_v1", [])?;
    tx.execute(CREATE_TRADE_DECISIONS_DUE_INDEX, [])?;
    tx.commit()
}

/// One IP a peer has connected from, with its country when the offline database knew it.
#[derive(Debug, Clone, PartialEq)]
pub struct PeerLocationRecord {
    pub ip: String,
    pub country_code: Option<String>,
    pub country_name: Option<String>,
    pub first_seen_at: i64,
    pub last_seen_at: i64,
}

/// A settlement_payments label: which protocol flow a payment belongs to.
#[derive(Debug, Clone, PartialEq)]
pub struct SettlementLabel {
    pub payment_id: String,
    pub kind: String,
    pub user_channel_id: Option<String>,
}

/// What revenue needs from a trade decision: its outcome, the user, and the reply keysend.
#[derive(Debug, Clone, PartialEq)]
pub struct TradeDecisionSummary {
    pub inbound_payment_id: String,
    pub outcome: String,
    pub counterparty: String,
    pub user_channel_id: String,
    pub response_payment_id: Option<String>,
}

/// A refund of a rejected trade fee; `refund_payment_id` is None while claimed but not yet recorded.
#[derive(Debug, Clone, PartialEq)]
pub struct TradeFeeRefund {
    pub trade_payment_id: String,
    pub refund_payment_id: Option<String>,
    pub amount_msat: u64,
    pub counterparty: String,
    pub created_at: i64,
}

/// A ledger row the revenue snapshot reads: forward fees and channel funding events.
#[derive(Debug, Clone, PartialEq)]
pub struct RevenueLedgerRow {
    pub id: i64,
    pub event_type: String,
    pub occurred_at_ms: i64,
    pub detail_json: String,
}

/// The channel fields of a ledger row found through one of its references; a field is None unless the row holds it as a string.
#[derive(Debug, Clone, PartialEq)]
pub struct LedgerChannelRow {
    pub event_type: String,
    pub occurred_at_ms: i64,
    pub counterparty_node_id: Option<String>,
    pub user_channel_id: Option<String>,
    pub funding_txo: Option<String>,
    pub channel_id: Option<String>,
}

/// SQL for the channel fields of ledger rows found through one reference, with `type_count` event-type placeholders; the rest of each row stays in SQLite.
fn ledger_channel_rows_sql(type_count: usize, order: &str, limit: Option<usize>) -> String {
    let types = vec!["?"; type_count].join(", ");
    let limit = limit.map(|n| format!(" LIMIT {n}")).unwrap_or_default();
    let field = |name: &str| {
        format!(
            "CASE WHEN json_valid(e.detail_json) THEN CASE WHEN json_type(e.detail_json, '$.{name}') = 'text' THEN json_extract(e.detail_json, '$.{name}') END END"
        )
    };
    format!(
        "SELECT e.event_type, e.occurred_at_ms, {}, {}, {}, {}
         FROM ledger_event_refs r JOIN ledger_events e ON e.id = r.event_id
         WHERE r.value = ? AND r.role = ? AND e.event_type IN ({types})
         ORDER BY {order}{limit}",
        field("counterparty_node_id"),
        field("user_channel_id"),
        field("funding_txo"),
        field("channel_id"),
    )
}

fn trade_decision_summary_row(row: &rusqlite::Row<'_>) -> SqliteResult<TradeDecisionSummary> {
    Ok(TradeDecisionSummary {
        inbound_payment_id: row.get(0)?,
        outcome: row.get(1)?,
        counterparty: row.get(2)?,
        user_channel_id: row.get(3)?,
        response_payment_id: row.get(4)?,
    })
}

fn trade_fee_refund_row(row: &rusqlite::Row<'_>) -> SqliteResult<TradeFeeRefund> {
    Ok(TradeFeeRefund {
        trade_payment_id: row.get(0)?,
        refund_payment_id: row.get(1)?,
        amount_msat: row.get::<_, i64>(2)? as u64,
        counterparty: row.get(3)?,
        created_at: row.get(4)?,
    })
}

/// An LSP splice-in the operator queued for a channel. The daemon wakes the phone and runs the
/// splice once the channel is usable, so the row carries where that got to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedSplice {
    /// Distinguishes the requests made for one channel over time; a new request gets a new id.
    pub request_id: i64,
    pub user_channel_id: String,
    pub counterparty: String,
    pub amount_sats: u64,
    /// One of `queued`, `waking`, `splicing`, `negotiated`, `locked`, `failed`, `stalled`, `cancelled`.
    pub status: String,
    /// Attempts that ended in a failure.
    pub attempts: u32,
    /// The failed attempts in a row that the node refused; any other failure resets it.
    pub refusals: u32,
    pub last_error: Option<String>,
    /// Why the phone is not being pushed right now; cleared when a push goes out or a call is made.
    pub wake_note: Option<String>,
    /// The outpoint the node negotiated while this row's call was out. A lock is attributed by the channel and the wallet, not by it, since a user's splice can negotiate in the same window; but a row that holds one keeps its call through a later negotiation failure, since the signed splice may have landed.
    pub funding_txo: Option<String>,
    /// When that outpoint was negotiated; cleared with it by the next call.
    pub negotiated_at: Option<i64>,
    pub wake_sent_at: Option<i64>,
    pub last_attempt_at: Option<i64>,
    /// The channel's funding outpoint when the last splice-in call was made.
    pub channel_funding_txo: Option<String>,
    /// The channel's value when the last splice-in call was made.
    pub channel_value_before: Option<u64>,
    /// The LSP's side of the channel, spendable plus reserve, when the last splice-in call was made.
    pub lsp_sats_before: Option<u64>,
    /// Whether the last splice-in call may still be pending on the node: set by the call, cleared only when the node refuses or drops it, when it locks, or when the operator releases it. No second call and no new request go out while it is set.
    pub pending_on_node: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

impl QueuedSplice {
    /// Whether the daemon is still working on the row, so a new request for the channel must wait.
    pub fn is_active(&self) -> bool {
        matches!(self.status.as_str(), "queued" | "waking" | "splicing" | "negotiated")
    }
}

/// A splice-in the operator made by hand, noted so that a queued request for the channel waits until the channel has moved past the funding it was made on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManualSplice {
    pub user_channel_id: String,
    pub channel_funding_txo: String,
    pub made_at: i64,
}

/// The LSP's own part in a splice it took part in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LspSplicePart {
    /// The channel's queued splice-in of this many sats, which LDK adds with a small drift of its own on top, merged with the user's or not.
    Queued(u64),
    /// The node reported negotiating it, or a splice-in made by hand may be it, and no record holds what the LSP put in or took out.
    Unknown,
}

/// What noting a splice-in made by hand did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManualNoteOutcome {
    /// The note is in, replacing an earlier one if `existed`.
    Noted { existed: bool },
    /// The channel's queued row holds the channel, so no note was made.
    Blocked(QueuedSplice),
}

/// What queueing a splice-in did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueSpliceOutcome {
    Queued(QueuedSplice),
    /// The channel already has a splice the daemon is working on; nothing changed.
    Busy(QueuedSplice),
    /// The channel's last splice-in call may still be pending on the node; nothing changed.
    PendingOnNode(QueuedSplice),
    /// The node's failure event released the channel's last call inside the backoff, and a signing can still revive it; nothing changed.
    Revivable(QueuedSplice),
    /// A splice-in made by hand is noted on the funding the channel is on now; nothing changed.
    ManualPending(ManualSplice),
}

const QUEUED_SPLICE_COLUMNS: &str = "rowid, user_channel_id, counterparty, amount_sats, status, attempts, last_error, wake_note, funding_txo, wake_sent_at, last_attempt_at, channel_funding_txo, channel_value_before, lsp_sats_before, pending_on_node, created_at, updated_at, negotiated_at, refusals";

fn queued_splice_row(row: &rusqlite::Row<'_>) -> SqliteResult<QueuedSplice> {
    Ok(QueuedSplice {
        request_id: row.get(0)?,
        user_channel_id: row.get(1)?,
        counterparty: row.get(2)?,
        amount_sats: row.get::<_, i64>(3)?.max(0) as u64,
        status: row.get(4)?,
        attempts: row.get::<_, i64>(5)?.max(0) as u32,
        last_error: row.get(6)?,
        wake_note: row.get(7)?,
        funding_txo: row.get(8)?,
        wake_sent_at: row.get(9)?,
        last_attempt_at: row.get(10)?,
        channel_funding_txo: row.get(11)?,
        channel_value_before: row.get::<_, Option<i64>>(12)?.map(|sats| sats.max(0) as u64),
        lsp_sats_before: row.get::<_, Option<i64>>(13)?.map(|sats| sats.max(0) as u64),
        pending_on_node: row.get::<_, i64>(14)? != 0,
        created_at: row.get(15)?,
        updated_at: row.get(16)?,
        negotiated_at: row.get(17)?,
        refusals: row.get::<_, i64>(18)?.max(0) as u32,
    })
}

/// Thread-safe database handle
#[derive(Clone)]
pub struct Database {
    conn: Arc<Mutex<Connection>>,
}

/// Correlation attributes only, NEVER a forwarded-payment identity. Identical
/// routes and amounts can represent arbitrarily many distinct payments.
pub fn forward_fingerprint(
    prev_channel_id: &str,
    next_channel_id: &str,
    outbound_amount_msat: Option<u64>,
    total_fee_msat: Option<u64>,
) -> String {
    serde_json::json!([
        prev_channel_id,
        next_channel_id,
        outbound_amount_msat,
        total_fee_msat,
    ]).to_string()
}

/// An unresolved or historically resolved trade addressable by protocol correlation fields.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingTradeRow {
    pub id: i64,
    pub channel_id: String,
    pub trade_id: Option<String>,
    pub payment_id: Option<String>,
    pub request_hash: Option<String>,
    pub fee_msat: u64,
    pub new_expected_usd: f64,
    pub btc_price: f64,
    pub new_backing_sats: Option<u64>,
    pub action: String,
    pub status: String,
}

fn pending_trade_from_row(row: &rusqlite::Row<'_>) -> SqliteResult<PendingTradeRow> {
    Ok(PendingTradeRow {
        id: row.get(0)?,
        channel_id: row.get(1)?,
        trade_id: row.get(2)?,
        payment_id: row.get(3)?,
        request_hash: row.get(4)?,
        fee_msat: row.get::<_, i64>(5)?.max(0) as u64,
        new_expected_usd: row.get(6)?,
        btc_price: row.get(7)?,
        new_backing_sats: row.get::<_, Option<i64>>(8)?.map(|value| value.max(0) as u64),
        action: row.get(9)?,
        status: row.get(10)?,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TradeDecisionIdentity {
    pub inbound_payment_id: String,
    pub trade_id: String,
    pub request_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingTradeResponse {
    pub inbound_payment_id: String,
    pub counterparty: String,
    pub response_envelope: String,
    pub attempts: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CorrelatedTradeAcceptance {
    pub trade_resolved: bool,
    pub allocation_applied: bool,
}

fn finish_transaction<T>(conn: &Connection, result: SqliteResult<T>) -> SqliteResult<T> {
    match result {
        Ok(value) => match conn.execute_batch("COMMIT") {
            Ok(()) => Ok(value),
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(error)
            },
        },
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(error)
        },
    }
}

/// Make `payments.payment_id` unique without discarding legacy retry rows.
///
/// Older databases may contain one row per attempt for the same payment id. Preserve the
/// reconciled row when one exists; otherwise preserve the newest attempt, matching the lookup
/// behavior used before this migration. Historical duplicates remain queryable under a reserved
/// synthetic id. The rewrite and index creation are atomic so startup never continues while the
/// deduplication invariant is only partially installed.
fn ensure_unique_payment_ids(conn: &Connection) -> SqliteResult<()> {
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let result = (|| {
        conn.execute(
            "WITH ranked AS (
                 SELECT id,
                        ROW_NUMBER() OVER (
                            PARTITION BY payment_id
                            ORDER BY stable_reconciled DESC, id DESC
                        ) AS payment_rank
                 FROM payments
                 WHERE payment_id IS NOT NULL
             )
             UPDATE payments
                SET payment_id = '__sc_duplicate_payment_row_' || id || '__' || payment_id
              WHERE id IN (SELECT id FROM ranked WHERE payment_rank > 1)",
            [],
        )?;
        conn.execute(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_payments_payment_id
             ON payments(payment_id) WHERE payment_id IS NOT NULL",
            [],
        )?;
        Ok(())
    })();
    finish_transaction(conn, result)
}

impl Database {
    /// Open or create the database at the given directory path.
    pub fn open(data_dir: &Path) -> SqliteResult<Self> {
        let db_path = data_dir.join(DB_FILENAME);

        // Ensure directory exists
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent).ok();
        }

        let conn = Connection::open(&db_path)?;

        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
        };

        db.init_schema()?;
        Ok(db)
    }

    /// Open an in-memory database (for testing)
    #[cfg(test)]
    pub fn open_in_memory() -> SqliteResult<Self> {
        let conn = Connection::open_in_memory()?;
        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        db.init_schema()?;
        Ok(db)
    }

    /// Initialize database schema
    fn init_schema(&self) -> SqliteResult<()> {
        let mut conn = self.conn.lock().unwrap();

        // Channels table - stores channel settings
        conn.execute(
            "CREATE TABLE IF NOT EXISTS channels (
                channel_id TEXT PRIMARY KEY,
                expected_usd REAL NOT NULL DEFAULT 0.0,
                note TEXT,
                created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
                updated_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now'))
            )",
            [],
        )?;

        // Trades table - stores trade history
        conn.execute(
            "CREATE TABLE IF NOT EXISTS trades (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                channel_id TEXT NOT NULL,
                action TEXT NOT NULL,
                amount_usd REAL NOT NULL,
                amount_btc REAL NOT NULL DEFAULT 0.0,
                btc_price REAL NOT NULL,
                fee_usd REAL NOT NULL DEFAULT 0.0,
                new_expected_usd REAL NOT NULL DEFAULT 0.0,
                new_backing_sats INTEGER,
                payment_id TEXT,
                status TEXT NOT NULL DEFAULT 'pending',
                created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now'))
            )",
            [],
        )?;

        // Migration: Add amount_btc column to existing trades table if missing
        let _ = conn.execute(
            "ALTER TABLE trades ADD COLUMN amount_btc REAL NOT NULL DEFAULT 0.0",
            [],
        ); // Ignore error if column already exists

        // Migration: persist new_expected_usd so a trade settling after a restart can be
        // finalized from its pending row (the in-memory pending-trade map is empty on launch).
        let _ = conn.execute(
            "ALTER TABLE trades ADD COLUMN new_expected_usd REAL NOT NULL DEFAULT 0.0",
            [],
        );

        // Exact allocation signed in TRADE_V1. NULL identifies trades written by older wallets,
        // which still need the legacy price-derived recovery path.
        let _ = conn.execute("ALTER TABLE trades ADD COLUMN new_backing_sats INTEGER", []);

        let _ = conn.execute("ALTER TABLE trades ADD COLUMN trade_id TEXT", []);
        let _ = conn.execute("ALTER TABLE trades ADD COLUMN request_hash TEXT", []);
        let _ = conn.execute("ALTER TABLE trades ADD COLUMN request_payload TEXT", []);
        let _ = conn.execute(
            "ALTER TABLE trades ADD COLUMN fee_msat INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE trades ADD COLUMN fee_status TEXT NOT NULL DEFAULT 'legacy'",
            [],
        );
        let _ = conn.execute("ALTER TABLE trades ADD COLUMN failure_code TEXT", []);
        let _ = conn.execute("ALTER TABLE trades ADD COLUMN expires_at INTEGER", []);
        let _ = conn.execute("ALTER TABLE trades ADD COLUMN resolved_at INTEGER", []);
        conn.execute(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_trades_trade_id
             ON trades(trade_id) WHERE trade_id IS NOT NULL",
            [],
        )?;
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_trades_unresolved_channel
             ON trades(channel_id, status)",
            [],
        )?;

        // Migration: Add stable_sats column to channels table if missing
        // stable_sats tracks the BTC backing the stable portion (excludes native BTC)
        let _ = conn.execute(
            "ALTER TABLE channels ADD COLUMN stable_sats INTEGER NOT NULL DEFAULT 0",
            [],
        ); // Ignore error if column already exists

        // Migration: Add user_channel_id column (stable across splices, unlike channel_id)
        let _ = conn.execute("ALTER TABLE channels ADD COLUMN user_channel_id TEXT", []); // Ignore error if column already exists

        // Migration: Add native_sats column — sats NOT backing the stable position
        let _ = conn.execute(
            "ALTER TABLE channels ADD COLUMN native_sats INTEGER NOT NULL DEFAULT 0",
            [],
        ); // Ignore error if column already exists

        // Monotonic version for signed SYNC_V1 state. The LSP increments this before sending;
        // the wallet persists the last accepted value with the allocation it protects.
        let _ = conn.execute(
            "ALTER TABLE channels ADD COLUMN sync_version INTEGER NOT NULL DEFAULT 0",
            [],
        );

        // Migration: Add closed_at column. NULL = active, unix timestamp = soft-closed.
        // We never hard-delete channel rows from reconcile / handle_channel_closed —
        // they're marked closed so closed-channel forensics survive transient gRPC blips.
        let _ = conn.execute("ALTER TABLE channels ADD COLUMN closed_at INTEGER", []);
        // Ignore error if column already exists

        // Price history table - stores historical prices for charts
        conn.execute(
            "CREATE TABLE IF NOT EXISTS price_history (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                price REAL NOT NULL,
                source TEXT,
                timestamp INTEGER NOT NULL DEFAULT (strftime('%s', 'now'))
            )",
            [],
        )?;

        // Create index for faster price history queries
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_price_history_timestamp
             ON price_history(timestamp DESC)",
            [],
        )?;

        // Payments table - stores incoming/outgoing payment history
        conn.execute(
            "CREATE TABLE IF NOT EXISTS payments (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                payment_id TEXT,
                payment_type TEXT NOT NULL DEFAULT 'manual',
                direction TEXT NOT NULL,
                amount_msat INTEGER NOT NULL,
                amount_usd REAL,
                btc_price REAL,
                counterparty TEXT,
                status TEXT NOT NULL DEFAULT 'pending',
                user_channel_id TEXT,
                backing_sats_before INTEGER,
                backing_sats_after INTEGER,
                created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now'))
            )",
            [],
        )?;

        // Migration: Add payment_type column to existing payments table if missing
        let _ = conn.execute(
            "ALTER TABLE payments ADD COLUMN payment_type TEXT NOT NULL DEFAULT 'manual'",
            [],
        ); // Ignore error if column already exists

        // Migration: Add fee_msat column to existing payments table if missing
        let _ = conn.execute(
            "ALTER TABLE payments ADD COLUMN fee_msat INTEGER NOT NULL DEFAULT 0",
            [],
        ); // Ignore error if column already exists

        // Metadata needed to conditionally roll back an optimistic stability allocation when LDK
        // later reports PaymentFailed. NULL values identify legacy payment rows.
        let _ = conn.execute("ALTER TABLE payments ADD COLUMN user_channel_id TEXT", []);
        let _ = conn.execute(
            "ALTER TABLE payments ADD COLUMN backing_sats_before INTEGER",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE payments ADD COLUMN backing_sats_after INTEGER",
            [],
        );

        // Migration: Add on-chain fields to payments table
        let _ = conn.execute("ALTER TABLE payments ADD COLUMN txid TEXT", []);
        let _ = conn.execute("ALTER TABLE payments ADD COLUMN address TEXT", []);
        let _ = conn.execute(
            "ALTER TABLE payments ADD COLUMN confirmations INTEGER NOT NULL DEFAULT 0",
            [],
        );

        // Durable reconciliation marker. Splices use it to prevent a second deduction at
        // ChannelReady; outgoing Lightning payments use it to make PaymentSuccessful replay-safe.
        let _ = conn.execute(
            "ALTER TABLE payments ADD COLUMN stable_reconciled INTEGER NOT NULL DEFAULT 0",
            [],
        );

        // Create index for faster payment queries
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_payments_created
             ON payments(created_at DESC)",
            [],
        )?;

        // Uniqueness backstop for deterministic payment ids (e.g. onchain_receive_<txid>).
        // This migration preserves legacy duplicate history while keeping the authoritative
        // reconciled/newest row under the real payment id.
        ensure_unique_payment_ids(&conn)?;

        // Desktop splice identity survives restart and RBF without moving an unrelated
        // latest payment row. Funding aliases also make late events harmless.
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS desktop_splice_operations (
                payment_row_id INTEGER PRIMARY KEY REFERENCES payments(id),
                user_channel_id TEXT NOT NULL,
                base_funding_txo TEXT NOT NULL,
                current_funding_txo TEXT,
                terminated INTEGER NOT NULL DEFAULT 0,
                submitted INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS desktop_splice_funding (
                funding_txo TEXT PRIMARY KEY,
                payment_row_id INTEGER NOT NULL REFERENCES desktop_splice_operations(payment_row_id)
             );",
        )?;
        let _ = conn.execute("ALTER TABLE desktop_splice_operations ADD COLUMN terminated INTEGER NOT NULL DEFAULT 0", []);
        let _ = conn.execute("ALTER TABLE desktop_splice_operations ADD COLUMN submitted INTEGER NOT NULL DEFAULT 0", []);

        // On-chain transactions table - stores on-chain tx history
        conn.execute(
            "CREATE TABLE IF NOT EXISTS onchain_txs (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                txid TEXT NOT NULL,
                direction TEXT NOT NULL,
                amount_sats INTEGER NOT NULL,
                address TEXT,
                btc_price REAL,
                status TEXT NOT NULL DEFAULT 'pending',
                confirmations INTEGER NOT NULL DEFAULT 0,
                created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now'))
            )",
            [],
        )?;

        // Create index for faster on-chain tx queries
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_onchain_txs_created
             ON onchain_txs(created_at DESC)",
            [],
        )?;

        // Daily prices table - stores daily OHLC data for long-term charts
        conn.execute(
            "CREATE TABLE IF NOT EXISTS daily_prices (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                date TEXT NOT NULL UNIQUE,
                open REAL NOT NULL,
                high REAL NOT NULL,
                low REAL NOT NULL,
                close REAL NOT NULL,
                volume REAL,
                source TEXT
            )",
            [],
        )?;

        // Create index for faster daily price queries
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_daily_prices_date
             ON daily_prices(date DESC)",
            [],
        )?;

        // Settlement payments - records stable-channel settlement keysends by payment_id + kind
        conn.execute(
            "CREATE TABLE IF NOT EXISTS settlement_payments (
                payment_id TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                recorded_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now'))
            )",
            [],
        )?;

        // Migration: add user_channel_id column to settlement_payments for outcome-event keying
        let _ = conn.execute(
            "ALTER TABLE settlement_payments ADD COLUMN user_channel_id TEXT",
            [],
        ); // Ignore error if column already exists
        // Older daemons moved backing when a top-up was sent; these columns hold that transition so a failure of such a row can still undo it.
        let _ = conn.execute(
            "ALTER TABLE settlement_payments ADD COLUMN backing_sats_before INTEGER",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE settlement_payments ADD COLUMN backing_sats_after INTEGER",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE settlement_payments ADD COLUMN native_sats_before INTEGER",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE settlement_payments ADD COLUMN expected_usd REAL",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE settlement_payments ADD COLUMN last_stability_payment_before INTEGER",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE settlement_payments ADD COLUMN outcome TEXT NOT NULL DEFAULT 'pending'",
            [],
        );
        // Sats of a stability top-up that reach the books only when it is claimed; NULL on rows that moved backing at send time.
        let _ = conn.execute(
            "ALTER TABLE settlement_payments ADD COLUMN top_up_sats INTEGER",
            [],
        );
        // Sats of a pending top-up the wallet has already paid back, which are left out when it is booked; NULL counts as none.
        let _ = conn.execute(
            "ALTER TABLE settlement_payments ADD COLUMN top_up_offset_sats INTEGER",
            [],
        );
        // Ordinary SYNC attempts are ordered by the signed version, so an older payment's
        // terminal event cannot supersede the delivery status of a newer correction.
        let _ = conn.execute(
            "ALTER TABLE settlement_payments ADD COLUMN sync_version INTEGER",
            [],
        );
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_settlement_sync_version
             ON settlement_payments(user_channel_id, sync_version) WHERE kind = 'sync'",
            [],
        );

        // Authenticated stability-payment inbox. The settlement id prevents the same signed
        // authorization being reused with another keysend, while payment_id makes LDK event
        // replay idempotent. The raw envelope is retained for audit and conflict detection.
        conn.execute(
            "CREATE TABLE IF NOT EXISTS inbound_stability_settlements (
                settlement_id TEXT PRIMARY KEY,
                payment_id TEXT NOT NULL UNIQUE,
                channel_id TEXT NOT NULL,
                amount_msat INTEGER NOT NULL,
                direction TEXT NOT NULL,
                envelope TEXT NOT NULL,
                state TEXT NOT NULL DEFAULT 'pending',
                reason TEXT,
                created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
                updated_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now'))
            )",
            [],
        )?;
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_inbound_stability_settlements_state
             ON inbound_stability_settlements(state, updated_at)",
            [],
        )?;
        // The books read the pay-backs pending on one channel under the manager lock, whichever case its id was stored in.
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_inbound_stability_settlements_pending_channel
             ON inbound_stability_settlements(lower(channel_id)) WHERE state = 'pending'",
            [],
        )?;
        // The books read top-ups an older daemon added to backing each pass, so they are found without reading every settlement.
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_settlement_payments_legacy_top_ups
             ON settlement_payments(user_channel_id)
             WHERE kind = 'stability' AND top_up_sats IS NULL AND backing_sats_after IS NOT NULL AND user_channel_id IS NOT NULL",
            [],
        )?;
        // The books read the payments still pending from the last hour each pass, so they are found without reading every settlement.
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_settlement_payments_pending
             ON settlement_payments(recorded_at) WHERE outcome = 'pending'",
            [],
        )?;

        init_trade_decisions_schema(&mut conn)?;
        // The books find a trade response's channel by its payment id at each of its outcomes.
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_trade_decisions_response_payment ON trade_decisions(response_payment_id)",
            [],
        )?;

        // Retained for old installations; fingerprints are no longer read as identities.
        conn.execute(
            "CREATE TABLE IF NOT EXISTS forwarded_seen (fingerprint TEXT PRIMARY KEY)",
            [],
        )?;

        // Where each stable counterparty has connected from; kept outside the append-only ledger so it can be deleted.
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS peer_locations (
                node_id TEXT NOT NULL,
                ip TEXT NOT NULL,
                country_code TEXT,
                country_name TEXT,
                first_seen_at INTEGER NOT NULL,
                last_seen_at INTEGER NOT NULL,
                PRIMARY KEY (node_id, ip)
            );
            CREATE INDEX IF NOT EXISTS idx_peer_locations_recent ON peer_locations(node_id, last_seen_at DESC);",
        )?;

        // Operator refunds of rejected trade fees; claimed before the keysend so a fee is never refunded twice.
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS trade_fee_refunds (
                trade_payment_id TEXT PRIMARY KEY,
                refund_payment_id TEXT,
                amount_msat INTEGER NOT NULL,
                counterparty TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );",
        )?;
        // The books find a refund claim by its payment id at its outcome, and read the claims of the last hour, and every claim, each pass.
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_trade_fee_refunds_refund_payment ON trade_fee_refunds(refund_payment_id);
             CREATE INDEX IF NOT EXISTS idx_trade_fee_refunds_created ON trade_fee_refunds(created_at, refund_payment_id, trade_payment_id);",
        )?;

        // LSP splice-ins the operator queued; the wake job finishes them once the phone is online.
        // One row per channel: a finished row is replaced by the next request.
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS queued_splices (
                user_channel_id TEXT PRIMARY KEY,
                counterparty TEXT NOT NULL,
                amount_sats INTEGER NOT NULL,
                status TEXT NOT NULL,
                attempts INTEGER NOT NULL DEFAULT 0,
                last_error TEXT,
                wake_note TEXT,
                funding_txo TEXT,
                negotiated_at INTEGER,
                wake_sent_at INTEGER,
                last_attempt_at INTEGER,
                channel_funding_txo TEXT,
                channel_value_before INTEGER,
                lsp_sats_before INTEGER,
                pending_on_node INTEGER NOT NULL DEFAULT 0,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                refusals INTEGER NOT NULL DEFAULT 0
            );",
        )?;
        // Tables made before the column; ignore the error if it is there already.
        let _ = conn.execute("ALTER TABLE queued_splices ADD COLUMN refusals INTEGER NOT NULL DEFAULT 0", []);

        // A splice-in the operator made by hand, with the funding the channel was on: a queued request
        // for the channel waits until the channel has moved past it, so the hand-made splice is not
        // taken for the request's lock. One note per channel.
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS manual_splices (
                user_channel_id TEXT PRIMARY KEY,
                channel_funding_txo TEXT NOT NULL,
                made_at INTEGER NOT NULL
            );",
        )?;

        // When the LSP's wallet last funded a splice-in. Its wallet takes a while to see the funds that splice
        // spent, so the next splice-in waits until the wallet has synced since. One row.
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS lsp_wallet_splices (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                made_at INTEGER NOT NULL
            );",
        )?;

        // Append-only operator history. There is intentionally no pruning path.
        ledger::init_schema(&conn)?;
        let set_aside = booked_balance::set_aside_incomplete_table(&conn)?;
        booked_balance::create_reads_table(&conn)?;
        drop(conn);
        booked_balance::mirror(set_aside);

        Ok(())
    }

    // =========================================================================
    // Authoritative channel ledger
    // =========================================================================

    pub fn append_ledger_event(&self, draft: &LedgerEventDraft) -> SqliteResult<AppendOutcome> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let outcome = ledger::append_on_connection(&tx, draft)?;
        tx.commit()?;
        Ok(outcome)
    }

    /// Append a reconstructed snapshot only when this entity differs from the last snapshot seen
    /// for the same scope. Unlike a permanent dedup key, overwriting the stored fingerprint keeps
    /// A -> B -> A transitions visible while suppressing identical reconnect snapshots.
    pub fn append_reconstructed_event_if_changed(
        &self,
        scope: &str,
        identity: &str,
        fingerprint: &str,
        draft: &LedgerEventDraft,
    ) -> SqliteResult<bool> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let previous: Option<String> = tx
            .query_row(
                "SELECT fingerprint FROM ledger_reconstruction_state
                 WHERE scope = ?1 AND identity = ?2",
                params![scope, identity],
                |row| row.get(0),
            )
            .optional()?;
        if previous.as_deref() == Some(fingerprint) {
            tx.commit()?;
            return Ok(false);
        }

        let outcome = ledger::append_on_connection(&tx, draft)?;
        tx.execute(
            "INSERT INTO ledger_reconstruction_state (scope, identity, fingerprint)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(scope, identity) DO UPDATE SET
                fingerprint = excluded.fingerprint,
                updated_at_ms = unixepoch('subsec') * 1000",
            params![scope, identity, fingerprint],
        )?;
        tx.commit()?;
        if outcome.inserted {
            crate::audit::mirror_committed_ledger_event(draft, outcome.event_id);
        }
        Ok(outcome.inserted)
    }

    pub fn list_ledger_events(&self, query: &LedgerQuery) -> SqliteResult<LedgerPage> {
        let conn = self.conn.lock().unwrap();
        ledger::list_on_connection(&conn, query)
    }

    /// Newest channel-state events across every channel; see `ledger::list_recent_state_events`.
    pub fn list_recent_state_events(&self, query: &LedgerQuery) -> SqliteResult<LedgerPage> {
        let conn = self.conn.lock().unwrap();
        ledger::list_recent_state_events(&conn, query)
    }

    /// When each channel row was first written, by user_channel_id (unix seconds).
    pub fn channel_created_at(&self) -> SqliteResult<HashMap<String, i64>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT user_channel_id, created_at FROM channels WHERE user_channel_id IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))?;
        rows.collect()
    }

    /// One row per (node, ip): a new pair is inserted, a repeat moves last_seen_at and fills a missing country. Returns true for a new pair.
    pub fn record_peer_sighting(
        &self,
        node_id: &str,
        ip: &str,
        country: Option<(&str, &str)>,
        seen_at: i64,
    ) -> SqliteResult<bool> {
        let conn = self.conn.lock().unwrap();
        let inserted = conn.execute(
            "INSERT INTO peer_locations (node_id, ip, country_code, country_name, first_seen_at, last_seen_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)
             ON CONFLICT(node_id, ip) DO NOTHING",
            params![node_id, ip, country.map(|c| c.0), country.map(|c| c.1), seen_at],
        )?;
        if inserted == 0 {
            conn.execute(
                "UPDATE peer_locations SET last_seen_at = MAX(last_seen_at, ?3),
                 country_code = COALESCE(country_code, ?4), country_name = COALESCE(country_name, ?5)
                 WHERE node_id = ?1 AND ip = ?2",
                params![node_id, ip, seen_at, country.map(|c| c.0), country.map(|c| c.1)],
            )?;
        }
        Ok(inserted == 1)
    }

    pub fn peer_ip_has_country(&self, node_id: &str, ip: &str) -> SqliteResult<bool> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM peer_locations WHERE node_id = ?1 AND ip = ?2 AND country_code IS NOT NULL)",
            params![node_id, ip],
            |row| row.get(0),
        )
    }

    /// Forget sightings not seen since `older_than` (unix seconds); returns how many were dropped.
    pub fn prune_peer_locations(&self, older_than: i64) -> SqliteResult<usize> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM peer_locations WHERE last_seen_at < ?1", params![older_than])
    }

    pub fn recent_peer_locations(&self, node_id: &str, limit: usize) -> SqliteResult<Vec<PeerLocationRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT ip, country_code, country_name, first_seen_at, last_seen_at FROM peer_locations
             WHERE node_id = ?1 ORDER BY last_seen_at DESC, ip LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![node_id, limit as i64], |row| {
            Ok(PeerLocationRecord {
                ip: row.get(0)?,
                country_code: row.get(1)?,
                country_name: row.get(2)?,
                first_seen_at: row.get(3)?,
                last_seen_at: row.get(4)?,
            })
        })?;
        rows.collect()
    }

    /// Labels written after `after_rowid`, with the new high-water rowid (labels never change once written).
    pub fn list_settlement_labels_after(&self, after_rowid: i64) -> SqliteResult<(Vec<SettlementLabel>, i64)> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT rowid, payment_id, kind, user_channel_id FROM settlement_payments WHERE rowid > ?1 ORDER BY rowid",
        )?;
        let mut last = after_rowid;
        let mut labels = Vec::new();
        let rows = stmt.query_map(params![after_rowid], |row| {
            Ok((row.get::<_, i64>(0)?, SettlementLabel { payment_id: row.get(1)?, kind: row.get(2)?, user_channel_id: row.get(3)? }))
        })?;
        for row in rows {
            let (rowid, label) = row?;
            last = last.max(rowid);
            labels.push(label);
        }
        Ok((labels, last))
    }

    pub fn list_trade_decision_summaries(&self) -> SqliteResult<Vec<TradeDecisionSummary>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT inbound_payment_id, outcome, counterparty, user_channel_id, response_payment_id FROM trade_decisions",
        )?;
        let rows = stmt.query_map([], trade_decision_summary_row)?;
        rows.collect()
    }

    pub fn trade_decision_summary(&self, inbound_payment_id: &str) -> SqliteResult<Option<TradeDecisionSummary>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT inbound_payment_id, outcome, counterparty, user_channel_id, response_payment_id
             FROM trade_decisions WHERE inbound_payment_id = ?1",
            params![inbound_payment_id],
            trade_decision_summary_row,
        )
        .optional()
    }

    /// Claims a refund for a trade fee; returns the existing row instead when one is already there.
    pub fn claim_trade_fee_refund(
        &self,
        trade_payment_id: &str,
        amount_msat: u64,
        counterparty: &str,
        now: i64,
        refund_payment_id: Option<&str>,
    ) -> SqliteResult<Option<TradeFeeRefund>> {
        let conn = self.conn.lock().unwrap();
        // The deterministic payment id is written with the claim, before anything is sent, so a
        // crash or ambiguous error afterwards leaves a row that a lookup by that id can resolve.
        let inserted = conn.execute(
            "INSERT OR IGNORE INTO trade_fee_refunds (trade_payment_id, amount_msat, counterparty, created_at, refund_payment_id)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![trade_payment_id, amount_msat as i64, counterparty, now, refund_payment_id],
        )?;
        if inserted == 1 {
            return Ok(None);
        }
        conn.query_row(
            "SELECT trade_payment_id, refund_payment_id, amount_msat, counterparty, created_at
             FROM trade_fee_refunds WHERE trade_payment_id = ?1",
            params![trade_payment_id],
            trade_fee_refund_row,
        )
        .map(Some)
    }

    /// Takes over a refund whose keysend failed, only if no one else already did.
    pub fn retake_failed_trade_fee_refund(&self, trade_payment_id: &str, failed_payment_id: &str, now: i64) -> SqliteResult<bool> {
        let conn = self.conn.lock().unwrap();
        let updated = conn.execute(
            "UPDATE trade_fee_refunds SET refund_payment_id = NULL, created_at = ?3
             WHERE trade_payment_id = ?1 AND refund_payment_id = ?2",
            params![trade_payment_id, failed_payment_id, now],
        )?;
        Ok(updated == 1)
    }

    /// Records the refund keysend's payment id and labels that payment `refund`.
    pub fn record_trade_fee_refund_payment(&self, trade_payment_id: &str, refund_payment_id: &str) -> SqliteResult<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE trade_fee_refunds SET refund_payment_id = ?2 WHERE trade_payment_id = ?1",
            params![trade_payment_id, refund_payment_id],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO settlement_payments (payment_id, kind) VALUES (?1, 'refund')",
            params![refund_payment_id],
        )?;
        tx.commit()
    }

    /// Drops a claim whose keysend never left, so the operator can try again. Only a claim still
    /// carrying no id or the id this attempt would have used is dropped, never a recorded send.
    pub fn release_trade_fee_refund(&self, trade_payment_id: &str, attempted_payment_id: Option<&str>) -> SqliteResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM trade_fee_refunds
             WHERE trade_payment_id = ?1 AND (refund_payment_id IS NULL OR refund_payment_id = ?2)",
            params![trade_payment_id, attempted_payment_id],
        )?;
        Ok(())
    }

    // =========================================================================
    // Queued LSP splice-ins
    // =========================================================================

    fn queued_splice_on(conn: &Connection, user_channel_id: &str) -> SqliteResult<Option<QueuedSplice>> {
        conn.query_row(
            &format!("SELECT {QUEUED_SPLICE_COLUMNS} FROM queued_splices WHERE user_channel_id = ?1"),
            params![user_channel_id],
            queued_splice_row,
        )
        .optional()
    }

    /// Queue an LSP splice-in for a channel. A row the daemon is still working on is returned as
    /// `Busy`, one whose last call may still be pending on the node as `PendingOnNode`, and nothing
    /// changes; any other row is replaced.
    /// Saves a request for the channel in place of any finished row. A row the node's failure event released with
    /// `failure_event_error` less than `revivable_for_secs` ago is not replaced: the event may have been stale, and the
    /// call's signing can still revive the row. The check runs inside the transaction, so an event that lands while the
    /// caller is away from the table cannot slip a replacement past it.
    ///
    /// With `channel_funding_txo`, the funding the caller saw the channel on, a splice-in made by hand and noted on that
    /// funding refuses the request too, inside the same transaction, so a note made while the caller was away is seen.
    pub fn queue_splice_in(
        &self,
        user_channel_id: &str,
        counterparty: &str,
        amount_sats: u64,
        now: i64,
        revivable_for_secs: i64,
        failure_event_error: &str,
        channel_funding_txo: Option<&str>,
    ) -> SqliteResult<QueueSpliceOutcome> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if let Some(existing) = Self::queued_splice_on(&tx, user_channel_id)? {
            if existing.is_active() {
                tx.commit()?;
                return Ok(QueueSpliceOutcome::Busy(existing));
            }
            if existing.pending_on_node {
                tx.commit()?;
                return Ok(QueueSpliceOutcome::PendingOnNode(existing));
            }
            if matches!(existing.status.as_str(), "failed" | "stalled" | "cancelled")
                && existing.last_error.as_deref() == Some(failure_event_error)
                && existing.last_attempt_at.is_some_and(|released_at| now < released_at + revivable_for_secs)
            {
                tx.commit()?;
                return Ok(QueueSpliceOutcome::Revivable(existing));
            }
        }
        if let Some(funding) = channel_funding_txo {
            if let Some(manual) = Self::manual_splice_on(&tx, user_channel_id)? {
                if manual.channel_funding_txo == funding {
                    tx.commit()?;
                    return Ok(QueueSpliceOutcome::ManualPending(manual));
                }
            }
        }
        tx.execute(
            "INSERT OR REPLACE INTO queued_splices
             (user_channel_id, counterparty, amount_sats, status, attempts, pending_on_node, created_at, updated_at)
             VALUES (?1, ?2, ?3, 'queued', 0, 0, ?4, ?4)",
            params![user_channel_id, counterparty, amount_sats as i64, now],
        )?;
        let row = Self::queued_splice_on(&tx, user_channel_id)?.expect("just inserted");
        tx.commit()?;
        Ok(QueueSpliceOutcome::Queued(row))
    }

    pub fn load_queued_splice(&self, user_channel_id: &str) -> SqliteResult<Option<QueuedSplice>> {
        let conn = self.conn.lock().unwrap();
        Self::queued_splice_on(&conn, user_channel_id)
    }

    /// Every channel's queued splice, newest first.
    pub fn list_queued_splices(&self) -> SqliteResult<Vec<QueuedSplice>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT {QUEUED_SPLICE_COLUMNS} FROM queued_splices ORDER BY created_at DESC, user_channel_id"
        ))?;
        let rows = stmt.query_map([], queued_splice_row)?;
        rows.collect()
    }

    /// The rows the wake job still looks at, oldest first: every row but a locked one, and a cancelled
    /// row only while a call it made may still be pending on the node, however long that is.
    pub fn list_open_queued_splices(&self) -> SqliteResult<Vec<QueuedSplice>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT {QUEUED_SPLICE_COLUMNS} FROM queued_splices
             WHERE status != 'locked'
               AND (status != 'cancelled' OR pending_on_node = 1)
             ORDER BY created_at, user_channel_id"
        ))?;
        let rows = stmt.query_map([], queued_splice_row)?;
        rows.collect()
    }

    /// Notes a splice-in the operator made by hand on the channel, with the funding it was on, unless the channel's
    /// queued row `holds_channel`; the check and the note are one transaction, so a request saved meanwhile is seen.
    /// A later note replaces an earlier one, and says so. The note also marks the LSP's wallet as funding a splice-in now.
    pub fn note_manual_splice_unless(
        &self,
        user_channel_id: &str,
        channel_funding_txo: &str,
        now: i64,
        holds_channel: impl Fn(&QueuedSplice) -> bool,
    ) -> SqliteResult<ManualNoteOutcome> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if let Some(row) = Self::queued_splice_on(&tx, user_channel_id)?.filter(|row| holds_channel(row)) {
            tx.commit()?;
            return Ok(ManualNoteOutcome::Blocked(row));
        }
        let existed = Self::manual_splice_on(&tx, user_channel_id)?.is_some();
        tx.execute(
            "INSERT OR REPLACE INTO manual_splices (user_channel_id, channel_funding_txo, made_at) VALUES (?1, ?2, ?3)",
            params![user_channel_id, channel_funding_txo, now],
        )?;
        Self::note_lsp_wallet_splice_on(&tx, now)?;
        tx.commit()?;
        Ok(ManualNoteOutcome::Noted { existed })
    }

    fn manual_splice_on(conn: &Connection, user_channel_id: &str) -> SqliteResult<Option<ManualSplice>> {
        conn.query_row(
            "SELECT user_channel_id, channel_funding_txo, made_at FROM manual_splices WHERE user_channel_id = ?1",
            params![user_channel_id],
            |row| Ok(ManualSplice { user_channel_id: row.get(0)?, channel_funding_txo: row.get(1)?, made_at: row.get(2)? }),
        )
        .optional()
    }

    /// The splice-in made by hand on the channel that the queue has not yet seen through, if any.
    pub fn load_manual_splice(&self, user_channel_id: &str) -> SqliteResult<Option<ManualSplice>> {
        let conn = self.conn.lock().unwrap();
        Self::manual_splice_on(&conn, user_channel_id)
    }

    /// Forgets the channel's hand-made splice: it locked, the node refused it, or the operator released it. Whether there was one.
    pub fn clear_manual_splice(&self, user_channel_id: &str) -> SqliteResult<bool> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute("DELETE FROM manual_splices WHERE user_channel_id = ?1", params![user_channel_id])? > 0)
    }

    /// Notes that the LSP's wallet is funding a splice-in made at `at`, on any channel, inside the write that lets the call go out. A later time never goes back, and a call the node then refuses keeps it: moving it back could hide a splice made meanwhile.
    fn note_lsp_wallet_splice_on(conn: &Connection, at: i64) -> SqliteResult<()> {
        conn.execute(
            "INSERT INTO lsp_wallet_splices (id, made_at) VALUES (1, ?1)
             ON CONFLICT(id) DO UPDATE SET made_at = MAX(made_at, excluded.made_at)",
            params![at],
        )?;
        Ok(())
    }

    /// When the LSP's wallet last funded a splice-in, if it ever did.
    pub fn last_lsp_wallet_splice_at(&self) -> SqliteResult<Option<i64>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT made_at FROM lsp_wallet_splices WHERE id = 1", [], |row| row.get(0)).optional()
    }

    /// The LSP's part in the splice that moved the channel from `value_before_sats` onto `funding_txo`: the queued amount when the channel's queued splice-in names that funding, unknown when the node only reported negotiating it or a splice-in made by hand is newer than the channel's books and their last splice; None when no record says the LSP took part.
    pub fn lsp_splice_part(&self, uid: u128, funding_txo: &str, value_before_sats: u64, value_after_sats: u64) -> SqliteResult<Option<LspSplicePart>> {
        let conn = self.conn.lock().unwrap();
        let key = uid.to_string();
        if !funding_txo.is_empty() {
            // The node's negotiation writes the funding on the row before the job sees the lock, and the lock writes it again; a new request replaces the row and clears it.
            let queued: Option<i64> = conn
                .query_row("SELECT amount_sats FROM queued_splices WHERE user_channel_id = ?1 AND funding_txo = ?2", params![key, funding_txo], |row| row.get(0))
                .optional()?;
            if let Some(amount_sats) = queued {
                return Ok(Some(LspSplicePart::Queued(amount_sats.max(0) as u64)));
            }
            // LDK reports a negotiated splice only to a node that put inputs or outputs of its own into it, and the audit keeps one row per funding.
            let negotiated = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM ledger_events WHERE dedup_key = ?1)",
                params![format!("lsp:splice-negotiated:{key}:{funding_txo}")],
                |row| row.get::<_, bool>(0),
            )?;
            if negotiated {
                return Ok(Some(LspSplicePart::Unknown));
            }
        }
        // A note outlives its lock until a later request, a close or a cancel clears it, so one the books have moved past is spent.
        match Self::manual_splice_on(&conn, &key)? {
            Some(manual) if value_after_sats > value_before_sats && manual.channel_funding_txo != funding_txo => {
                Ok(booked_balance::noted_since_books(&conn, &key, manual.made_at)?.then_some(LspSplicePart::Unknown))
            }
            _ => Ok(None),
        }
    }

    /// Apply one update and return the row when it changed; None when the row is missing or not in a state the update applies to.
    fn update_queued_splice(&self, sql: &str, params: &[&dyn rusqlite::ToSql], user_channel_id: &str) -> SqliteResult<Option<QueuedSplice>> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let changed = tx.execute(sql, params)?;
        let row = if changed == 1 { Self::queued_splice_on(&tx, user_channel_id)? } else { None };
        tx.commit()?;
        Ok(row)
    }

    /// The phone was pushed for request `request_id`; the job now watches for the channel to become usable. A request replaced since it was read is left alone.
    pub fn mark_queued_splice_waking(&self, user_channel_id: &str, request_id: i64, now: i64) -> SqliteResult<Option<QueuedSplice>> {
        self.update_queued_splice(
            "UPDATE queued_splices SET status = 'waking', wake_sent_at = ?3, wake_note = NULL, updated_at = ?3
             WHERE user_channel_id = ?1 AND rowid = ?2 AND status IN ('queued', 'failed', 'stalled')",
            params![user_channel_id, request_id, now],
            user_channel_id,
        )
    }

    /// The phone was pushed again for a splice the node is still finishing; the row keeps its state.
    pub fn note_queued_splice_wake_sent(&self, user_channel_id: &str, request_id: i64, now: i64) -> SqliteResult<Option<QueuedSplice>> {
        self.update_queued_splice(
            "UPDATE queued_splices SET wake_sent_at = ?3, wake_note = NULL
             WHERE user_channel_id = ?1 AND rowid = ?2 AND status NOT IN ('locked', 'cancelled')",
            params![user_channel_id, request_id, now],
            user_channel_id,
        )
    }

    /// A splice-in call is being made for the request `request_id`, on a channel whose funding outpoint, value and LSP-side balance are given; those are what a later lock is judged against. The same write marks the LSP's wallet as funding a splice-in now. A request replaced since it was read is left alone.
    pub fn mark_queued_splice_splicing(
        &self,
        user_channel_id: &str,
        request_id: i64,
        channel_funding_txo: Option<&str>,
        channel_value_before: u64,
        lsp_sats_before: u64,
        now: i64,
    ) -> SqliteResult<Option<QueuedSplice>> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE queued_splices
             SET status = 'splicing', last_attempt_at = ?6, last_error = NULL, wake_note = NULL, funding_txo = NULL, negotiated_at = NULL,
                 channel_funding_txo = ?3, channel_value_before = ?4, lsp_sats_before = ?5, pending_on_node = 1, updated_at = ?6
             WHERE user_channel_id = ?1 AND rowid = ?2 AND pending_on_node = 0
               AND status IN ('queued', 'waking', 'failed', 'stalled')",
            params![user_channel_id, request_id, channel_funding_txo, channel_value_before as i64, lsp_sats_before as i64, now],
        )?;
        let row = if changed == 1 {
            Self::note_lsp_wallet_splice_on(&tx, now)?;
            Self::queued_splice_on(&tx, user_channel_id)?
        } else {
            None
        };
        tx.commit()?;
        Ok(row)
    }

    /// The node negotiated a splice while the call of request `request_id` was out. Every row whose call is pending records it, whatever its status, since a signed splice keeps the call through a later negotiation failure; a row still `splicing` moves to `negotiated`, and so does one stalled because the node had not reported the call, dropping that stall's note. A cancelled row keeps its status. A request replaced since it was read is left alone.
    pub fn note_queued_splice_negotiated(&self, user_channel_id: &str, request_id: i64, funding_txo: &str, now: i64) -> SqliteResult<Option<QueuedSplice>> {
        self.update_queued_splice(
            "UPDATE queued_splices
             SET status = CASE WHEN status = 'splicing' OR (status = 'stalled' AND funding_txo IS NULL) THEN 'negotiated' ELSE status END,
                 last_error = CASE WHEN status = 'stalled' AND funding_txo IS NULL THEN NULL ELSE last_error END,
                 funding_txo = ?3, negotiated_at = ?4, updated_at = ?4
             WHERE user_channel_id = ?1 AND rowid = ?2 AND pending_on_node = 1 AND status != 'locked'",
            params![user_channel_id, request_id, funding_txo, now],
            user_channel_id,
        )
    }

    /// The node negotiated a splice on the channel soon after a failure event released the call of request `request_id`: the event may have been for someone else's splice, so the call is pending again, with the outpoint it signed. A failed or stalled row is `negotiated` again; a cancelled one stays cancelled, holding the channel until it locks or the operator releases it. `failure_event_error` is what that event wrote on the row; a row called again since, or released by anything else (the operator, a refusal), is left alone.
    pub fn revive_queued_splice_negotiated(&self, user_channel_id: &str, request_id: i64, funding_txo: &str, failure_event_error: &str, now: i64) -> SqliteResult<Option<QueuedSplice>> {
        self.update_queued_splice(
            "UPDATE queued_splices
             SET status = CASE WHEN status = 'cancelled' THEN status ELSE 'negotiated' END,
                 pending_on_node = 1, funding_txo = ?3, negotiated_at = ?4, last_error = NULL, wake_note = NULL, updated_at = ?4
             WHERE user_channel_id = ?1 AND rowid = ?2 AND pending_on_node = 0 AND last_error = ?5
               AND status IN ('failed', 'stalled', 'cancelled')",
            params![user_channel_id, request_id, funding_txo, now, failure_event_error],
            user_channel_id,
        )
    }

    /// The channel shows the splice of request `request_id` locked on `funding_txo`. Applies to that row in any state but locked, cancelled included, since the funds moved either way; a request replaced since it was read is left alone.
    pub fn mark_queued_splice_locked(&self, user_channel_id: &str, request_id: i64, funding_txo: &str, now: i64) -> SqliteResult<Option<QueuedSplice>> {
        self.update_queued_splice(
            "UPDATE queued_splices
             SET status = 'locked', funding_txo = ?3, pending_on_node = 0, last_error = NULL, wake_note = NULL, updated_at = ?4
             WHERE user_channel_id = ?1 AND rowid = ?2 AND status != 'locked'",
            params![user_channel_id, request_id, funding_txo, now],
            user_channel_id,
        )
    }

    /// Count a failed attempt on request `request_id` while it is still in `from_status`: the node answered or no call was made, so nothing of it is pending. The row goes back to `failed` for its next try, however many have failed. A request replaced since it was read is left alone. The node's refusals in a row start again from none.
    pub fn fail_queued_splice(
        &self,
        user_channel_id: &str,
        request_id: i64,
        from_status: &str,
        error: &str,
        now: i64,
    ) -> SqliteResult<Option<QueuedSplice>> {
        self.fail_queued_splice_with(user_channel_id, request_id, from_status, error, false, now)
    }

    /// [`Self::fail_queued_splice`] for an attempt the node refused: one more refusal in a row.
    pub fn refuse_queued_splice(
        &self,
        user_channel_id: &str,
        request_id: i64,
        from_status: &str,
        error: &str,
        now: i64,
    ) -> SqliteResult<Option<QueuedSplice>> {
        self.fail_queued_splice_with(user_channel_id, request_id, from_status, error, true, now)
    }

    fn fail_queued_splice_with(
        &self,
        user_channel_id: &str,
        request_id: i64,
        from_status: &str,
        error: &str,
        refused: bool,
        now: i64,
    ) -> SqliteResult<Option<QueuedSplice>> {
        self.update_queued_splice(
            "UPDATE queued_splices
             SET attempts = attempts + 1, status = 'failed', refusals = CASE WHEN ?6 THEN refusals + 1 ELSE 0 END,
                 pending_on_node = 0, last_error = ?4, wake_note = NULL, last_attempt_at = ?5, updated_at = ?5
             WHERE user_channel_id = ?1 AND rowid = ?2 AND status = ?3",
            params![user_channel_id, request_id, from_status, error, now, refused],
            user_channel_id,
        )
    }

    /// A call the node has not answered in time: the row stalls so the operator is alerted, while the call stays pending and the job keeps watching for its lock.
    pub fn stall_queued_splice_pending(&self, user_channel_id: &str, request_id: i64, error: &str, now: i64) -> SqliteResult<Option<QueuedSplice>> {
        self.update_queued_splice(
            "UPDATE queued_splices SET status = 'stalled', last_error = ?3, updated_at = ?4
             WHERE user_channel_id = ?1 AND rowid = ?2 AND pending_on_node = 1 AND status IN ('splicing', 'negotiated')",
            params![user_channel_id, request_id, error, now],
            user_channel_id,
        )
    }

    /// A row with no call pending (never called, or waiting to be called again) is stalled so the operator is alerted; it is still tried on the schedule.
    pub fn stall_queued_splice(&self, user_channel_id: &str, request_id: i64, error: &str, now: i64) -> SqliteResult<Option<QueuedSplice>> {
        self.update_queued_splice(
            "UPDATE queued_splices SET status = 'stalled', last_error = ?3, updated_at = ?4
             WHERE user_channel_id = ?1 AND rowid = ?2 AND pending_on_node = 0 AND status IN ('queued', 'waking', 'failed')",
            params![user_channel_id, request_id, error, now],
            user_channel_id,
        )
    }

    /// The node no longer holds the last call of request `request_id` (it refused or dropped it), so a new call or request may go out. `note` replaces the error the operator sees, and the answer counts as the attempt's time, so what follows it can be timed from it.
    pub fn clear_queued_splice_pending(&self, user_channel_id: &str, request_id: i64, note: &str, now: i64) -> SqliteResult<Option<QueuedSplice>> {
        self.update_queued_splice(
            "UPDATE queued_splices SET pending_on_node = 0, last_error = ?3, wake_note = NULL, last_attempt_at = ?4, updated_at = ?4
             WHERE user_channel_id = ?1 AND rowid = ?2 AND pending_on_node = 1",
            params![user_channel_id, request_id, note, now],
            user_channel_id,
        )
    }

    /// Record why the phone is not being pushed for request `request_id` (no token, cooldown, provider refused) without changing the row's state.
    pub fn note_queued_splice_wake_issue(&self, user_channel_id: &str, request_id: i64, note: &str, now: i64) -> SqliteResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE queued_splices SET wake_note = ?3, updated_at = ?4
             WHERE user_channel_id = ?1 AND rowid = ?2 AND status NOT IN ('locked', 'cancelled') AND wake_note IS NOT ?3",
            params![user_channel_id, request_id, note, now],
        )?;
        Ok(())
    }

    /// Cancel a row that has not locked. A call already made cannot be taken back, so `pending_on_node` is kept and the job keeps watching for its lock, unless `release` says the operator has checked that the node holds no splice for the channel; then the flag is cleared too, on a row already cancelled as well, and a row still showing the node's failure event (`failure_event_error`, which could revive its call) records the release instead, so nothing revives it. Without `release`, a row showing that event keeps it in place of the reason (its status says it was cancelled), so the call can still be revived while the job allows.
    pub fn cancel_queued_splice(&self, user_channel_id: &str, reason: Option<&str>, release: bool, failure_event_error: &str, now: i64) -> SqliteResult<Option<QueuedSplice>> {
        self.update_queued_splice(
            "UPDATE queued_splices
             SET status = 'cancelled', wake_note = NULL, updated_at = ?3,
                 last_error = CASE WHEN ?4 THEN COALESCE(?2, 'released by the operator')
                                   WHEN last_error = ?5 THEN last_error
                                   ELSE COALESCE(?2, last_error) END,
                 pending_on_node = CASE WHEN ?4 THEN 0 ELSE pending_on_node END
             WHERE user_channel_id = ?1 AND status != 'locked'
               AND (status != 'cancelled' OR (?4 AND (pending_on_node = 1 OR last_error = ?5)))",
            params![user_channel_id, reason, now, release, failure_event_error],
            user_channel_id,
        )
    }

    /// The operator's release, a forced cancel, of the call they checked: as [`Self::cancel_queued_splice`] with `release`, except that a row whose call is still pending on the node is released only while it is still the call that was checked, in the same write. `checked` is that call as the list showed it: the row's `created_at`, its `last_attempt_at` (0 when none) and its `funding_txo` (empty when none). A new request, a new call or a signing since then changes one of them, and the row is then left alone.
    pub fn release_queued_splice(
        &self,
        user_channel_id: &str,
        reason: Option<&str>,
        checked: (i64, i64, &str),
        failure_event_error: &str,
        now: i64,
    ) -> SqliteResult<Option<QueuedSplice>> {
        let (created_at, last_attempt_at, funding_txo) = checked;
        self.update_queued_splice(
            "UPDATE queued_splices
             SET status = 'cancelled', wake_note = NULL, updated_at = ?3,
                 last_error = COALESCE(?2, 'released by the operator'),
                 pending_on_node = 0
             WHERE user_channel_id = ?1 AND status != 'locked'
               AND (status != 'cancelled' OR pending_on_node = 1 OR last_error = ?4)
               AND (pending_on_node = 0
                    OR (created_at = ?5 AND COALESCE(last_attempt_at, 0) = ?6 AND COALESCE(funding_txo, '') = ?7))",
            params![user_channel_id, reason, now, failure_event_error, created_at, last_attempt_at, funding_txo],
            user_channel_id,
        )
    }

    /// The channel is gone, so the row is cancelled. The node's own closed event says nothing on it can be pending or lock, and `release` then clears the pending call, on a row already cancelled as well; a listing that merely omits the channel is not that, so without `release` a call keeps pending until it locks or the operator releases it, and an already cancelled row is left alone. Returns the row when it changed.
    pub fn close_queued_splice_channel(&self, user_channel_id: &str, reason: &str, release: bool, now: i64) -> SqliteResult<Option<QueuedSplice>> {
        self.update_queued_splice(
            "UPDATE queued_splices
             SET status = 'cancelled',
                 last_error = CASE WHEN status = 'cancelled' THEN last_error ELSE ?2 END,
                 pending_on_node = CASE WHEN ?4 THEN 0 ELSE pending_on_node END,
                 lsp_sats_before = NULL, wake_note = NULL, updated_at = ?3
             WHERE user_channel_id = ?1 AND status != 'locked' AND (status != 'cancelled' OR (?4 AND pending_on_node = 1))",
            params![user_channel_id, reason, now, release],
            user_channel_id,
        )
    }

    pub fn list_trade_fee_refunds(&self) -> SqliteResult<Vec<TradeFeeRefund>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT trade_payment_id, refund_payment_id, amount_msat, counterparty, created_at FROM trade_fee_refunds",
        )?;
        let rows = stmt.query_map([], trade_fee_refund_row)?;
        rows.collect()
    }

    pub fn max_ledger_event_id(&self) -> SqliteResult<i64> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT COALESCE(MAX(id), 0) FROM ledger_events", [], |row| row.get(0))
    }

    /// Forward and channel-funding ledger rows with ids in (after_id, up_to_id], oldest first.
    pub fn revenue_ledger_rows_between(&self, after_id: i64, up_to_id: i64) -> SqliteResult<Vec<RevenueLedgerRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, event_type, occurred_at_ms, detail_json FROM ledger_events
             WHERE id > ?1 AND id <= ?2 AND event_type IN ('PAYMENT_FORWARDED', 'PAYMENT_FORWARDED_BACKFILL',
                 'CHANNEL_READY_TRACKED', 'CHANNEL_READY_SPLICE', 'CHANNEL_RECONSTRUCTED')
             ORDER BY id",
        )?;
        let rows = stmt.query_map(params![after_id, up_to_id], |row| {
            Ok(RevenueLedgerRow { id: row.get(0)?, event_type: row.get(1)?, occurred_at_ms: row.get(2)?, detail_json: row.get(3)? })
        })?;
        rows.collect()
    }

    /// Channel fields of the ledger rows of the given event types that reference `value` under `role`, oldest first.
    pub fn ledger_channel_rows_by_ref(&self, role: &str, value: &str, event_types: &[&str]) -> SqliteResult<Vec<LedgerChannelRow>> {
        let sql = ledger_channel_rows_sql(event_types.len(), "e.occurred_at_ms, e.id", None);
        self.query_ledger_channel_rows(&sql, role, value, event_types)
    }

    /// Channel fields of at most `limit` such rows, most recently recorded first.
    pub fn newest_ledger_channel_rows_by_ref(&self, role: &str, value: &str, event_types: &[&str], limit: usize) -> SqliteResult<Vec<LedgerChannelRow>> {
        let sql = ledger_channel_rows_sql(event_types.len(), "r.event_id DESC", Some(limit));
        self.query_ledger_channel_rows(&sql, role, value, event_types)
    }

    fn query_ledger_channel_rows(&self, sql: &str, role: &str, value: &str, event_types: &[&str]) -> SqliteResult<Vec<LedgerChannelRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(sql)?;
        let values = [value, role].into_iter().chain(event_types.iter().copied());
        let rows = stmt.query_map(rusqlite::params_from_iter(values), |row| {
            Ok(LedgerChannelRow {
                event_type: row.get(0)?,
                occurred_at_ms: row.get(1)?,
                counterparty_node_id: row.get(2)?,
                user_channel_id: row.get(3)?,
                funding_txo: row.get(4)?,
                channel_id: row.get(5)?,
            })
        })?;
        rows.collect()
    }

    /// Import valid historical JSONL once. Malformed source lines remain in the
    /// raw file and are reported as skipped, but are not invented into events.
    pub fn import_legacy_audit_log(&self, path: &Path) -> SqliteResult<LegacyImportReport> {
        let conn = self.conn.lock().unwrap();
        ledger::import_legacy_jsonl(&conn, path)
    }

    // =========================================================================
    // Channel Operations
    // =========================================================================

    /// Save or update channel settings.
    ///
    /// Calling this is an active assertion that the channel is live, so any
    /// prior `closed_at` is cleared on UPDATE. This way a channel that was
    /// marked closed in error (e.g. a transient gRPC blip during reconcile)
    /// re-activates the next time we save it.
    pub fn save_channel(
        &self,
        channel_id: &str,
        user_channel_id: &str,
        expected_usd: f64,
        backing_sats: u64,
        native_sats: u64,
        note: Option<&str>,
    ) -> SqliteResult<()> {
        self.save_channel_inner(channel_id, user_channel_id, expected_usd, backing_sats, native_sats, note, false, false)
            .map(|_| ())
    }

    /// Record a newly seen channel at a $0 target with all its sats native, unless it already has a row, open or closed, under either notation of its id or under its channel id. True if it was recorded.
    pub fn insert_channel_if_absent(&self, channel_id: &str, user_channel_id: &str, native_sats: u64) -> SqliteResult<bool> {
        self.save_channel_inner(channel_id, user_channel_id, 0.0, 0, native_sats, None, false, true)
    }

    /// A channel's row, open or closed, keyed under either notation of its id; None when it has none or more than one.
    pub fn load_channel_any_notation(&self, user_channel_id: &str) -> SqliteResult<Option<ChannelRecord>> {
        let key = {
            let conn = self.conn.lock().unwrap();
            channel_books(&conn, user_channel_id)?.map(|row| row.0)
        };
        match key {
            Some(key) => self.load_channel(&key),
            None => Ok(None),
        }
    }

    /// Save a channel after a forwarded spend. A spend is not a newer allocation decision, so a
    /// pending outbound stability payment whose rollback snapshot matched the channel still
    /// matches it afterwards, and its failure restores what that payment changed.
    pub fn save_channel_after_spend(
        &self,
        channel_id: &str,
        user_channel_id: &str,
        expected_usd: f64,
        backing_sats: u64,
        native_sats: u64,
        note: Option<&str>,
    ) -> SqliteResult<()> {
        self.save_channel_inner(channel_id, user_channel_id, expected_usd, backing_sats, native_sats, note, true, false)
            .map(|_| ())
    }

    fn save_channel_inner(
        &self,
        channel_id: &str,
        user_channel_id: &str,
        expected_usd: f64,
        backing_sats: u64,
        native_sats: u64,
        note: Option<&str>,
        keep_pending_rollback: bool,
        only_if_absent: bool,
    ) -> SqliteResult<bool> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let mut mirror = None;
        let result = (|| {
            if only_if_absent {
                let wanted = user_channel_id_value(user_channel_id);
                let mut stmt = conn.prepare("SELECT user_channel_id, channel_id FROM channels")?;
                let taken = stmt
                    .query_map([], |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, String>(1)?)))?
                    .collect::<SqliteResult<Vec<_>>>()?
                    .into_iter()
                    .any(|(row_id, row_channel)| {
                        row_channel == channel_id
                            || row_id.is_some_and(|id| id == user_channel_id || (wanted.is_some() && user_channel_id_value(&id) == wanted))
                    });
                if taken {
                    return Ok(false);
                }
            }
            let before: Option<(f64, i64, i64, String, Option<i64>, Option<String>)> = conn
                .query_row(
                    "SELECT expected_usd, stable_sats, native_sats, channel_id, closed_at, note
                     FROM channels WHERE user_channel_id = ?1",
                    params![user_channel_id],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                        ))
                    },
                )
                .optional()?;
            let accounting_changed = before.as_ref().map_or(true, |previous| {
                previous.0.to_bits() != expected_usd.to_bits()
                    || previous.1 != backing_sats as i64
                    || previous.2 != native_sats as i64
                    || previous.3 != channel_id
                    || previous.4.is_some()
            });
            let row_changed = accounting_changed
                || before
                    .as_ref()
                    .map_or(true, |previous| previous.5.as_deref() != note);
            if !row_changed {
                return Ok(false);
            }
            if let (true, Some((old_expected, old_backing, old_native, ..))) = (keep_pending_rollback, &before) {
                // Move the snapshot by the same spend, only where it matched the row being replaced.
                conn.execute(
                    "UPDATE settlement_payments
                     SET backing_sats_before = backing_sats_before + ?1 - ?2,
                         backing_sats_after = ?1, native_sats_before = ?3, expected_usd = ?4
                     WHERE user_channel_id = ?5 AND kind = 'stability' AND outcome = 'pending'
                       AND backing_sats_after = ?2 AND native_sats_before = ?6 AND expected_usd = ?7
                       AND backing_sats_before + ?1 - ?2 >= 0",
                    params![
                        backing_sats as i64,
                        old_backing,
                        native_sats as i64,
                        expected_usd,
                        user_channel_id,
                        old_native,
                        old_expected
                    ],
                )?;
            }
            // Try to update by user_channel_id first (handles channel_id changes from splices)
            let updated = conn.execute(
            "UPDATE channels SET channel_id = ?1, expected_usd = ?2, stable_sats = ?3,
                                 note = ?4, user_channel_id = ?5, native_sats = ?6,
                                 closed_at = NULL,
                                 updated_at = strftime('%s', 'now')
             WHERE user_channel_id = ?5",
            params![
                channel_id,
                expected_usd,
                backing_sats as i64,
                note,
                user_channel_id,
                native_sats as i64
            ],
            )?;
            if updated == 0 {
                // No existing row — insert new
                conn.execute(
                "INSERT INTO channels (channel_id, user_channel_id, expected_usd, stable_sats, native_sats, note)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(channel_id) DO UPDATE SET
                    user_channel_id = ?2,
                    expected_usd = ?3,
                    stable_sats = ?4,
                    native_sats = ?5,
                    note = ?6,
                    closed_at = NULL,
                    updated_at = strftime('%s', 'now')",
                params![channel_id, user_channel_id, expected_usd, backing_sats as i64, native_sats as i64, note],
                )?;
            }
            if !accounting_changed {
                return Ok(true);
            }
            let live_receiver_sats = backing_sats.saturating_add(native_sats);
            let draft = LedgerEventDraft {
                event_type: "CHANNEL_ACCOUNTING_STATE_COMMITTED".to_owned(),
                category: "channel".to_owned(),
                severity: "info".to_owned(),
                status: "completed".to_owned(),
                source: "database".to_owned(),
                completeness: LedgerCompleteness::Observed,
                occurred_at_ms: Utc::now().timestamp_millis(),
                dedup_key: None,
                before: before
                    .as_ref()
                    .map(|(expected, backing, native, _, _, _)| AccountingSnapshot {
                    expected_usd: Some(*expected),
                    backing_sats: u64::try_from(*backing).ok(),
                    native_sats: u64::try_from(*native).ok(),
                    live_receiver_sats: u64::try_from(backing.saturating_add(*native)).ok(),
                    ..Default::default()
                }),
                after: Some(AccountingSnapshot {
                    expected_usd: Some(expected_usd),
                    backing_sats: Some(backing_sats),
                    native_sats: Some(native_sats),
                    live_receiver_sats: Some(live_receiver_sats),
                    ..Default::default()
                }),
                detail: serde_json::json!({
                    "user_channel_id": user_channel_id,
                    "channel_id": channel_id,
                    "previous_channel_id": before.as_ref().map(|row| row.3.as_str()),
                    "expected_usd": expected_usd,
                    "backing_sats": backing_sats,
                    "native_sats": native_sats,
                    "live_receiver_sats": live_receiver_sats,
                }),
                refs: {
                    let mut refs = vec![
                        LedgerRef::new("user_channel_id", user_channel_id),
                        LedgerRef::new("channel_id", channel_id),
                    ];
                    if let Some((_, _, _, previous_channel_id, _, _)) = &before {
                        if previous_channel_id != channel_id {
                            refs.push(LedgerRef::new("channel_id", previous_channel_id));
                        }
                    }
                    refs
                },
            };
            let outcome = ledger::append_on_connection(&conn, &draft)?;
            if outcome.inserted {
                mirror = Some((draft, outcome.event_id));
            }
            Ok(true)
        })();
        let committed = finish_transaction(&conn, result);
        if committed.is_ok() {
            if let Some((draft, event_id)) = mirror {
                crate::audit::mirror_committed_ledger_event(&draft, event_id);
            }
        }
        committed
    }

    /// Save channel settings without touching `stable_sats`.
    ///
    /// `stable_sats` is owned by the transactional payment path
    /// (`record_payment_and_maybe_update_backing`) and intentional absolute
    /// writers (trades, channel creation, settings edits). State saves that
    /// only carry a stale in-memory snapshot must use this so they can't
    /// silently overwrite a backing delta committed concurrently.
    ///
    /// UPDATE-only: returns Ok(true) if a row was updated, Ok(false) if no
    /// row exists for `user_channel_id` (caller may fall back to the full
    /// `save_channel` insert path). Like `save_channel`, this asserts the
    /// channel is live, so `closed_at` is cleared.
    pub fn save_channel_preserving_backing(
        &self,
        channel_id: &str,
        user_channel_id: &str,
        expected_usd: f64,
        native_sats: u64,
        note: Option<&str>,
    ) -> SqliteResult<bool> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let mut mirror = None;
        let result: SqliteResult<bool> = (|| {
            let before: Option<(String, f64, i64, i64, Option<i64>, Option<String>)> = conn
                .query_row(
                    "SELECT channel_id, expected_usd, stable_sats, native_sats, closed_at, note
                     FROM channels WHERE user_channel_id = ?1",
                    params![user_channel_id],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                        ))
                    },
                )
                .optional()?;
            let Some((
                previous_channel_id,
                previous_expected,
                backing,
                previous_native,
                previous_closed_at,
                previous_note,
            )) = before
            else {
                return Ok(false);
            };
            let accounting_changed = previous_channel_id != channel_id
                || previous_expected.to_bits() != expected_usd.to_bits()
                || previous_native != native_sats as i64
                || previous_closed_at.is_some();
            if !accounting_changed && previous_note.as_deref() == note {
                return Ok(true);
            }
            let updated = conn.execute(
                "UPDATE channels SET channel_id = ?1, expected_usd = ?2,
                                     note = ?3, user_channel_id = ?4, native_sats = ?5,
                                     closed_at = NULL,
                                     updated_at = strftime('%s', 'now')
                 WHERE user_channel_id = ?4",
                params![
                    channel_id,
                    expected_usd,
                    note,
                    user_channel_id,
                    native_sats as i64
                ],
            )?;
            if !accounting_changed {
                return Ok(updated > 0);
            }
            let draft = LedgerEventDraft {
                event_type: "CHANNEL_ACCOUNTING_STATE_COMMITTED".to_owned(),
                category: "channel".to_owned(),
                severity: "info".to_owned(),
                status: "completed".to_owned(),
                source: "database".to_owned(),
                completeness: LedgerCompleteness::Observed,
                occurred_at_ms: Utc::now().timestamp_millis(),
                dedup_key: None,
                before: Some(AccountingSnapshot {
                    expected_usd: Some(previous_expected),
                    backing_sats: u64::try_from(backing).ok(),
                    native_sats: u64::try_from(previous_native).ok(),
                    live_receiver_sats: u64::try_from(backing.saturating_add(previous_native)).ok(),
                    ..Default::default()
                }),
                after: Some(AccountingSnapshot {
                    expected_usd: Some(expected_usd),
                    backing_sats: u64::try_from(backing).ok(),
                    native_sats: Some(native_sats),
                    live_receiver_sats: u64::try_from(backing)
                        .ok()
                        .map(|value| value.saturating_add(native_sats)),
                    ..Default::default()
                }),
                detail: serde_json::json!({
                    "user_channel_id": user_channel_id,
                    "channel_id": channel_id,
                    "previous_channel_id": previous_channel_id,
                    "expected_usd": expected_usd,
                    "backing_sats": backing,
                    "native_sats": native_sats,
                }),
                refs: {
                    let mut refs = vec![
                        LedgerRef::new("user_channel_id", user_channel_id),
                        LedgerRef::new("channel_id", channel_id),
                    ];
                    if previous_channel_id != channel_id {
                        refs.push(LedgerRef::new("channel_id", previous_channel_id));
                    }
                    refs
                },
            };
            let outcome = ledger::append_on_connection(&conn, &draft)?;
            if outcome.inserted {
                mirror = Some((draft, outcome.event_id));
            }
            Ok(updated > 0)
        })();
        let committed = finish_transaction(&conn, result);
        if committed.is_ok() {
            if let Some((draft, event_id)) = mirror {
                crate::audit::mirror_committed_ledger_event(&draft, event_id);
            }
        }
        committed
    }

    /// Atomically reserve the next outbound SYNC_V1 version for a channel.
    pub fn next_sync_version(&self, user_channel_id: &str) -> SqliteResult<u64> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let updated = tx.execute(
            "UPDATE channels
             SET sync_version = sync_version + 1
             WHERE user_channel_id = ?1 AND sync_version < 9223372036854775807",
            params![user_channel_id],
        )?;
        if updated == 0 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        let version: i64 = tx.query_row(
            "SELECT sync_version FROM channels WHERE user_channel_id = ?1",
            params![user_channel_id],
            |row| row.get(0),
        )?;
        tx.commit()?;
        Ok(version as u64)
    }

    pub fn candidate_sync_version(&self, user_channel_id: &str) -> SqliteResult<u64> {
        let conn = self.conn.lock().unwrap();
        let current: i64 = conn.query_row(
            "SELECT sync_version FROM channels WHERE user_channel_id = ?1",
            params![user_channel_id],
            |row| row.get(0),
        )?;
        current
            .checked_add(1)
            .filter(|version| *version > 0)
            .map(|version| version as u64)
            .ok_or(rusqlite::Error::IntegralValueOutOfRange(0, current))
    }

    pub fn trade_decision_by_payment(
        &self,
        inbound_payment_id: &str,
    ) -> SqliteResult<Option<TradeDecisionIdentity>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT inbound_payment_id, trade_id, request_hash
             FROM trade_decisions WHERE inbound_payment_id = ?1",
            params![inbound_payment_id],
            |row| Ok(TradeDecisionIdentity {
                inbound_payment_id: row.get(0)?,
                trade_id: row.get(1)?,
                request_hash: row.get(2)?,
            }),
        ).optional()
    }

    pub fn trade_decision_by_trade_id(
        &self,
        trade_id: &str,
    ) -> SqliteResult<Option<TradeDecisionIdentity>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT inbound_payment_id, trade_id, request_hash
             FROM trade_decisions WHERE trade_id = ?1",
            params![trade_id],
            |row| Ok(TradeDecisionIdentity {
                inbound_payment_id: row.get(0)?,
                trade_id: row.get(1)?,
                request_hash: row.get(2)?,
            }),
        ).optional()
    }

    pub fn requeue_exact_trade_response(
        &self,
        inbound_payment_id: &str,
        trade_id: &str,
        request_hash: &str,
        now: i64,
    ) -> SqliteResult<bool> {
        let conn = self.conn.lock().unwrap();
        let updated = conn.execute(
            "UPDATE trade_decisions
             SET response_status = 'pending', response_payment_id = NULL,
                 next_response_attempt_at = ?4
             WHERE inbound_payment_id = ?1 AND trade_id = ?2 AND request_hash = ?3
               AND response_envelope IS NOT NULL AND delivery_deadline > ?4",
            params![inbound_payment_id, trade_id, request_hash, now],
        )?;
        Ok(updated == 1)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn persist_trade_rejection(
        &self,
        inbound_payment_id: &str,
        trade_id: &str,
        request_hash: &str,
        channel_id: &str,
        user_channel_id: &str,
        counterparty: &str,
        reason_code: &str,
        decided_at: i64,
        response_envelope: &str,
    ) -> SqliteResult<bool> {
        let deadline = decided_at.saturating_add(
            crate::constants::TRADE_RESPONSE_RETRY_WINDOW_SECS.min(i64::MAX as u64) as i64,
        );
        let conn = self.conn.lock().unwrap();
        let inserted = conn.execute(
            "INSERT OR IGNORE INTO trade_decisions (
                inbound_payment_id, trade_id, request_hash, channel_id, user_channel_id,
                counterparty, outcome, reason_code, decided_at, response_envelope,
                next_response_attempt_at, delivery_deadline
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'rejected', ?7, ?8, ?9, ?8, ?10)",
            params![inbound_payment_id, trade_id, request_hash, channel_id, user_channel_id,
                counterparty, reason_code, decided_at, response_envelope, deadline],
        )?;
        Ok(inserted == 1)
    }

    /// Saves a refused old-format trade as rejected, so its fee can be refunded; the wallet is sent no response.
    pub fn record_old_format_trade_refusal(
        &self,
        inbound_payment_id: &str,
        request_hash: &str,
        channel_id: &str,
        user_channel_id: &str,
        counterparty: &str,
        decided_at: i64,
    ) -> SqliteResult<bool> {
        let conn = self.conn.lock().unwrap();
        let inserted = conn.execute(
            "INSERT OR IGNORE INTO trade_decisions (
                inbound_payment_id, trade_id, request_hash, channel_id, user_channel_id,
                counterparty, outcome, reason_code, decided_at, response_status,
                next_response_attempt_at, delivery_deadline
             ) VALUES (?1, 'legacy:' || ?1, ?2, ?3, ?4, ?5, 'rejected', 'legacy_format', ?6, 'abandoned', ?6, ?6)",
            params![inbound_payment_id, request_hash, channel_id, user_channel_id, counterparty, decided_at],
        )?;
        Ok(inserted == 1)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn persist_trade_acceptance(
        &self,
        inbound_payment_id: &str,
        trade_id: &str,
        request_hash: &str,
        channel_id: &str,
        user_channel_id: &str,
        counterparty: &str,
        expected_usd: f64,
        backing_sats: u64,
        native_sats: u64,
        sync_version: u64,
        decided_at: i64,
        response_envelope: &str,
    ) -> SqliteResult<bool> {
        if !expected_usd.is_finite() || expected_usd < 0.0
            || backing_sats > i64::MAX as u64 || native_sats > i64::MAX as u64
            || sync_version == 0 || sync_version > i64::MAX as u64 {
            return Ok(false);
        }
        let deadline = decided_at.saturating_add(
            crate::constants::TRADE_RESPONSE_RETRY_WINDOW_SECS.min(i64::MAX as u64) as i64,
        );
        let previous_version = sync_version as i64 - 1;
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let duplicate: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM trade_decisions
             WHERE inbound_payment_id = ?1 OR trade_id = ?2)",
            params![inbound_payment_id, trade_id], |row| row.get(0),
        )?;
        if duplicate { tx.commit()?; return Ok(false); }
        let updated = tx.execute(
            "UPDATE channels SET channel_id = ?1, expected_usd = ?2, stable_sats = ?3,
             native_sats = ?4, sync_version = ?5, updated_at = strftime('%s', 'now'),
             closed_at = NULL WHERE user_channel_id = ?6 AND sync_version = ?7",
            params![channel_id, expected_usd, backing_sats as i64, native_sats as i64,
                sync_version as i64, user_channel_id, previous_version],
        )?;
        if updated != 1 { tx.rollback()?; return Ok(false); }
        tx.execute(
            "INSERT INTO trade_decisions (inbound_payment_id, trade_id, request_hash,
             channel_id, user_channel_id, counterparty, outcome, expected_usd, backing_sats,
             sync_version, decided_at, response_envelope, next_response_attempt_at,
             delivery_deadline) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'accepted', ?7, ?8,
             ?9, ?10, ?11, ?10, ?12)",
            params![inbound_payment_id, trade_id, request_hash, channel_id, user_channel_id,
                counterparty, expected_usd, backing_sats as i64, sync_version as i64,
                decided_at, response_envelope, deadline],
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub fn due_trade_responses(&self, now: i64, limit: usize) -> SqliteResult<Vec<PendingTradeResponse>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT inbound_payment_id, counterparty, response_envelope, response_attempts
             FROM trade_decisions WHERE response_status = 'pending'
             AND next_response_attempt_at <= ?1 AND delivery_deadline > ?1
             AND response_envelope IS NOT NULL ORDER BY next_response_attempt_at, decided_at LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![now, limit as i64], |row| Ok(PendingTradeResponse {
            inbound_payment_id: row.get(0)?, counterparty: row.get(1)?,
            response_envelope: row.get(2)?, attempts: row.get::<_, i64>(3)?.max(0) as u32,
        }))?;
        rows.collect()
    }

    fn trade_response_delay_secs(attempt: u32) -> i64 {
        let exponent = attempt.saturating_sub(1).min(10);
        5_i64.saturating_mul(1_i64 << exponent).min(60 * 60)
    }

    pub fn reserve_trade_response_attempt(&self, inbound_payment_id: &str,
        expected_attempts: u32, now: i64) -> SqliteResult<bool> {
        let next_attempt = expected_attempts.saturating_add(1);
        let next_at = now.saturating_add(Self::trade_response_delay_secs(next_attempt));
        let conn = self.conn.lock().unwrap();
        let updated = conn.execute(
            "UPDATE trade_decisions SET response_attempts = ?2, next_response_attempt_at = ?3
             WHERE inbound_payment_id = ?1 AND response_status = 'pending'
             AND response_attempts = ?4 AND next_response_attempt_at <= ?5
             AND delivery_deadline > ?5 AND response_envelope IS NOT NULL",
            params![inbound_payment_id, next_attempt, next_at, expected_attempts, now],
        )?;
        Ok(updated == 1)
    }

    pub fn mark_trade_response_in_flight(&self, inbound_payment_id: &str,
        response_payment_id: &str) -> SqliteResult<bool> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute(
            "UPDATE trade_decisions SET response_status = 'in_flight', response_payment_id = ?2
             WHERE inbound_payment_id = ?1 AND response_status = 'pending'",
            params![inbound_payment_id, response_payment_id],
        )? == 1)
    }

    pub fn in_flight_trade_response_payment_ids(&self) -> SqliteResult<Vec<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT response_payment_id FROM trade_decisions
             WHERE response_status = 'in_flight' AND response_payment_id IS NOT NULL")?;
        let payment_ids = stmt.query_map([], |row| row.get(0))?.collect();
        payment_ids
    }

    pub fn mark_trade_response_delivered(&self, response_payment_id: &str, now: i64) -> SqliteResult<bool> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute(
            "UPDATE trade_decisions SET response_status = 'delivered',
             delivered_at = COALESCE(delivered_at, ?2)
             WHERE response_payment_id = ?1 AND response_status <> 'delivered'",
            params![response_payment_id, now],
        )? > 0)
    }

    pub fn mark_trade_response_failed(&self, response_payment_id: &str, now: i64) -> SqliteResult<bool> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute(
            "UPDATE trade_decisions SET response_status = 'pending', response_payment_id = NULL,
             next_response_attempt_at = MAX(next_response_attempt_at, ?2)
             WHERE response_payment_id = ?1 AND response_status = 'in_flight'",
            params![response_payment_id, now],
        )? > 0)
    }

    pub fn abandon_expired_trade_responses(&self, now: i64) -> SqliteResult<usize> {
        let conn = self.conn.lock().unwrap();
        conn.execute("UPDATE trade_decisions SET response_status = 'abandoned'
             WHERE response_status IN ('pending', 'in_flight') AND delivery_deadline <= ?1", params![now])
    }

    pub fn prune_trade_response_details(&self, now: i64) -> SqliteResult<usize> {
        let cutoff = now.saturating_sub(
            crate::constants::TRADE_RESPONSE_DETAIL_RETENTION_SECS.min(i64::MAX as u64) as i64,
        );
        let conn = self.conn.lock().unwrap();
        conn.execute("UPDATE trade_decisions SET response_envelope = NULL, details_pruned_at = ?1
             WHERE response_status IN ('delivered', 'abandoned') AND decided_at <= ?2
             AND response_envelope IS NOT NULL", params![now, cutoff])
    }

    /// Apply a signed inbound SYNC_V1 allocation only when its version is newer.
    /// The version and allocation share one SQLite statement, so a crash cannot
    /// persist one without the other. Returns false for stale/replayed versions.
    pub fn apply_sync_if_newer(
        &self,
        user_channel_id: &str,
        sync_version: u64,
        expected_usd: f64,
        backing_sats: u64,
        native_sats: u64,
    ) -> SqliteResult<bool> {
        self.apply_sync_if_newer_and_complete_trade(
            user_channel_id,
            sync_version,
            expected_usd,
            backing_sats,
            native_sats,
            None,
        )
    }

    /// Apply a signed sync and, when it acknowledges a wallet-authored trade, complete that trade
    /// in the same transaction. This closes the crash window between accepting the allocation and
    /// marking its fee payment as a trade rather than an ordinary outgoing payment.
    pub fn apply_sync_if_newer_and_complete_trade(
        &self,
        user_channel_id: &str,
        sync_version: u64,
        expected_usd: f64,
        backing_sats: u64,
        native_sats: u64,
        trade_id: Option<i64>,
    ) -> SqliteResult<bool> {
        if sync_version == 0
            || sync_version > i64::MAX as u64
            || !expected_usd.is_finite()
            || expected_usd < 0.0
            || backing_sats > i64::MAX as u64
            || native_sats > i64::MAX as u64
        {
            return Ok(false);
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let before: Option<(f64, i64, i64)> = tx
            .query_row(
                "SELECT expected_usd, stable_sats, native_sats FROM channels WHERE user_channel_id = ?1",
                params![user_channel_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let updated = tx.execute(
            "UPDATE channels
             SET expected_usd = ?1, stable_sats = ?2, native_sats = ?3,
                 sync_version = ?4, updated_at = strftime('%s', 'now')
             WHERE user_channel_id = ?5 AND sync_version < ?4",
            params![
                expected_usd,
                backing_sats as i64,
                native_sats as i64,
                sync_version as i64,
                user_channel_id,
            ],
        )?;
        if updated == 0 {
            let exists: bool = tx.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM channels WHERE user_channel_id = ?1
                 )",
                params![user_channel_id],
                |row| row.get(0),
            )?;
            if !exists {
                return Err(rusqlite::Error::QueryReturnedNoRows);
            }
            tx.commit()?;
            return Ok(false);
        }
        if let Some(trade_id) = trade_id {
            let completed = tx.execute(
                "UPDATE trades SET status = 'completed' WHERE id = ?1 AND status = 'pending'",
                params![trade_id],
            )?;
            if completed != 1 {
                return Err(rusqlite::Error::QueryReturnedNoRows);
            }
        }
        let draft = LedgerEventDraft {
            event_type: "SYNC_V1_APPLIED".to_owned(),
            category: "stability".to_owned(),
            severity: "info".to_owned(),
            status: "completed".to_owned(),
            source: "signed_sync".to_owned(),
            completeness: LedgerCompleteness::Observed,
            occurred_at_ms: Utc::now().timestamp_millis(),
            dedup_key: Some(format!(
                "signed-sync:sync-v1:{user_channel_id}:{sync_version}"
            )),
            before: before.map(|(expected, backing, native)| AccountingSnapshot {
                expected_usd: Some(expected),
                backing_sats: u64::try_from(backing).ok(),
                native_sats: u64::try_from(native).ok(),
                live_receiver_sats: u64::try_from(backing.saturating_add(native)).ok(),
                ..Default::default()
            }),
            after: Some(AccountingSnapshot {
                expected_usd: Some(expected_usd),
                backing_sats: Some(backing_sats),
                native_sats: Some(native_sats),
                live_receiver_sats: Some(backing_sats.saturating_add(native_sats)),
                ..Default::default()
            }),
            detail: serde_json::json!({
                "user_channel_id": user_channel_id,
                "sync_version": sync_version,
                "trade_id": trade_id,
                "new_expected_usd": expected_usd,
                "new_backing_sats": backing_sats,
                "new_native_sats": native_sats,
                "live_receiver_sats": backing_sats.saturating_add(native_sats),
            }),
            refs: vec![LedgerRef::new("user_channel_id", user_channel_id)],
        };
        let outcome = ledger::append_on_connection(&tx, &draft)?;
        tx.commit()?;
        if outcome.inserted {
            crate::audit::mirror_committed_ledger_event(&draft, outcome.event_id);
        }
        Ok(true)
    }

    pub fn get_sync_version(&self, user_channel_id: &str) -> SqliteResult<Option<u64>> {
        let conn = self.conn.lock().unwrap();
        let version = conn
            .query_row(
                "SELECT sync_version FROM channels WHERE user_channel_id = ?1",
                params![user_channel_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()?;
        Ok(version.map(|value| value.max(0) as u64))
    }

    /// Hard-delete a channel row. Reserved for explicit admin purge; reconcile
    /// and channel-close paths should call `mark_channel_closed` instead so the
    /// row survives for forensics.
    pub fn delete_channel(&self, user_channel_id: &str) -> SqliteResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM channels WHERE user_channel_id = ?1",
            params![user_channel_id],
        )?;
        Ok(())
    }

    /// Closes a channel for good: soft-closes its row and closes its books, even when a listing blip soft-closed the row first.
    pub fn mark_channel_closed(&self, user_channel_id: &str) -> SqliteResult<()> {
        self.soft_close_channel(user_channel_id, true)
    }

    /// Soft-closes a channel one listing left out; its books stay open, as the channel may be listed and saved again.
    pub fn mark_unlisted_channel_closed(&self, user_channel_id: &str) -> SqliteResult<()> {
        self.soft_close_channel(user_channel_id, false)
    }

    /// Soft-close a channel row: set `closed_at` to now if not already set.
    /// Idempotent — preserves the original close time on subsequent calls so
    /// the audit trail stays meaningful.
    fn soft_close_channel(&self, user_channel_id: &str, close_books: bool) -> SqliteResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let mut mirror = None;
        let mut closed_books = None;
        let mut books_failed = None;
        let result: SqliteResult<()> = (|| {
            let before: Option<(String, f64, i64, i64)> = conn
                .query_row(
                    "SELECT channel_id, expected_usd, stable_sats, native_sats
                     FROM channels WHERE user_channel_id = ?1 AND closed_at IS NULL",
                    params![user_channel_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?;
            let updated = conn.execute(
                "UPDATE channels
                 SET closed_at = strftime('%s', 'now'),
                     updated_at = strftime('%s', 'now')
                 WHERE user_channel_id = ?1 AND closed_at IS NULL",
                params![user_channel_id],
            )?;
            if close_books {
                match booked_balance::best_effort_books(&conn, |conn| booked_balance::close_and_capture(conn, user_channel_id, Utc::now().timestamp_millis()))? {
                    Ok(entry) => closed_books = entry,
                    Err(error) => books_failed = Some(error),
                }
            }
            if updated == 0 {
                return Ok(());
            }
            let Some((channel_id, expected_usd, backing, native)) = before else {
                return Err(rusqlite::Error::QueryReturnedNoRows);
            };
            let snapshot = AccountingSnapshot {
                expected_usd: Some(expected_usd),
                backing_sats: u64::try_from(backing).ok(),
                native_sats: u64::try_from(native).ok(),
                live_receiver_sats: u64::try_from(backing.saturating_add(native)).ok(),
                ..Default::default()
            };
            let draft = LedgerEventDraft {
                event_type: "CHANNEL_CLOSED_COMMITTED".to_owned(),
                category: "channel".to_owned(),
                severity: "info".to_owned(),
                status: "completed".to_owned(),
                source: "database".to_owned(),
                completeness: LedgerCompleteness::Observed,
                occurred_at_ms: Utc::now().timestamp_millis(),
                // The UPDATE guard above is the idempotency boundary. A later reopen followed by
                // another close is a distinct transition and must remain visible.
                dedup_key: None,
                before: Some(snapshot.clone()),
                after: Some(snapshot),
                detail: serde_json::json!({
                    "user_channel_id": user_channel_id,
                    "channel_id": channel_id,
                }),
                refs: vec![
                    LedgerRef::new("user_channel_id", user_channel_id),
                    LedgerRef::new("channel_id", channel_id),
                ],
            };
            let outcome = ledger::append_on_connection(&conn, &draft)?;
            if outcome.inserted {
                mirror = Some((draft, outcome.event_id));
            }
            Ok(())
        })();
        let committed = finish_transaction(&conn, result);
        if committed.is_ok() {
            if let Some((draft, event_id)) = mirror {
                crate::audit::mirror_committed_ledger_event(&draft, event_id);
            }
            booked_balance::mirror(closed_books);
        }
        // The books' own record of a skipped close is logged without the lock, as it may write to this database.
        drop(conn);
        if let (true, Some(error)) = (committed.is_ok(), books_failed) {
            booked_balance::log_skipped_books("close_booked_balance", user_channel_id, &error);
        }
        committed
    }

    /// Resolve user_channel_id from a (possibly closed) channel_id.
    pub fn get_user_channel_id_by_channel_id(&self, channel_id: &str) -> SqliteResult<Option<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT user_channel_id FROM channels WHERE channel_id = ?1")?;
        let mut rows = stmt.query(params![channel_id])?;
        if let Some(row) = rows.next()? {
            Ok(row.get::<_, Option<String>>(0)?)
        } else {
            Ok(None)
        }
    }

    /// Resolve user_channel_id only when the channel is currently tracked as active.
    pub fn get_active_user_channel_id_by_channel_id(
        &self,
        channel_id: &str,
    ) -> SqliteResult<Option<String>> {
        let conn = self.conn.lock().unwrap();
        let user_channel_id: Option<Option<String>> = conn
            .query_row(
                "SELECT user_channel_id FROM channels
                 WHERE channel_id = ?1 AND closed_at IS NULL",
                params![channel_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(user_channel_id.flatten())
    }

    /// Load channel settings by user_channel_id (stable across splices)
    pub fn load_channel(&self, user_channel_id: &str) -> SqliteResult<Option<ChannelRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT channel_id, expected_usd, note, stable_sats, user_channel_id, native_sats
             FROM channels WHERE user_channel_id = ?1",
        )?;

        let mut rows = stmt.query(params![user_channel_id])?;

        if let Some(row) = rows.next()? {
            let backing_sats: i64 = row.get(3).unwrap_or(0);
            let native_sats: i64 = row.get(5).unwrap_or(0);
            Ok(Some(ChannelRecord {
                channel_id: row.get(0)?,
                user_channel_id: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                expected_usd: row.get(1)?,
                note: row.get(2)?,
                backing_sats: backing_sats as u64,
                native_sats: native_sats as u64,
            }))
        } else {
            Ok(None)
        }
    }

    /// Load all *active* channel records (closed_at IS NULL). This is the
    /// load called by reconcile and the stability tick — closed channels are
    /// excluded so we never act on them.
    pub fn load_all_channels(&self) -> SqliteResult<Vec<ChannelRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT channel_id, expected_usd, note, stable_sats, user_channel_id, native_sats
             FROM channels
             WHERE closed_at IS NULL",
        )?;

        let rows = stmt.query_map([], |row| {
            let backing_sats: i64 = row.get(3).unwrap_or(0);
            let native_sats: i64 = row.get(5).unwrap_or(0);
            Ok(ChannelRecord {
                channel_id: row.get(0)?,
                user_channel_id: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                expected_usd: row.get(1)?,
                note: row.get(2)?,
                backing_sats: backing_sats as u64,
                native_sats: native_sats as u64,
            })
        })?;

        let mut channels = Vec::new();
        for row in rows {
            channels.push(row?);
        }
        Ok(channels)
    }

    /// Load every channel row, active or closed. Use this for forensics /
    /// closed-channel history views, never for reconcile.
    pub fn load_all_channels_including_closed(&self) -> SqliteResult<Vec<ChannelRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT channel_id, expected_usd, note, stable_sats, user_channel_id, native_sats FROM channels",
        )?;

        let rows = stmt.query_map([], |row| {
            let backing_sats: i64 = row.get(3).unwrap_or(0);
            let native_sats: i64 = row.get(5).unwrap_or(0);
            Ok(ChannelRecord {
                channel_id: row.get(0)?,
                user_channel_id: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                expected_usd: row.get(1)?,
                note: row.get(2)?,
                backing_sats: backing_sats as u64,
                native_sats: native_sats as u64,
            })
        })?;

        let mut channels = Vec::new();
        for row in rows {
            channels.push(row?);
        }
        Ok(channels)
    }

    // =========================================================================
    // Trade Operations
    // =========================================================================

    /// Record a trade
    pub fn record_trade(
        &self,
        channel_id: &str,
        action: &str,
        amount_usd: f64,
        amount_btc: f64,
        btc_price: f64,
        fee_usd: f64,
        new_expected_usd: f64,
        new_backing_sats: Option<u64>,
        payment_id: Option<&str>,
        status: &str,
    ) -> SqliteResult<i64> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO trades (channel_id, action, amount_usd, amount_btc, btc_price, fee_usd,
                                 new_expected_usd, new_backing_sats, payment_id, status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                channel_id, action, amount_usd, amount_btc, btc_price, fee_usd, new_expected_usd,
                new_backing_sats, payment_id, status
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_prepared_trade(&self, channel_id: &str, trade_id: &str,
        request_hash: &str, request_payload: &str, action: &str, amount_usd: f64,
        amount_btc: f64, btc_price: f64, fee_usd: f64, fee_msat: u64,
        new_expected_usd: f64, new_backing_sats: u64, expires_at: i64) -> SqliteResult<i64> {
        if !crate::trade::is_channel_id(channel_id) || !crate::trade::is_trade_id(trade_id)
            || !crate::trade::is_request_hash(request_hash)
            || crate::trade::request_hash(request_payload.as_bytes()) != request_hash
            || fee_msat > i64::MAX as u64 || new_backing_sats > i64::MAX as u64
            || !new_expected_usd.is_finite() || new_expected_usd < 0.0 {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO trades (channel_id, trade_id, request_hash, request_payload, action,
             amount_usd, amount_btc, btc_price, fee_usd, fee_msat, fee_status, new_expected_usd,
             new_backing_sats, status, expires_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8,
             ?9, ?10, 'sending', ?11, ?12, 'sending', ?13)",
            params![channel_id, trade_id, request_hash, request_payload, action, amount_usd,
                amount_btc, btc_price, fee_usd, fee_msat as i64, new_expected_usd,
                new_backing_sats as i64, expires_at],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn attach_trade_payment_id(&self, trade_db_id: i64, payment_id: &str) -> SqliteResult<bool> {
        if !crate::trade::is_payment_id(payment_id) { return Ok(false); }
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute("UPDATE trades SET payment_id = ?2, fee_status = 'pending',
             status = 'awaiting_result' WHERE id = ?1 AND payment_id IS NULL AND status = 'sending'",
            params![trade_db_id, payment_id])? == 1)
    }

    pub fn mark_trade_send_failed(&self, trade_db_id: i64) -> SqliteResult<bool> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute("UPDATE trades SET status = 'payment_failed', fee_status = 'failed',
             failure_code = 'payment_failed', resolved_at = strftime('%s', 'now')
             WHERE id = ?1 AND status = 'sending'", params![trade_db_id])? == 1)
    }

    pub fn mark_trade_fee_paid(&self, payment_id: &str) -> SqliteResult<bool> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute("UPDATE trades SET fee_status = 'paid' WHERE payment_id = ?1
             AND status IN ('sending', 'awaiting_result', 'outcome_unknown')", params![payment_id])? == 1)
    }

    /// Look up a still-pending trade by its payment_id, for restart recovery. Only returns rows
    /// that have either an exact allocation or a non-zero legacy target.
    pub fn get_pending_trade_by_payment_id(
        &self,
        payment_id: &str,
    ) -> SqliteResult<Option<PendingTradeRow>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, channel_id, trade_id, payment_id, request_hash, fee_msat,
                    new_expected_usd, btc_price, new_backing_sats, action, status FROM trades
             WHERE payment_id = ?1 AND status IN ('pending', 'sending', 'awaiting_result', 'outcome_unknown')
               AND (new_backing_sats IS NOT NULL OR new_expected_usd > 0.0)
             ORDER BY id DESC LIMIT 1",
            params![payment_id],
            pending_trade_from_row,
        )
        .optional()
    }

    /// Match an acknowledgment to a trade authored by this wallet. Backing is deliberately not a
    /// correlation key because each peer derives it independently from its own price.
    pub fn get_pending_trade_by_expected_usd(
        &self,
        new_expected_usd: f64,
    ) -> SqliteResult<Option<PendingTradeRow>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, channel_id, trade_id, payment_id, request_hash, fee_msat,
                    new_expected_usd, btc_price, new_backing_sats, action, status FROM trades
             WHERE status = 'pending' AND trade_id IS NULL
               AND ABS(new_expected_usd - ?1) <= 0.000000001
             ORDER BY id DESC LIMIT 1",
            params![new_expected_usd],
            pending_trade_from_row,
        )
        .optional()
    }

    pub fn get_trade_by_correlation(&self, trade_id: &str, trade_payment_id: &str,
        request_hash: &str) -> SqliteResult<Option<PendingTradeRow>> {
        if !crate::trade::is_trade_id(trade_id) || !crate::trade::is_payment_id(trade_payment_id)
            || !crate::trade::is_request_hash(request_hash) { return Ok(None); }
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT id, channel_id, trade_id, payment_id, request_hash, fee_msat,
             new_expected_usd, btc_price, new_backing_sats, action, status FROM trades
             WHERE trade_id = ?1 AND request_hash = ?2 AND (payment_id IS NULL OR payment_id = ?3)
             LIMIT 1", params![trade_id, request_hash, trade_payment_id], pending_trade_from_row).optional()
    }

    pub fn mark_trade_rejected(&self, trade_db_id: i64, trade_payment_id: &str,
        reason_code: &str, decided_at: i64) -> SqliteResult<bool> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute("UPDATE trades SET status = 'rejected', fee_status = 'paid',
             failure_code = ?3, payment_id = COALESCE(payment_id, ?2), resolved_at = ?4
             WHERE id = ?1 AND status IN ('sending', 'awaiting_result', 'outcome_unknown')
             AND (payment_id IS NULL OR payment_id = ?2)",
            params![trade_db_id, trade_payment_id, reason_code, decided_at])? == 1)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn apply_correlated_trade_acceptance(&self, user_channel_id: &str, sync_version: u64,
        expected_usd: f64, backing_sats: u64, native_sats: u64, trade_db_id: i64,
        trade_payment_id: &str) -> SqliteResult<CorrelatedTradeAcceptance> {
        let none = CorrelatedTradeAcceptance { trade_resolved: false, allocation_applied: false };
        if sync_version == 0 || sync_version > i64::MAX as u64 || !expected_usd.is_finite()
            || expected_usd < 0.0 || backing_sats > i64::MAX as u64
            || native_sats > i64::MAX as u64 { return Ok(none); }
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let trade: Option<(f64, Option<String>, String, Option<String>)> = tx.query_row(
            "SELECT new_expected_usd, payment_id, status, trade_id FROM trades WHERE id = ?1",
            params![trade_db_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        ).optional()?;
        let Some((requested_usd, stored_payment_id, status, correlated_trade_id)) = trade else {
            tx.commit()?;
            return Ok(none);
        };
        if !crate::trade::target_matches(requested_usd, expected_usd)
            || stored_payment_id.as_deref().is_some_and(|stored| stored != trade_payment_id) {
            tx.commit()?; return Ok(none);
        }
        let unresolved = matches!(status.as_str(), "sending" | "awaiting_result" | "outcome_unknown");
        let (current_version, before_expected, before_backing, before_native):
            (i64, f64, i64, i64) = tx.query_row(
                "SELECT sync_version, expected_usd, stable_sats, native_sats FROM channels
                 WHERE user_channel_id = ?1",
                params![user_channel_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?;
        let allocation_applied = unresolved && current_version < sync_version as i64 && tx.execute(
            "UPDATE channels SET expected_usd = ?1, stable_sats = ?2, native_sats = ?3,
             sync_version = ?4, updated_at = strftime('%s', 'now')
             WHERE user_channel_id = ?5 AND sync_version < ?4",
            params![expected_usd, backing_sats as i64, native_sats as i64,
                sync_version as i64, user_channel_id])? == 1;
        let trade_resolved = unresolved && tx.execute(
            "UPDATE trades SET status = 'accepted', fee_status = 'paid',
             payment_id = COALESCE(payment_id, ?2), resolved_at = strftime('%s', 'now')
             WHERE id = ?1 AND status IN ('sending', 'awaiting_result', 'outcome_unknown')",
            params![trade_db_id, trade_payment_id])? == 1;
        let ledger_mirror = if allocation_applied {
            let draft = LedgerEventDraft {
                event_type: "SYNC_V1_APPLIED".to_owned(),
                category: "stability".to_owned(),
                severity: "info".to_owned(),
                status: "completed".to_owned(),
                source: "signed_sync".to_owned(),
                completeness: LedgerCompleteness::Observed,
                occurred_at_ms: Utc::now().timestamp_millis(),
                dedup_key: Some(format!(
                    "signed-sync:sync-v1:{user_channel_id}:{sync_version}"
                )),
                before: Some(AccountingSnapshot {
                    expected_usd: Some(before_expected),
                    backing_sats: u64::try_from(before_backing).ok(),
                    native_sats: u64::try_from(before_native).ok(),
                    live_receiver_sats: u64::try_from(
                        before_backing.saturating_add(before_native),
                    ).ok(),
                    ..Default::default()
                }),
                after: Some(AccountingSnapshot {
                    expected_usd: Some(expected_usd),
                    backing_sats: Some(backing_sats),
                    native_sats: Some(native_sats),
                    live_receiver_sats: Some(backing_sats.saturating_add(native_sats)),
                    ..Default::default()
                }),
                detail: serde_json::json!({
                    "user_channel_id": user_channel_id,
                    "sync_version": sync_version,
                    "trade_id": correlated_trade_id,
                    "trade_db_id": trade_db_id,
                    "new_expected_usd": expected_usd,
                    "new_backing_sats": backing_sats,
                    "new_native_sats": native_sats,
                    "live_receiver_sats": backing_sats.saturating_add(native_sats),
                }),
                refs: vec![LedgerRef::new("user_channel_id", user_channel_id)],
            };
            let outcome = ledger::append_on_connection(&tx, &draft)?;
            Some((draft, outcome))
        } else {
            None
        };
        tx.commit()?;
        if let Some((draft, outcome)) = ledger_mirror {
            if outcome.inserted {
                crate::audit::mirror_committed_ledger_event(&draft, outcome.event_id);
            }
        }
        Ok(CorrelatedTradeAcceptance { trade_resolved, allocation_applied })
    }

    pub fn mark_trade_payment_failed(&self, payment_id: &str) -> SqliteResult<Option<PendingTradeRow>> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let trade = tx.query_row("SELECT id, channel_id, trade_id, payment_id, request_hash,
             fee_msat, new_expected_usd, btc_price, new_backing_sats, action, status FROM trades
             WHERE payment_id = ?1 AND status IN ('pending', 'sending', 'awaiting_result', 'outcome_unknown')
             ORDER BY id DESC LIMIT 1", params![payment_id], pending_trade_from_row).optional()?;
        if let Some(trade) = trade.as_ref() {
            tx.execute("UPDATE trades SET status = 'payment_failed', fee_status = 'failed',
                 failure_code = 'payment_failed', resolved_at = strftime('%s', 'now') WHERE id = ?1",
                params![trade.id])?;
        }
        tx.commit()?;
        Ok(trade)
    }

    pub fn mark_unresolved_trades_unknown(&self, now: i64) -> SqliteResult<usize> {
        let conn = self.conn.lock().unwrap();
        conn.execute("UPDATE trades SET status = 'outcome_unknown'
             WHERE status IN ('sending', 'awaiting_result') AND expires_at IS NOT NULL
             AND expires_at <= ?1", params![now])
    }

    pub fn has_unresolved_trade_for_channel(&self, channel_id: &str) -> SqliteResult<bool> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT EXISTS(SELECT 1 FROM trades WHERE channel_id = ?1
             AND status IN ('sending', 'awaiting_result', 'outcome_unknown'))",
            params![channel_id], |row| row.get(0))
    }

    /// Whether this payment id belongs to any trade, including one already completed by an
    /// earlier SYNC_V1. This prevents an out-of-order PaymentSuccessful event from being
    /// reconciled as an ordinary wallet send.
    pub fn is_trade_payment(&self, payment_id: &str) -> SqliteResult<bool> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM trades WHERE payment_id = ?1)",
            params![payment_id],
            |row| row.get(0),
        )
    }

    /// Update trade status
    pub fn update_trade_status(&self, trade_id: i64, status: &str) -> SqliteResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE trades SET status = ?1 WHERE id = ?2",
            params![status, trade_id],
        )?;
        Ok(())
    }

    /// Get recent trades across all channels
    pub fn get_recent_trades(&self, limit: usize) -> SqliteResult<Vec<TradeRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, channel_id, action, amount_usd, amount_btc, btc_price, fee_usd,
                    payment_id, status, created_at, failure_code
             FROM trades
             ORDER BY id DESC
             LIMIT ?1",
        )?;

        let rows = stmt.query_map(params![limit as i64], |row| {
            Ok(TradeRecord {
                id: row.get(0)?,
                channel_id: row.get(1)?,
                action: row.get(2)?,
                amount_usd: row.get(3)?,
                amount_btc: row.get(4)?,
                btc_price: row.get(5)?,
                fee_usd: row.get(6)?,
                payment_id: row.get(7)?,
                status: row.get(8)?,
                created_at: row.get(9)?,
                failure_code: row.get(10)?,
            })
        })?;

        rows.collect()
    }

    // =========================================================================
    // Price History Operations
    // =========================================================================

    /// Record a price point
    pub fn record_price(&self, price: f64, source: Option<&str>) -> SqliteResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO price_history (price, source) VALUES (?1, ?2)",
            params![price, source],
        )?;
        Ok(())
    }

    /// Record a price with a specific timestamp (for backfill)
    pub fn record_price_at(
        &self,
        price: f64,
        timestamp: i64,
        source: Option<&str>,
    ) -> SqliteResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO price_history (price, source, timestamp) VALUES (?1, ?2, ?3)",
            params![price, source, timestamp],
        )?;
        Ok(())
    }

    /// Get price history for the last N hours
    pub fn get_price_history(&self, hours: u32) -> SqliteResult<Vec<PriceRecord>> {
        let conn = self.conn.lock().unwrap();
        let cutoff = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
            - (hours as i64 * 3600);

        let mut stmt = conn.prepare(
            "SELECT id, price, source, timestamp
             FROM price_history
             WHERE timestamp > ?1
             ORDER BY timestamp ASC",
        )?;

        let rows = stmt.query_map(params![cutoff], |row| {
            Ok(PriceRecord {
                id: row.get(0)?,
                price: row.get(1)?,
                source: row.get(2)?,
                timestamp: row.get(3)?,
            })
        })?;

        rows.collect()
    }

    /// Get the price from approximately 24 hours ago (for 24h change calculation)
    pub fn get_price_24h_ago(&self) -> SqliteResult<Option<f64>> {
        let conn = self.conn.lock().unwrap();
        let target_time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
            - 86400; // 24 hours ago

        // Get the price closest to 24 hours ago
        let mut stmt = conn.prepare(
            "SELECT price FROM price_history
             WHERE timestamp <= ?1
             ORDER BY timestamp DESC
             LIMIT 1",
        )?;

        let mut rows = stmt.query(params![target_time])?;
        if let Some(row) = rows.next()? {
            Ok(Some(row.get(0)?))
        } else {
            Ok(None)
        }
    }

    /// Prune old price history (keep last N days)
    pub fn prune_price_history(&self, days_to_keep: u32) -> SqliteResult<usize> {
        let conn = self.conn.lock().unwrap();
        let cutoff = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
            - (days_to_keep as i64 * 86400);

        conn.execute(
            "DELETE FROM price_history WHERE timestamp < ?1",
            params![cutoff],
        )
    }

    // =========================================================================
    // Daily Price Operations (for long-term charts)
    // =========================================================================

    /// Record or update a daily price (OHLC)
    pub fn record_daily_price(
        &self,
        date: &str,
        open: f64,
        high: f64,
        low: f64,
        close: f64,
        volume: Option<f64>,
        source: Option<&str>,
    ) -> SqliteResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO daily_prices (date, open, high, low, close, volume, source)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![date, open, high, low, close, volume, source],
        )?;
        Ok(())
    }

    /// Bulk insert daily prices (for seeding historical data)
    pub fn bulk_insert_daily_prices(
        &self,
        prices: &[(String, f64, f64, f64, f64, Option<f64>)],
    ) -> SqliteResult<usize> {
        let conn = self.conn.lock().unwrap();
        let mut count = 0;
        for (date, open, high, low, close, volume) in prices {
            conn.execute(
                "INSERT OR IGNORE INTO daily_prices (date, open, high, low, close, volume, source)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'seed')",
                params![date, open, high, low, close, volume],
            )?;
            count += 1;
        }
        Ok(count)
    }

    /// Get daily prices for chart (returns prices within the given number of days from today)
    pub fn get_daily_prices(&self, days: u32) -> SqliteResult<Vec<DailyPriceRecord>> {
        let conn = self.conn.lock().unwrap();

        // Calculate the cutoff date
        let cutoff_date = Utc::now()
            .checked_sub_signed(ChronoDuration::days(days as i64))
            .map(|dt| dt.format("%Y-%m-%d").to_string())
            .unwrap_or_else(|| "2000-01-01".to_string());

        let mut stmt = conn.prepare(
            "SELECT date, open, high, low, close, volume
             FROM daily_prices
             WHERE date >= ?1
             ORDER BY date ASC",
        )?;

        let rows = stmt.query_map(params![cutoff_date], |row| {
            Ok(DailyPriceRecord {
                date: row.get(0)?,
                open: row.get(1)?,
                high: row.get(2)?,
                low: row.get(3)?,
                close: row.get(4)?,
                volume: row.get(5)?,
            })
        })?;

        rows.collect()
    }

    /// Get the most recent daily price date
    pub fn get_latest_daily_price_date(&self) -> SqliteResult<Option<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT date FROM daily_prices ORDER BY date DESC LIMIT 1")?;

        let mut rows = stmt.query([])?;
        if let Some(row) = rows.next()? {
            Ok(Some(row.get(0)?))
        } else {
            Ok(None)
        }
    }

    /// Get the oldest daily price date
    pub fn get_oldest_daily_price_date(&self) -> SqliteResult<Option<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT date FROM daily_prices ORDER BY date ASC LIMIT 1")?;

        let mut rows = stmt.query([])?;
        if let Some(row) = rows.next()? {
            Ok(Some(row.get(0)?))
        } else {
            Ok(None)
        }
    }

    /// Get daily price count
    pub fn get_daily_price_count(&self) -> SqliteResult<i64> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT COUNT(*) FROM daily_prices")?;
        let count: i64 = stmt.query_row([], |row| row.get(0))?;
        Ok(count)
    }

    // =========================================================================
    // Payment Operations
    // =========================================================================

    /// Check if a payment with the given payment_id already exists
    pub fn payment_exists(&self, payment_id: &str) -> SqliteResult<bool> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT 1 FROM payments WHERE payment_id = ?1 LIMIT 1")?;
        let exists = stmt.exists(params![payment_id])?;
        Ok(exists)
    }

    /// Whether any payment row already carries this txid — the websocket path's dedup key
    /// against the balance-delta detection path.
    pub fn payment_txid_exists(&self, txid: &str) -> SqliteResult<bool> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT 1 FROM payments WHERE txid = ?1 LIMIT 1")?;
        let exists = stmt.exists(params![txid])?;
        Ok(exists)
    }

    /// Complete a non-splice payment carrying this txid. LDK's confirmed status is authoritative, so it
    /// may recover a row that a prior mempool eviction marked failed before the same transaction
    /// was rebroadcast. Splices instead wait for ChannelReady for their exact funding transaction.
    /// Returns true if a row transitioned.
    pub fn complete_payment_by_txid(&self, txid: &str) -> SqliteResult<bool> {
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute(
            "UPDATE payments SET status = 'completed'
             WHERE txid = ?1 AND status IN ('pending', 'failed')
                 AND payment_type NOT IN ('splice_in', 'splice_out')",
            params![txid],
        )?;
        Ok(changed > 0)
    }

    /// Price the history rows recorded without a fresh price since `since_unix`, at the first fresh price after them.
    pub fn fill_unpriced_payments(&self, price: f64, since_unix: i64) -> SqliteResult<usize> {
        if !(price > 0.0 && price.is_finite()) {
            return Ok(0);
        }
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE payments SET amount_usd = amount_msat / 1000.0 / 100000000.0 * ?1, btc_price = ?1
             WHERE amount_usd IS NULL AND btc_price IS NULL AND created_at >= ?2",
            params![price, since_unix],
        )
    }

    /// Record a websocket-detected receive unless its txid is already tracked. The check and
    /// the insert run in one transaction so a racing balance-delta detection cannot slip a
    /// duplicate in between; the unique payment_id index is the backstop underneath.
    /// Returns true when a new row was inserted.
    pub fn record_websocket_receive(
        &self,
        txid: &str,
        address: &str,
        amount_msat: u64,
        amount_usd: Option<f64>,
        btc_price: Option<f64>,
    ) -> SqliteResult<bool> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let already_tracked = tx
            .prepare("SELECT 1 FROM payments WHERE txid = ?1 LIMIT 1")?
            .exists(params![txid])?;
        let inserted = if already_tracked {
            false
        } else {
            tx.execute(
                "INSERT OR IGNORE INTO payments (payment_id, payment_type, direction, amount_msat, amount_usd, btc_price, status, txid, address)
                 VALUES (?1, 'onchain', 'received', ?2, ?3, ?4, 'pending', ?5, ?6)",
                params![
                    format!("onchain_receive_{txid}"),
                    amount_msat as i64,
                    amount_usd,
                    btc_price,
                    txid,
                    address
                ],
            )? > 0
        };
        tx.commit()?;
        Ok(inserted)
    }

    /// Fail any pending payment carrying this txid (RBF replacement or mempool eviction).
    /// Completed rows are never touched.
    pub fn fail_payment_by_txid(&self, txid: &str) -> SqliteResult<bool> {
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute(
            "UPDATE payments SET status = 'failed' WHERE txid = ?1 AND status = 'pending'",
            params![txid],
        )?;
        Ok(changed > 0)
    }

    /// Whether a payment (by payment_id) is a recorded stability (peg-maintenance) payment.
    pub fn is_stability_payment(&self, payment_id: &str) -> SqliteResult<bool> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT 1 FROM payments WHERE payment_id = ?1 AND payment_type = 'stability' LIMIT 1",
        )?;
        let exists = stmt.exists(params![payment_id])?;
        Ok(exists)
    }

    /// Atomically persist an outgoing payment's completed status and post-settlement channel state.
    ///
    /// `event_id` is the LDK `PaymentId` when available (falling back to its payment hash for old
    /// events). `stable_reconciled` is the durable idempotency marker: a replay after commit returns
    /// `Ok(false)` without applying the supplied state again. Any error rolls back the marker,
    /// payment completion, and channel update together so the LDK event can be retried safely.
    pub fn persist_outgoing_reconciliation(
        &self,
        event_id: &str,
        payment_db_id: Option<i64>,
        fee_msat: Option<u64>,
        channel_id: &str,
        user_channel_id: &str,
        expected_usd: f64,
        backing_sats: u64,
        native_sats: u64,
        note: Option<&str>,
        btc_price: Option<f64>,
    ) -> SqliteResult<bool> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let mut mirror = None;
        let result: SqliteResult<bool> = (|| {
            let before: Option<(f64, i64, i64)> = conn
                .query_row(
                    "SELECT expected_usd, stable_sats, native_sats
                     FROM channels WHERE user_channel_id = ?1",
                    params![user_channel_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            let payment_row = if let Some(id) = payment_db_id {
                conn.query_row(
                    "SELECT id, stable_reconciled FROM payments WHERE id = ?1",
                    params![id],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)? != 0)),
                )
                .optional()?
            } else {
                conn.query_row(
                    "SELECT id, stable_reconciled FROM payments
                     WHERE payment_id = ?1 ORDER BY id DESC LIMIT 1",
                    params![event_id],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)? != 0)),
                )
                .optional()?
            };

            if matches!(payment_row, Some((_, true))) {
                return Ok(false);
            }

            let updated = conn.execute(
                "UPDATE channels SET channel_id = ?1, expected_usd = ?2, stable_sats = ?3,
                                     note = ?4, user_channel_id = ?5, native_sats = ?6,
                                     closed_at = NULL, updated_at = strftime('%s', 'now')
                 WHERE user_channel_id = ?5",
                params![
                    channel_id,
                    expected_usd,
                    backing_sats as i64,
                    note,
                    user_channel_id,
                    native_sats as i64,
                ],
            )?;
            if updated == 0 {
                conn.execute(
                    "INSERT INTO channels
                        (channel_id, user_channel_id, expected_usd, stable_sats, native_sats, note)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT(channel_id) DO UPDATE SET
                        user_channel_id = ?2, expected_usd = ?3, stable_sats = ?4,
                        native_sats = ?5, note = ?6, closed_at = NULL,
                        updated_at = strftime('%s', 'now')",
                    params![
                        channel_id,
                        user_channel_id,
                        expected_usd,
                        backing_sats as i64,
                        native_sats as i64,
                        note,
                    ],
                )?;
            }

            let fee_msat_db = fee_msat.map(|fee| fee as i64);
            if let Some((id, _)) = payment_row {
                conn.execute(
                    "UPDATE payments SET payment_id = COALESCE(payment_id, ?1),
                                         status = 'completed',
                                         fee_msat = COALESCE(?2, fee_msat),
                                         stable_reconciled = 1
                     WHERE id = ?3",
                    params![event_id, fee_msat_db, id],
                )?;
            } else {
                conn.execute(
                    "INSERT INTO payments
                        (payment_id, payment_type, direction, amount_msat, btc_price, status,
                         fee_msat, stable_reconciled)
                     VALUES (?1, 'lightning', 'sent', 0, ?2, 'completed', ?3, 1)",
                    params![event_id, btc_price, fee_msat_db.unwrap_or(0)],
                )?;
            }

            let draft = LedgerEventDraft {
                event_type: "PAYMENT_OUTGOING_RECONCILED".to_owned(),
                category: "payment".to_owned(),
                severity: "info".to_owned(),
                status: "completed".to_owned(),
                source: "ldk_event".to_owned(),
                completeness: LedgerCompleteness::Observed,
                occurred_at_ms: Utc::now().timestamp_millis(),
                dedup_key: Some(format!(
                    "ldk-event:outgoing-reconcile:{event_id}:{user_channel_id}"
                )),
                before: before.map(|(expected, backing, native)| AccountingSnapshot {
                    expected_usd: Some(expected),
                    backing_sats: u64::try_from(backing).ok(),
                    native_sats: u64::try_from(native).ok(),
                    live_receiver_sats: u64::try_from(backing.saturating_add(native)).ok(),
                    btc_price,
                    fee_msat,
                    ..Default::default()
                }),
                after: Some(AccountingSnapshot {
                    expected_usd: Some(expected_usd),
                    backing_sats: Some(backing_sats),
                    native_sats: Some(native_sats),
                    live_receiver_sats: Some(backing_sats.saturating_add(native_sats)),
                    btc_price,
                    fee_msat,
                    ..Default::default()
                }),
                detail: serde_json::json!({
                    "payment_id": event_id,
                    "channel_id": channel_id,
                    "user_channel_id": user_channel_id,
                    "fee_msat": fee_msat,
                    "btc_price": btc_price,
                    "new_expected_usd": expected_usd,
                    "new_backing_sats": backing_sats,
                    "new_native_sats": native_sats,
                    "live_receiver_sats": backing_sats.saturating_add(native_sats),
                }),
                refs: vec![
                    LedgerRef::new("payment_id", event_id),
                    LedgerRef::new("user_channel_id", user_channel_id),
                    LedgerRef::new("channel_id", channel_id),
                ],
            };
            let outcome = ledger::append_on_connection(&conn, &draft)?;
            if outcome.inserted {
                mirror = Some((draft, outcome.event_id));
            }

            Ok(true)
        })();

        let committed = finish_transaction(&conn, result);
        if committed.is_ok() {
            if let Some((draft, event_id)) = mirror {
                crate::audit::mirror_committed_ledger_event(&draft, event_id);
            }
        }
        committed
    }

    /// Record a payment
    /// payment_type: "stability", "lightning", "splice_in", "splice_out", or "manual"
    pub fn record_payment(
        &self,
        payment_id: Option<&str>,
        payment_type: &str,
        direction: &str,
        amount_msat: u64,
        amount_usd: Option<f64>,
        btc_price: Option<f64>,
        counterparty: Option<&str>,
        status: &str,
        txid: Option<&str>,
        address: Option<&str>,
    ) -> SqliteResult<i64> {
        let conn = self.conn.lock().unwrap();
        // OR IGNORE + the unique payment_id index turn a duplicate insert into a no-op
        // instead of a second row for the same payment.
        let changed = conn.execute(
            "INSERT OR IGNORE INTO payments (payment_id, payment_type, direction, amount_msat, amount_usd, btc_price, counterparty, status, txid, address)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![payment_id, payment_type, direction, amount_msat as i64, amount_usd, btc_price, counterparty, status, txid, address],
        )?;
        if changed > 0 {
            return Ok(conn.last_insert_rowid());
        }
        // Duplicate payment_id — a legitimate replay: retrying a failed BOLT11 invoice
        // reuses its payment hash. Hand back the REAL row id (callers store it and later
        // update by id), and revive a failed row into the caller's fresh status so the
        // retry tracks the same row. Completed rows are never downgraded, and non-failed
        // rows are returned untouched (idempotent replay).
        let Some(pid) = payment_id else {
            // Unreachable in practice: only the unique payment_id index can trigger
            // OR IGNORE, and it exempts NULL ids.
            return Err(rusqlite::Error::InvalidParameterName(
                "ignored payment insert had no payment_id".to_string(),
            ));
        };
        let (existing_id, existing_status): (i64, String) = conn.query_row(
            "SELECT id, status FROM payments WHERE payment_id = ?1",
            params![pid],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if existing_status == "failed" && status != "failed" {
            conn.execute(
                // The retry is a new payment: its own amount, price and time, so one with no price is priced at the next.
                "UPDATE payments SET status = ?1, amount_msat = ?2, amount_usd = ?3, btc_price = ?4,
                                     created_at = strftime('%s', 'now')
                 WHERE id = ?5",
                params![status, amount_msat as i64, amount_usd, btc_price, existing_id],
            )?;
        }
        Ok(existing_id)
    }

    /// Persist a sent stability payment and its optimistic channel allocation in one transaction.
    /// The before/after values make a later PaymentFailed rollback both durable across restart and
    /// conditional, so it cannot overwrite a newer trade, sync, or reconciliation.
    #[allow(clippy::too_many_arguments)]
    pub fn record_pending_stability_payment(
        &self,
        payment_id: &str,
        amount_msat: u64,
        amount_usd: Option<f64>,
        btc_price: f64,
        counterparty: &str,
        channel_id: &str,
        user_channel_id: &str,
        expected_usd: f64,
        backing_sats_before: u64,
        backing_sats_after: u64,
        native_sats: u64,
        note: Option<&str>,
    ) -> SqliteResult<i64> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let mut mirror = None;
        let result: SqliteResult<i64> = (|| {
            let before = i64::try_from(backing_sats_before)
                .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, i64::MAX))?;
            let after = i64::try_from(backing_sats_after)
                .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, i64::MAX))?;
            let native = i64::try_from(native_sats)
                .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, i64::MAX))?;
            let amount = i64::try_from(amount_msat)
                .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, i64::MAX))?;

            conn.execute(
                "INSERT INTO payments
                    (payment_id, payment_type, direction, amount_msat, amount_usd, btc_price,
                     counterparty, status, user_channel_id, backing_sats_before,
                     backing_sats_after)
                 VALUES (?1, 'stability', 'sent', ?2, ?3, ?4, ?5, 'pending', ?6, ?7, ?8)",
                params![
                    payment_id,
                    amount,
                    amount_usd,
                    btc_price,
                    counterparty,
                    user_channel_id,
                    before,
                    after,
                ],
            )?;
            let payment_db_id = conn.last_insert_rowid();

            let updated = conn.execute(
                "UPDATE channels SET channel_id = ?1, expected_usd = ?2, stable_sats = ?3,
                                     note = ?4, user_channel_id = ?5, native_sats = ?6,
                                     closed_at = NULL, updated_at = strftime('%s', 'now')
                 WHERE user_channel_id = ?5",
                params![channel_id, expected_usd, after, note, user_channel_id, native],
            )?;
            if updated == 0 {
                conn.execute(
                    "INSERT INTO channels
                        (channel_id, user_channel_id, expected_usd, stable_sats, native_sats, note)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT(channel_id) DO UPDATE SET
                        user_channel_id = ?2, expected_usd = ?3, stable_sats = ?4,
                        native_sats = ?5, note = ?6, closed_at = NULL,
                        updated_at = strftime('%s', 'now')",
                    params![channel_id, user_channel_id, expected_usd, after, native, note],
                )?;
            }

            let before_snapshot = AccountingSnapshot {
                expected_usd: Some(expected_usd),
                backing_sats: Some(backing_sats_before),
                native_sats: Some(native_sats),
                live_receiver_sats: Some(backing_sats_before.saturating_add(native_sats)),
                btc_price: Some(btc_price),
                amount_msat: Some(amount_msat),
                amount_usd,
                ..Default::default()
            };
            let after_snapshot = AccountingSnapshot {
                backing_sats: Some(backing_sats_after),
                live_receiver_sats: Some(backing_sats_after.saturating_add(native_sats)),
                ..before_snapshot.clone()
            };
            let draft = LedgerEventDraft {
                event_type: "STABILITY_PAYMENT_SENT".to_owned(),
                category: "stability".to_owned(),
                severity: "info".to_owned(),
                status: "pending".to_owned(),
                source: "desktop_wallet".to_owned(),
                completeness: LedgerCompleteness::Observed,
                occurred_at_ms: Utc::now().timestamp_millis(),
                dedup_key: Some(format!(
                    "desktop-wallet:stability-payment-sent:{payment_id}"
                )),
                before: Some(before_snapshot),
                after: Some(after_snapshot),
                detail: serde_json::json!({
                    "payment_id": payment_id,
                    "channel_id": channel_id,
                    "user_channel_id": user_channel_id,
                    "counterparty_node_id": counterparty,
                    "direction": "outbound",
                    "amount_msat": amount_msat,
                    "amount_usd": amount_usd,
                    "btc_price": btc_price,
                    "before_backing_sats": backing_sats_before,
                    "after_backing_sats": backing_sats_after,
                    "native_sats": native_sats,
                    "expected_usd": expected_usd,
                    "status": "pending",
                }),
                refs: vec![
                    LedgerRef::new("payment_id", payment_id),
                    LedgerRef::new("channel_id", channel_id),
                    LedgerRef::new("user_channel_id", user_channel_id),
                    LedgerRef::new("node_id", counterparty),
                ],
            };
            let outcome = ledger::append_on_connection(&conn, &draft)?;
            if outcome.inserted {
                mirror = Some((draft, outcome.event_id));
            }

            Ok(payment_db_id)
        })();
        let committed = finish_transaction(&conn, result);
        if committed.is_ok() {
            if let Some((draft, event_id)) = mirror {
                crate::audit::mirror_committed_ledger_event(&draft, event_id);
            }
        }
        committed
    }

    /// Mark a pending stability payment failed and restore its prior backing only if no newer
    /// accounting transition has replaced the optimistic after-state.
    pub fn fail_pending_stability_payment(
        &self,
        payment_id: &str,
    ) -> SqliteResult<Option<StabilityPaymentRollback>> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let mut mirror = None;
        let result: SqliteResult<Option<StabilityPaymentRollback>> = (|| {
            let row: Option<(i64, Option<String>, Option<i64>, Option<i64>)> = conn
                .query_row(
                    "SELECT id, user_channel_id, backing_sats_before, backing_sats_after
                     FROM payments
                     WHERE payment_id = ?1 AND payment_type = 'stability'
                       AND direction = 'sent' AND status = 'pending'
                     ORDER BY id DESC LIMIT 1",
                    params![payment_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?;
            let Some((payment_db_id, user_channel_id, before_i64, after_i64)) = row else {
                return Ok(None);
            };

            conn.execute(
                "UPDATE payments SET status = 'failed' WHERE id = ?1 AND status = 'pending'",
                params![payment_db_id],
            )?;

            let backing_sats_before = before_i64.and_then(|value| u64::try_from(value).ok());
            let backing_sats_after = after_i64.and_then(|value| u64::try_from(value).ok());
            let channel_before: Option<(String, f64, i64, i64)> = match user_channel_id.as_deref() {
                Some(uid) => conn
                    .query_row(
                        "SELECT channel_id, expected_usd, stable_sats, native_sats
                         FROM channels WHERE user_channel_id = ?1",
                        params![uid],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                    )
                    .optional()?,
                None => None,
            };
            let restored = match (
                user_channel_id.as_deref(),
                backing_sats_before,
                backing_sats_after,
            ) {
                (Some(uid), Some(before), Some(after)) => {
                    let before = i64::try_from(before).ok();
                    let after = i64::try_from(after).ok();
                    match (before, after) {
                        (Some(before), Some(after)) => {
                            conn.execute(
                                "UPDATE channels SET stable_sats = ?1,
                                                     updated_at = strftime('%s', 'now')
                                 WHERE user_channel_id = ?2 AND stable_sats = ?3",
                                params![before, uid, after],
                            )? > 0
                        }
                        _ => false,
                    }
                }
                _ => false,
            };

            let channel_after: Option<(String, f64, i64, i64)> = match user_channel_id.as_deref() {
                Some(uid) => conn
                    .query_row(
                        "SELECT channel_id, expected_usd, stable_sats, native_sats
                         FROM channels WHERE user_channel_id = ?1",
                        params![uid],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                    )
                    .optional()?,
                None => None,
            };
            let snapshot = |row: &(String, f64, i64, i64)| AccountingSnapshot {
                expected_usd: Some(row.1),
                backing_sats: u64::try_from(row.2).ok(),
                native_sats: u64::try_from(row.3).ok(),
                live_receiver_sats: u64::try_from(row.2.saturating_add(row.3)).ok(),
                ..Default::default()
            };
            let mut refs = vec![LedgerRef::new("payment_id", payment_id)];
            if let Some(uid) = user_channel_id.as_deref() {
                refs.push(LedgerRef::new("user_channel_id", uid));
            }
            if let Some((channel_id, ..)) = channel_after.as_ref().or(channel_before.as_ref()) {
                refs.push(LedgerRef::new("channel_id", channel_id));
            }
            let draft = LedgerEventDraft {
                event_type: "STABILITY_PAYMENT_FAILED_RECONCILED".to_owned(),
                category: "stability".to_owned(),
                severity: "error".to_owned(),
                status: "failed".to_owned(),
                source: "desktop_wallet".to_owned(),
                completeness: LedgerCompleteness::Observed,
                occurred_at_ms: Utc::now().timestamp_millis(),
                dedup_key: Some(format!(
                    "desktop-wallet:stability-payment-failure:{payment_id}"
                )),
                before: channel_before.as_ref().map(snapshot),
                after: channel_after.as_ref().map(snapshot),
                detail: serde_json::json!({
                    "payment_id": payment_id,
                    "user_channel_id": user_channel_id,
                    "backing_sats_before": backing_sats_before,
                    "backing_sats_after": backing_sats_after,
                    "database_restored": restored,
                    "status": "failed",
                }),
                refs,
            };
            let outcome = ledger::append_on_connection(&conn, &draft)?;
            if outcome.inserted {
                mirror = Some((draft, outcome.event_id));
            }

            Ok(Some(StabilityPaymentRollback {
                user_channel_id,
                backing_sats_before,
                backing_sats_after,
                restored,
            }))
        })();
        let committed = finish_transaction(&conn, result);
        if committed.is_ok() {
            if let Some((draft, event_id)) = mirror {
                crate::audit::mirror_committed_ledger_event(&draft, event_id);
            }
        }
        committed
    }

    /// Complete a desktop stability payment and append its terminal ledger event atomically.
    pub fn complete_pending_stability_payment(
        &self,
        payment_id: &str,
        payment_hash: &str,
        fee_paid_msat: Option<u64>,
    ) -> SqliteResult<bool> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let payment: Option<(i64, Option<String>, i64, Option<f64>, Option<f64>, Option<String>)> =
            tx.query_row(
                "SELECT id, user_channel_id, amount_msat, amount_usd, btc_price, counterparty
                 FROM payments
                 WHERE payment_id = ?1 AND payment_type = 'stability'
                   AND direction = 'sent' AND status = 'pending'
                 ORDER BY id DESC LIMIT 1",
                params![payment_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .optional()?;
        let Some((payment_db_id, user_channel_id, amount_msat, amount_usd, btc_price, counterparty)) =
            payment
        else {
            tx.commit()?;
            return Ok(false);
        };
        let fee = fee_paid_msat.and_then(|value| i64::try_from(value).ok());
        let updated = tx.execute(
            "UPDATE payments SET status = 'completed', fee_msat = COALESCE(?1, fee_msat)
             WHERE id = ?2 AND status = 'pending'",
            params![fee, payment_db_id],
        )?;
        if updated != 1 {
            tx.commit()?;
            return Ok(false);
        }

        let channel: Option<(String, f64, i64, i64)> = match user_channel_id.as_deref() {
            Some(user_channel_id) => tx
                .query_row(
                    "SELECT channel_id, expected_usd, stable_sats, native_sats
                     FROM channels WHERE user_channel_id = ?1",
                    params![user_channel_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?,
            None => None,
        };
        let amount_msat = u64::try_from(amount_msat).ok();
        let after = channel.as_ref().map(|(_, expected_usd, backing, native)| {
            AccountingSnapshot {
                expected_usd: Some(*expected_usd),
                backing_sats: u64::try_from(*backing).ok(),
                native_sats: u64::try_from(*native).ok(),
                live_receiver_sats: u64::try_from(backing.saturating_add(*native)).ok(),
                btc_price,
                amount_msat,
                amount_usd,
                fee_msat: fee_paid_msat,
                ..Default::default()
            }
        });
        let mut refs = vec![
            LedgerRef::new("payment_id", payment_id),
            LedgerRef::new("payment_hash", payment_hash),
        ];
        if let Some(user_channel_id) = user_channel_id.as_deref() {
            refs.push(LedgerRef::new("user_channel_id", user_channel_id));
        }
        if let Some((channel_id, ..)) = channel.as_ref() {
            refs.push(LedgerRef::new("channel_id", channel_id));
        }
        if let Some(counterparty) = counterparty.as_deref() {
            refs.push(LedgerRef::new("node_id", counterparty));
        }
        let draft = LedgerEventDraft {
            event_type: "STABILITY_PAYMENT_SETTLED".to_owned(),
            category: "stability".to_owned(),
            severity: "info".to_owned(),
            status: "completed".to_owned(),
            source: "desktop_wallet".to_owned(),
            completeness: LedgerCompleteness::Observed,
            occurred_at_ms: Utc::now().timestamp_millis(),
            dedup_key: Some(format!(
                "desktop-wallet:stability-payment-settled:{payment_id}"
            )),
            before: None,
            after,
            detail: serde_json::json!({
                "payment_id": payment_id,
                "payment_hash": payment_hash,
                "user_channel_id": user_channel_id,
                "channel_id": channel.as_ref().map(|row| row.0.as_str()),
                "counterparty_node_id": counterparty,
                "amount_msat": amount_msat,
                "amount_usd": amount_usd,
                "btc_price": btc_price,
                "fee_paid_msat": fee_paid_msat,
                "direction": "outbound",
                "status": "completed",
            }),
            refs,
        };
        let ledger_outcome = ledger::append_on_connection(&tx, &draft)?;
        tx.commit()?;
        if ledger_outcome.inserted {
            crate::audit::mirror_committed_ledger_event(&draft, ledger_outcome.event_id);
        }
        Ok(true)
    }

    /// Insert a payment and optionally update channel backing sats in one SQLite transaction.
    ///
    /// The dedup check runs inside `BEGIN IMMEDIATE` so concurrent writers
    /// (including other processes) can't race between the check and the insert.
    /// The backing update is a floored delta: `new = max(0, current + delta)` —
    /// the payment already happened, so refusing to record (or going negative)
    /// would misaccount; clamping is surfaced via `PaymentPersistence::clamped`.
    ///
    /// Errors: if a backing update is requested but no `channels` row exists for
    /// `user_channel_id`, the transaction is rolled back and the distinct
    /// `rusqlite::Error::QueryReturnedNoRows` is returned (match it with
    /// `is_missing_channel_row`) so callers can recreate the row and retry.
    /// No other failure mode of this function returns that variant.
    pub fn record_payment_and_maybe_update_backing(
        &self,
        payment_id: Option<&str>,
        payment_type: &str,
        direction: &str,
        amount_msat: u64,
        amount_usd: Option<f64>,
        btc_price: Option<f64>,
        status: &str,
        user_channel_id: Option<&str>,
        backing_delta_sats: Option<i64>,
    ) -> SqliteResult<PaymentPersistence> {
        self.record_payment_and_update_allocation_inner(
            payment_id,
            payment_type,
            direction,
            amount_msat,
            amount_usd,
            btc_price,
            status,
            user_channel_id,
            backing_delta_sats,
            None,
            None,
        )
    }

    /// Atomically record an authenticated inbound stability payment, apply its complete local
    /// allocation transition, classify the payment, and consume its settlement id.
    #[allow(clippy::too_many_arguments)]
    pub fn record_signed_stability_payment_and_update_allocation(
        &self,
        payment_id: &str,
        settlement_id: &str,
        amount_msat: u64,
        amount_usd: Option<f64>,
        btc_price: Option<f64>,
        user_channel_id: &str,
        backing_sats_before: u64,
        backing_sats_after: u64,
        native_sats_after: u64,
    ) -> SqliteResult<PaymentPersistence> {
        if amount_msat > i64::MAX as u64
            || backing_sats_before > i64::MAX as u64
            || backing_sats_after > i64::MAX as u64
            || native_sats_after > i64::MAX as u64
        {
            return Err(rusqlite::Error::InvalidParameterName(
                "stability allocation exceeds sqlite range".to_string(),
            ));
        }
        self.record_payment_and_update_allocation_inner(
            Some(payment_id),
            "stability",
            "received",
            amount_msat,
            amount_usd,
            btc_price,
            "completed",
            Some(user_channel_id),
            None,
            Some((
                backing_sats_before,
                backing_sats_after,
                native_sats_after,
            )),
            Some(settlement_id),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn record_payment_and_update_allocation_inner(
        &self,
        payment_id: Option<&str>,
        payment_type: &str,
        direction: &str,
        amount_msat: u64,
        amount_usd: Option<f64>,
        btc_price: Option<f64>,
        status: &str,
        user_channel_id: Option<&str>,
        backing_delta_sats: Option<i64>,
        absolute_allocation: Option<(u64, u64, u64)>,
        inbound_settlement_id: Option<&str>,
    ) -> SqliteResult<PaymentPersistence> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let mut mirror = None;
        let result: SqliteResult<PaymentPersistence> = (|| {
            if let Some(settlement_id) = inbound_settlement_id {
                let pid = payment_id.ok_or_else(|| {
                    rusqlite::Error::InvalidParameterName(
                        "payment_id required for stability settlement".to_string(),
                    )
                })?;
                let registered: (String, i64, String) = conn.query_row(
                    "SELECT payment_id, amount_msat, state
                     FROM inbound_stability_settlements WHERE settlement_id = ?1",
                    params![settlement_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )?;
                if registered.0 != pid || registered.1 != amount_msat as i64 {
                    return Err(rusqlite::Error::InvalidParameterName(
                        "stability settlement does not match its inbox record".to_string(),
                    ));
                }
                match registered.2.as_str() {
                    "pending" => {}
                    "applied" => {
                        return Ok(PaymentPersistence {
                            is_new: false,
                            new_backing: None,
                            clamped: false,
                        });
                    }
                    _ => {
                        return Err(rusqlite::Error::InvalidParameterName(
                            "stability settlement is not pending".to_string(),
                        ));
                    }
                }
            }
            // Dedup check inside the transaction to prevent cross-process TOCTOU
            if let Some(pid) = payment_id {
                let exists: Option<i64> = conn
                    .query_row(
                        "SELECT 1 FROM payments WHERE payment_id = ?1 LIMIT 1",
                        params![pid],
                        |row| row.get(0),
                    )
                    .optional()?;
                if exists.is_some() {
                    if inbound_settlement_id.is_some() {
                        return Err(rusqlite::Error::InvalidParameterName(
                            "stability payment id was already classified elsewhere".to_string(),
                        ));
                    }
                    return Ok(PaymentPersistence {
                        is_new: false,
                        new_backing: None,
                        clamped: false,
                    });
                }
            }
            conn.execute(
                "INSERT INTO payments (payment_id, payment_type, direction, amount_msat, amount_usd, btc_price, status)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    payment_id, payment_type, direction,
                    amount_msat as i64, amount_usd, btc_price, status
                ],
            )?;
            let payment_row_id = conn.last_insert_rowid();
            let mut new_backing = None;
            let mut new_native = None;
            let mut clamped = false;
            let mut channel_before: Option<(f64, i64, i64)> = None;
            if let Some((backing_before, backing_after, native_after)) = absolute_allocation {
                let ucid = user_channel_id.ok_or_else(|| {
                    rusqlite::Error::InvalidParameterName(
                        "user_channel_id required for allocation update".to_string(),
                    )
                })?;
                channel_before = conn
                    .query_row(
                        "SELECT expected_usd, stable_sats, native_sats
                         FROM channels WHERE user_channel_id = ?1",
                        params![ucid],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .optional()?;
                let current = channel_before
                    .as_ref()
                    .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
                if current.1 != backing_before as i64 {
                    return Err(rusqlite::Error::InvalidParameterName(
                        STALE_INBOUND_STABILITY_ALLOCATION.to_string(),
                    ));
                }
                conn.execute(
                    "UPDATE channels
                     SET stable_sats = ?1, native_sats = ?2,
                         updated_at = strftime('%s', 'now')
                     WHERE user_channel_id = ?3",
                    params![backing_after as i64, native_after as i64, ucid],
                )?;
                if inbound_settlement_id.is_some() && backing_after <= backing_before {
                    // Sats paid to the LSP that backing did not give up are taken off a pending top-up, in this same transaction so a replay cannot take them twice.
                    let unabsorbed = (amount_msat / 1000).saturating_sub(backing_before - backing_after);
                    offset_pending_top_up(&conn, ucid, unabsorbed)?;
                }
                new_backing = Some(backing_after as i64);
                new_native = Some(native_after as i64);
            } else if let Some(delta) = backing_delta_sats {
                // user_channel_id must be set when a backing update is requested.
                let ucid = user_channel_id.ok_or_else(|| {
                    rusqlite::Error::InvalidParameterName(
                        "user_channel_id required for backing update".to_string(),
                    )
                })?;
                channel_before = conn
                    .query_row(
                        "SELECT expected_usd, stable_sats, native_sats
                         FROM channels WHERE user_channel_id = ?1",
                        params![ucid],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .optional()?;
                // Distinct missing-channel-row error — see doc comment.
                let current = channel_before
                    .as_ref()
                    .map(|row| row.1)
                    .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
                let target = current.saturating_add(delta);
                let updated = target.max(0);
                clamped = target < 0;
                conn.execute(
                    "UPDATE channels SET stable_sats = ?1, updated_at = strftime('%s', 'now') WHERE user_channel_id = ?2",
                    params![updated, ucid],
                )?;
                new_backing = Some(updated);
            }
            if let Some(settlement_id) = inbound_settlement_id {
                let pid = payment_id.ok_or_else(|| {
                    rusqlite::Error::InvalidParameterName(
                        "payment_id required for stability settlement".to_string(),
                    )
                })?;
                let ucid = user_channel_id.ok_or_else(|| {
                    rusqlite::Error::InvalidParameterName(
                        "user_channel_id required for stability settlement".to_string(),
                    )
                })?;
                conn.execute(
                    "INSERT OR IGNORE INTO settlement_payments
                        (payment_id, kind, user_channel_id, outcome)
                     VALUES (?1, 'stability', ?2, 'succeeded')",
                    params![pid, ucid],
                )?;
                let consumed = conn.execute(
                    "UPDATE inbound_stability_settlements
                     SET state = 'applied', reason = NULL,
                         updated_at = strftime('%s', 'now')
                     WHERE settlement_id = ?1 AND payment_id = ?2 AND state = 'pending'",
                    params![settlement_id, pid],
                )?;
                if consumed != 1 {
                    return Err(rusqlite::Error::InvalidParameterName(
                        "stability settlement inbox transition failed".to_string(),
                    ));
                }
            }
            let after_backing = new_backing.and_then(|value| u64::try_from(value).ok());
            let before_snapshot = channel_before.map(|(expected, backing, native)| AccountingSnapshot {
                expected_usd: Some(expected),
                backing_sats: u64::try_from(backing).ok(),
                native_sats: u64::try_from(native).ok(),
                live_receiver_sats: u64::try_from(backing.saturating_add(native)).ok(),
                btc_price,
                amount_msat: Some(amount_msat),
                amount_usd,
                ..Default::default()
            });
            let after_snapshot = before_snapshot.as_ref().map(|before| AccountingSnapshot {
                expected_usd: before.expected_usd,
                backing_sats: after_backing.or(before.backing_sats),
                native_sats: new_native
                    .and_then(|value| u64::try_from(value).ok())
                    .or(before.native_sats),
                live_receiver_sats: after_backing
                    .or(before.backing_sats)
                    .zip(
                        new_native
                            .and_then(|value| u64::try_from(value).ok())
                            .or(before.native_sats),
                    )
                    .map(|(backing, native)| backing.saturating_add(native)),
                btc_price,
                amount_msat: Some(amount_msat),
                amount_usd,
                ..Default::default()
            });
            let event_type = if payment_type == "stability" {
                "STABILITY_PAYMENT_RECORDED"
            } else {
                "PAYMENT_RECORDED"
            };
            let mut refs = Vec::new();
            if let Some(payment_id) = payment_id {
                refs.push(LedgerRef::new("payment_id", payment_id));
            }
            if let Some(user_channel_id) = user_channel_id {
                refs.push(LedgerRef::new("user_channel_id", user_channel_id));
            }
            let draft = LedgerEventDraft {
                event_type: event_type.to_owned(),
                category: if payment_type == "stability" { "stability" } else { "payment" }.to_owned(),
                severity: "info".to_owned(),
                status: status.to_owned(),
                source: "ldk_event".to_owned(),
                completeness: LedgerCompleteness::Observed,
                occurred_at_ms: Utc::now().timestamp_millis(),
                dedup_key: Some(format!(
                    "ldk-event:payment-recorded:{}:{status}",
                    payment_id.map(str::to_owned).unwrap_or_else(|| format!("row-{payment_row_id}"))
                )),
                before: before_snapshot,
                after: after_snapshot,
                detail: serde_json::json!({
                    "payment_id": payment_id,
                    "payment_type": payment_type,
                    "direction": direction,
                    "amount_msat": amount_msat,
                    "amount_usd": amount_usd,
                    "btc_price": btc_price,
                    "status": status,
                    "user_channel_id": user_channel_id,
                    "backing_delta_sats": backing_delta_sats,
                    "new_backing_sats": new_backing,
                    "new_native_sats": new_native,
                    "clamped": clamped,
                    "settlement_id": inbound_settlement_id,
                }),
                refs,
            };
            let outcome = ledger::append_on_connection(&conn, &draft)?;
            if outcome.inserted {
                mirror = Some((draft, outcome.event_id));
            }
            Ok(PaymentPersistence {
                is_new: true,
                new_backing,
                clamped,
            })
        })();
        let committed = finish_transaction(&conn, result);
        if committed.is_ok() {
            if let Some((draft, event_id)) = mirror {
                crate::audit::mirror_committed_ledger_event(&draft, event_id);
            }
        }
        committed
    }

    /// Update payment status (pending -> completed/failed) and optionally set fee
    pub fn update_payment_status(
        &self,
        payment_db_id: i64,
        status: &str,
        fee_msat: Option<u64>,
    ) -> SqliteResult<()> {
        let conn = self.conn.lock().unwrap();
        if let Some(fee) = fee_msat {
            conn.execute(
                "UPDATE payments SET status = ?1, fee_msat = ?2 WHERE id = ?3",
                params![status, fee as i64, payment_db_id],
            )?;
        } else {
            conn.execute(
                "UPDATE payments SET status = ?1 WHERE id = ?2",
                params![status, payment_db_id],
            )?;
        }
        Ok(())
    }

    /// Update payment status by payment_id string and optionally set fee
    pub fn update_payment_status_by_pid(
        &self,
        payment_id: &str,
        status: &str,
        fee_msat: Option<u64>,
    ) -> SqliteResult<usize> {
        let conn = self.conn.lock().unwrap();
        let rows = if let Some(fee) = fee_msat {
            conn.execute(
                "UPDATE payments SET status = ?1, fee_msat = ?2 WHERE payment_id = ?3 AND status = 'pending'",
                params![status, fee as i64, payment_id],
            )?
        } else {
            conn.execute(
                "UPDATE payments SET status = ?1 WHERE payment_id = ?2 AND status = 'pending'",
                params![status, payment_id],
            )?
        };
        Ok(rows)
    }

    /// Persist a desktop splice's operation identity before submitting it to LDK.
    #[allow(clippy::too_many_arguments)]
    pub fn record_desktop_splice(
        &self,
        user_channel_id: &str,
        base_funding_txo: &str,
        direction: &str,
        amount_msat: u64,
        amount_usd: Option<f64>,
        btc_price: Option<f64>,
        address: Option<&str>,
    ) -> SqliteResult<i64> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let active: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM desktop_splice_operations o JOIN payments p ON p.id = o.payment_row_id
             WHERE o.user_channel_id = ?1 AND o.terminated = 0 AND p.status IN ('pending', 'failed'))",
            params![user_channel_id], |row| row.get(0),
        )?;
        if active || !matches!(direction, "in" | "out") || base_funding_txo.is_empty() {
            return Err(rusqlite::Error::InvalidParameterName("splice operation already pending or missing identity".into()));
        }
        let (kind, payment_direction) = if direction == "in" { ("splice_in", "received") } else { ("splice_out", "sent") };
        tx.execute(
            "INSERT INTO payments (payment_type, direction, amount_msat, amount_usd, btc_price, status, address, user_channel_id)
             VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6, ?7)",
            params![kind, payment_direction, amount_msat as i64, amount_usd, btc_price, address, user_channel_id],
        )?;
        let id = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO desktop_splice_operations (payment_row_id, user_channel_id, base_funding_txo) VALUES (?1, ?2, ?3)",
            params![id, user_channel_id, base_funding_txo],
        )?;
        tx.commit()?;
        Ok(id)
    }

    /// Bind a negotiated funding output to its exact pending operation. A remembered
    /// old output is returned as stale and cannot replace a newer association.
    pub fn associate_desktop_splice_funding(
        &self,
        user_channel_id: &str,
        live_funding_txo: Option<&str>,
        funding_txo: &str,
        txid: &str,
    ) -> SqliteResult<Option<DesktopSpliceFunding>> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let known = tx.query_row(
            "SELECT o.payment_row_id, p.payment_type, o.current_funding_txo = ?2 AND o.terminated = 0 AND p.status != 'completed'
             FROM desktop_splice_funding f JOIN desktop_splice_operations o ON o.payment_row_id = f.payment_row_id
             JOIN payments p ON p.id = o.payment_row_id
             WHERE o.user_channel_id = ?1 AND f.funding_txo = ?2",
            params![user_channel_id, funding_txo],
            |row| Ok(DesktopSpliceFunding {
                payment_row_id: row.get(0)?,
                direction: if row.get::<_, String>(1)? == "splice_in" { "in" } else { "out" }.into(),
                is_current: row.get(2)?,
            }),
        ).optional()?;
        if known.is_some() { return Ok(known); }

        // Exact base funding is the operation boundary. If the splice already locked,
        // its output can be live, but it cannot also be the operation's starting funding.
        let candidates = {
            let mut stmt = tx.prepare(
                "SELECT o.payment_row_id, p.payment_type FROM desktop_splice_operations o
                 JOIN payments p ON p.id = o.payment_row_id
                 WHERE o.user_channel_id = ?1 AND o.terminated = 0 AND p.status IN ('pending', 'failed')
                   AND o.base_funding_txo != ?3 AND (o.base_funding_txo = ?2 OR ?2 = ?3)",
            )?;
            let rows = stmt.query_map(params![user_channel_id, live_funding_txo, funding_txo],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)))?
                .collect::<SqliteResult<Vec<_>>>()?;
            rows
        };
        // An operation that expired unnegotiated was never proved abandoned. If LDK accepted
        // that exact request (`submitted`), it can still own a late negotiation. An active Move
        // based on the negotiated output started after this splice locked, so it cannot own it.
        let candidates = if candidates.is_empty() {
            let expired = tx.query_row(
                "SELECT o.payment_row_id, p.payment_type FROM desktop_splice_operations o
                 JOIN payments p ON p.id = o.payment_row_id
                 WHERE o.user_channel_id = ?1 AND o.terminated = 2 AND o.submitted = 1
                   AND p.status IN ('pending', 'failed')
                   AND o.base_funding_txo != ?3 AND (o.base_funding_txo = ?2 OR ?2 = ?3)
                   AND NOT EXISTS (SELECT 1 FROM desktop_splice_operations a JOIN payments ap ON ap.id = a.payment_row_id
                       WHERE a.user_channel_id = ?1 AND a.terminated = 0 AND ap.status IN ('pending', 'failed')
                         AND a.base_funding_txo != ?3)
                 ORDER BY o.payment_row_id DESC LIMIT 1",
                params![user_channel_id, live_funding_txo, funding_txo],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
            ).optional()?;
            if let Some((id, _)) = expired.as_ref() {
                tx.execute("UPDATE desktop_splice_operations SET terminated = 0 WHERE payment_row_id = ?1", params![id])?;
            }
            expired.into_iter().collect()
        } else {
            candidates
        };
        let [(id, kind)] = candidates.as_slice() else { return Ok(None) };
        tx.execute("INSERT INTO desktop_splice_funding (funding_txo, payment_row_id) VALUES (?1, ?2)", params![funding_txo, id])?;
        tx.execute("UPDATE desktop_splice_operations SET current_funding_txo = ?1 WHERE payment_row_id = ?2", params![funding_txo, id])?;
        // The operation's payment ID and accounting marker are immutable across RBF.
        tx.execute("UPDATE payments SET txid = ?1, payment_id = COALESCE(payment_id, ?1), confirmations = 0, status = 'pending' WHERE id = ?2", params![txid, id])?;
        let result = DesktopSpliceFunding { payment_row_id: *id, direction: if kind == "splice_in" { "in" } else { "out" }.into(), is_current: true };
        tx.commit()?;
        Ok(Some(result))
    }

    pub fn desktop_splice_has_negotiated_funding(&self, user_channel_id: &str) -> SqliteResult<bool> {
        self.conn.lock().unwrap().query_row(
            "SELECT EXISTS(SELECT 1 FROM desktop_splice_operations o JOIN payments p ON p.id = o.payment_row_id
             WHERE o.user_channel_id = ?1 AND o.terminated = 0 AND p.status IN ('pending', 'failed') AND o.current_funding_txo IS NOT NULL)",
            params![user_channel_id], |row| row.get(0),
        )
    }

    /// The first ChannelReady chooses the winning candidate, which may be an older
    /// transaction that confirmed before its replacement. Completion is irreversible.
    pub fn complete_desktop_splice(&self, user_channel_id: &str, funding_txo: &str) -> SqliteResult<Option<i64>> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let id = tx.query_row(
            "SELECT o.payment_row_id FROM desktop_splice_operations o
             JOIN desktop_splice_funding f ON f.payment_row_id = o.payment_row_id
             JOIN payments p ON p.id = o.payment_row_id
             WHERE o.user_channel_id = ?1 AND f.funding_txo = ?2 AND o.terminated = 0 AND p.status IN ('pending', 'failed')",
            params![user_channel_id, funding_txo], |row| row.get::<_, i64>(0),
        ).optional()?;
        if let Some(id) = id {
            let (txid, _) = funding_txo.rsplit_once(':')
                .ok_or_else(|| rusqlite::Error::InvalidParameterName("invalid funding output".into()))?;
            tx.execute("UPDATE desktop_splice_operations SET current_funding_txo = ?1 WHERE payment_row_id = ?2", params![funding_txo, id])?;
            tx.execute("UPDATE payments SET txid = ?1, status = 'completed' WHERE id = ?2", params![txid, id])?;
        }
        tx.commit()?;
        Ok(id)
    }

    /// LDK accepted this exact request. Only then can a negotiation that arrives after the
    /// operation expired be its own (see `associate_desktop_splice_funding`).
    pub fn mark_desktop_splice_submitted(&self, payment_row_id: i64) -> SqliteResult<usize> {
        self.conn.lock().unwrap().execute(
            "UPDATE desktop_splice_operations SET submitted = 1 WHERE payment_row_id = ?1",
            params![payment_row_id],
        )
    }

    /// Pending splice rows from before operations were recorded that still carry no
    /// transaction ID: `(row id, payment type, amount_msat)`. A negotiation that matches no
    /// operation may be one of these; it is reported with them, never attached to one.
    pub fn legacy_pending_splices_without_txid(&self) -> SqliteResult<Vec<(i64, String, i64)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, payment_type, amount_msat FROM payments
             WHERE payment_type IN ('splice_in', 'splice_out') AND status = 'pending'
               AND (txid IS NULL OR txid = '')
               AND id NOT IN (SELECT payment_row_id FROM desktop_splice_operations)
             ORDER BY id",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<SqliteResult<Vec<_>>>()?;
        Ok(rows)
    }

    /// Release operations that produced no funding transaction within `max_age_secs`.
    /// Recording precedes the LDK call, so a crash in between leaves a request LDK never
    /// saw and will never report, which would hold the channel's splices until it closed.
    /// Releasing the hold submits nothing: LDK refuses a second request while it still holds
    /// one that is queued, being negotiated or negotiated, so the retry cannot become a
    /// second splice. Expired (2) is not terminated (1): if LDK accepted the request and
    /// kept it, its late negotiation still finds this operation. Returns the rows released.
    pub fn expire_unnegotiated_desktop_splices(
        &self,
        user_channel_id: &str,
        now_secs: i64,
        max_age_secs: i64,
    ) -> SqliteResult<Vec<i64>> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let ids = {
            let mut stmt = tx.prepare(
                "SELECT o.payment_row_id FROM desktop_splice_operations o JOIN payments p ON p.id = o.payment_row_id
                 WHERE o.user_channel_id = ?1 AND o.terminated = 0 AND o.current_funding_txo IS NULL
                   AND p.status IN ('pending', 'failed') AND p.created_at <= ?2",
            )?;
            let rows = stmt.query_map(params![user_channel_id, now_secs.saturating_sub(max_age_secs)],
                |row| row.get::<_, i64>(0))?
                .collect::<SqliteResult<Vec<_>>>()?;
            rows
        };
        for id in &ids {
            tx.execute("UPDATE desktop_splice_operations SET terminated = 2 WHERE payment_row_id = ?1", params![id])?;
            tx.execute("UPDATE payments SET status = 'failed' WHERE id = ?1 AND status = 'pending'", params![id])?;
        }
        tx.commit()?;
        Ok(ids)
    }

    /// LDK refused this exact request, so only it ends. An older operation that expired
    /// while LDK may still hold its request stays available to a late negotiation.
    pub fn fail_desktop_splice_operation(&self, payment_row_id: i64) -> SqliteResult<usize> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let changed = tx.execute(
            "UPDATE payments SET status = 'failed' WHERE status = 'pending' AND id IN
             (SELECT payment_row_id FROM desktop_splice_operations WHERE payment_row_id = ?1)",
            params![payment_row_id],
        )?;
        tx.execute("UPDATE desktop_splice_operations SET terminated = 1 WHERE payment_row_id = ?1", params![payment_row_id])?;
        tx.commit()?;
        Ok(changed)
    }

    /// A definitive end for the channel's operations, expired ones included: the
    /// negotiation failed with no funding transaction, or the channel closed.
    pub fn fail_desktop_splice(&self, user_channel_id: &str) -> SqliteResult<usize> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let changed = tx.execute(
            "UPDATE payments SET status = 'failed' WHERE status = 'pending' AND id IN
             (SELECT payment_row_id FROM desktop_splice_operations WHERE user_channel_id = ?1)",
            params![user_channel_id],
        )?;
        tx.execute("UPDATE desktop_splice_operations SET terminated = 1 WHERE user_channel_id = ?1", params![user_channel_id])?;
        tx.commit()?;
        Ok(changed)
    }

    /// Set txid on the most recent pending splice_in payment (legacy caller only)
    pub fn set_pending_splice_txid(&self, txid: &str) -> SqliteResult<usize> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE payments SET txid = ?1, payment_id = ?1
             WHERE id = (SELECT id FROM payments WHERE payment_type = 'splice_in' AND status IN ('pending','failed') AND txid IS NULL ORDER BY id DESC LIMIT 1)",
            params![txid],
        )?;
        Ok(rows)
    }

    /// Set txid on the most recent pending splice_out payment (desktop records it before txid is known)
    pub fn set_pending_splice_out_txid(&self, txid: &str) -> SqliteResult<usize> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE payments SET txid = ?1, payment_id = ?1
             WHERE id = (SELECT id FROM payments WHERE payment_type = 'splice_out' AND status IN ('pending','failed') AND txid IS NULL ORDER BY id DESC LIMIT 1)",
            params![txid],
        )?;
        Ok(rows)
    }

    pub fn complete_latest_splice(&self, txid: Option<&str>) -> SqliteResult<usize> {
        let conn = self.conn.lock().unwrap();
        let rows = match txid {
            Some(txid) if !txid.is_empty() => conn.execute(
                "UPDATE payments SET status = 'completed'
                 WHERE payment_type IN ('splice_in','splice_out') AND txid = ?1 AND status IN ('pending','failed')
                   AND id NOT IN (SELECT payment_row_id FROM desktop_splice_operations)",
                params![txid],
            )?,
            // No funding identity means there is no proof this splice has locked.
            _ => 0,
        };
        Ok(rows)
    }

    pub fn fail_latest_pending_splice(&self) -> SqliteResult<usize> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE payments SET status = 'failed'
             WHERE id = (SELECT id FROM payments WHERE payment_type IN ('splice_in','splice_out') AND status = 'pending' ORDER BY id DESC LIMIT 1)",
            [],
        )?;
        Ok(rows)
    }

    /// Whether the splice with this funding txid was already stable-reconciled.
    pub fn is_splice_stable_reconciled(&self, txid: &str) -> SqliteResult<bool> {
        let conn = self.conn.lock().unwrap();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM payments
             WHERE payment_type IN ('splice_in','splice_out') AND txid = ?1 AND stable_reconciled = 1",
            params![txid],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    /// Return the recorded splice direction ("in" or "out") for a funding transaction.
    pub fn get_splice_direction(&self, txid: &str) -> SqliteResult<Option<String>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT CASE payment_type
                        WHEN 'splice_in' THEN 'in'
                        WHEN 'splice_out' THEN 'out'
                    END
             FROM payments
             WHERE txid = ?1 AND payment_type IN ('splice_in','splice_out')
             ORDER BY id DESC LIMIT 1",
            params![txid],
            |row| row.get(0),
        )
        .optional()
    }

    /// Atomically persist splice allocation state and its durable idempotency marker.
    /// This may run before channel lock, so payment completion is recorded separately.
    /// Returns false when this funding transaction was already reconciled.
    pub fn persist_splice_reconciliation(
        &self,
        txid: &str,
        channel_id: &str,
        user_channel_id: &str,
        expected_usd: f64,
        backing_sats: u64,
        native_sats: u64,
        note: Option<&str>,
    ) -> SqliteResult<bool> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let mut mirror = None;
        let result: SqliteResult<bool> = (|| {
            let before: Option<(f64, i64, i64, String)> = conn
                .query_row(
                    "SELECT expected_usd, stable_sats, native_sats, channel_id
                     FROM channels WHERE user_channel_id = ?1",
                    params![user_channel_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?;
            let payment = conn
                .query_row(
                    "SELECT id, stable_reconciled FROM payments
                     WHERE txid = ?1 AND payment_type IN ('splice_in','splice_out')
                     ORDER BY id DESC LIMIT 1",
                    params![txid],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)? != 0)),
                )
                .optional()?
                .ok_or(rusqlite::Error::QueryReturnedNoRows)?;

            if payment.1 {
                return Ok(false);
            }

            let updated = conn.execute(
                "UPDATE channels SET channel_id = ?1, expected_usd = ?2, stable_sats = ?3,
                                     note = ?4, user_channel_id = ?5, native_sats = ?6,
                                     closed_at = NULL, updated_at = strftime('%s', 'now')
                 WHERE user_channel_id = ?5",
                params![
                    channel_id,
                    expected_usd,
                    backing_sats as i64,
                    note,
                    user_channel_id,
                    native_sats as i64,
                ],
            )?;
            if updated == 0 {
                return Err(rusqlite::Error::QueryReturnedNoRows);
            }

            conn.execute(
                "UPDATE payments SET stable_reconciled = 1 WHERE id = ?1",
                params![payment.0],
            )?;
            let draft = LedgerEventDraft {
                event_type: "SPLICE_RECONCILED".to_owned(),
                category: "channel".to_owned(),
                severity: "info".to_owned(),
                status: "completed".to_owned(),
                source: "ldk_event".to_owned(),
                completeness: LedgerCompleteness::Observed,
                occurred_at_ms: Utc::now().timestamp_millis(),
                dedup_key: Some(format!(
                    "ldk-event:splice-reconcile:{txid}:{user_channel_id}"
                )),
                before: before.map(|(expected, backing, native, _)| AccountingSnapshot {
                    expected_usd: Some(expected),
                    backing_sats: u64::try_from(backing).ok(),
                    native_sats: u64::try_from(native).ok(),
                    live_receiver_sats: u64::try_from(backing.saturating_add(native)).ok(),
                    ..Default::default()
                }),
                after: Some(AccountingSnapshot {
                    expected_usd: Some(expected_usd),
                    backing_sats: Some(backing_sats),
                    native_sats: Some(native_sats),
                    live_receiver_sats: Some(backing_sats.saturating_add(native_sats)),
                    ..Default::default()
                }),
                detail: serde_json::json!({
                    "txid": txid,
                    "channel_id": channel_id,
                    "user_channel_id": user_channel_id,
                    "new_expected_usd": expected_usd,
                    "new_backing_sats": backing_sats,
                    "new_native_sats": native_sats,
                    "live_receiver_sats": backing_sats.saturating_add(native_sats),
                }),
                refs: vec![
                    LedgerRef::new("transaction_id", txid),
                    LedgerRef::new("user_channel_id", user_channel_id),
                    LedgerRef::new("channel_id", channel_id),
                ],
            };
            let outcome = ledger::append_on_connection(&conn, &draft)?;
            if outcome.inserted {
                mirror = Some((draft, outcome.event_id));
            }
            Ok(true)
        })();

        let committed = finish_transaction(&conn, result);
        if committed.is_ok() {
            if let Some((draft, event_id)) = mirror {
                crate::audit::mirror_committed_ledger_event(&draft, event_id);
            }
        }
        committed
    }

    /// Update wallet confirmations. Only ChannelReady can complete a splice; even six
    /// confirmations alone do not establish that the counterparty has locked its funding.
    pub fn update_payment_confirmations(
        &self,
        txid: &str,
        confirmations: u32,
        status: &str,
    ) -> SqliteResult<usize> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE payments SET confirmations = ?1,
                status = CASE WHEN payment_type IN ('splice_in', 'splice_out') AND ?2 = 'completed'
                    THEN status ELSE ?2 END
             WHERE txid = ?3",
            params![confirmations as i32, status, txid],
        )?;
        Ok(rows)
    }

    /// Get recent payments
    pub fn get_recent_payments(&self, limit: usize) -> SqliteResult<Vec<PaymentRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, payment_id, payment_type, direction, amount_msat, amount_usd, btc_price, counterparty, status, created_at, fee_msat, txid, address, confirmations
             FROM payments
             WHERE NOT (payment_type = 'lightning' AND amount_msat < 1000)
             ORDER BY id DESC
             LIMIT ?1"
        )?;

        let rows = stmt.query_map(params![limit as i64], |row| {
            Ok(PaymentRecord {
                id: row.get(0)?,
                payment_id: row.get(1)?,
                payment_type: row.get(2)?,
                direction: row.get(3)?,
                amount_msat: row.get::<_, i64>(4)? as u64,
                amount_usd: row.get(5)?,
                btc_price: row.get(6)?,
                counterparty: row.get(7)?,
                status: row.get(8)?,
                created_at: row.get(9)?,
                fee_msat: row.get::<_, i64>(10).unwrap_or(0) as u64,
                txid: row.get(11)?,
                address: row.get(12)?,
                confirmations: row.get::<_, i32>(13).unwrap_or(0) as u32,
            })
        })?;

        rows.collect()
    }

    // =========================================================================
    // On-chain Transaction Operations
    // =========================================================================

    /// Record an on-chain transaction
    pub fn record_onchain_tx(
        &self,
        txid: &str,
        direction: &str,
        amount_sats: u64,
        address: Option<&str>,
        btc_price: Option<f64>,
        status: &str,
    ) -> SqliteResult<i64> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO onchain_txs (txid, direction, amount_sats, address, btc_price, status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![txid, direction, amount_sats, address, btc_price, status],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// Update on-chain transaction status and confirmations
    pub fn update_onchain_tx_status(
        &self,
        txid: &str,
        status: &str,
        confirmations: u32,
    ) -> SqliteResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE onchain_txs SET status = ?1, confirmations = ?2 WHERE txid = ?3",
            params![status, confirmations, txid],
        )?;
        Ok(())
    }

    /// Get recent on-chain transactions
    pub fn get_recent_onchain_txs(&self, limit: usize) -> SqliteResult<Vec<OnchainTxRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, txid, direction, amount_sats, address, btc_price, status, confirmations, created_at
             FROM onchain_txs
             ORDER BY created_at DESC
             LIMIT ?1"
        )?;

        let rows = stmt.query_map(params![limit as i64], |row| {
            Ok(OnchainTxRecord {
                id: row.get(0)?,
                txid: row.get(1)?,
                direction: row.get(2)?,
                amount_sats: row.get(3)?,
                address: row.get(4)?,
                btc_price: row.get(5)?,
                status: row.get(6)?,
                confirmations: row.get(7)?,
                created_at: row.get(8)?,
            })
        })?;

        rows.collect()
    }

    /// Record a settlement keysend by payment_id + kind ("stability"/"sync"). INSERT OR IGNORE so a duplicate id is a no-op.
    pub fn record_settlement(&self, payment_id: &str, kind: &str) -> SqliteResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO settlement_payments (payment_id, kind)
             VALUES (?1, ?2)",
            params![payment_id, kind],
        )?;
        Ok(())
    }

    /// Like `record_settlement` but also records the `user_channel_id` for outcome-event keying.
    pub fn record_settlement_with_channel(
        &self,
        payment_id: &str,
        kind: &str,
        user_channel_id: &str,
    ) -> SqliteResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO settlement_payments (payment_id, kind, user_channel_id)
             VALUES (?1, ?2, ?3)",
            params![payment_id, kind, user_channel_id],
        )?;
        Ok(())
    }

    /// Track an accepted ordinary SYNC send until its terminal delivery outcome is known.
    pub fn record_sync_payment(
        &self,
        payment_id: &str,
        user_channel_id: &str,
        sync_version: u64,
    ) -> SqliteResult<()> {
        if payment_id.is_empty() || user_channel_id.is_empty()
            || sync_version == 0 || sync_version > i64::MAX as u64
        {
            return Err(rusqlite::Error::InvalidParameterName(
                "invalid SYNC attempt".into(),
            ));
        }
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO settlement_payments (payment_id, kind, user_channel_id, sync_version)
             VALUES (?1, 'sync', ?2, ?3)",
            params![payment_id, user_channel_id, sync_version as i64],
        )?;
        Ok(())
    }

    /// Record a SYNC that LDK refused before creating a payment as a failed attempt, so retries back off and cap.
    pub fn record_refused_sync_attempt(&self, user_channel_id: &str, sync_version: u64) -> SqliteResult<()> {
        if user_channel_id.is_empty() || sync_version == 0 || sync_version > i64::MAX as u64 {
            return Err(rusqlite::Error::InvalidParameterName("invalid SYNC attempt".into()));
        }
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO settlement_payments (payment_id, kind, user_channel_id, sync_version, outcome)
             VALUES (?1, 'sync', ?2, ?3, 'failed')",
            params![format!("refused:{user_channel_id}:{sync_version}"), user_channel_id, sync_version as i64],
        )?;
        Ok(())
    }

    /// A failed ordinary SYNC remains a durable retry obligation. Other protocol payments and
    /// already consumed outcomes are untouched; successful delivery cannot be downgraded.
    pub fn mark_sync_payment_failed(&self, payment_id: &str) -> SqliteResult<bool> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute(
            "UPDATE settlement_payments SET outcome = 'failed'
             WHERE payment_id = ?1 AND kind = 'sync' AND outcome = 'pending'",
            params![payment_id],
        )? == 1)
    }

    /// Accepted ordinary SYNC attempts still awaiting a terminal outcome, with their unix
    /// `recorded_at` so a long-stuck attempt can be aged out.
    pub fn list_pending_sync_payments(&self) -> SqliteResult<Vec<(String, i64)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT payment_id, recorded_at FROM settlement_payments
             WHERE kind = 'sync' AND outcome = 'pending'",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect()
    }

    /// Ordinary SYNC attempts since the last delivered one, and the newest attempt's unix
    /// `recorded_at`, so retries can back off and stop instead of repeating every tick.
    pub fn sync_retry_attempts(&self, user_channel_id: &str) -> SqliteResult<(u64, i64)> {
        let conn = self.conn.lock().unwrap();
        let (attempts, last_attempt_at): (i64, i64) = conn.query_row(
            "SELECT COUNT(*), COALESCE(MAX(recorded_at), 0) FROM settlement_payments
             WHERE kind = 'sync' AND user_channel_id = ?1
               AND COALESCE(sync_version, 0) > COALESCE((
                 SELECT MAX(COALESCE(sync_version, 0)) FROM settlement_payments
                 WHERE kind = 'sync' AND user_channel_id = ?1 AND outcome = 'succeeded'), -1)",
            params![user_channel_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        Ok((attempts.max(0) as u64, last_attempt_at))
    }

    /// Only the newest ordinary SYNC attempt can require a retry. A newer pending or delivered
    /// correction supersedes older failures. Pre-migration sends are superseded by any versioned
    /// attempt; startup reconciliation sends a fresh version after an upgrade or restart.
    pub fn list_failed_sync_channels(&self) -> SqliteResult<Vec<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT DISTINCT s.user_channel_id FROM settlement_payments s
             JOIN channels c ON c.user_channel_id = s.user_channel_id AND c.closed_at IS NULL
             WHERE s.kind = 'sync' AND s.outcome = 'failed'
               AND NOT EXISTS (
                 SELECT 1 FROM settlement_payments newer
                 WHERE newer.kind = 'sync' AND newer.user_channel_id = s.user_channel_id
                   AND COALESCE(newer.sync_version, 0) > COALESCE(s.sync_version, 0)
               )",
        )?;
        let rows = stmt.query_map([], |row| row.get(0))?;
        rows.collect()
    }

    /// Durably register signed stability metadata before changing channel accounting.
    /// Replays must match the original payment and complete signed envelope exactly.
    #[allow(clippy::too_many_arguments)]
    pub fn register_inbound_stability_settlement(
        &self,
        settlement_id: &str,
        payment_id: &str,
        channel_id: &str,
        amount_msat: u64,
        direction: &str,
        envelope: &str,
    ) -> SqliteResult<InboundStabilityRegistration> {
        if settlement_id.is_empty()
            || payment_id.is_empty()
            || channel_id.is_empty()
            || direction.is_empty()
            || envelope.is_empty()
            || amount_msat == 0
            || amount_msat > i64::MAX as u64
        {
            return Err(rusqlite::Error::InvalidParameterName(
                "invalid inbound stability settlement".to_string(),
            ));
        }
        let conn = self.conn.lock().unwrap();
        // Terminal rows are replay tombstones only until their signed authorization is guaranteed
        // to be expired. Prune them opportunistically so paid one-sat garbage cannot grow the
        // inbox forever, while pending work remains durable.
        let terminal_retention_secs = crate::constants::STABILITY_PAYMENT_AUTH_TTL_SECS
            .saturating_add(crate::constants::STABILITY_PAYMENT_CLOCK_SKEW_SECS);
        conn.execute(
            "DELETE FROM inbound_stability_settlements
             WHERE state IN ('applied', 'invalid')
               AND updated_at < strftime('%s', 'now') - ?1",
            params![i64::try_from(terminal_retention_secs).unwrap_or(i64::MAX)],
        )?;
        let inserted = conn.execute(
            "INSERT OR IGNORE INTO inbound_stability_settlements
                (settlement_id, payment_id, channel_id, amount_msat, direction, envelope)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                settlement_id,
                payment_id,
                channel_id,
                amount_msat as i64,
                direction,
                envelope,
            ],
        )?;
        let existing: (String, String, i64, String, String, String) = conn.query_row(
            "SELECT payment_id, channel_id, amount_msat, direction, envelope, state
             FROM inbound_stability_settlements WHERE settlement_id = ?1",
            params![settlement_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )?;
        if existing.0 != payment_id
            || existing.1 != channel_id
            || existing.2 != amount_msat as i64
            || existing.3 != direction
            || existing.4 != envelope
        {
            return Err(rusqlite::Error::InvalidParameterName(
                "conflicting inbound stability settlement replay".to_string(),
            ));
        }
        if inserted == 1 {
            return Ok(InboundStabilityRegistration::New);
        }
        match existing.5.as_str() {
            "pending" => Ok(InboundStabilityRegistration::Pending),
            "applied" => Ok(InboundStabilityRegistration::Applied),
            "invalid" => Ok(InboundStabilityRegistration::Invalid),
            _ => Err(rusqlite::Error::InvalidQuery),
        }
    }

    pub fn finish_inbound_stability_settlement(
        &self,
        settlement_id: &str,
        state: &str,
        reason: Option<&str>,
    ) -> SqliteResult<()> {
        if !matches!(state, "applied" | "invalid") {
            return Err(rusqlite::Error::InvalidParameterName(
                "invalid inbound stability settlement state".to_string(),
            ));
        }
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE inbound_stability_settlements
             SET state = ?2, reason = ?3, updated_at = strftime('%s', 'now')
             WHERE settlement_id = ?1 AND state = 'pending'",
            params![settlement_id, state, reason],
        )?;
        Ok(())
    }

    #[doc(hidden)]
    pub fn inbound_stability_settlement_state(
        &self,
        settlement_id: &str,
    ) -> SqliteResult<Option<String>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT state FROM inbound_stability_settlements WHERE settlement_id = ?1",
            params![settlement_id],
            |row| row.get(0),
        )
        .optional()
    }

    pub fn inbound_stability_settlement_received_at(
        &self,
        settlement_id: &str,
    ) -> SqliteResult<Option<u64>> {
        let conn = self.conn.lock().unwrap();
        let created_at: Option<i64> = conn
            .query_row(
                "SELECT created_at FROM inbound_stability_settlements
                 WHERE settlement_id = ?1",
                params![settlement_id],
                |row| row.get(0),
            )
            .optional()?;
        created_at
            .map(|value| {
                u64::try_from(value).map_err(|_| {
                    rusqlite::Error::IntegralValueOutOfRange(0, value)
                })
            })
            .transpose()
    }

    /// Lowercased channel ids of pending inbound stability settlements registered at or after `since` (unix seconds).
    pub fn channels_with_inbound_stability_settlements_since(&self, since: i64) -> SqliteResult<HashSet<String>> {
        let conn = self.conn.lock().unwrap();
        let mut statement = conn.prepare(
            "SELECT DISTINCT lower(channel_id) FROM inbound_stability_settlements WHERE state = 'pending' AND created_at >= ?1",
        )?;
        let rows = statement.query_map(params![since], |row| row.get::<_, String>(0))?;
        rows.map(|row| row.map(|channel_id| channel_id.to_ascii_lowercase())).collect()
    }

    pub fn pending_inbound_stability_settlements(
        &self,
        limit: usize,
    ) -> SqliteResult<Vec<PendingInboundStabilitySettlement>> {
        let limit = i64::try_from(limit.max(1)).unwrap_or(i64::MAX);
        let conn = self.conn.lock().unwrap();
        let mut statement = conn.prepare(
            "SELECT settlement_id, payment_id, amount_msat, envelope, channel_id
             FROM inbound_stability_settlements
             WHERE state = 'pending'
             ORDER BY created_at ASC, settlement_id ASC
             LIMIT ?1",
        )?;
        let settlements = statement
            .query_map(params![limit], |row| {
                let amount_msat: i64 = row.get(2)?;
                let amount_msat = u64::try_from(amount_msat).map_err(|_| {
                    rusqlite::Error::IntegralValueOutOfRange(2, amount_msat)
                })?;
                Ok(PendingInboundStabilitySettlement {
                    settlement_id: row.get(0)?,
                    payment_id: row.get(1)?,
                    channel_id: row.get(4)?,
                    amount_msat,
                    envelope: row.get(3)?,
                })
            })?
            .collect();
        settlements
    }

    /// Record a stability top-up as on the way without changing the channel's books. Returns false if the payment id was already present.
    #[allow(clippy::too_many_arguments)]
    pub fn record_stability_top_up_in_flight(
        &self,
        payment_id: &str,
        user_channel_id: &str,
        channel_id: &str,
        top_up_sats: u64,
        expected_usd: f64,
        backing_sats: u64,
        native_sats: u64,
        amount_msat: u64,
        direction: &str,
        counterparty: &str,
    ) -> SqliteResult<bool> {
        if top_up_sats == 0 || top_up_sats > i64::MAX as u64 {
            return Ok(false);
        }
        let conn = self.conn.lock().unwrap();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let mut mirror = None;
        let result = (|| {
            let inserted = conn.execute(
                "INSERT OR IGNORE INTO settlement_payments (payment_id, kind, user_channel_id, top_up_sats)
                 VALUES (?1, 'stability', ?2, ?3)",
                params![payment_id, user_channel_id, top_up_sats as i64],
            )?;
            if inserted != 1 {
                return Ok(false);
            }
            let books = AccountingSnapshot {
                expected_usd: Some(expected_usd),
                backing_sats: Some(backing_sats),
                native_sats: Some(native_sats),
                live_receiver_sats: Some(backing_sats.saturating_add(native_sats)),
                amount_msat: Some(amount_msat),
                ..Default::default()
            };
            let draft = LedgerEventDraft {
                event_type: "STABILITY_PAYMENT_SENT".to_owned(),
                category: "stability".to_owned(),
                severity: "info".to_owned(),
                status: "pending".to_owned(),
                source: "lsp".to_owned(),
                completeness: LedgerCompleteness::Observed,
                occurred_at_ms: Utc::now().timestamp_millis(),
                dedup_key: Some(format!("lsp:stability-payment-sent:{payment_id}")),
                before: Some(books.clone()),
                after: Some(books),
                detail: serde_json::json!({
                    "payment_id": payment_id,
                    "channel_id": channel_id,
                    "user_channel_id": user_channel_id,
                    "counterparty_node_id": counterparty,
                    "direction": direction,
                    "amount_msat": amount_msat,
                    "expected_usd": expected_usd,
                    "top_up_sats": top_up_sats,
                    "backing_sats": backing_sats,
                    "native_sats": native_sats,
                    "status": "pending",
                }),
                refs: vec![
                    LedgerRef::new("payment_id", payment_id),
                    LedgerRef::new("channel_id", channel_id),
                    LedgerRef::new("user_channel_id", user_channel_id),
                    LedgerRef::new("node_id", counterparty),
                ],
            };
            let outcome = ledger::append_on_connection(&conn, &draft)?;
            if outcome.inserted {
                mirror = Some((draft, outcome.event_id));
            }
            Ok(true)
        })();
        let committed = finish_transaction(&conn, result);
        if committed.is_ok() {
            if let Some((draft, event_id)) = mirror {
                crate::audit::mirror_committed_ledger_event(&draft, event_id);
            }
        }
        committed
    }

    /// Stability top-ups recorded and not yet known to be claimed or failed, oldest first.
    pub fn stability_top_ups_in_flight(&self) -> SqliteResult<Vec<StabilityTopUp>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT payment_id, user_channel_id, top_up_sats, recorded_at, COALESCE(top_up_offset_sats, 0) FROM settlement_payments
             WHERE kind = 'stability' AND outcome = 'pending' AND top_up_sats IS NOT NULL
             ORDER BY recorded_at ASC, payment_id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            let sats: i64 = row.get(2)?;
            let offset: i64 = row.get(4)?;
            Ok(StabilityTopUp {
                payment_id: row.get(0)?,
                user_channel_id: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                top_up_sats: u64::try_from(sats).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(2, sats))?,
                offset_sats: u64::try_from(offset).unwrap_or(0),
                recorded_at: row.get(3)?,
            })
        })?;
        rows.collect()
    }

    /// Key a top-up still on the way by the id the node gave its payment, so the node's outcome events find it. False if no such top-up is on the way.
    pub fn rekey_stability_top_up(&self, recorded_id: &str, node_payment_id: &str) -> SqliteResult<bool> {
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute(
            "UPDATE settlement_payments SET payment_id = ?2
             WHERE payment_id = ?1 AND kind = 'stability' AND outcome = 'pending' AND top_up_sats IS NOT NULL",
            params![recorded_id, node_payment_id],
        )?;
        Ok(changed == 1)
    }

    /// Top-ups an older daemon booked when it sent them and whose outcome is still not recorded, as (payment id, channel, unix seconds recorded).
    pub fn legacy_stability_payments_pending(&self) -> SqliteResult<Vec<(String, String, i64)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT payment_id, user_channel_id, recorded_at FROM settlement_payments
             WHERE kind = 'stability' AND outcome = 'pending' AND top_up_sats IS NULL
               AND backing_sats_after IS NOT NULL AND user_channel_id IS NOT NULL
             ORDER BY recorded_at ASC, payment_id ASC",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        rows.collect()
    }

    /// Channels with a stability payment from the LSP whose outcome is not known yet, whichever way it was booked.
    pub fn channels_with_pending_stability_payment(&self) -> SqliteResult<Vec<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT DISTINCT user_channel_id FROM settlement_payments
             WHERE kind = 'stability' AND outcome = 'pending' AND user_channel_id IS NOT NULL
               AND (top_up_sats IS NOT NULL OR backing_sats_after IS NOT NULL)",
        )?;
        let rows = stmt.query_map([], |row| row.get(0))?;
        rows.collect()
    }

    /// Mark a top-up claimed and add its sats to the channel's backing in one transaction. The transition to succeeded makes it apply once; None means there was nothing to claim. One an operator released as not arrived is still booked, since its sats did reach the user. Open books keep it whole in the same transaction, for a books pass to book once a listing shows its peer with this one channel.
    pub fn claim_stability_top_up(
        &self,
        payment_id: &str,
        amount_msat: Option<u64>,
        fee_paid_msat: Option<u64>,
    ) -> SqliteResult<Option<StabilityTopUpClaim>> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some((user_channel_id, top_up_sats, sent_at, after_release, offset_sats)) = pending_top_up(&tx, payment_id, true)? else {
            return Ok(None);
        };
        // What the wallet already paid back of it never stayed in the channel, so only the rest is backing.
        let booked_sats = top_up_sats.saturating_sub(offset_sats).max(0);
        let Some(before) = channel_books(&tx, &user_channel_id)? else {
            // Settling it without its books would let the next tick pay the same need again.
            return Ok(Some(StabilityTopUpClaim { user_channel_id, top_up_sats: top_up_sats as u64, booked_sats: booked_sats as u64, backing_sats_after: None, sent_at, after_release }));
        };
        if tx.execute(
            "UPDATE settlement_payments SET outcome = 'succeeded'
             WHERE payment_id = ?1 AND outcome IN ('pending', 'released') AND top_up_sats IS NOT NULL",
            params![payment_id],
        )? != 1
        {
            return Ok(None);
        }
        tx.execute(
            "UPDATE channels SET stable_sats = stable_sats + ?1, updated_at = strftime('%s', 'now')
             WHERE user_channel_id = ?2",
            params![booked_sats, before.0],
        )?;
        let before = Some(before);
        let after = channel_books(&tx, &user_channel_id)?;
        let mut refs = vec![
            LedgerRef::new("payment_id", payment_id),
            LedgerRef::new("user_channel_id", &user_channel_id),
        ];
        if let Some((_, channel_id, ..)) = after.as_ref() {
            refs.push(LedgerRef::new("channel_id", channel_id));
        }
        let draft = LedgerEventDraft {
            event_type: "STABILITY_PAYMENT_SETTLED".to_owned(),
            category: "stability".to_owned(),
            severity: "info".to_owned(),
            status: "completed".to_owned(),
            source: "lsp".to_owned(),
            completeness: LedgerCompleteness::Observed,
            occurred_at_ms: Utc::now().timestamp_millis(),
            dedup_key: Some(format!("lsp:stability_payment_settled:{payment_id}")),
            before: before.as_ref().map(books_snapshot),
            after: after.as_ref().map(|row| AccountingSnapshot { amount_msat, fee_msat: fee_paid_msat, ..books_snapshot(row) }),
            detail: serde_json::json!({
                "payment_id": payment_id,
                "user_channel_id": user_channel_id,
                "channel_id": after.as_ref().map(|row| row.1.as_str()),
                "settlement_kind": "stability",
                "amount_msat": amount_msat,
                "fee_paid_msat": fee_paid_msat,
                "top_up_sats": top_up_sats,
                "booked_sats": booked_sats,
                "direction": "outbound",
                "status": "completed",
            }),
            refs,
        };
        let ledger_outcome = ledger::append_on_connection(&tx, &draft)?;
        // The user's side gets the whole top-up; a pay-back of part of it is booked as its own payment.
        let change = user_channel_id_value(&user_channel_id).map(|uid| BookChange {
            user_channel_id: uid,
            delta_msat: top_up_sats.saturating_mul(1000),
            reason: BookReason::TopUpClaimed,
            evidence: payment_id.to_owned(),
            cursor: None,
            channel_value_sats: None,
            detail: serde_json::json!({ "top_up_sats": top_up_sats, "amount_msat": amount_msat }),
            // The send names no channel and the claim waits on no listing, so open books keep it whole.
            peer_channels: None,
        });
        let books = match &change {
            Some(change) => booked_balance::best_effort_books(&tx, |conn| booked_balance::book_and_capture(conn, change, Utc::now().timestamp_millis()))?,
            None => Ok((BookOutcome::NotAnchored, None)),
        };
        tx.commit()?;
        if ledger_outcome.inserted {
            crate::audit::mirror_committed_ledger_event(&draft, ledger_outcome.event_id);
        }
        // A top-up kept for a books pass waits there with nothing to report; only a books write that failed is logged.
        let books_failed = match books {
            Ok((_, entry)) => {
                booked_balance::mirror(entry);
                None
            }
            Err(error) => Some(error),
        };
        // The books' own record of a skipped booking is logged without the lock, as it may write to this database.
        drop(conn);
        if let Some(error) = books_failed {
            booked_balance::log_skipped_books("book_claimed_top_up", &user_channel_id, &error);
        }
        Ok(Some(StabilityTopUpClaim {
            user_channel_id,
            top_up_sats: top_up_sats as u64,
            booked_sats: booked_sats as u64,
            backing_sats_after: after.and_then(|row| u64::try_from(row.3).ok()),
            sent_at,
            after_release,
        }))
    }

    /// Mark a top-up released by an operator as not arrived, with `record` as the ledger entry of that decision in the same transaction. It never reached the books, so nothing else changes, and it no longer holds its channel; returns its channel, or None if nothing was pending.
    pub fn release_stability_top_up(&self, payment_id: &str, record: &serde_json::Value) -> SqliteResult<Option<String>> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some((user_channel_id, ..)) = pending_top_up(&tx, payment_id, false)? else {
            return Ok(None);
        };
        if tx.execute(
            "UPDATE settlement_payments SET outcome = 'released'
             WHERE payment_id = ?1 AND outcome = 'pending' AND top_up_sats IS NOT NULL",
            params![payment_id],
        )? != 1
        {
            return Ok(None);
        }
        let draft = LedgerEventDraft::from_audit_event("STABILITY_TOP_UP_RELEASED", record.clone());
        let ledger_outcome = ledger::append_on_connection(&tx, &draft)?;
        tx.commit()?;
        if ledger_outcome.inserted {
            crate::audit::mirror_committed_ledger_event(&draft, ledger_outcome.event_id);
        }
        Ok(Some(user_channel_id))
    }

    /// Take sats the wallet paid back, and backing could not take, off the pending top-up they came from; see `offset_pending_top_up`.
    pub fn offset_stability_top_up_on_the_way(&self, user_channel_id: &str, sats: u64) -> SqliteResult<u64> {
        let conn = self.conn.lock().unwrap();
        offset_pending_top_up(&conn, user_channel_id, sats)
    }

    /// The channel and sats of a top-up already booked as claimed, if this payment is one.
    pub fn booked_stability_top_up(&self, payment_id: &str) -> SqliteResult<Option<(String, u64)>> {
        let conn = self.conn.lock().unwrap();
        let row: Option<(Option<String>, i64)> = conn
            .query_row(
                "SELECT user_channel_id, top_up_sats FROM settlement_payments
                 WHERE payment_id = ?1 AND kind = 'stability' AND outcome = 'succeeded' AND top_up_sats IS NOT NULL",
                params![payment_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        Ok(row.and_then(|(user_channel_id, sats)| Some((user_channel_id?, u64::try_from(sats).ok()?))))
    }

    /// Mark a top-up failed. It never reached the books, so nothing else changes; returns its channel, or None if nothing was pending.
    pub fn fail_stability_top_up(&self, payment_id: &str) -> SqliteResult<Option<String>> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some((user_channel_id, top_up_sats, ..)) = pending_top_up(&tx, payment_id, false)? else {
            return Ok(None);
        };
        if tx.execute(
            "UPDATE settlement_payments SET outcome = 'failed'
             WHERE payment_id = ?1 AND outcome = 'pending' AND top_up_sats IS NOT NULL",
            params![payment_id],
        )? != 1
        {
            return Ok(None);
        }
        let books = channel_books(&tx, &user_channel_id)?;
        let mut refs = vec![
            LedgerRef::new("payment_id", payment_id),
            LedgerRef::new("user_channel_id", &user_channel_id),
        ];
        if let Some((_, channel_id, ..)) = books.as_ref() {
            refs.push(LedgerRef::new("channel_id", channel_id));
        }
        let draft = LedgerEventDraft {
            event_type: "STABILITY_PAYMENT_FAILED".to_owned(),
            category: "stability".to_owned(),
            severity: "error".to_owned(),
            status: "failed".to_owned(),
            source: "lsp".to_owned(),
            completeness: LedgerCompleteness::Observed,
            occurred_at_ms: Utc::now().timestamp_millis(),
            dedup_key: Some(format!("lsp:stability-payment-failure:{payment_id}")),
            before: books.as_ref().map(books_snapshot),
            after: books.as_ref().map(books_snapshot),
            detail: serde_json::json!({
                "payment_id": payment_id,
                "user_channel_id": user_channel_id,
                "top_up_sats": top_up_sats,
                "direction": "lsp_to_user",
                "status": "failed",
            }),
            refs,
        };
        let ledger_outcome = ledger::append_on_connection(&tx, &draft)?;
        tx.commit()?;
        if ledger_outcome.inserted {
            crate::audit::mirror_committed_ledger_event(&draft, ledger_outcome.event_id);
        }
        Ok(Some(user_channel_id))
    }

    /// How older daemons recorded a top-up: backing moves at send time and the row keeps the transition for a rollback. Kept so rows already in flight at an upgrade, and tests of them, still work.
    #[allow(clippy::too_many_arguments)]
    pub fn record_stability_settlement_with_rollback(
        &self,
        payment_id: &str,
        user_channel_id: &str,
        channel_id: &str,
        backing_sats_before: u64,
        backing_sats_after: u64,
        native_sats_before: u64,
        expected_usd: f64,
        last_stability_payment_before: i64,
        amount_msat: u64,
        direction: &str,
        counterparty: &str,
        note: Option<&str>,
    ) -> SqliteResult<bool> {
        if backing_sats_before > i64::MAX as u64
            || backing_sats_after > i64::MAX as u64
            || native_sats_before > i64::MAX as u64
            || !expected_usd.is_finite()
            || expected_usd < 0.0
        {
            return Ok(false);
        }
        let conn = self.conn.lock().unwrap();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let mut mirror = None;
        let result = (|| {
            let before: Option<(String, f64, i64, i64)> = conn
                .query_row(
                    "SELECT channel_id, expected_usd, stable_sats, native_sats
                     FROM channels WHERE user_channel_id = ?1",
                    params![user_channel_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?;
            let inserted = conn.execute(
                "INSERT OR IGNORE INTO settlement_payments
                    (payment_id, kind, user_channel_id, backing_sats_before,
                     backing_sats_after, native_sats_before, expected_usd,
                     last_stability_payment_before)
                 VALUES (?1, 'stability', ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    payment_id,
                    user_channel_id,
                    backing_sats_before as i64,
                    backing_sats_after as i64,
                    native_sats_before as i64,
                    expected_usd,
                    last_stability_payment_before,
                ],
            )?;
            if inserted != 1 {
                return Ok(false);
            }

            let updated = conn.execute(
                "UPDATE channels SET channel_id = ?1, expected_usd = ?2, stable_sats = ?3,
                                     native_sats = ?4, note = ?5, closed_at = NULL,
                                     updated_at = strftime('%s', 'now')
                 WHERE user_channel_id = ?6",
                params![
                    channel_id,
                    expected_usd,
                    backing_sats_after as i64,
                    native_sats_before as i64,
                    note,
                    user_channel_id,
                ],
            )?;
            if updated == 0 {
                conn.execute(
                    "INSERT INTO channels
                        (channel_id, user_channel_id, expected_usd, stable_sats, native_sats, note)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT(channel_id) DO UPDATE SET
                        user_channel_id = ?2, expected_usd = ?3, stable_sats = ?4,
                        native_sats = ?5, note = ?6, closed_at = NULL,
                        updated_at = strftime('%s', 'now')",
                    params![
                        channel_id,
                        user_channel_id,
                        expected_usd,
                        backing_sats_after as i64,
                        native_sats_before as i64,
                        note,
                    ],
                )?;
            }

            let before_snapshot = before
                .as_ref()
                .map(|(_, expected, backing, native)| AccountingSnapshot {
                    expected_usd: Some(*expected),
                    backing_sats: u64::try_from(*backing).ok(),
                    native_sats: u64::try_from(*native).ok(),
                    live_receiver_sats: u64::try_from(backing.saturating_add(*native)).ok(),
                    amount_msat: Some(amount_msat),
                    ..Default::default()
                })
                .unwrap_or_else(|| AccountingSnapshot {
                    expected_usd: Some(expected_usd),
                    backing_sats: Some(backing_sats_before),
                    native_sats: Some(native_sats_before),
                    live_receiver_sats: Some(backing_sats_before.saturating_add(native_sats_before)),
                    amount_msat: Some(amount_msat),
                    ..Default::default()
                });
            let after_snapshot = AccountingSnapshot {
                expected_usd: Some(expected_usd),
                backing_sats: Some(backing_sats_after),
                native_sats: Some(native_sats_before),
                live_receiver_sats: Some(backing_sats_after.saturating_add(native_sats_before)),
                amount_msat: Some(amount_msat),
                ..Default::default()
            };
            let draft = LedgerEventDraft {
                event_type: "STABILITY_PAYMENT_SENT".to_owned(),
                category: "stability".to_owned(),
                severity: "info".to_owned(),
                status: "pending".to_owned(),
                source: "lsp".to_owned(),
                completeness: LedgerCompleteness::Observed,
                occurred_at_ms: Utc::now().timestamp_millis(),
                dedup_key: Some(format!("lsp:stability-payment-sent:{payment_id}")),
                before: Some(before_snapshot),
                after: Some(after_snapshot),
                detail: serde_json::json!({
                    "payment_id": payment_id,
                    "channel_id": channel_id,
                    "user_channel_id": user_channel_id,
                    "counterparty_node_id": counterparty,
                    "direction": direction,
                    "amount_msat": amount_msat,
                    "expected_usd": expected_usd,
                    "before_backing_sats": backing_sats_before,
                    "after_backing_sats": backing_sats_after,
                    "native_sats": native_sats_before,
                    "status": "pending",
                }),
                refs: vec![
                    LedgerRef::new("payment_id", payment_id),
                    LedgerRef::new("channel_id", channel_id),
                    LedgerRef::new("user_channel_id", user_channel_id),
                    LedgerRef::new("node_id", counterparty),
                ],
            };
            let outcome = ledger::append_on_connection(&conn, &draft)?;
            if outcome.inserted {
                mirror = Some((draft, outcome.event_id));
            }
            Ok(true)
        })();
        let committed = finish_transaction(&conn, result);
        if committed.is_ok() {
            if let Some((draft, event_id)) = mirror {
                crate::audit::mirror_committed_ledger_event(&draft, event_id);
            }
        }
        committed
    }

    /// Mark a settlement successful and append its terminal ledger event in the same transaction.
    /// Returns true when this call consumed the pending outcome.
    pub fn mark_settlement_succeeded(
        &self,
        payment_id: &str,
        amount_msat: Option<u64>,
        fee_paid_msat: Option<u64>,
        direction: Option<&str>,
    ) -> SqliteResult<bool> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let row: Option<(String, Option<String>, String)> = tx
            .query_row(
                "SELECT kind, user_channel_id, outcome FROM settlement_payments
                 WHERE payment_id = ?1 AND top_up_sats IS NULL",
                params![payment_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((kind, user_channel_id, outcome)) = row else {
            tx.commit()?;
            return Ok(false);
        };
        if outcome != "pending" {
            tx.commit()?;
            return Ok(false);
        }
        let updated = tx.execute(
            "UPDATE settlement_payments SET outcome = 'succeeded'
             WHERE payment_id = ?1 AND outcome = 'pending' AND top_up_sats IS NULL",
            params![payment_id],
        )?;
        if updated != 1 {
            tx.commit()?;
            return Ok(false);
        }

        let channel: Option<(String, f64, i64, i64)> = match user_channel_id.as_deref() {
            Some(user_channel_id) => tx
                .query_row(
                    "SELECT channel_id, expected_usd, stable_sats, native_sats
                     FROM channels WHERE user_channel_id = ?1",
                    params![user_channel_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?,
            None => None,
        };
        let after = channel.as_ref().map(|(_, expected_usd, backing, native)| {
            AccountingSnapshot {
                expected_usd: Some(*expected_usd),
                backing_sats: u64::try_from(*backing).ok(),
                native_sats: u64::try_from(*native).ok(),
                live_receiver_sats: u64::try_from(backing.saturating_add(*native)).ok(),
                amount_msat,
                fee_msat: fee_paid_msat,
                ..Default::default()
            }
        });
        let mut refs = vec![LedgerRef::new("payment_id", payment_id)];
        if let Some(user_channel_id) = user_channel_id.as_deref() {
            refs.push(LedgerRef::new("user_channel_id", user_channel_id));
        }
        if let Some((channel_id, ..)) = channel.as_ref() {
            refs.push(LedgerRef::new("channel_id", channel_id));
        }
        let event_type = if kind == "stability" {
            "STABILITY_PAYMENT_SETTLED"
        } else {
            "PAYMENT_SETTLED"
        };
        let category = if kind == "stability" {
            "stability"
        } else {
            "payment"
        };
        let draft = LedgerEventDraft {
            event_type: event_type.to_owned(),
            category: category.to_owned(),
            severity: "info".to_owned(),
            status: "completed".to_owned(),
            source: "lsp".to_owned(),
            completeness: LedgerCompleteness::Observed,
            occurred_at_ms: Utc::now().timestamp_millis(),
            dedup_key: Some(format!("lsp:{}:{payment_id}", event_type.to_ascii_lowercase())),
            before: None,
            after,
            detail: serde_json::json!({
                "payment_id": payment_id,
                "user_channel_id": user_channel_id,
                "channel_id": channel.as_ref().map(|row| row.0.as_str()),
                "settlement_kind": kind,
                "amount_msat": amount_msat,
                "fee_paid_msat": fee_paid_msat,
                "direction": direction,
                "status": "completed",
            }),
            refs,
        };
        let ledger_outcome = ledger::append_on_connection(&tx, &draft)?;
        tx.commit()?;
        if ledger_outcome.inserted {
            crate::audit::mirror_committed_ledger_event(&draft, ledger_outcome.event_id);
        }
        Ok(true)
    }

    /// Consume a failed outbound stability settlement and conditionally restore its allocation.
    /// The channel update compares the optimistic backing, native sats, and expected USD snapshot:
    /// if a newer trade, sync, or settlement changed the allocation, that newer state wins. The
    /// outcome is still consumed so a replay cannot accidentally roll back a future allocation.
    pub fn rollback_failed_stability_settlement(
        &self,
        payment_id: &str,
    ) -> SqliteResult<Option<StabilityRollback>> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let row = tx
            .query_row(
                "SELECT user_channel_id, backing_sats_before, backing_sats_after,
                        native_sats_before, expected_usd, last_stability_payment_before, outcome
                 FROM settlement_payments
                 WHERE payment_id = ?1 AND kind = 'stability'",
                params![payment_id],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<i64>>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                        row.get::<_, Option<i64>>(3)?,
                        row.get::<_, Option<f64>>(4)?,
                        row.get::<_, Option<i64>>(5)?,
                        row.get::<_, String>(6)?,
                    ))
                },
            )
            .optional()?;
        let Some((Some(user_channel_id), Some(before), Some(after), Some(native_before), Some(expected_usd), last_before, outcome)) = row else {
            return Ok(None);
        };
        if outcome != "pending"
            || before < 0
            || after < 0
            || native_before < 0
            || !expected_usd.is_finite()
            || expected_usd < 0.0
        {
            return Ok(None);
        }

        let channel_before: Option<(String, f64, i64, i64)> = tx
            .query_row(
                "SELECT channel_id, expected_usd, stable_sats, native_sats
                 FROM channels WHERE user_channel_id = ?1",
                params![user_channel_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;

        let consumed = tx.execute(
            "UPDATE settlement_payments SET outcome = 'failed'
             WHERE payment_id = ?1 AND outcome = 'pending'",
            params![payment_id],
        )?;
        if consumed != 1 {
            tx.commit()?;
            return Ok(None);
        }
        let applied = tx.execute(
            "UPDATE channels
             SET stable_sats = ?1, native_sats = ?2, updated_at = strftime('%s', 'now')
             WHERE user_channel_id = ?3 AND stable_sats = ?4
                   AND native_sats = ?2 AND expected_usd = ?5",
            params![before, native_before, user_channel_id, after, expected_usd],
        )? == 1;
        let channel_after: Option<(String, f64, i64, i64)> = tx
            .query_row(
                "SELECT channel_id, expected_usd, stable_sats, native_sats
                 FROM channels WHERE user_channel_id = ?1",
                params![user_channel_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let snapshot = |row: &(String, f64, i64, i64)| AccountingSnapshot {
            expected_usd: Some(row.1),
            backing_sats: u64::try_from(row.2).ok(),
            native_sats: u64::try_from(row.3).ok(),
            live_receiver_sats: u64::try_from(row.2.saturating_add(row.3)).ok(),
            ..Default::default()
        };
        let event_type = if applied {
            "STABILITY_PAYMENT_ROLLED_BACK"
        } else {
            "STABILITY_PAYMENT_ROLLBACK_SKIPPED"
        };
        let mut refs = vec![
            LedgerRef::new("payment_id", payment_id),
            LedgerRef::new("user_channel_id", &user_channel_id),
        ];
        if let Some((channel_id, ..)) = channel_after.as_ref().or(channel_before.as_ref()) {
            refs.push(LedgerRef::new("channel_id", channel_id));
        }
        let draft = LedgerEventDraft {
            event_type: event_type.to_owned(),
            category: "stability".to_owned(),
            severity: "error".to_owned(),
            status: "failed".to_owned(),
            source: "lsp".to_owned(),
            completeness: LedgerCompleteness::Observed,
            occurred_at_ms: Utc::now().timestamp_millis(),
            dedup_key: Some(format!("lsp:stability-payment-failure:{payment_id}")),
            before: channel_before.as_ref().map(snapshot),
            after: channel_after.as_ref().map(snapshot),
            detail: serde_json::json!({
                "payment_id": payment_id,
                "user_channel_id": user_channel_id,
                "backing_sats_before": before,
                "backing_sats_after": after,
                "restored_native_sats": native_before,
                "expected_usd": expected_usd,
                "database_restored": applied,
                "status": "failed",
            }),
            refs,
        };
        let ledger_outcome = ledger::append_on_connection(&tx, &draft)?;
        tx.commit()?;
        if ledger_outcome.inserted {
            crate::audit::mirror_committed_ledger_event(&draft, ledger_outcome.event_id);
        }

        Ok(Some(StabilityRollback {
            user_channel_id,
            backing_sats_before: before as u64,
            backing_sats_after: after as u64,
            native_sats_before: native_before as u64,
            expected_usd,
            last_stability_payment_before: last_before.unwrap_or(0),
            applied,
        }))
    }

    pub fn settlement_exists(&self, payment_id: &str) -> SqliteResult<bool> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM settlement_payments WHERE payment_id = ?1)",
            params![payment_id],
            |row| row.get(0),
        )
    }

    /// Pending protocol payments whose terminal LDK outcome still needs to be persisted. Top-ups booked on claim are listed by stability_top_ups_in_flight.
    pub fn list_pending_settlements(&self) -> SqliteResult<Vec<(String, String)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT payment_id, kind FROM settlement_payments
             WHERE outcome = 'pending' AND top_up_sats IS NULL ORDER BY recorded_at ASC, payment_id ASC",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect()
    }

    /// Return the stored `user_channel_id` for a payment_id, or None if absent/NULL/not found.
    pub fn get_settlement_channel(&self, payment_id: &str) -> SqliteResult<Option<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT user_channel_id FROM settlement_payments WHERE payment_id = ?1",
        )?;
        let mut rows = stmt.query(params![payment_id])?;
        if let Some(row) = rows.next()? {
            Ok(row.get::<_, Option<String>>(0)?)
        } else {
            Ok(None)
        }
    }

    /// What a top-up an older daemon booked when it sent it added to backing, in msat; None for any other payment.
    pub fn legacy_top_up_msat(&self, payment_id: &str) -> SqliteResult<Option<u64>> {
        let conn = self.conn.lock().unwrap();
        let row: Option<(Option<i64>, i64)> = conn
            .query_row(
                "SELECT backing_sats_before, backing_sats_after FROM settlement_payments
                 WHERE payment_id = ?1 AND kind = 'stability' AND top_up_sats IS NULL AND backing_sats_after IS NOT NULL",
                params![payment_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        Ok(row
            .and_then(|(before, after)| u64::try_from(after.saturating_sub(before?)).ok())
            .filter(|sats| *sats > 0)
            .map(|sats| sats.saturating_mul(1000)))
    }

    /// The channel of a SYNC, fee refund, trade response or send-time top-up the LSP sent to a user; a top-up booked on claim is left to its claim.
    pub fn lsp_payment_channel(&self, payment_id: &str) -> SqliteResult<Option<u128>> {
        let conn = self.conn.lock().unwrap();
        // Only a top-up sent the old way carries a backing transition; a pay-back the user sent never does. A refund's row names no channel, so its claim does.
        let settlement: Option<Option<String>> = conn
            .query_row(
                "SELECT user_channel_id FROM settlement_payments
                 WHERE payment_id = ?1 AND (kind = 'sync'
                    OR (kind = 'stability' AND top_up_sats IS NULL AND backing_sats_after IS NOT NULL))",
                params![payment_id],
                |row| row.get(0),
            )
            .optional()?;
        let mut user_channel_id = match settlement.flatten() {
            Some(user_channel_id) => Some(user_channel_id),
            None => conn.query_row(LSP_PAYMENT_RESPONSE_SQL, params![payment_id], |row| row.get(0)).optional()?,
        };
        if user_channel_id.is_none() {
            // A refund's claim holds its payment id from before the send and keeps the one it was sent with, so its outcome finds the channel there.
            user_channel_id = conn.query_row(LSP_PAYMENT_REFUND_SQL, params![payment_id], |row| row.get(0)).optional()?;
        }
        Ok(user_channel_id.as_deref().and_then(user_channel_id_value))
    }

    /// Channels with a payment from the LSP whose outcome is not known yet: a SYNC, a top-up sent the old way, a fee refund claimed or sent, or a trade response; rows from before `since` (unix seconds) do not count, so a refund whose failure is never marked stops counting then, and one whose row is marked failed or landed stops counting at once. A refund that lands after either leaves money above the books unexplained, which the check logs as a gap: it fails toward an alarm.
    pub fn channels_awaiting_lsp_payment(&self, since: i64) -> SqliteResult<HashSet<u128>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(LSP_PAYMENTS_AWAITED_SQL)?;
        let rows = stmt.query_map(params![since], |row| row.get::<_, String>(0))?;
        let mut channels = HashSet::new();
        for row in rows {
            channels.extend(user_channel_id_value(&row?));
        }
        Ok(channels)
    }

    /// The payments of money from the LSP that can still land on user channel `uid`'s side without the books, of any age: each fee refund claimed for it, and each top-up an older daemon sent it whose outcome is pending or succeeded, read as `lsp_money_payments_by_channel` reads them. SYNC messages and trade responses carry one msat and are left out.
    pub fn lsp_money_payments(&self, uid: u128, keyed_since_ms: i64, unknown_until: i64) -> SqliteResult<LspMoneyPayments> {
        Ok(self.lsp_money_payments_by_channel(keyed_since_ms, unknown_until)?.remove(&uid).unwrap_or_default())
    }

    /// Every channel's payments of money from the LSP in one read, each channel's oldest first, ties by payment id, and at most `LSP_MONEY_PAYMENTS_PER_CHANNEL` of them. A payment keyed before `keyed_since_ms` (unix ms) is left out, as is one with no key that cannot land without the books any more: a refund LDK was found final under, one claimed with no id at or before `unknown_until` (unix seconds), or a top-up whose outcome is in.
    pub fn lsp_money_payments_by_channel(&self, keyed_since_ms: i64, unknown_until: i64) -> SqliteResult<std::collections::HashMap<u128, LspMoneyPayments>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(LSP_MONEY_PAYMENTS_SQL)?;
        // One row past the limit tells a channel that has more.
        let rows = stmt.query_map(params![keyed_since_ms, unknown_until, LSP_MONEY_PAYMENTS_PER_CHANNEL as i64 + 1], |row| {
            Ok((
                row.get::<_, String>(0)?,
                LspMoneyPayment { payment_id: row.get(1)?, trade_payment_id: row.get(2)?, outcome: row.get(3)?, since: row.get(4)?, found_final: row.get(5)? },
            ))
        })?;
        let mut payments: std::collections::HashMap<u128, LspMoneyPayments> = std::collections::HashMap::new();
        for row in rows {
            let (user_channel_id, payment) = row?;
            // A row keyed in either notation of the id is the channel's.
            if let Some(uid) = user_channel_id_value(&user_channel_id) {
                // A row in another notation comes unsifted and uncapped, so a channel's old settled rows can't fill its limit for good.
                if user_channel_id != uid.to_string() && !booked_balance::lsp_money_payment_read(&conn, uid, &payment, keyed_since_ms)? {
                    continue;
                }
                let channel = payments.entry(uid).or_default();
                if channel.payments.len() < LSP_MONEY_PAYMENTS_PER_CHANNEL {
                    channel.payments.push(payment);
                } else {
                    channel.more = true;
                }
            }
        }
        Ok(payments)
    }

    /// List recorded settlements as (payment_id, kind) pairs, oldest first.
    pub fn list_settlements(&self) -> SqliteResult<Vec<(String, String)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT payment_id, kind FROM settlement_payments ORDER BY recorded_at ASC")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect()
    }
}

// =============================================================================
// Record Types
// =============================================================================

/// One user channel's payments of money from the LSP that can still land without the books, oldest first; `more` when the read left some out at its limit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LspMoneyPayments {
    pub payments: Vec<LspMoneyPayment>,
    pub more: bool,
}

/// A payment of money from the LSP to one user channel, as the books read it to tell whether it can still land without them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspMoneyPayment {
    /// None for a refund claimed with no id: one written before refunds had fixed ids, or retaken and not yet recorded as sent again.
    pub payment_id: Option<String>,
    /// The trade whose fee a refund returns; None for a top-up an older daemon sent.
    pub trade_payment_id: Option<String>,
    /// The payment's row outcome, or None for a refund claimed but not recorded as sent; only an older daemon's top-up is decided by it, never a refund.
    pub outcome: Option<String>,
    /// When a refund was claimed or last retaken, or a top-up recorded, in unix seconds.
    pub since: i64,
    /// The books found it final at LDK under this claim, failed or never sent, while it was claimed at `since` and its send recorded or not as now; it is not asked about again until either changes.
    pub found_final: bool,
}

#[derive(Debug, Clone)]
pub struct ChannelRecord {
    pub channel_id: String,
    pub user_channel_id: String,
    pub expected_usd: f64,
    pub note: Option<String>,
    pub backing_sats: u64,
    pub native_sats: u64,
}

#[derive(Debug, Clone)]
pub struct TradeRecord {
    pub id: i64,
    pub channel_id: String,
    pub action: String,
    pub amount_usd: f64,
    pub amount_btc: f64,
    pub btc_price: f64,
    pub fee_usd: f64,
    pub payment_id: Option<String>,
    pub status: String,
    pub created_at: i64,
    pub failure_code: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PriceRecord {
    pub id: i64,
    pub price: f64,
    pub source: Option<String>,
    pub timestamp: i64,
}

/// How long a desktop splice may wait for its funding transaction before it stops holding
/// the channel's splices. The mobile apps release a splice without a txid after the same wait.
pub const DESKTOP_SPLICE_NEGOTIATION_TIMEOUT_SECS: i64 = 10 * 60;

#[derive(Debug, Clone)]
pub struct DesktopSpliceFunding {
    pub payment_row_id: i64,
    pub direction: String,
    pub is_current: bool,
}

#[derive(Debug, Clone)]
pub struct PaymentRecord {
    pub id: i64,
    pub payment_id: Option<String>,
    pub payment_type: String,
    pub direction: String,
    pub amount_msat: u64,
    pub amount_usd: Option<f64>,
    pub btc_price: Option<f64>,
    pub counterparty: Option<String>,
    pub status: String,
    pub created_at: i64,
    pub fee_msat: u64,
    pub txid: Option<String>,
    pub address: Option<String>,
    pub confirmations: u32,
}

#[derive(Debug, Clone)]
pub struct OnchainTxRecord {
    pub id: i64,
    pub txid: String,
    pub direction: String,
    pub amount_sats: u64,
    pub address: Option<String>,
    pub btc_price: Option<f64>,
    pub status: String,
    pub confirmations: u32,
    pub created_at: i64,
}

#[derive(Debug, Clone)]
pub struct DailyPriceRecord {
    pub date: String,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: Option<f64>,
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_created_at_is_read_for_every_tracked_channel() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel("chan-1", "7", 50.0, 60_000, 0, None).unwrap();
        db.save_channel("chan-2", "8", 0.0, 0, 0, None).unwrap();
        let created = db.channel_created_at().unwrap();
        assert_eq!(created.len(), 2);
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
        assert!((now - created["7"]).abs() < 5, "created_at is the insert time");
        assert!(created.contains_key("8"));
    }

    #[test]
    fn peer_sightings_keep_one_row_per_ip_newest_first() {
        let db = Database::open_in_memory().unwrap();
        assert!(db.record_peer_sighting("node", "1.2.3.4", Some(("IN", "India")), 100).unwrap());
        assert!(!db.record_peer_sighting("node", "1.2.3.4", None, 200).unwrap(), "a repeat only bumps last_seen_at");
        assert!(db.record_peer_sighting("node", "5.6.7.8", None, 300).unwrap());
        assert!(db.peer_ip_has_country("node", "1.2.3.4").unwrap());
        assert!(!db.peer_ip_has_country("node", "5.6.7.8").unwrap());
        let rows = db.recent_peer_locations("node", 10).unwrap();
        assert_eq!(rows.iter().map(|r| r.ip.as_str()).collect::<Vec<_>>(), ["5.6.7.8", "1.2.3.4"]);
        assert_eq!((rows[1].first_seen_at, rows[1].last_seen_at), (100, 200));
        assert_eq!(rows[1].country_code.as_deref(), Some("IN"), "a repeat never erases the country");
        assert_eq!(rows[0].country_code, None);
        assert_eq!(db.recent_peer_locations("node", 1).unwrap().len(), 1);
        assert_eq!(db.prune_peer_locations(250).unwrap(), 1, "the sighting last seen at 200 is dropped");
        assert_eq!(db.recent_peer_locations("node", 10).unwrap().iter().map(|r| r.ip.as_str()).collect::<Vec<_>>(), ["5.6.7.8"]);
    }

    #[test]
    fn a_trade_fee_refund_is_claimed_once_and_retaken_only_after_its_payment_failed() {
        let db = Database::open_in_memory().unwrap();
        assert_eq!(db.claim_trade_fee_refund("trade-1", 1_000_000, "02ab", 100, None).unwrap(), None, "first claim wins");
        let existing = db.claim_trade_fee_refund("trade-1", 1_000_000, "02ab", 101, Some("ignored")).unwrap().expect("second claim sees the row");
        assert_eq!(existing.refund_payment_id, None);
        db.record_trade_fee_refund_payment("trade-1", "refund-1").unwrap();
        assert!(!db.retake_failed_trade_fee_refund("trade-1", "other", 102).unwrap(), "only the recorded payment can be retaken");
        assert!(db.retake_failed_trade_fee_refund("trade-1", "refund-1", 103).unwrap());
        assert!(!db.retake_failed_trade_fee_refund("trade-1", "refund-1", 104).unwrap(), "a retake happens once");
        db.release_trade_fee_refund("trade-1", None).unwrap();
        assert!(db.list_trade_fee_refunds().unwrap().is_empty(), "an unsent claim can be released");
        db.claim_trade_fee_refund("trade-2", 5_000, "02cd", 200, Some("expected-2")).unwrap();
        db.release_trade_fee_refund("trade-2", Some("other")).unwrap();
        assert_eq!(db.list_trade_fee_refunds().unwrap().len(), 1, "a claim with a different id is not released");
        db.record_trade_fee_refund_payment("trade-2", "refund-2").unwrap();
        db.release_trade_fee_refund("trade-2", Some("expected-2")).unwrap();
        let rows = db.list_trade_fee_refunds().unwrap();
        assert_eq!(rows.len(), 1, "a sent refund is never released");
        assert_eq!((rows[0].amount_msat, rows[0].counterparty.as_str(), rows[0].refund_payment_id.as_deref()), (5_000, "02cd", Some("refund-2")));
        let (labels, _) = db.list_settlement_labels_after(0).unwrap();
        assert!(labels.iter().any(|l| l.payment_id == "refund-2" && l.kind == "refund"));
    }

    #[test]
    fn revenue_reads_labels_and_trade_decisions() {
        let db = Database::open_in_memory().unwrap();
        db.record_settlement_with_channel("pay-sync", "sync", "7").unwrap();
        db.record_settlement("pay-trade", "trade").unwrap();
        assert!(db.persist_trade_rejection("pay-trade", "trade-1", "hash", "chan", "7", "02ab", "quote_expired", 100, "{}").unwrap());
        let (labels, _) = db.list_settlement_labels_after(0).unwrap();
        assert!(labels.contains(&SettlementLabel { payment_id: "pay-sync".into(), kind: "sync".into(), user_channel_id: Some("7".into()) }));
        let decision = db.trade_decision_summary("pay-trade").unwrap().unwrap();
        assert_eq!((decision.outcome.as_str(), decision.counterparty.as_str(), decision.user_channel_id.as_str()), ("rejected", "02ab", "7"));
        assert_eq!(db.list_trade_decision_summaries().unwrap(), vec![decision]);
        assert!(db.trade_decision_summary("missing").unwrap().is_none());
    }

    #[test]
    fn a_refused_old_format_trade_is_a_rejected_decision_with_no_response_to_send() {
        let db = Database::open_in_memory().unwrap();
        let payment_id = "3c9e1f7a5b2d8064e1a3c5f7092b4d6e8f0a1c3e5b7d9f2a4c6e8b0d1f3a5c7e";
        assert!(db.record_old_format_trade_refusal(payment_id, "hash", "chan", "7", "02ab", 100).unwrap());
        assert!(!db.record_old_format_trade_refusal(payment_id, "hash", "chan", "7", "02ab", 200).unwrap(), "saved once");
        let decision = db.trade_decision_summary(payment_id).unwrap().unwrap();
        assert_eq!((decision.outcome.as_str(), decision.counterparty.as_str(), decision.user_channel_id.as_str()), ("rejected", "02ab", "7"));
        assert!(db.due_trade_responses(100, 10).unwrap().is_empty());
        assert!(db.trade_decision_by_trade_id(payment_id).unwrap().is_none(), "its id can't be taken for a trade id");
        // A newer-format trade whose id happens to equal the payment id still saves its own decision.
        assert!(db.persist_trade_rejection(&"d".repeat(64), payment_id, "other", "chan", "7", "02ab", "quote_expired", 100, "{}").unwrap());
    }

    #[test]
    fn revenue_ledger_rows_read_a_bounded_id_range_and_skip_other_events() {
        use crate::ledger::LedgerEventDraft;
        let db = Database::open_in_memory().unwrap();
        assert_eq!(db.max_ledger_event_id().unwrap(), 0);
        for (event, detail) in [
            ("PAYMENT_FORWARDED", serde_json::json!({"fee_msat": 1000, "occurred_at_ms": 5_000})),
            ("TRADE_ACCEPTED", serde_json::json!({"trade_id": "t"})),
            ("CHANNEL_READY_SPLICE", serde_json::json!({"funding_txo": "aa:0"})),
            ("PAYMENT_FORWARDED_BACKFILL", serde_json::json!({"total_fee_msat": 2000})),
        ] {
            db.append_ledger_event(&LedgerEventDraft::from_audit_event(event, detail)).unwrap();
        }
        let max = db.max_ledger_event_id().unwrap();
        let all = db.revenue_ledger_rows_between(0, max).unwrap();
        assert_eq!(all.iter().map(|r| r.event_type.as_str()).collect::<Vec<_>>(), ["PAYMENT_FORWARDED", "CHANNEL_READY_SPLICE", "PAYMENT_FORWARDED_BACKFILL"]);
        assert_eq!(all[0].occurred_at_ms, 5_000);
        let middle = db.revenue_ledger_rows_between(all[0].id, all[1].id).unwrap();
        assert_eq!(middle.iter().map(|r| r.event_type.as_str()).collect::<Vec<_>>(), ["CHANNEL_READY_SPLICE"], "the range is (after, up_to]");
    }

    #[test]
    fn ledger_channel_rows_by_ref_match_the_role_value_and_type_in_time_order() {
        use crate::ledger::LedgerEventDraft;
        let db = Database::open_in_memory().unwrap();
        let alice = "025a29399255108f82a158c7740053fb19933e3b874c68556deed6dd574da1c0f0";
        let bob = "0380ba01cf1f8232298198ce1c6da12a7bd159656e79cbc22a5dfbea62ab1aef4b";
        let uid = "5293213951182344713304712262222632001";
        let txo = "a2a93969722ff1335da9b6b2c029a1f754cfd4ccfea0740a0bf0a41c641a3e86:1";
        let channel = "863e1a641ca4f00b0a74a0fecc4dcf54f7a129c0b2b6a95d33f12f726939a9a3";
        for (event, detail) in [
            ("CHANNEL_PENDING", serde_json::json!({"channel_id": channel, "counterparty_node_id": alice, "user_channel_id": uid, "funding_txo": txo, "reason_message": "x".repeat(100_000), "occurred_at_ms": 3_000})),
            ("PAYMENT_FORWARDED", serde_json::json!({"prev_node_id": alice, "next_node_id": bob, "occurred_at_ms": 2_000})),
            ("SPLICE_NEGOTIATED", serde_json::json!({"channel_id": 7, "counterparty_node_id": alice, "user_channel_id": 7, "funding_txo": 7, "occurred_at_ms": 1_000})),
            ("CHANNEL_PENDING", serde_json::json!({"counterparty_node_id": bob, "user_channel_id": "281056294790600824049085389430669369069", "occurred_at_ms": 4_000})),
        ] {
            db.append_ledger_event(&LedgerEventDraft::from_audit_event(event, detail)).unwrap();
        }
        let rows = db.ledger_channel_rows_by_ref("node_id", alice, &["CHANNEL_PENDING", "SPLICE_NEGOTIATED"]).unwrap();
        // Oldest first, other types and other nodes left out; only the channel fields leave SQLite, and one that isn't a string reads as None.
        assert_eq!(rows, [
            LedgerChannelRow { event_type: "SPLICE_NEGOTIATED".into(), occurred_at_ms: 1_000, counterparty_node_id: Some(alice.into()), user_channel_id: None, funding_txo: None, channel_id: None },
            LedgerChannelRow { event_type: "CHANNEL_PENDING".into(), occurred_at_ms: 3_000, counterparty_node_id: Some(alice.into()), user_channel_id: Some(uid.into()), funding_txo: Some(txo.into()), channel_id: Some(channel.into()) },
        ]);
        assert!(db.ledger_channel_rows_by_ref("user_channel_id", alice, &["CHANNEL_PENDING"]).unwrap().is_empty(), "a value under another role does not match");
    }

    #[test]
    fn newest_ledger_channel_rows_by_ref_stop_at_the_limit_newest_first() {
        use crate::ledger::LedgerEventDraft;
        let db = Database::open_in_memory().unwrap();
        let alice = "025a29399255108f82a158c7740053fb19933e3b874c68556deed6dd574da1c0f0";
        let bob = "0380ba01cf1f8232298198ce1c6da12a7bd159656e79cbc22a5dfbea62ab1aef4b";
        for (event, node) in [
            ("CHANNEL_PENDING", alice),
            ("SPLICE_NEGOTIATED", alice),
            ("PEER_CONNECTED", alice),
            ("CHANNEL_CLOSED", alice),
            ("CHANNEL_PENDING", bob),
        ] {
            let detail = serde_json::json!({"counterparty_node_id": node, "node_id": node, "user_channel_id": "5293213951182344713304712262222632001", "occurred_at_ms": 1_000});
            db.append_ledger_event(&LedgerEventDraft::from_audit_event(event, detail)).unwrap();
        }
        let types = ["CHANNEL_PENDING", "SPLICE_NEGOTIATED", "CHANNEL_CLOSED"];
        let rows = db.newest_ledger_channel_rows_by_ref("node_id", alice, &types, 2).unwrap();
        assert_eq!(rows.iter().map(|r| r.event_type.as_str()).collect::<Vec<_>>(), ["CHANNEL_CLOSED", "SPLICE_NEGOTIATED"], "newest recorded first, other types and nodes skipped");
        assert_eq!(db.newest_ledger_channel_rows_by_ref("node_id", alice, &types, 10).unwrap().len(), 3);
        // The index is walked newest first and the walk stops at the limit, without sorting every match.
        let conn = db.conn.lock().unwrap();
        let plan = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {}", ledger_channel_rows_sql(types.len(), "r.event_id DESC", Some(2))))
            .unwrap()
            .query_map(params![alice, "node_id", types[0], types[1], types[2]], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<SqliteResult<Vec<_>>>()
            .unwrap()
            .join(" ");
        assert!(plan.contains("idx_ledger_refs_exact") && !plan.contains("TEMP B-TREE"), "query plan was {plan}");
    }

    #[test]
    fn settlement_labels_are_read_after_a_rowid() {
        let db = Database::open_in_memory().unwrap();
        db.record_settlement("a", "sync").unwrap();
        let (first, after) = db.list_settlement_labels_after(0).unwrap();
        assert_eq!(first.len(), 1);
        db.record_settlement("b", "trade").unwrap();
        let (next, later) = db.list_settlement_labels_after(after).unwrap();
        assert_eq!(next.iter().map(|l| l.payment_id.as_str()).collect::<Vec<_>>(), ["b"]);
        assert!(later > after);
        assert_eq!(db.list_settlement_labels_after(later).unwrap(), (Vec::new(), later), "nothing new keeps the mark");
    }

    #[test]
    fn a_repeat_sighting_fills_a_missing_country_but_never_replaces_one() {
        let db = Database::open_in_memory().unwrap();
        db.record_peer_sighting("node", "1.2.3.4", None, 100).unwrap();
        assert!(!db.peer_ip_has_country("node", "1.2.3.4").unwrap());
        db.record_peer_sighting("node", "1.2.3.4", Some(("IN", "India")), 200).unwrap();
        assert!(db.peer_ip_has_country("node", "1.2.3.4").unwrap());
        db.record_peer_sighting("node", "1.2.3.4", Some(("DE", "Germany")), 300).unwrap();
        let row = &db.recent_peer_locations("node", 10).unwrap()[0];
        assert_eq!((row.country_code.as_deref(), row.country_name.as_deref()), (Some("IN"), Some("India")));
        assert_eq!((row.first_seen_at, row.last_seen_at), (100, 300));
        assert!(!db.peer_ip_has_country("other", "1.2.3.4").unwrap());
    }

    #[test]
    fn inbound_stability_registration_detects_replays_and_conflicts() {
        let db = Database::open_in_memory().unwrap();
        let settlement_id = "11".repeat(32);
        let channel_id = "22".repeat(32);
        assert_eq!(
            db.register_inbound_stability_settlement(
                &settlement_id,
                "payment-1",
                &channel_id,
                909_000,
                "user_to_lsp",
                "signed-envelope",
            )
            .unwrap(),
            InboundStabilityRegistration::New
        );
        assert_eq!(
            db.register_inbound_stability_settlement(
                &settlement_id,
                "payment-1",
                &channel_id,
                909_000,
                "user_to_lsp",
                "signed-envelope",
            )
            .unwrap(),
            InboundStabilityRegistration::Pending
        );
        assert_eq!(
            db.pending_inbound_stability_settlements(10)
                .unwrap()
                .len(),
            1
        );
        assert!(db
            .register_inbound_stability_settlement(
                &settlement_id,
                "payment-2",
                &channel_id,
                909_000,
                "user_to_lsp",
                "signed-envelope",
            )
            .is_err());

        db.finish_inbound_stability_settlement(&settlement_id, "invalid", Some("signature"))
            .unwrap();
        assert_eq!(
            db.inbound_stability_settlement_state(&settlement_id)
                .unwrap()
                .as_deref(),
            Some("invalid")
        );
        assert!(db
            .pending_inbound_stability_settlements(10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn inbound_stability_registration_prunes_only_expired_terminal_tombstones() {
        let db = Database::open_in_memory().unwrap();
        let old_settlement_id = "11".repeat(32);
        let channel_id = "22".repeat(32);
        db.register_inbound_stability_settlement(
            &old_settlement_id,
            "payment-old",
            &channel_id,
            1_000,
            "user_to_lsp",
            "old-envelope",
        )
        .unwrap();
        db.finish_inbound_stability_settlement(&old_settlement_id, "invalid", Some("test"))
            .unwrap();
        db.conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE inbound_stability_settlements SET updated_at = 0
                 WHERE settlement_id = ?1",
                params![old_settlement_id],
            )
            .unwrap();

        let new_settlement_id = "33".repeat(32);
        db.register_inbound_stability_settlement(
            &new_settlement_id,
            "payment-new",
            &channel_id,
            1_000,
            "user_to_lsp",
            "new-envelope",
        )
        .unwrap();

        assert_eq!(
            db.inbound_stability_settlement_state(&old_settlement_id)
                .unwrap(),
            None,
        );
        assert_eq!(
            db.inbound_stability_settlement_state(&new_settlement_id)
                .unwrap()
                .as_deref(),
            Some("pending"),
        );
    }

    #[test]
    fn signed_stability_payment_updates_allocation_once_atomically() {
        let db = Database::open_in_memory().unwrap();
        let settlement_id = "11".repeat(32);
        let channel_id = "22".repeat(32);
        db.save_channel(&channel_id, "42", 10.0, 10_000, 40_000, None)
            .unwrap();
        db.register_inbound_stability_settlement(
            &settlement_id,
            "payment-1",
            &channel_id,
            909_000,
            "user_to_lsp",
            "signed-envelope",
        )
        .unwrap();

        let first = db
            .record_signed_stability_payment_and_update_allocation(
                "payment-1",
                &settlement_id,
                909_000,
                Some(0.9999),
                Some(110_000.0),
                "42",
                10_000,
                9_091,
                40_000,
            )
            .unwrap();
        assert!(first.is_new);
        let channel = db.load_channel("42").unwrap().unwrap();
        assert_eq!(channel.backing_sats, 9_091);
        assert_eq!(channel.native_sats, 40_000);
        assert_eq!(
            db.inbound_stability_settlement_state(&settlement_id)
                .unwrap()
                .as_deref(),
            Some("applied")
        );

        let replay = db
            .record_signed_stability_payment_and_update_allocation(
                "payment-1",
                &settlement_id,
                909_000,
                Some(0.9999),
                Some(110_000.0),
                "42",
                10_000,
                9_091,
                40_000,
            )
            .unwrap();
        assert!(!replay.is_new);
        assert_eq!(
            db.load_channel("42").unwrap().unwrap().backing_sats,
            9_091
        );
    }

    #[test]
    fn test_open_in_memory() {
        let db = Database::open_in_memory().unwrap();
        assert!(db.conn.lock().is_ok());
    }

    #[test]
    fn payment_id_migration_preserves_the_authoritative_legacy_row() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE payments (
                 id INTEGER PRIMARY KEY,
                 payment_id TEXT,
                 status TEXT NOT NULL,
                 stable_reconciled INTEGER NOT NULL DEFAULT 0
             );
             INSERT INTO payments (id, payment_id, status, stable_reconciled) VALUES
                 (1, 'reconciled', 'failed', 0),
                 (2, 'reconciled', 'completed', 1),
                 (3, 'reconciled', 'pending', 0),
                 (4, 'latest', 'failed', 0),
                 (5, 'latest', 'pending', 0),
                 (6, NULL, 'completed', 0);",
        )
        .unwrap();

        ensure_unique_payment_ids(&conn).unwrap();

        let reconciled: (i64, String) = conn
            .query_row(
                "SELECT id, status FROM payments WHERE payment_id = 'reconciled'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(reconciled, (2, "completed".to_string()));

        let latest: (i64, String) = conn
            .query_row(
                "SELECT id, status FROM payments WHERE payment_id = 'latest'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(latest, (5, "pending".to_string()));

        let row_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM payments", [], |row| row.get(0))
            .unwrap();
        assert_eq!(row_count, 6, "the migration must preserve payment history");
        assert!(conn
            .execute(
                "INSERT INTO payments (payment_id, status) VALUES ('latest', 'pending')",
                [],
            )
            .is_err());
    }

    #[test]
    fn rows_recorded_without_a_price_take_the_next_fresh_one() {
        let db = Database::open_in_memory().unwrap();
        let record = |id: &str, amount_msat: u64, price: Option<f64>| {
            db.record_payment(
                Some(id),
                "onchain",
                "received",
                amount_msat,
                price.map(|p| amount_msat as f64 / 100_000_000_000.0 * p),
                price,
                None,
                "pending",
                Some(id),
                None,
            )
            .unwrap();
        };
        record("before", 50_000_000, None);
        record("priced", 50_000_000, Some(60_000.0));
        record("unpriced", 100_000_000, None);
        record("price_only", 0, None);
        let conn = db.conn.lock().unwrap();
        conn.execute("UPDATE payments SET created_at = 100 WHERE payment_id = 'before'", []).unwrap();
        conn.execute("UPDATE payments SET created_at = 200 WHERE payment_id != 'before'", []).unwrap();
        // A row with only one of the two figures is not an unpriced row.
        conn.execute("UPDATE payments SET btc_price = 50000.0 WHERE payment_id = 'price_only'", []).unwrap();
        drop(conn);

        assert_eq!(db.fill_unpriced_payments(0.0, 150).unwrap(), 0);
        assert_eq!(db.fill_unpriced_payments(f64::NAN, 150).unwrap(), 0);
        assert_eq!(db.fill_unpriced_payments(f64::INFINITY, 150).unwrap(), 0);
        // A row from the very second the gap began counts as in it.
        assert_eq!(db.fill_unpriced_payments(72_000.0, 200).unwrap(), 1);
        let by_id: std::collections::HashMap<_, _> = db
            .get_recent_payments(10)
            .unwrap()
            .into_iter()
            .map(|p| (p.payment_id.clone().unwrap(), (p.amount_usd, p.btc_price)))
            .collect();
        let usd = |id: &str| by_id[id].0.map(|v| (v * 100.0).round() / 100.0);
        assert_eq!((usd("unpriced"), by_id["unpriced"].1), (Some(72.0), Some(72_000.0)));
        assert_eq!((usd("priced"), by_id["priced"].1), (Some(30.0), Some(60_000.0)), "a priced row keeps its price");
        assert_eq!(by_id["before"], (None, None), "a row from before the gap is not priced at a later price");

        assert_eq!(by_id["price_only"], (None, Some(50_000.0)));

        db.complete_payment_by_txid("unpriced").unwrap();
        assert_eq!(db.fill_unpriced_payments(90_000.0, 150).unwrap(), 0, "a filled row is not filled again");
    }

    #[test]
    fn a_failed_send_retried_without_a_price_takes_the_next_one_for_its_own_amount() {
        let db = Database::open_in_memory().unwrap();
        let send = |amount_msat: u64, price: Option<f64>, status: &str| {
            db.record_payment(
                Some("hash"),
                "lightning",
                "sent",
                amount_msat,
                price.map(|p| amount_msat as f64 / 100_000_000_000.0 * p),
                price,
                None,
                status,
                None,
                None,
            )
            .unwrap()
        };
        let id = send(1_000_000_000, Some(60_000.0), "pending");
        db.update_payment_status(id, "failed", None).unwrap();
        db.conn.lock().unwrap().execute("UPDATE payments SET created_at = 100", []).unwrap();

        assert_eq!(send(2_000_000_000, None, "pending"), id);
        let row = db.get_recent_payments(1).unwrap().remove(0);
        assert_eq!((row.amount_msat, row.amount_usd, row.btc_price), (2_000_000_000, None, None));
        assert!(row.created_at > 100, "the retry takes its own time");

        assert_eq!(db.fill_unpriced_payments(72_000.0, row.created_at).unwrap(), 1);
        let row = db.get_recent_payments(1).unwrap().remove(0);
        assert_eq!((row.amount_usd.map(|v| v.round()), row.btc_price), (Some(1_440.0), Some(72_000.0)));
    }

    #[test]
    fn splice_replacement_keeps_operation_identity_and_accounting_across_restart() {
        let directory = tempfile::tempdir().unwrap();
        let id;
        {
            let db = Database::open(directory.path()).unwrap();
            id = db.record_desktop_splice("7", "base:0", "out", 60_000_000, None, None, Some("address")).unwrap();
            assert!(db.record_desktop_splice("7", "base:0", "in", 1_000, None, None, None).is_err());
            let unrelated = db.record_desktop_splice("8", "other-base:0", "in", 1_000, None, None, None).unwrap();
            assert_ne!(id, unrelated);
            assert!(db.associate_desktop_splice_funding("7", Some("wrong-base:0"), "first:0", "first").unwrap().is_none());
            let first = db.associate_desktop_splice_funding("7", Some("base:0"), "first:0", "first").unwrap().unwrap();
            assert_eq!(first.payment_row_id, id);
            assert_eq!(first.direction, "out");
            assert!(first.is_current);
            db.save_channel("channel", "7", 1.0, 1_000, 1_000, None).unwrap();
            assert!(db.persist_splice_reconciliation("first", "channel", "7", 0.5, 500, 1_000, None).unwrap());
            // A mempool eviction is not definitive abandonment of the splice operation.
            assert!(db.fail_payment_by_txid("first").unwrap());
            assert!(db.desktop_splice_has_negotiated_funding("7").unwrap());
        }
        let db = Database::open(directory.path()).unwrap();
        let replacement = db.associate_desktop_splice_funding("7", Some("base:0"), "replacement:1", "replacement").unwrap().unwrap();
        assert_eq!(replacement.payment_row_id, id);
        assert!(replacement.is_current);
        let row = db.get_recent_payments(10).unwrap().into_iter().find(|row| row.id == id).unwrap();
        assert_eq!(row.txid.as_deref(), Some("replacement"));
        assert_eq!(row.payment_id.as_deref(), Some("first"));
        assert_eq!(row.status, "pending");
        assert!(db.is_splice_stable_reconciled("replacement").unwrap());
        assert!(!db.persist_splice_reconciliation("replacement", "channel", "7", 0.0, 0, 0, None).unwrap());
        assert_eq!(db.load_channel("7").unwrap().unwrap().backing_sats, 500);

        // Late old negotiation does not roll history back. Wrong-channel/output ready
        // events cannot finish the replacement.
        let old = db.associate_desktop_splice_funding("7", Some("base:0"), "first:0", "first").unwrap().unwrap();
        assert_eq!(old.payment_row_id, id);
        assert!(!old.is_current);
        assert_eq!(db.complete_desktop_splice("8", "replacement:1").unwrap(), None);
        assert_eq!(db.complete_desktop_splice("7", "replacement:0").unwrap(), None);
        assert_eq!(db.complete_latest_splice(Some("replacement")).unwrap(), 0);
        assert_eq!(db.complete_desktop_splice("7", "replacement:1").unwrap(), Some(id));
        assert_eq!(db.complete_desktop_splice("7", "first:0").unwrap(), None);

        let next = db.record_desktop_splice("7", "replacement:1", "in", 1_000, None, None, None).unwrap();
        let old = db.associate_desktop_splice_funding("7", Some("replacement:1"), "first:0", "first").unwrap().unwrap();
        assert_eq!(old.payment_row_id, id);
        assert_ne!(old.payment_row_id, next);
        assert!(!old.is_current);
    }

    #[test]
    fn first_ready_can_select_an_older_splice_candidate_without_rebooking() {
        let db = Database::open_in_memory().unwrap();
        let id = db.record_desktop_splice("7", "base:0", "out", 1_000, None, None, None).unwrap();
        db.associate_desktop_splice_funding("7", Some("base:0"), "first:0", "first").unwrap();
        db.associate_desktop_splice_funding("7", Some("base:0"), "replacement:1", "replacement").unwrap();
        assert_eq!(db.complete_desktop_splice("7", "first:0").unwrap(), Some(id));
        assert_eq!(db.complete_desktop_splice("7", "replacement:1").unwrap(), None);
        let row = db.get_recent_payments(1).unwrap().remove(0);
        assert_eq!(row.id, id);
        assert_eq!(row.txid.as_deref(), Some("first"));
        assert_eq!(row.status, "completed");
        assert!(!db.associate_desktop_splice_funding("7", Some("first:0"), "replacement:1", "replacement").unwrap().unwrap().is_current);
    }

    #[test]
    fn splice_association_does_not_guess_legacy_rows_or_other_operations() {
        let db = Database::open_in_memory().unwrap();
        db.record_payment(None, "splice_in", "received", 1_000, None, None, None, "pending", None, None).unwrap();
        assert!(db.associate_desktop_splice_funding("7", Some("base:0"), "new:0", "new").unwrap().is_none());
        let id = db.record_desktop_splice("7", "base:0", "in", 1_000, None, None, None).unwrap();
        assert!(!db.desktop_splice_has_negotiated_funding("7").unwrap());
        db.update_payment_status(id, "failed", None).unwrap();
        assert!(db.record_desktop_splice("7", "base:0", "in", 1_000, None, None, None).is_err(),
            "an expired history row cannot authorize another splice while the operation is unresolved");
        // Negotiation can be processed after Node has already activated the new output.
        assert_eq!(db.associate_desktop_splice_funding("7", Some("new:0"), "new:0", "new").unwrap().unwrap().payment_row_id, id);
        assert!(db.desktop_splice_has_negotiated_funding("7").unwrap());
        assert!(!db.desktop_splice_has_negotiated_funding("8").unwrap());
        assert_eq!(db.fail_desktop_splice("8").unwrap(), 0);
        assert_eq!(db.fail_desktop_splice("7").unwrap(), 1);
        assert!(!db.desktop_splice_has_negotiated_funding("7").unwrap());
        assert_eq!(db.complete_desktop_splice("7", "new:0").unwrap(), None);
        assert!(db.record_desktop_splice("7", "base:0", "out", 1_000, None, None, None).is_ok(),
            "definitive termination releases the operation hold");
        let rows = db.get_recent_payments(10).unwrap();
        assert_eq!(rows.iter().find(|row| row.id == id).unwrap().status, "failed");
        assert!(rows.iter().filter(|row| row.id != id).all(|row| row.status == "pending"));
    }

    #[test]
    fn unnegotiated_splice_expires_after_the_wait_and_a_late_negotiation_revives_it() {
        let db = Database::open_in_memory().unwrap();
        let id = db.record_desktop_splice("7", "base:0", "out", 60_000_000, None, None, Some("address")).unwrap();
        assert_eq!(db.mark_desktop_splice_submitted(id).unwrap(), 1, "LDK accepted the request");
        db.conn.lock().unwrap().execute("UPDATE payments SET created_at = 1000 WHERE id = ?1", params![id]).unwrap();
        let status = |row: i64| db.get_recent_payments(10).unwrap().into_iter().find(|p| p.id == row).unwrap().status;

        // Inside the wait the operation still holds the channel; another channel's wait is its own.
        assert!(db.expire_unnegotiated_desktop_splices("7", 1599, 600).unwrap().is_empty());
        assert!(db.expire_unnegotiated_desktop_splices("8", 9999, 600).unwrap().is_empty());
        assert!(db.record_desktop_splice("7", "base:0", "in", 1_000, None, None, None).is_err());
        assert_eq!(status(id), "pending");

        assert_eq!(db.expire_unnegotiated_desktop_splices("7", 1600, 600).unwrap(), vec![id]);
        assert!(db.expire_unnegotiated_desktop_splices("7", 1600, 600).unwrap().is_empty());
        assert_eq!(status(id), "failed");
        assert!(!db.desktop_splice_has_negotiated_funding("7").unwrap());

        // The hold is released, but LDK refuses the retry: it kept the first request after all.
        // Only the retry ends.
        let retry = db.record_desktop_splice("7", "base:0", "in", 1_000, None, None, None).unwrap();
        assert_eq!(db.fail_desktop_splice_operation(retry).unwrap(), 1);
        assert_eq!(status(retry), "failed");

        // The first request negotiates late and finds its own operation, not a guessed row.
        assert!(db.associate_desktop_splice_funding("7", Some("other-base:0"), "late:0", "late").unwrap().is_none());
        let late = db.associate_desktop_splice_funding("7", Some("base:0"), "late:0", "late").unwrap().unwrap();
        assert_eq!((late.payment_row_id, late.direction.as_str(), late.is_current), (id, "out", true));
        assert_eq!(status(id), "pending");
        assert!(db.desktop_splice_has_negotiated_funding("7").unwrap());
        assert!(db.record_desktop_splice("7", "base:0", "in", 1_000, None, None, None).is_err());
        // Negotiated funding waits for its lock however long that takes.
        assert!(db.expire_unnegotiated_desktop_splices("7", i64::MAX, 600).unwrap().is_empty());
        assert_eq!(db.complete_desktop_splice("7", "late:0").unwrap(), Some(id));
        assert_eq!(status(id), "completed");
    }

    #[test]
    fn delayed_negotiation_does_not_claim_a_move_based_on_its_locked_output() {
        for expire_newer in [false, true] {
            let db = Database::open_in_memory().unwrap();
            let first = db.record_desktop_splice("7", "base:0", "out", 60_000_000, None, None, None).unwrap();
            db.mark_desktop_splice_submitted(first).unwrap();
            db.conn.lock().unwrap().execute("UPDATE payments SET created_at = 1000 WHERE id = ?1", params![first]).unwrap();
            assert_eq!(db.expire_unnegotiated_desktop_splices("7", 1600, 600).unwrap(), vec![first]);

            // The first splice locked between event polls. A later Move starts on that funding.
            let next = db.record_desktop_splice("7", "first:0", "in", 1_000, None, None, None).unwrap();
            db.mark_desktop_splice_submitted(next).unwrap();
            if expire_newer {
                db.conn.lock().unwrap().execute("UPDATE payments SET created_at = 1600 WHERE id = ?1", params![next]).unwrap();
                assert_eq!(db.expire_unnegotiated_desktop_splices("7", 2200, 600).unwrap(), vec![next]);
            }

            let funding = db.associate_desktop_splice_funding("7", Some("first:0"), "first:0", "first").unwrap().unwrap();
            assert_eq!((funding.payment_row_id, funding.direction.as_str()), (first, "out"));
            assert_eq!(db.complete_desktop_splice("7", "first:0").unwrap(), Some(first));
            assert!(db.get_recent_payments(2).unwrap().iter().find(|row| row.id == next).unwrap().txid.is_none());

            let funding = db.associate_desktop_splice_funding("7", Some("first:0"), "next:0", "next").unwrap().unwrap();
            assert_eq!((funding.payment_row_id, funding.direction.as_str()), (next, "in"));
        }
    }

    #[test]
    fn an_accepted_retry_takes_the_negotiation_and_a_definitive_end_covers_expired_operations() {
        let db = Database::open_in_memory().unwrap();
        let lost = db.record_desktop_splice("7", "base:0", "out", 60_000_000, None, None, None).unwrap();
        db.conn.lock().unwrap().execute("UPDATE payments SET created_at = 1000 WHERE id = ?1", params![lost]).unwrap();
        assert_eq!(db.expire_unnegotiated_desktop_splices("7", 1600, 600).unwrap(), vec![lost]);

        // LDK never saw the lost request, so it accepts the retry and the negotiation is the retry's.
        let retry = db.record_desktop_splice("7", "base:0", "in", 1_000, None, None, None).unwrap();
        let funding = db.associate_desktop_splice_funding("7", Some("base:0"), "new:0", "new").unwrap().unwrap();
        assert_eq!((funding.payment_row_id, funding.direction.as_str()), (retry, "in"));
        assert_eq!(db.complete_desktop_splice("7", "new:0").unwrap(), Some(retry));

        // A failed negotiation or a closed channel ends an expired operation for good.
        let next = db.record_desktop_splice("7", "new:0", "out", 1_000, None, None, None).unwrap();
        db.mark_desktop_splice_submitted(next).unwrap();
        db.conn.lock().unwrap().execute("UPDATE payments SET created_at = 1000 WHERE id = ?1", params![next]).unwrap();
        assert_eq!(db.expire_unnegotiated_desktop_splices("7", 1600, 600).unwrap(), vec![next]);
        assert_eq!(db.fail_desktop_splice("7").unwrap(), 0);
        assert!(db.associate_desktop_splice_funding("7", Some("new:0"), "after-close:0", "after-close").unwrap().is_none());
    }

    #[test]
    fn a_request_ldk_never_accepted_is_never_given_a_negotiation() {
        let db = Database::open_in_memory().unwrap();
        // The wallet stopped between recording the operation and LDK accepting it.
        let lost = db.record_desktop_splice("7", "base:0", "out", 60_000_000, None, None, None).unwrap();
        db.conn.lock().unwrap().execute("UPDATE payments SET created_at = 1000 WHERE id = ?1", params![lost]).unwrap();
        // A move from before operations were recorded is still waiting for its transaction.
        let legacy = db.record_payment(None, "splice_in", "received", 5_000, None, None, None, "pending", None, None).unwrap();
        assert_eq!(db.legacy_pending_splices_without_txid().unwrap(), vec![(legacy, "splice_in".to_string(), 5_000)]);

        assert_eq!(db.expire_unnegotiated_desktop_splices("7", 1600, 600).unwrap(), vec![lost]);
        // Whatever negotiated this funding, it was not the request LDK never saw: the event stays
        // unmatched for the audit instead of booking a withdrawal that was never submitted.
        assert!(db.associate_desktop_splice_funding("7", Some("base:0"), "foreign:0", "foreign").unwrap().is_none());
        assert!(db.associate_desktop_splice_funding("7", Some("foreign:0"), "foreign:0", "foreign").unwrap().is_none());
        assert_eq!(db.complete_desktop_splice("7", "foreign:0").unwrap(), None);
        let rows = db.get_recent_payments(10).unwrap();
        assert_eq!(rows.iter().find(|row| row.id == lost).unwrap().status, "failed");
        let legacy_row = rows.iter().find(|row| row.id == legacy).unwrap();
        assert_eq!((legacy_row.status.as_str(), legacy_row.txid.as_deref()), ("pending", None));
        // The hold is released all the same.
        assert!(db.record_desktop_splice("7", "base:0", "in", 1_000, None, None, None).is_ok());
    }

    #[test]
    fn wallet_confirmations_cannot_complete_a_splice_before_channel_lock() {
        let db = Database::open_in_memory().unwrap();
        for (kind, direction) in [("splice_in", "received"), ("splice_out", "sent")] {
            db.record_payment(None, kind, direction, 60_000_000, None, None, None,
                "pending", Some(kind), None).unwrap();
            assert!(!db.complete_payment_by_txid(kind).unwrap());
            for confirmations in [1, 6, 100] {
                assert_eq!(db.update_payment_confirmations(kind, confirmations, "completed").unwrap(), 1);
                let row = db.get_recent_payments(10).unwrap().into_iter()
                    .find(|row| row.txid.as_deref() == Some(kind)).unwrap();
                assert_eq!(row.status, "pending");
                assert_eq!(row.confirmations, confirmations);
            }
            assert_eq!(db.complete_latest_splice(Some("other_funding")).unwrap(), 0);
            assert_eq!(db.complete_latest_splice(None).unwrap(), 0);
            assert_eq!(db.complete_latest_splice(Some("")).unwrap(), 0);
            assert_eq!(db.complete_latest_splice(Some(kind)).unwrap(), 1);
            db.update_payment_confirmations(kind, 6, "completed").unwrap();
            let row = db.get_recent_payments(10).unwrap().into_iter()
                .find(|row| row.txid.as_deref() == Some(kind)).unwrap();
            assert_eq!(row.status, "completed");
        }
    }

    #[test]
    fn websocket_receive_reconciliation_helpers() {
        let db = Database::open_in_memory().unwrap();
        let record_pending = |payment_id: &str, amount_msat: u64, txid: &str| {
            db.record_payment(
                Some(payment_id),
                "onchain",
                "received",
                amount_msat,
                None,
                None,
                None,
                "pending",
                Some(txid),
                Some("bc1qme"),
            )
            .unwrap();
        };

        record_pending("onchain_receive_tx1", 50_000_000, "tx1");
        assert!(db.payment_txid_exists("tx1").unwrap());
        assert!(!db.payment_txid_exists("tx2").unwrap());

        assert!(db.complete_payment_by_txid("tx1").unwrap());
        assert!(
            !db.complete_payment_by_txid("tx1").unwrap(),
            "an already-completed row must not transition again"
        );

        // Websocket recording is txid-deduped atomically; a second sighting is a no-op,
        // as is a sighting of a txid the delta path already recorded (tx1).
        assert!(db
            .record_websocket_receive("tx2", "bc1qme", 70_000_000, None, None)
            .unwrap());
        assert!(!db
            .record_websocket_receive("tx2", "bc1qme", 70_000_000, None, None)
            .unwrap());
        assert!(!db
            .record_websocket_receive("tx1", "bc1qme", 50_000_000, None, None)
            .unwrap());

        // Duplicate deterministic payment_ids collapse to the EXISTING row (never -1, never
        // a second row): callers store the returned id and later update by id, so a retry
        // of the same payment hash must resolve to the row it will be updating.
        record_pending("onchain_receive_tx3", 30_000_000, "tx3");
        let first = db
            .record_payment(
                Some("onchain_receive_tx3"),
                "onchain",
                "received",
                30_000_000,
                None,
                None,
                None,
                "pending",
                Some("tx3"),
                None,
            )
            .unwrap();
        assert!(first > 0, "a duplicate payment_id must return the real row id");

        // RBF failure touches pending rows only.
        assert!(db.fail_payment_by_txid("tx3").unwrap());
        assert!(
            !db.fail_payment_by_txid("tx1").unwrap(),
            "completed rows are never marked failed by an RBF event"
        );
        assert!(
            db.complete_payment_by_txid("tx3").unwrap(),
            "authoritative confirmation must recover a transaction after mempool eviction"
        );
        let recovered_status: String = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT status FROM payments WHERE txid = 'tx3'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(recovered_status, "completed");
    }

    #[test]
    fn retrying_a_failed_payment_revives_its_row() {
        let db = Database::open_in_memory().unwrap();
        let record = |status: &str| {
            db.record_payment(
                Some("bolt11_hash"),
                "lightning",
                "sent",
                10_000,
                None,
                None,
                None,
                status,
                None,
                None,
            )
            .unwrap()
        };
        let status_of = |id: i64| -> String {
            db.conn
                .lock()
                .unwrap()
                .query_row(
                    "SELECT status FROM payments WHERE id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .unwrap()
        };

        let first = record("pending");
        db.update_payment_status(first, "failed", None).unwrap();

        // Retrying the same invoice reuses its payment hash: same row, revived to pending.
        let retry = record("pending");
        assert_eq!(retry, first, "the retry must track the original row");
        assert_eq!(status_of(first), "pending");

        // A replay against a completed row is idempotent — never downgraded.
        db.update_payment_status(first, "completed", None).unwrap();
        let replay = record("pending");
        assert_eq!(replay, first);
        assert_eq!(status_of(first), "completed");
    }

    #[test]
    fn test_record_and_list_settlements() {
        let db = Database::open_in_memory().unwrap();
        db.record_settlement("pay_a", "stability").unwrap();
        db.record_settlement("pay_b", "sync").unwrap();
        db.record_settlement("pay_a", "stability").unwrap(); // duplicate is a no-op
        let list = db.list_settlements().unwrap();
        assert_eq!(list.len(), 2);
        assert!(list.contains(&("pay_a".to_string(), "stability".to_string())));
        assert!(list.contains(&("pay_b".to_string(), "sync".to_string())));
        assert!(db.settlement_exists("pay_a").unwrap());
        assert!(!db.settlement_exists("missing").unwrap());
        assert_eq!(db.list_pending_settlements().unwrap().len(), 2);
    }

    #[test]
    fn test_settlement_channel_round_trip() {
        let db = Database::open_in_memory().unwrap();
        // with-channel variant stores and retrieves user_channel_id
        db.record_settlement_with_channel("pmt1", "stability", "12345").unwrap();
        assert_eq!(db.get_settlement_channel("pmt1").unwrap(), Some("12345".to_string()));
        // absent key returns None
        assert_eq!(db.get_settlement_channel("absent").unwrap(), None);
        // plain record_settlement leaves user_channel_id as NULL (returns None)
        db.record_settlement("pmt2", "sync").unwrap();
        assert_eq!(db.get_settlement_channel("pmt2").unwrap(), None);
    }

    #[test]
    fn sync_delivery_migration_preserves_history_and_isolates_channels() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(DB_FILENAME);
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE settlement_payments (
                payment_id TEXT PRIMARY KEY, kind TEXT NOT NULL,
                recorded_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
                user_channel_id TEXT, outcome TEXT NOT NULL DEFAULT 'pending'
             );
             INSERT INTO settlement_payments (payment_id, kind, user_channel_id)
             VALUES ('legacy-sync', 'sync', '7');",
        ).unwrap();
        drop(conn);

        let db = Database::open(dir.path()).unwrap();
        db.save_channel("channel-seven", "7", 25.0, 31_250, 0, None).unwrap();
        db.save_channel("channel-eight", "8", 25.0, 31_250, 0, None).unwrap();
        let pending = db.list_pending_sync_payments().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].0, "legacy-sync");
        assert!(pending[0].1 > 0, "recorded_at is exposed for age-out");
        assert!(db.mark_sync_payment_failed("legacy-sync").unwrap());
        assert_eq!(db.list_failed_sync_channels().unwrap(), vec!["7"]);

        db.record_sync_payment("new-sync", "7", 1).unwrap();
        assert!(db.list_failed_sync_channels().unwrap().is_empty());
        db.record_sync_payment("other-channel-sync", "8", 9).unwrap();
        db.mark_sync_payment_failed("new-sync").unwrap();
        assert_eq!(db.list_failed_sync_channels().unwrap(), vec!["7"],
            "higher versions on another channel must not suppress this retry");
        assert!(db.record_sync_payment("", "7", 2).is_err());
        assert!(db.record_sync_payment("duplicate", "7", 0).is_err());
        assert!(db.record_sync_payment("new-sync", "7", 2).is_err());
        drop(db);

        let db = Database::open(dir.path()).unwrap();
        assert_eq!(db.list_failed_sync_channels().unwrap(), vec!["7"]);
        assert_eq!(db.list_settlements().unwrap().len(), 3);
        db.record_sync_payment("retry", "7", 3).unwrap();
        db.mark_settlement_succeeded("retry", Some(1), None, Some("outbound")).unwrap();
        assert!(!db.mark_sync_payment_failed("retry").unwrap());
        assert!(db.list_failed_sync_channels().unwrap().is_empty());
    }

    #[test]
    fn sync_retry_attempts_count_since_the_last_delivered_sync() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel("chan-seven", "7", 25.0, 31_250, 0, None).unwrap();
        assert_eq!(db.sync_retry_attempts("7").unwrap(), (0, 0));

        db.record_sync_payment("a", "7", 1).unwrap();
        db.mark_sync_payment_failed("a").unwrap();
        let (attempts, last_attempt_at) = db.sync_retry_attempts("7").unwrap();
        assert_eq!(attempts, 1);
        assert!(last_attempt_at > 0, "the newest attempt's recorded_at drives the backoff");

        db.record_sync_payment("b", "7", 2).unwrap();
        db.mark_settlement_succeeded("b", Some(1), None, Some("outbound")).unwrap();
        assert_eq!(db.sync_retry_attempts("7").unwrap().0, 0, "a delivered SYNC resets the count");

        db.record_sync_payment("c", "7", 3).unwrap();
        db.mark_sync_payment_failed("c").unwrap();
        db.record_sync_payment("d", "7", 4).unwrap();
        assert_eq!(db.sync_retry_attempts("7").unwrap().0, 2, "pending attempts count too");

        db.record_sync_payment("other", "8", 9).unwrap();
        db.mark_sync_payment_failed("other").unwrap();
        assert_eq!(db.sync_retry_attempts("7").unwrap().0, 2, "channels are isolated");
    }

    #[test]
    fn failed_stability_settlement_rolls_back_only_its_optimistic_state() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel("channel", "user-channel", 50.0, 50_000, 50_000, None)
            .unwrap();
        assert!(db
            .record_stability_settlement_with_rollback(
                "payment", "user-channel", "channel", 50_000, 62_500, 50_000, 50.0, 17,
                12_500_000, "lsp_to_user", "counterparty", None,
            )
            .unwrap());
        db.save_channel("channel", "user-channel", 50.0, 62_500, 50_000, None)
            .unwrap();

        let rollback = db
            .rollback_failed_stability_settlement("payment")
            .unwrap()
            .unwrap();
        assert!(rollback.applied);
        assert_eq!(rollback.backing_sats_before, 50_000);
        assert_eq!(rollback.backing_sats_after, 62_500);
        assert_eq!(rollback.last_stability_payment_before, 17);
        let channel = db.load_channel("user-channel").unwrap().unwrap();
        assert_eq!(channel.backing_sats, 50_000);
        assert_eq!(channel.native_sats, 50_000);
        assert!(db
            .rollback_failed_stability_settlement("payment")
            .unwrap()
            .is_none());
    }

    #[test]
    fn failed_stability_settlement_does_not_overwrite_newer_allocation() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel("channel", "user-channel", 50.0, 50_000, 50_000, None)
            .unwrap();
        db.record_stability_settlement_with_rollback(
            "payment", "user-channel", "channel", 50_000, 62_500, 50_000, 50.0, 0,
            12_500_000, "lsp_to_user", "counterparty", None,
        )
        .unwrap();
        db.save_channel("channel", "user-channel", 55.0, 70_000, 30_000, None)
            .unwrap();

        let rollback = db
            .rollback_failed_stability_settlement("payment")
            .unwrap()
            .unwrap();
        assert!(!rollback.applied);
        let channel = db.load_channel("user-channel").unwrap().unwrap();
        assert_eq!(channel.backing_sats, 70_000);
        assert_eq!(channel.native_sats, 30_000);
    }

    fn channel_with_pending_top_up() -> Database {
        let db = Database::open_in_memory().unwrap();
        db.save_channel("channel", "user-channel", 50.0, 50_000, 0, None).unwrap();
        assert!(db
            .record_stability_settlement_with_rollback(
                "payment", "user-channel", "channel", 50_000, 62_500, 0, 50.0, 17,
                12_500_000, "lsp_to_user", "counterparty", None,
            )
            .unwrap());
        db
    }

    #[test]
    fn failed_stability_settlement_is_still_undone_after_a_forwarded_spend() {
        let db = channel_with_pending_top_up();
        // A 10,000-sat spend at $80k leaves the stable allocation while the payment is pending.
        db.save_channel_after_spend("channel", "user-channel", 42.0, 52_500, 0, None).unwrap();

        let rollback = db.rollback_failed_stability_settlement("payment").unwrap().unwrap();
        assert!(rollback.applied);
        assert_eq!((rollback.backing_sats_before, rollback.backing_sats_after), (40_000, 52_500));
        let channel = db.load_channel("user-channel").unwrap().unwrap();
        assert_eq!((channel.expected_usd, channel.backing_sats, channel.native_sats), (42.0, 40_000, 0));
    }

    #[test]
    fn forwarded_spend_does_not_revive_a_rollback_that_a_newer_allocation_replaced() {
        let db = channel_with_pending_top_up();
        db.save_channel("channel", "user-channel", 55.0, 70_000, 0, None).unwrap();
        db.save_channel_after_spend("channel", "user-channel", 47.0, 60_000, 0, None).unwrap();

        let rollback = db.rollback_failed_stability_settlement("payment").unwrap().unwrap();
        assert!(!rollback.applied);
        assert_eq!(db.load_channel("user-channel").unwrap().unwrap().backing_sats, 60_000);
    }

    #[test]
    fn successful_stability_settlement_cannot_be_rolled_back() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel("channel", "user-channel", 50.0, 62_500, 50_000, None)
            .unwrap();
        db.record_stability_settlement_with_rollback(
            "payment", "user-channel", "channel", 50_000, 62_500, 50_000, 50.0, 0,
            12_500_000, "lsp_to_user", "counterparty", None,
        )
        .unwrap();
        assert!(db
            .mark_settlement_succeeded(
                "payment",
                Some(12_500_000),
                Some(1_000),
                Some("outbound"),
            )
            .unwrap());
        assert!(db
            .rollback_failed_stability_settlement("payment")
            .unwrap()
            .is_none());
        assert_eq!(
            db.load_channel("user-channel")
                .unwrap()
                .unwrap()
                .backing_sats,
            62_500
        );
        let terminal = db
            .list_ledger_events(&LedgerQuery {
                identifier: Some("user-channel".to_owned()),
                status: Some("completed".to_owned()),
                limit: 20,
                ..Default::default()
            })
            .unwrap()
            .events
            .into_iter()
            .find(|event| event.event_type == "STABILITY_PAYMENT_SETTLED")
            .unwrap();
        assert_eq!(terminal.detail["payment_id"], "payment");
    }

    #[test]
    fn splice_reconciliation_direction_and_state_commit_once() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel(
            "channel-before",
            "user-channel",
            31.4424,
            47_615,
            44_407,
            None,
        )
        .unwrap();
        db.record_payment(
            None,
            "splice_out",
            "sent",
            90_094_000,
            Some(59.34),
            Some(65_872.5),
            None,
            "pending",
            None,
            Some("tb1qexample"),
        )
        .unwrap();
        assert_eq!(db.set_pending_splice_out_txid("splice-txid").unwrap(), 1);
        assert_eq!(
            db.get_splice_direction("splice-txid").unwrap().as_deref(),
            Some("out")
        );

        assert!(db
            .persist_splice_reconciliation(
                "splice-txid",
                "channel-after",
                "user-channel",
                1.224708075,
                1_742,
                0,
                None,
            )
            .unwrap());
        assert!(!db
            .persist_splice_reconciliation(
                "splice-txid",
                "channel-after",
                "user-channel",
                0.0,
                0,
                1_742,
                None,
            )
            .unwrap());

        let channel = db.load_channel("user-channel").unwrap().unwrap();
        assert!((channel.expected_usd - 1.224708075).abs() < 1e-9);
        assert_eq!(channel.backing_sats, 1_742);
        assert_eq!(channel.native_sats, 0);
        assert!(db.is_splice_stable_reconciled("splice-txid").unwrap());
        let payment = db.get_recent_payments(1).unwrap().remove(0);
        assert_eq!(payment.status, "pending", "accounting can reconcile before channel lock");
        assert_eq!(db.complete_latest_splice(Some("splice-txid")).unwrap(), 1);
        assert_eq!(db.get_recent_payments(1).unwrap()[0].status, "completed");

        db.record_payment(
            None,
            "splice_out",
            "sent",
            1_000,
            None,
            None,
            None,
            "pending",
            None,
            None,
        )
        .unwrap();
        assert_eq!(db.set_pending_splice_out_txid("rollback-txid").unwrap(), 1);
        assert!(db
            .persist_splice_reconciliation(
                "rollback-txid",
                "missing-channel",
                "missing-user-channel",
                0.0,
                0,
                0,
                None,
            )
            .is_err());
        assert!(!db
            .is_splice_stable_reconciled("rollback-txid")
            .unwrap());
    }

    #[test]
    fn forward_history_ids_dedup_without_collapsing_equal_payments() {
        let db = Database::open_in_memory().unwrap();
        let fp = forward_fingerprint("aa", "bb", Some(1000), Some(7));
        assert_eq!(fp, forward_fingerprint("aa", "bb", Some(1000), Some(7)));
        assert_ne!(fp, forward_fingerprint("aa", "bb", Some(1001), Some(7)));
        assert_ne!(forward_fingerprint("aa", "bb", None, None), forward_fingerprint("aa", "bb", Some(0), Some(0)));
        let draft = LedgerEventDraft::from_audit_event(
            "PAYMENT_FORWARDED_BACKFILL",
            serde_json::json!({"prev_channel_id": "aa", "next_channel_id": "bb", "outbound_amount_msat": 1000, "total_fee_msat": 7}),
        );
        assert!(db.append_forwarded_event_if_unseen("history-1", &draft).unwrap());
        assert!(db.append_forwarded_event_if_unseen("history-2", &draft).unwrap());
        assert!(!db.append_forwarded_event_if_unseen("history-1", &draft).unwrap());
        assert!(!db.append_forwarded_event_if_unseen("history-2", &draft).unwrap());
        assert!(db.append_forwarded_event_if_unseen("", &draft).is_err());
        assert_eq!(db.list_ledger_events(&LedgerQuery::default()).unwrap().events.len(), 2);
    }

    #[test]
    fn forwarded_marker_rolls_back_when_ledger_append_fails() {
        let db = Database::open_in_memory().unwrap();
        let draft = LedgerEventDraft::from_audit_event(
            "PAYMENT_FORWARDED_BACKFILL",
            serde_json::json!({
                "prev_channel_id": "aa",
                "next_channel_id": "bb",
                "outbound_amount_msat": 1_000,
                "total_fee_msat": 7,
            }),
        );
        db.conn
            .lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER inject_forward_ledger_failure
                 BEFORE INSERT ON ledger_event_refs
                 BEGIN SELECT RAISE(ABORT, 'injected forward ledger failure'); END;",
            )
            .unwrap();

        assert!(db
            .append_forwarded_event_if_unseen("history-retry", &draft)
            .is_err());
        {
            let conn = db.conn.lock().unwrap();
            let event_count: i64 = conn
                .query_row("SELECT COUNT(*) FROM ledger_events", [], |row| row.get(0))
                .unwrap();
            assert_eq!(event_count, 0);
            conn.execute_batch("DROP TRIGGER inject_forward_ledger_failure").unwrap();
        }
        assert!(db.append_forwarded_event_if_unseen("history-retry", &draft).unwrap());
        assert!(!db.append_forwarded_event_if_unseen("history-retry", &draft).unwrap());
        let conn = db.conn.lock().unwrap();
        assert_eq!(conn.query_row("SELECT COUNT(*) FROM forward_audit_occurrences", [], |row| row.get::<_, i64>(0)).unwrap(), 1);
        assert_eq!(conn.query_row("SELECT COUNT(*) FROM ledger_events", [], |row| row.get::<_, i64>(0)).unwrap(), 1);
    }

    #[test]
    fn test_save_and_load_channel() {
        let db = Database::open_in_memory().unwrap();

        // backing_sats = 100_000 (backing $100 at some price), native_sats = 50_000
        db.save_channel(
            "test_channel_123",
            "uch_123",
            100.0,
            100_000,
            50_000,
            Some("test note"),
        )
        .unwrap();

        let loaded = db.load_channel("uch_123").unwrap().unwrap();
        assert_eq!(loaded.channel_id, "test_channel_123");
        assert_eq!(loaded.user_channel_id, "uch_123");
        assert!((loaded.expected_usd - 100.0).abs() < 0.001);
        assert_eq!(loaded.backing_sats, 100_000);
        assert_eq!(loaded.native_sats, 50_000);
        assert_eq!(loaded.note, Some("test note".to_string()));
    }

    #[test]
    fn sync_versions_are_monotonic_and_persisted() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel("channel-1", "user-channel-1", 10.0, 10_000, 5_000, None)
            .unwrap();

        assert_eq!(db.next_sync_version("user-channel-1").unwrap(), 1);
        assert_eq!(db.next_sync_version("user-channel-1").unwrap(), 2);
        assert_eq!(db.get_sync_version("user-channel-1").unwrap(), Some(2));
        assert!(db.next_sync_version("missing").is_err());
    }

    #[test]
    fn legacy_trade_decisions_are_migrated_to_terminal_dedup_records() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(DB_FILENAME);
        let payment_id = "11".repeat(32);
        let trade_id = "22".repeat(32);
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE trade_decisions (
                inbound_payment_id TEXT PRIMARY KEY,
                trade_id TEXT,
                channel_id TEXT NOT NULL,
                user_channel_id TEXT NOT NULL,
                counterparty TEXT NOT NULL,
                outcome TEXT NOT NULL,
                reason_code TEXT,
                explanation TEXT,
                expected_usd REAL,
                backing_sats INTEGER,
                sync_version INTEGER,
                response_envelope TEXT NOT NULL,
                response_amount_msat INTEGER NOT NULL,
                response_payment_id TEXT,
                response_status TEXT NOT NULL DEFAULT 'pending',
                response_attempts INTEGER NOT NULL DEFAULT 0,
                next_response_attempt_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
                created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
                resolved_at INTEGER,
                remote_user_channel_id TEXT
             );
             CREATE INDEX idx_trade_decisions_response_due
                ON trade_decisions(response_status, next_response_attempt_at);",
        ).unwrap();
        conn.execute(
            "INSERT INTO trade_decisions (
                inbound_payment_id, trade_id, channel_id, user_channel_id, counterparty,
                outcome, expected_usd, backing_sats, sync_version, response_envelope,
                response_amount_msat, response_payment_id, response_status,
                response_attempts, next_response_attempt_at, created_at, resolved_at
             ) VALUES (?1, ?2, ?3, 'user-channel', 'counterparty', 'accepted', 20.0,
                20000, 7, 'old-signed-sync', 1, ?4, 'succeeded', 1, 101, 100, 102)",
            params![payment_id, trade_id, "33".repeat(32), "44".repeat(32)],
        ).unwrap();
        drop(conn);

        let db = Database::open(directory.path()).unwrap();
        assert_eq!(db.trade_decision_by_payment(&payment_id).unwrap(), Some(TradeDecisionIdentity {
            inbound_payment_id: payment_id.clone(),
            trade_id: trade_id.clone(),
            request_hash: payment_id.clone(),
        }));
        let conn = db.conn.lock().unwrap();
        let (status, delivered_at): (String, Option<i64>) = conn.query_row(
            "SELECT response_status, delivered_at FROM trade_decisions
             WHERE inbound_payment_id = ?1",
            params![payment_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
        assert_eq!(status, "delivered");
        assert_eq!(delivered_at, Some(102));
        let columns = trade_decision_columns(&conn).unwrap();
        assert!(columns.contains("request_hash"));
        assert!(columns.contains("delivery_deadline"));
        assert!(!columns.contains("response_amount_msat"));
        drop(conn);

        assert!(db.persist_trade_rejection(
            &"55".repeat(32), &"66".repeat(32), &"77".repeat(32), &"88".repeat(32),
            "user-channel", "counterparty", "internal_failure", 200,
            "new-signed-rejection",
        ).unwrap());
        drop(db);

        let reopened = Database::open(directory.path()).unwrap();
        assert_eq!(reopened.due_trade_responses(200, 10).unwrap().len(), 1);
    }

    #[test]
    fn lsp_trade_acceptance_and_decision_commit_atomically() {
        let db = Database::open_in_memory().unwrap();
        let channel_id = "11".repeat(32);
        let trade_id = "22".repeat(32);
        let request_hash = "33".repeat(32);
        let payment_id = "44".repeat(32);
        db.save_channel(&channel_id, "user-channel-1", 10.0, 10_000, 5_000, None)
            .unwrap();

        db.conn
            .lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER reject_trade_decision BEFORE INSERT ON trade_decisions
                 BEGIN SELECT RAISE(ABORT, 'injected decision failure'); END;",
            )
            .unwrap();
        assert!(db
            .persist_trade_acceptance(
                &payment_id,
                &trade_id,
                &request_hash,
                &channel_id,
                "user-channel-1",
                "counterparty",
                20.0,
                20_000,
                4_000,
                1,
                100,
                "signed-sync",
            )
            .is_err());
        let unchanged = db.load_channel("user-channel-1").unwrap().unwrap();
        assert_eq!(unchanged.expected_usd, 10.0);
        assert_eq!(db.get_sync_version("user-channel-1").unwrap(), Some(0));
        assert!(db.trade_decision_by_payment(&payment_id).unwrap().is_none());

        db.conn
            .lock()
            .unwrap()
            .execute_batch("DROP TRIGGER reject_trade_decision")
            .unwrap();
        assert!(db
            .persist_trade_acceptance(
                &payment_id,
                &trade_id,
                &request_hash,
                &channel_id,
                "user-channel-1",
                "counterparty",
                20.0,
                20_000,
                4_000,
                1,
                100,
                "signed-sync",
            )
            .unwrap());
        let accepted = db.load_channel("user-channel-1").unwrap().unwrap();
        assert_eq!(accepted.expected_usd, 20.0);
        assert_eq!(db.get_sync_version("user-channel-1").unwrap(), Some(1));
        assert!(db.trade_decision_by_payment(&payment_id).unwrap().is_some());
        assert!(!db
            .persist_trade_acceptance(
                &payment_id,
                &trade_id,
                &request_hash,
                &channel_id,
                "user-channel-1",
                "counterparty",
                30.0,
                30_000,
                1_000,
                2,
                101,
                "different-sync",
            )
            .unwrap());
        assert_eq!(
            db.load_channel("user-channel-1")
                .unwrap()
                .unwrap()
                .expected_usd,
            20.0
        );
    }

    #[test]
    fn durable_trade_response_reserves_backoff_and_stops_after_delivery() {
        let db = Database::open_in_memory().unwrap();
        assert_eq!(Database::trade_response_delay_secs(1), 5);
        assert_eq!(Database::trade_response_delay_secs(2), 10);
        assert_eq!(Database::trade_response_delay_secs(100), 60 * 60);
        let payment_id = "55".repeat(32);
        assert!(db
            .persist_trade_rejection(
                &payment_id,
                &"66".repeat(32),
                &"77".repeat(32),
                &"88".repeat(32),
                "user-channel-1",
                "counterparty",
                "insufficient_capacity",
                100,
                "signed-rejection",
            )
            .unwrap());
        let due = db.due_trade_responses(100, 10).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].attempts, 0);
        assert!(db.reserve_trade_response_attempt(&payment_id, 0, 100).unwrap());
        assert!(db.due_trade_responses(104, 10).unwrap().is_empty());
        assert_eq!(db.due_trade_responses(105, 10).unwrap()[0].attempts, 1);

        assert!(db.reserve_trade_response_attempt(&payment_id, 1, 105).unwrap());
        let response_payment_id = "99".repeat(32);
        assert!(db
            .mark_trade_response_in_flight(&payment_id, &response_payment_id)
            .unwrap());
        assert_eq!(
            db.in_flight_trade_response_payment_ids().unwrap(),
            vec![response_payment_id.clone()]
        );
        assert!(db
            .mark_trade_response_failed(&response_payment_id, 106)
            .unwrap());
        assert!(db.due_trade_responses(114, 10).unwrap().is_empty());
        assert_eq!(db.due_trade_responses(115, 10).unwrap().len(), 1);

        assert!(db.reserve_trade_response_attempt(&payment_id, 2, 115).unwrap());
        assert!(db
            .mark_trade_response_in_flight(&payment_id, &response_payment_id)
            .unwrap());
        assert!(db
            .mark_trade_response_delivered(&response_payment_id, 116)
            .unwrap());
        assert!(db.due_trade_responses(i64::MAX / 2, 10).unwrap().is_empty());
    }

    #[test]
    fn trade_response_retry_survives_restart_then_abandons_and_prunes_details() {
        let directory = tempfile::tempdir().unwrap();
        let payment_id = "0a".repeat(32);
        {
            let db = Database::open(directory.path()).unwrap();
            assert!(db
                .persist_trade_rejection(
                    &payment_id,
                    &"0b".repeat(32),
                    &"0c".repeat(32),
                    &"0d".repeat(32),
                    "user-channel-1",
                    "counterparty",
                    "internal_failure",
                    100,
                    "signed-rejection",
                )
                .unwrap());
        }

        let db = Database::open(directory.path()).unwrap();
        assert_eq!(db.due_trade_responses(100, 10).unwrap().len(), 1);
        let deadline = 100 + crate::constants::TRADE_RESPONSE_RETRY_WINDOW_SECS as i64;
        assert_eq!(db.abandon_expired_trade_responses(deadline).unwrap(), 1);
        assert!(db.due_trade_responses(deadline, 10).unwrap().is_empty());
        assert!(db.trade_decision_by_payment(&payment_id).unwrap().is_some());

        let prune_at = 100 + crate::constants::TRADE_RESPONSE_DETAIL_RETENTION_SECS as i64;
        assert_eq!(db.prune_trade_response_details(prune_at).unwrap(), 1);
        let envelope: Option<String> = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT response_envelope FROM trade_decisions WHERE inbound_payment_id = ?1",
                params![payment_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(envelope, None);
        assert!(db.trade_decision_by_payment(&payment_id).unwrap().is_some());
    }

    fn prepare_correlated_trade(
        db: &Database,
        channel_id: &str,
        user_channel_id: &str,
        trade_id: &str,
        payment_id: &str,
        request_hash: &str,
    ) -> i64 {
        let payload = "exact signed payload";
        db.save_channel(channel_id, user_channel_id, 10.0, 10_000, 5_000, None)
            .unwrap();
        let row_id = db
            .record_prepared_trade(
                channel_id,
                trade_id,
                request_hash,
                payload,
                "sell",
                10.0,
                0.0001,
                100_000.0,
                0.1,
                100_000,
                20.0,
                20_000,
                100,
            )
            .unwrap();
        assert!(db.attach_trade_payment_id(row_id, payment_id).unwrap());
        row_id
    }

    #[test]
    fn correlated_trade_acceptance_appends_accounting_ledger_atomically() {
        let db = Database::open_in_memory().unwrap();
        let channel_id = "a1".repeat(32);
        let trade_id = "b1".repeat(32);
        let payment_id = "c1".repeat(32);
        let request_hash = crate::trade::request_hash(b"exact signed payload");
        let row_id = prepare_correlated_trade(
            &db, &channel_id, "user-channel-1", &trade_id, &payment_id, &request_hash,
        );

        let result = db
            .apply_correlated_trade_acceptance(
                "user-channel-1", 1, 20.0, 20_000, 5_000, row_id, &payment_id,
            )
            .unwrap();
        assert_eq!(result, CorrelatedTradeAcceptance {
            trade_resolved: true,
            allocation_applied: true,
        });
        let events = db
            .list_ledger_events(&LedgerQuery {
                identifier: Some("user-channel-1".to_owned()),
                limit: 20,
                ..Default::default()
            })
            .unwrap()
            .events;
        let sync = events
            .iter()
            .find(|event| event.event_type == "SYNC_V1_APPLIED")
            .unwrap();
        assert_eq!(sync.before.as_ref().unwrap().backing_sats, Some(10_000));
        assert_eq!(sync.after.as_ref().unwrap().backing_sats, Some(20_000));
        assert_eq!(sync.after.as_ref().unwrap().native_sats, Some(5_000));
        assert_eq!(sync.detail["trade_id"], trade_id);
    }

    #[test]
    fn correlated_acceptance_ledger_failure_rolls_back_trade_and_allocation() {
        let db = Database::open_in_memory().unwrap();
        let channel_id = "a2".repeat(32);
        let trade_id = "b2".repeat(32);
        let payment_id = "c2".repeat(32);
        let request_hash = crate::trade::request_hash(b"exact signed payload");
        let row_id = prepare_correlated_trade(
            &db, &channel_id, "user-channel-1", &trade_id, &payment_id, &request_hash,
        );
        db.conn.lock().unwrap().execute_batch(
            "CREATE TRIGGER inject_correlated_sync_ledger_failure
             BEFORE INSERT ON ledger_events
             WHEN NEW.event_type = 'SYNC_V1_APPLIED'
             BEGIN SELECT RAISE(ABORT, 'injected ledger failure'); END;",
        ).unwrap();

        assert!(db
            .apply_correlated_trade_acceptance(
                "user-channel-1", 1, 20.0, 20_000, 5_000, row_id, &payment_id,
            )
            .is_err());
        let channel = db.load_channel("user-channel-1").unwrap().unwrap();
        assert_eq!(channel.expected_usd, 10.0);
        assert_eq!(channel.backing_sats, 10_000);
        assert_eq!(db.get_sync_version("user-channel-1").unwrap(), Some(0));
        assert_eq!(
            db.get_trade_by_correlation(&trade_id, &payment_id, &request_hash)
                .unwrap()
                .unwrap()
                .status,
            "awaiting_result"
        );
    }

    #[test]
    fn desktop_unknown_trade_accepts_late_older_correlated_sync_without_rollback() {
        let db = Database::open_in_memory().unwrap();
        let channel_id = "aa".repeat(32);
        let trade_id = "bb".repeat(32);
        let payment_id = "cc".repeat(32);
        let request_hash = crate::trade::request_hash(b"exact signed payload");
        let row_id = prepare_correlated_trade(
            &db, &channel_id, "user-channel-1", &trade_id, &payment_id, &request_hash,
        );
        assert!(db
            .apply_sync_if_newer("user-channel-1", 2, 30.0, 30_000, 7_000)
            .unwrap());
        assert_eq!(db.mark_unresolved_trades_unknown(100).unwrap(), 1);

        let result = db
            .apply_correlated_trade_acceptance(
                "user-channel-1",
                1,
                20.0,
                20_000,
                4_000,
                row_id,
                &payment_id,
            )
            .unwrap();
        assert!(result.trade_resolved);
        assert!(!result.allocation_applied);
        let current = db.load_channel("user-channel-1").unwrap().unwrap();
        assert_eq!(db.get_sync_version("user-channel-1").unwrap(), Some(2));
        assert_eq!(current.expected_usd, 30.0);
        assert_eq!(
            db.get_trade_by_correlation(&trade_id, &payment_id, &request_hash)
                .unwrap()
                .unwrap()
                .status,
            "accepted"
        );
    }

    #[test]
    fn rejected_trade_cannot_later_apply_a_conflicting_acceptance() {
        let db = Database::open_in_memory().unwrap();
        let channel_id = "da".repeat(32);
        let trade_id = "db".repeat(32);
        let payment_id = "dc".repeat(32);
        let payload = "signed request";
        let request_hash = crate::trade::request_hash(payload.as_bytes());
        db.save_channel(&channel_id, "user-channel-1", 10.0, 10_000, 5_000, None)
            .unwrap();
        let row_id = db
            .record_prepared_trade(
                &channel_id,
                &trade_id,
                &request_hash,
                payload,
                "sell",
                10.0,
                0.0001,
                100_000.0,
                0.1,
                100_000,
                20.0,
                20_000,
                1_000,
            )
            .unwrap();
        assert!(db.attach_trade_payment_id(row_id, &payment_id).unwrap());
        assert!(db
            .mark_trade_rejected(
                row_id,
                &payment_id,
                "insufficient_capacity",
                100,
            )
            .unwrap());
        let result = db
            .apply_correlated_trade_acceptance(
                "user-channel-1",
                1,
                20.0,
                20_000,
                4_000,
                row_id,
                &payment_id,
            )
            .unwrap();
        assert_eq!(
            result,
            CorrelatedTradeAcceptance {
                trade_resolved: false,
                allocation_applied: false,
            }
        );
        let channel = db.load_channel("user-channel-1").unwrap().unwrap();
        assert_eq!(channel.expected_usd, 10.0);
        assert_eq!(channel.backing_sats, 10_000);
    }

    #[test]
    fn inbound_sync_replay_cannot_overwrite_newer_state() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel("channel-1", "user-channel-1", 10.0, 10_000, 5_000, None)
            .unwrap();

        assert!(db
            .apply_sync_if_newer("user-channel-1", 2, 20.0, 20_000, 4_000)
            .unwrap());
        assert!(!db
            .apply_sync_if_newer("user-channel-1", 2, 12.0, 12_000, 1_000)
            .unwrap());
        assert!(!db
            .apply_sync_if_newer("user-channel-1", 1, 11.0, 11_000, 2_000)
            .unwrap());
        assert!(!db
            .apply_sync_if_newer("user-channel-1", 3, 30.0, u64::MAX, 0)
            .unwrap());

        let channel = db.load_channel("user-channel-1").unwrap().unwrap();
        assert_eq!(channel.expected_usd, 20.0);
        assert_eq!(channel.backing_sats, 20_000);
        assert_eq!(channel.native_sats, 4_000);
        assert_eq!(db.get_sync_version("user-channel-1").unwrap(), Some(2));
    }

    #[test]
    fn inbound_sync_for_missing_channel_is_an_error() {
        let db = Database::open_in_memory().unwrap();
        assert!(matches!(
            db.apply_sync_if_newer("missing", 1, 10.0, 10_000, 5_000),
            Err(rusqlite::Error::QueryReturnedNoRows)
        ));
    }

    #[test]
    fn test_payment_backing_delta_is_applied_once() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel("channel-1", "user-channel-1", 100.0, 1_000, 0, None)
            .unwrap();

        let first = db
            .record_payment_and_maybe_update_backing(
                Some("payment-1"),
                "stability",
                "received",
                100_000,
                Some(1.0),
                Some(100_000.0),
                "completed",
                Some("user-channel-1"),
                Some(100),
            )
            .unwrap();
        assert!(first.is_new);
        assert_eq!(first.new_backing, Some(1_100));
        assert!(!first.clamped);
        assert_eq!(
            db.load_channel("user-channel-1")
                .unwrap()
                .unwrap()
                .backing_sats,
            1_100
        );

        let duplicate = db
            .record_payment_and_maybe_update_backing(
                Some("payment-1"),
                "stability",
                "received",
                100_000,
                Some(1.0),
                Some(100_000.0),
                "completed",
                Some("user-channel-1"),
                Some(100),
            )
            .unwrap();
        assert!(!duplicate.is_new);
        assert_eq!(duplicate.new_backing, None);
        assert_eq!(
            db.load_channel("user-channel-1")
                .unwrap()
                .unwrap()
                .backing_sats,
            1_100
        );

        let second = db
            .record_payment_and_maybe_update_backing(
                Some("payment-2"),
                "stability",
                "received",
                50_000,
                Some(0.5),
                Some(100_000.0),
                "completed",
                Some("user-channel-1"),
                Some(50),
            )
            .unwrap();
        assert!(second.is_new);
        assert_eq!(second.new_backing, Some(1_150));
        assert_eq!(
            db.load_channel("user-channel-1")
                .unwrap()
                .unwrap()
                .backing_sats,
            1_150
        );
    }

    #[test]
    fn test_payment_backing_delta_clamps_at_zero() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel("channel-1", "user-channel-1", 100.0, 1_000, 0, None)
            .unwrap();

        let result = db
            .record_payment_and_maybe_update_backing(
                Some("payment-neg"),
                "stability",
                "sent",
                100_000,
                Some(1.0),
                Some(100_000.0),
                "completed",
                Some("user-channel-1"),
                Some(-5_000),
            )
            .unwrap();
        assert!(result.is_new);
        assert!(result.clamped);
        assert_eq!(result.new_backing, Some(0));
        assert_eq!(
            db.load_channel("user-channel-1")
                .unwrap()
                .unwrap()
                .backing_sats,
            0
        );
    }

    #[test]
    fn failed_stability_payment_restores_its_optimistic_backing() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel("channel-1", "user-channel-1", 100.0, 120_000, 20_000, None)
            .unwrap();
        db.record_pending_stability_payment(
            "stability-1",
            20_000_000,
            Some(20.0),
            100_000.0,
            "counterparty",
            "channel-1",
            "user-channel-1",
            100.0,
            120_000,
            100_000,
            20_000,
            None,
        )
        .unwrap();
        assert_eq!(
            db.load_channel("user-channel-1")
                .unwrap()
                .unwrap()
                .backing_sats,
            100_000
        );

        let rollback = db
            .fail_pending_stability_payment("stability-1")
            .unwrap()
            .unwrap();
        assert!(rollback.restored);
        assert_eq!(rollback.backing_sats_before, Some(120_000));
        assert_eq!(rollback.backing_sats_after, Some(100_000));
        assert_eq!(
            db.load_channel("user-channel-1")
                .unwrap()
                .unwrap()
                .backing_sats,
            120_000
        );
        assert_eq!(db.get_recent_payments(1).unwrap()[0].status, "failed");
        assert!(db
            .fail_pending_stability_payment("stability-1")
            .unwrap()
            .is_none());
    }

    #[test]
    fn late_stability_failure_does_not_overwrite_newer_allocation() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel("channel-1", "user-channel-1", 100.0, 120_000, 20_000, None)
            .unwrap();
        db.record_pending_stability_payment(
            "stability-1",
            20_000_000,
            Some(20.0),
            100_000.0,
            "counterparty",
            "channel-1",
            "user-channel-1",
            100.0,
            120_000,
            100_000,
            20_000,
            None,
        )
        .unwrap();
        db.save_channel("channel-1", "user-channel-1", 80.0, 80_000, 40_000, None)
            .unwrap();

        let rollback = db
            .fail_pending_stability_payment("stability-1")
            .unwrap()
            .unwrap();
        assert!(!rollback.restored);
        let channel = db.load_channel("user-channel-1").unwrap().unwrap();
        assert_eq!(channel.expected_usd, 80.0);
        assert_eq!(channel.backing_sats, 80_000);
    }

    #[test]
    fn test_payment_backing_missing_channel_row_is_distinct_error() {
        let db = Database::open_in_memory().unwrap();

        let err = db
            .record_payment_and_maybe_update_backing(
                Some("payment-orphan"),
                "stability",
                "received",
                100_000,
                Some(1.0),
                Some(100_000.0),
                "completed",
                Some("no-such-channel"),
                Some(100),
            )
            .unwrap_err();
        assert!(is_missing_channel_row(&err));
        // Transaction rolled back — the payment row must not exist either,
        // so a retry after recreating the channel row succeeds.
        assert!(!db.payment_exists("payment-orphan").unwrap());
    }

    #[test]
    fn outgoing_reconciliation_commits_once_across_event_replay() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel("channel-1", "user-channel-1", 50.0, 50_000, 10_000, None)
            .unwrap();
        let payment_db_id = db
            .record_payment(
                Some("payment-1"),
                "lightning",
                "sent",
                20_000_000,
                Some(20.0),
                Some(100_000.0),
                None,
                "pending",
                None,
                None,
            )
            .unwrap();

        assert!(db
            .persist_outgoing_reconciliation(
                "payment-1",
                Some(payment_db_id),
                Some(12_000),
                "channel-1",
                "user-channel-1",
                40.0,
                40_000,
                0,
                None,
                Some(100_000.0),
            )
            .unwrap());

        // Simulate restart replay: the in-memory row id is gone and the caller proposes a
        // different state. The durable marker must keep the first committed state unchanged.
        assert!(!db
            .persist_outgoing_reconciliation(
                "payment-1",
                None,
                Some(12_000),
                "channel-1",
                "user-channel-1",
                1.0,
                1,
                1,
                None,
                Some(100_000.0),
            )
            .unwrap());

        let channel = db.load_channel("user-channel-1").unwrap().unwrap();
        assert!((channel.expected_usd - 40.0).abs() < 1e-9);
        assert_eq!(channel.backing_sats, 40_000);
        assert_eq!(channel.native_sats, 0);
        let payments = db.get_recent_payments(1).unwrap();
        assert_eq!(payments[0].status, "completed");
        assert_eq!(payments[0].fee_msat, 12_000);
    }

    #[test]
    fn outgoing_reconciliation_failure_rolls_back_marker_payment_and_channel() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel("channel-1", "user-channel-1", 50.0, 50_000, 10_000, None)
            .unwrap();
        let payment_db_id = db
            .record_payment(
                Some("payment-rollback"),
                "lightning",
                "sent",
                20_000_000,
                Some(20.0),
                Some(100_000.0),
                None,
                "pending",
                None,
                None,
            )
            .unwrap();
        db.conn
            .lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER fail_outgoing_channel_save
                 BEFORE UPDATE ON channels
                 BEGIN SELECT RAISE(ABORT, 'forced channel save failure'); END;",
            )
            .unwrap();

        assert!(db
            .persist_outgoing_reconciliation(
                "payment-rollback",
                Some(payment_db_id),
                Some(12_000),
                "channel-1",
                "user-channel-1",
                40.0,
                40_000,
                0,
                None,
                Some(100_000.0),
            )
            .is_err());

        let channel = db.load_channel("user-channel-1").unwrap().unwrap();
        assert!((channel.expected_usd - 50.0).abs() < 1e-9);
        assert_eq!(channel.backing_sats, 50_000);
        assert_eq!(channel.native_sats, 10_000);
        let conn = db.conn.lock().unwrap();
        let (status, reconciled): (String, i64) = conn
            .query_row(
                "SELECT status, stable_reconciled FROM payments WHERE id = ?1",
                params![payment_db_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "pending");
        assert_eq!(reconciled, 0);
    }

    #[test]
    fn test_save_channel_preserving_backing() {
        let db = Database::open_in_memory().unwrap();
        // No row yet — signals false so the caller can fall back to save_channel
        assert!(!db
            .save_channel_preserving_backing("ch1", "uch1", 50.0, 10_000, None)
            .unwrap());

        db.save_channel("ch1", "uch1", 50.0, 50_000, 10_000, None)
            .unwrap();
        assert!(db
            .save_channel_preserving_backing("ch1", "uch1", 75.0, 20_000, Some("n"))
            .unwrap());

        let loaded = db.load_channel("uch1").unwrap().unwrap();
        assert!((loaded.expected_usd - 75.0).abs() < 0.001);
        assert_eq!(loaded.backing_sats, 50_000); // untouched
        assert_eq!(loaded.native_sats, 20_000);
        assert_eq!(loaded.note, Some("n".to_string()));
    }

    #[test]
    fn test_channel_upsert() {
        let db = Database::open_in_memory().unwrap();

        db.save_channel("ch1", "uch1", 50.0, 50_000, 10_000, None)
            .unwrap();
        // Same user_channel_id, new channel_id (simulates splice)
        db.save_channel("ch2", "uch1", 100.0, 100_000, 20_000, Some("updated"))
            .unwrap();

        let loaded = db.load_channel("uch1").unwrap().unwrap();
        assert_eq!(loaded.channel_id, "ch2"); // channel_id updated
        assert!((loaded.expected_usd - 100.0).abs() < 0.001);
        assert_eq!(loaded.backing_sats, 100_000);
        assert_eq!(loaded.native_sats, 20_000);
    }

    #[test]
    fn test_mark_channel_closed_excludes_from_load_all() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel("ch_a", "uch_a", 10.0, 1000, 0, None)
            .unwrap();
        db.save_channel("ch_b", "uch_b", 20.0, 2000, 0, None)
            .unwrap();
        assert_eq!(db.load_all_channels().unwrap().len(), 2);

        db.mark_channel_closed("uch_a").unwrap();

        let active = db.load_all_channels().unwrap();
        assert_eq!(
            active.len(),
            1,
            "closed channel must be excluded from load_all_channels"
        );
        assert_eq!(active[0].user_channel_id, "uch_b");

        let all = db.load_all_channels_including_closed().unwrap();
        assert_eq!(all.len(), 2, "closed channel must still exist in DB");
    }

    #[test]
    fn test_save_channel_reactivates_closed_row() {
        // A row marked closed by mistake (e.g. transient gRPC blip) must
        // re-activate the next time we save it.
        let db = Database::open_in_memory().unwrap();
        db.save_channel("ch_x", "uch_x", 50.0, 5000, 0, None)
            .unwrap();
        db.mark_channel_closed("uch_x").unwrap();
        assert!(db.load_all_channels().unwrap().is_empty());

        db.save_channel("ch_x", "uch_x", 75.0, 7500, 0, Some("revived"))
            .unwrap();

        let active = db.load_all_channels().unwrap();
        assert_eq!(active.len(), 1, "save_channel must clear closed_at");
        assert!((active[0].expected_usd - 75.0).abs() < 0.001);
        assert_eq!(active[0].note.as_deref(), Some("revived"));
    }

    #[test]
    fn test_mark_channel_closed_is_idempotent() {
        // Calling mark_channel_closed twice must preserve the original
        // close timestamp, not overwrite it.
        let db = Database::open_in_memory().unwrap();
        db.save_channel("ch_y", "uch_y", 10.0, 1000, 0, None)
            .unwrap();

        db.mark_channel_closed("uch_y").unwrap();
        // Read the closed_at value directly so we can compare across calls.
        let conn = db.conn.lock().unwrap();
        let first_ts: i64 = conn
            .query_row(
                "SELECT closed_at FROM channels WHERE user_channel_id = ?1",
                params!["uch_y"],
                |r| r.get(0),
            )
            .unwrap();
        drop(conn);

        // Sleep a beat so the wall clock advances past 1s resolution, then mark closed again.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        db.mark_channel_closed("uch_y").unwrap();

        let conn = db.conn.lock().unwrap();
        let second_ts: i64 = conn
            .query_row(
                "SELECT closed_at FROM channels WHERE user_channel_id = ?1",
                params!["uch_y"],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(first_ts, second_ts, "closed_at must not be overwritten");
    }

    #[test]
    fn test_record_and_get_trades() {
        let db = Database::open_in_memory().unwrap();

        db.record_trade(
            "ch1",
            "buy",
            25.0,
            0.00025,
            100000.0,
            0.25,
            75.0,
            Some(75_000),
            Some("pay123"),
            "completed",
        )
        .unwrap();

        db.record_trade(
            "ch1",
            "sell",
            10.0,
            0.000099,
            101000.0,
            0.10,
            60.0,
            Some(59_405),
            Some("pay456"),
            "completed",
        )
        .unwrap();

        let trades = db.get_recent_trades(10).unwrap();
        assert_eq!(trades.len(), 2);
        assert_eq!(trades[0].action, "sell"); // Most recent first
        assert_eq!(trades[1].action, "buy");
    }

    #[test]
    fn pending_full_buy_recovers_exact_zero_allocation() {
        let db = Database::open_in_memory().unwrap();
        db.record_trade(
            "ch1",
            "buy",
            25.0,
            0.00025,
            100_000.0,
            0.25,
            0.0,
            Some(0),
            Some("pending-full-buy"),
            "pending",
        )
        .unwrap();

        let pending = db
            .get_pending_trade_by_payment_id("pending-full-buy")
            .unwrap()
            .expect("new exact-allocation trades must recover even when the target is zero");
        assert_eq!(pending.new_expected_usd, 0.0);
        assert_eq!(pending.new_backing_sats, Some(0));
    }

    #[test]
    fn pending_trade_matches_expected_target_and_payment_id_remains_classified() {
        let db = Database::open_in_memory().unwrap();
        let trade_id = db
            .record_trade(
                "ch1",
                "sell",
                10.0,
                0.0001,
                100_000.0,
                0.10,
                60.0,
                Some(60_000),
                Some("trade-payment"),
                "pending",
            )
            .unwrap();

        let matched = db
            .get_pending_trade_by_expected_usd(60.0)
            .unwrap()
            .expect("wallet-authored target must match even when peer backing differs");
        assert_eq!(matched.id, trade_id);
        assert!(db
            .get_pending_trade_by_expected_usd(60.01)
            .unwrap()
            .is_none());
        assert!(db.is_trade_payment("trade-payment").unwrap());

        db.update_trade_status(trade_id, "completed").unwrap();
        assert!(db.is_trade_payment("trade-payment").unwrap());
        assert!(db
            .get_pending_trade_by_expected_usd(60.0)
            .unwrap()
            .is_none());
    }

    #[test]
    fn inbound_sync_atomically_completes_matching_trade() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel("channel-1", "user-channel-1", 10.0, 10_000, 5_000, None)
            .unwrap();
        let trade_id = db
            .record_trade(
                "user-channel-1",
                "sell",
                10.0,
                0.0001,
                100_000.0,
                0.10,
                20.0,
                Some(20_000),
                Some("trade-payment"),
                "pending",
            )
            .unwrap();

        assert!(db
            .apply_sync_if_newer_and_complete_trade(
                "user-channel-1",
                1,
                20.0,
                20_000,
                4_000,
                Some(trade_id),
            )
            .unwrap());
        assert!(db
            .get_pending_trade_by_payment_id("trade-payment")
            .unwrap()
            .is_none());
        assert!(db.is_trade_payment("trade-payment").unwrap());
        let channel = db.load_channel("user-channel-1").unwrap().unwrap();
        assert_eq!(channel.expected_usd, 20.0);
        assert_eq!(channel.backing_sats, 20_000);
    }

    #[test]
    fn test_record_and_get_price_history() {
        let db = Database::open_in_memory().unwrap();

        db.record_price(100000.0, Some("test")).unwrap();
        db.record_price(100500.0, Some("test")).unwrap();

        let history = db.get_price_history(24).unwrap();
        assert_eq!(history.len(), 2);
    }

    #[test]
    fn test_load_nonexistent_channel() {
        let db = Database::open_in_memory().unwrap();
        let result = db.load_channel("nonexistent").unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn user_channel_id_by_channel_id_roundtrips() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel("chan_x", "42", 0.0, 0, 0, None).unwrap();
        assert_eq!(db.get_user_channel_id_by_channel_id("chan_x").unwrap(), Some("42".to_string()));
        assert_eq!(
            db.get_active_user_channel_id_by_channel_id("chan_x").unwrap(),
            Some("42".to_string())
        );
        assert_eq!(db.get_user_channel_id_by_channel_id("missing").unwrap(), None);
        assert_eq!(db.get_active_user_channel_id_by_channel_id("missing").unwrap(), None);

        db.mark_channel_closed("42").unwrap();
        assert_eq!(
            db.get_user_channel_id_by_channel_id("chan_x").unwrap(),
            Some("42".to_string())
        );
        assert_eq!(db.get_active_user_channel_id_by_channel_id("chan_x").unwrap(), None);
    }

    #[test]
    fn ledger_schema_migrates_existing_database_and_keeps_indexes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(DB_FILENAME);
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "CREATE TABLE channels (
                channel_id TEXT PRIMARY KEY,
                expected_usd REAL NOT NULL DEFAULT 0.0,
                note TEXT,
                created_at INTEGER NOT NULL DEFAULT 0,
                updated_at INTEGER NOT NULL DEFAULT 0
             )",
            [],
        )
        .unwrap();
        drop(conn);

        let db = Database::open(dir.path()).unwrap();
        let conn = db.conn.lock().unwrap();
        for name in ["ledger_events", "ledger_event_refs", "ledger_metadata"] {
            let exists: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                    params![name],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(exists, "missing table {name}");
        }
        let plan = conn
            .prepare("EXPLAIN QUERY PLAN SELECT event_id FROM ledger_event_refs WHERE value = ?1")
            .unwrap()
            .query_map(params!["exact"], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<SqliteResult<Vec<_>>>()
            .unwrap()
            .join(" ");
        assert!(plan.contains("idx_ledger_refs_exact"), "query plan was {plan}");
    }

    #[test]
    fn ledger_reference_migration_backfills_plural_identifier_arrays_once() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "DELETE FROM ledger_metadata WHERE key = 'ledger_ref_backfill_v2_plural_ids'",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO ledger_events
                    (event_type, category, severity, status, source, completeness,
                     occurred_at_ms, detail_json)
                 VALUES ('PEER_CONNECTED', 'peer', 'info', 'observed', 'lsp', 'legacy',
                         1, ?1)",
                params![serde_json::json!({
                    "user_channel_ids": ["stable-a", "stable-b"],
                    "counterparty_node_id": "peer-node"
                })
                .to_string()],
            )
            .unwrap();
        }
        drop(db);

        let reopened = Database::open(dir.path()).unwrap();
        for identifier in ["stable-a", "stable-b", "peer-node"] {
            let page = reopened
                .list_ledger_events(&LedgerQuery {
                    identifier: Some(identifier.to_owned()),
                    limit: 10,
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(page.events.len(), 1, "missing backfilled ref for {identifier}");
        }
        drop(reopened);

        let reopened_again = Database::open(dir.path()).unwrap();
        let conn = reopened_again.conn.lock().unwrap();
        let ref_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM ledger_event_refs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(ref_count, 3);
        let metadata_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM ledger_metadata
                 WHERE key = 'ledger_ref_backfill_v2_plural_ids'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(metadata_count, 1);
    }

    #[test]
    fn ledger_multi_reference_exact_lookup_dedup_and_pagination() {
        let db = Database::open_in_memory().unwrap();
        let mut first = LedgerEventDraft::from_audit_event(
            "SPLICE_RECONSTRUCTED",
            serde_json::json!({
                "dedup_key": "splice-1",
                "user_channel_id": "stable-42",
                "channel_id": "physical-old",
                "previous": {"channel_id": "physical-new"},
                "txid": "funding-tx"
            }),
        );
        first.refs.push(LedgerRef::new("channel_id", "physical-new"));
        let one = db.append_ledger_event(&first).unwrap();
        let replay = db.append_ledger_event(&first).unwrap();
        assert!(one.inserted);
        assert!(!replay.inserted);
        assert_eq!(one.event_id, replay.event_id);

        for index in 0..6 {
            db.append_ledger_event(&LedgerEventDraft::from_audit_event(
                "OPERATOR_NOTE_EDITED",
                serde_json::json!({"correlation_id": format!("corr-{index}")}),
            ))
            .unwrap();
        }

        for identifier in ["stable-42", "physical-old", "physical-new", "funding-tx"] {
            let page = db
                .list_ledger_events(&LedgerQuery {
                    identifier: Some(identifier.to_owned()),
                    limit: 50,
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(page.events.len(), 1, "lookup failed for {identifier}");
            assert_eq!(page.events[0].id, one.event_id);
        }
        assert!(db
            .list_ledger_events(&LedgerQuery {
                identifier: Some("physical".to_owned()),
                limit: 50,
                ..Default::default()
            })
            .unwrap()
            .events
            .is_empty());
        let filtered = db
            .list_ledger_events(&LedgerQuery {
                category: Some("channel".to_owned()),
                status: Some("observed".to_owned()),
                completeness: Some("reconstructed".to_owned()),
                limit: 50,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(filtered.events.len(), 1);
        assert_eq!(filtered.events[0].id, one.event_id);

        let newest = db
            .list_ledger_events(&LedgerQuery { limit: 3, ..Default::default() })
            .unwrap();
        assert_eq!(newest.events.len(), 3);
        assert!(newest.events.windows(2).all(|pair| pair[0].id < pair[1].id));
        let older = db
            .list_ledger_events(&LedgerQuery {
                before: newest.next_cursor,
                limit: 3,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(older.events.len(), 3);
        assert!(older.events.last().unwrap().id < newest.events.first().unwrap().id);
    }

    #[test]
    fn ledger_pagination_follows_timeline_not_insertion_order() {
        let db = Database::open_in_memory().unwrap();
        for occurred_at_ms in [100, 400, 200, 300] {
            let mut draft = LedgerEventDraft::from_audit_event(
                "OPERATOR_NOTE_EDITED",
                serde_json::json!({"correlation_id": format!("at-{occurred_at_ms}")}),
            );
            draft.occurred_at_ms = occurred_at_ms;
            db.append_ledger_event(&draft).unwrap();
        }

        let newest = db
            .list_ledger_events(&LedgerQuery { limit: 2, ..Default::default() })
            .unwrap();
        assert_eq!(
            newest
                .events
                .iter()
                .map(|event| event.occurred_at_ms)
                .collect::<Vec<_>>(),
            vec![300, 400]
        );
        let older = db
            .list_ledger_events(&LedgerQuery {
                before: newest.next_cursor,
                limit: 2,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            older
                .events
                .iter()
                .map(|event| event.occurred_at_ms)
                .collect::<Vec<_>>(),
            vec![100, 200]
        );
    }

    #[test]
    fn ledger_overview_counts_identifier_scope_and_current_channel_state() {
        let db = Database::open_in_memory().unwrap();
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO channels
                    (channel_id, user_channel_id, expected_usd, stable_sats, native_sats, updated_at)
                 VALUES ('physical', 'stable-42', 99.0, 90, 9, 77)",
                [],
            )
            .unwrap();
        }
        for (index, completeness) in [
            LedgerCompleteness::Observed,
            LedgerCompleteness::Reconstructed,
            LedgerCompleteness::Legacy,
            LedgerCompleteness::Gap,
        ]
        .into_iter()
        .enumerate()
        {
            let mut draft = LedgerEventDraft::from_audit_event(
                "PAYMENT_NOTE",
                serde_json::json!({"user_channel_id": "stable-42"}),
            );
            draft.occurred_at_ms = 1_000 + index as i64;
            draft.completeness = completeness;
            draft.category = if index == 0 { "payment" } else { "system" }.to_owned();
            db.append_ledger_event(&draft).unwrap();
        }
        db.append_ledger_event(&LedgerEventDraft::from_audit_event(
            "PAYMENT_NOTE",
            serde_json::json!({"user_channel_id": "stable-420"}),
        ))
        .unwrap();

        let page = db
            .list_ledger_events(&LedgerQuery {
                identifier: Some("stable-42".to_owned()),
                category: Some("payment".to_owned()),
                limit: 2,
                ..Default::default()
            })
            .unwrap();
        let overview = page.overview;
        assert_eq!(overview.total_events, 4);
        assert_eq!(overview.matching_events, 1);
        assert_eq!(overview.oldest_occurred_at_ms, Some(1_000));
        assert_eq!(overview.newest_occurred_at_ms, Some(1_003));
        assert_eq!(overview.observed_events, 1);
        assert_eq!(overview.reconstructed_events, 1);
        assert_eq!(overview.legacy_events, 1);
        assert_eq!(overview.gap_events, 1);
        assert_eq!(
            overview.latest_accounting_source.as_deref(),
            Some("channels")
        );
        assert_eq!(overview.latest_accounting_at_ms, Some(77_000));
        let state = overview.latest_accounting.unwrap();
        assert_eq!(state.expected_usd, Some(99.0));
        assert_eq!(state.backing_sats, Some(90));
        assert_eq!(state.native_sats, Some(9));
        assert_eq!(state.live_receiver_sats, Some(99));
    }

    #[test]
    fn non_user_identifier_uses_newest_complete_exact_snapshot_only() {
        let db = Database::open_in_memory().unwrap();
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO channels
                    (channel_id, user_channel_id, expected_usd, stable_sats, native_sats, updated_at)
                 VALUES ('physical', 'stable-42', 99.0, 90, 9, 77)",
                [],
            )
            .unwrap();
        }
        let mut complete = LedgerEventDraft::from_audit_event(
            "CHANNEL_RECONSTRUCTED",
            serde_json::json!({"channel_id": "physical"}),
        );
        complete.occurred_at_ms = 5_000;
        complete.after = Some(AccountingSnapshot {
            expected_usd: Some(12.0),
            backing_sats: Some(12),
            native_sats: Some(3),
            live_receiver_sats: Some(15),
            btc_price: Some(80_000.0),
            ..Default::default()
        });
        db.append_ledger_event(&complete).unwrap();

        let mut newer_partial = LedgerEventDraft::from_audit_event(
            "CHANNEL_NOTE",
            serde_json::json!({"channel_id": "physical"}),
        );
        newer_partial.occurred_at_ms = 6_000;
        newer_partial.after = Some(AccountingSnapshot {
            backing_sats: Some(100),
            ..Default::default()
        });
        db.append_ledger_event(&newer_partial).unwrap();

        let overview = db
            .list_ledger_events(&LedgerQuery {
                identifier: Some("physical".to_owned()),
                limit: 10,
                ..Default::default()
            })
            .unwrap()
            .overview;
        assert_eq!(overview.latest_accounting_source.as_deref(), Some("ledger"));
        assert_eq!(overview.latest_accounting_at_ms, Some(5_000));
        assert_eq!(overview.latest_accounting.unwrap().expected_usd, Some(12.0));
    }

    #[test]
    fn legacy_jsonl_imports_valid_rows_once_and_leaves_malformed_raw() {
        let db = Database::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit_log.txt");
        let raw = concat!(
            "{\"ts\":\"2025-01-01T00:00:00Z\",\"event\":\"CHANNEL_READY\",\"data\":{\"user_channel_id\":\"42\",\"channel_id\":\"aa\"}}\n",
            "not-json\n",
            "{\"ts\":\"2025-01-02T00:00:00Z\",\"event\":\"PAYMENT_SETTLED\",\"data\":{\"payment_id\":\"pay\"}}\n",
            "{\"data\":{}}\n"
        );
        std::fs::write(&path, raw).unwrap();

        let report = db.import_legacy_audit_log(&path).unwrap();
        assert_eq!(report.imported, 2);
        assert_eq!(report.skipped, 2);
        assert!(!report.already_imported);
        let replay = db.import_legacy_audit_log(&path).unwrap();
        assert!(replay.already_imported);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);

        let page = db
            .list_ledger_events(&LedgerQuery {
                completeness: Some("legacy".to_owned()),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(page.events.len(), 2);
        assert!(page.events.iter().all(|event| event.completeness == LedgerCompleteness::Legacy));
        assert_eq!(db
            .list_ledger_events(&LedgerQuery {
                identifier: Some("42".to_owned()),
                limit: 10,
                ..Default::default()
            })
            .unwrap()
            .events
            .len(), 1);
    }

    #[test]
    fn legacy_jsonl_import_skips_invalid_utf8_without_failing() {
        let db = Database::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit_log.txt");
        let mut raw = br#"{"event":"CHANNEL_READY","data":{"user_channel_id":"42"}}
"#
        .to_vec();
        raw.extend_from_slice(b"\xff\xfe\n");
        std::fs::write(&path, raw).unwrap();

        let report = db.import_legacy_audit_log(&path).unwrap();
        assert_eq!(report.imported, 1);
        assert_eq!(report.skipped, 1);
    }

    #[test]
    fn stability_payment_ledger_failure_rolls_back_payment_and_accounting() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel("physical", "stable", 10.0, 10_000, 5_000, None)
            .unwrap();
        {
            let conn = db.conn.lock().unwrap();
            conn.execute_batch(
                "CREATE TRIGGER inject_stability_ledger_failure
                 BEFORE INSERT ON ledger_events
                 BEGIN SELECT RAISE(ABORT, 'injected ledger failure'); END;",
            )
            .unwrap();
        }

        assert!(db
            .record_pending_stability_payment(
                "payment", 1_000_000, Some(1.0), 100_000.0, "counterparty", "physical",
                "stable", 10.0, 10_000, 9_000, 5_000, None,
            )
            .is_err());
        assert!(!db.payment_exists("payment").unwrap());
        assert_eq!(db.load_channel("stable").unwrap().unwrap().backing_sats, 10_000);
    }

    #[test]
    fn failed_settlement_ledger_failure_rolls_back_the_rollback() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel("physical", "stable", 10.0, 10_000, 5_000, None)
            .unwrap();
        db.record_stability_settlement_with_rollback(
            "payment", "stable", "physical", 10_000, 9_000, 5_000, 10.0, 0,
            1_000_000, "lsp_to_user", "counterparty", None,
        )
        .unwrap();
        {
            let conn = db.conn.lock().unwrap();
            conn.execute_batch(
                "CREATE TRIGGER inject_rollback_ledger_failure
                 BEFORE INSERT ON ledger_events
                 BEGIN SELECT RAISE(ABORT, 'injected ledger failure'); END;",
            )
            .unwrap();
        }

        assert!(db.rollback_failed_stability_settlement("payment").is_err());
        assert_eq!(db.load_channel("stable").unwrap().unwrap().backing_sats, 9_000);
        let outcome: String = db.conn.lock().unwrap().query_row(
            "SELECT outcome FROM settlement_payments WHERE payment_id = 'payment'",
            [],
            |row| row.get(0),
        ).unwrap();
        assert_eq!(outcome, "pending");
    }

    fn top_up_in_flight(db: &Database, user_channel_id: &str) {
        assert!(db
            .record_stability_top_up_in_flight("top-up", user_channel_id, "physical", 2_500, 10.0, 10_000, 5_000, 2_500_000, "lsp_to_user", "counterparty")
            .unwrap());
    }

    fn settlement_outcome(db: &Database) -> String {
        db.conn.lock().unwrap()
            .query_row("SELECT outcome FROM settlement_payments WHERE payment_id = 'top-up'", [], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn top_up_reaches_the_books_only_when_claimed_and_only_once() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel("physical", "stable", 10.0, 10_000, 5_000, None).unwrap();
        top_up_in_flight(&db, "stable");

        let saved = db.load_channel("stable").unwrap().unwrap();
        assert_eq!((saved.backing_sats, saved.native_sats), (10_000, 5_000), "sending changes no books");
        let in_flight = db.stability_top_ups_in_flight().unwrap();
        assert_eq!(in_flight.len(), 1);
        assert_eq!((in_flight[0].payment_id.as_str(), in_flight[0].user_channel_id.as_str(), in_flight[0].top_up_sats), ("top-up", "stable", 2_500));
        assert!(in_flight[0].recorded_at > 0);
        assert_eq!(db.channels_with_pending_stability_payment().unwrap(), ["stable"]);
        // The paths that settle other payments leave it alone.
        assert!(db.list_pending_settlements().unwrap().is_empty());
        assert!(!db.mark_settlement_succeeded("top-up", None, None, None).unwrap());
        assert!(db.rollback_failed_stability_settlement("top-up").unwrap().is_none());
        assert_eq!(settlement_outcome(&db), "pending");

        let claim = db.claim_stability_top_up("top-up", Some(2_500_000), None).unwrap().unwrap();
        assert_eq!(claim.backing_sats_after, Some(12_500));
        assert_eq!(claim.booked_sats, 2_500);
        assert!(!claim.after_release);
        assert!(db.claim_stability_top_up("top-up", Some(2_500_000), None).unwrap().is_none());
        assert!(db.fail_stability_top_up("top-up").unwrap().is_none());
        assert!(db.release_stability_top_up("top-up", &serde_json::json!({})).unwrap().is_none(), "a claimed top-up cannot be released");
        let released: i64 = db.conn.lock().unwrap()
            .query_row("SELECT COUNT(*) FROM ledger_events WHERE event_type = 'STABILITY_TOP_UP_RELEASED'", [], |row| row.get(0))
            .unwrap();
        assert_eq!(released, 0, "a refused release leaves no record");
        let saved = db.load_channel("stable").unwrap().unwrap();
        assert_eq!((saved.backing_sats, saved.native_sats, saved.expected_usd), (12_500, 5_000, 10.0));
        assert_eq!(settlement_outcome(&db), "succeeded");
        assert!(db.stability_top_ups_in_flight().unwrap().is_empty());
    }

    #[test]
    fn failed_top_up_changes_no_books() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel("physical", "stable", 10.0, 10_000, 5_000, None).unwrap();
        top_up_in_flight(&db, "stable");

        assert_eq!(db.fail_stability_top_up("top-up").unwrap().as_deref(), Some("stable"));
        assert!(db.fail_stability_top_up("top-up").unwrap().is_none());
        assert!(db.claim_stability_top_up("top-up", None, None).unwrap().is_none(), "a failed top-up can never be booked");
        let saved = db.load_channel("stable").unwrap().unwrap();
        assert_eq!((saved.backing_sats, saved.native_sats), (10_000, 5_000));
        assert_eq!(settlement_outcome(&db), "failed");
    }

    #[test]
    fn pending_top_up_is_booked_for_less_by_what_the_wallet_already_paid_back() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel("physical", "stable", 10.0, 10_000, 5_000, None).unwrap();
        top_up_in_flight(&db, "stable");

        // Sats paid back on another channel, or none at all, leave it alone.
        assert_eq!(db.offset_stability_top_up_on_the_way("other", 1_000).unwrap(), 0);
        assert_eq!(db.offset_stability_top_up_on_the_way("stable", 0).unwrap(), 0);
        assert_eq!(db.stability_top_ups_in_flight().unwrap()[0].offset_sats, 0);

        assert_eq!(db.offset_stability_top_up_on_the_way("stable", 1_000).unwrap(), 1_000);
        assert_eq!(db.stability_top_ups_in_flight().unwrap()[0].offset_sats, 1_000);
        let saved = db.load_channel("stable").unwrap().unwrap();
        assert_eq!((saved.backing_sats, saved.native_sats), (10_000, 5_000), "the offset itself changes no books");

        let claim = db.claim_stability_top_up("top-up", Some(2_500_000), None).unwrap().unwrap();
        assert_eq!((claim.top_up_sats, claim.booked_sats, claim.backing_sats_after), (2_500, 1_500, Some(11_500)));
        assert_eq!(db.load_channel("stable").unwrap().unwrap().backing_sats, 11_500);
        assert_eq!(db.offset_stability_top_up_on_the_way("stable", 500).unwrap(), 0, "a booked top-up takes no more offsets");
    }

    #[test]
    fn top_up_the_wallet_paid_back_in_full_books_nothing_and_still_settles() {
        let db = Database::open_in_memory().unwrap();
        // The channel row is keyed in the other notation than the top-up was recorded with.
        db.save_channel("physical", "255", 10.0, 10_000, 5_000, None).unwrap();
        top_up_in_flight(&db, "000000000000000000000000000000ff");

        assert_eq!(db.offset_stability_top_up_on_the_way("255", 2_000).unwrap(), 2_000);
        assert_eq!(db.offset_stability_top_up_on_the_way("255", 2_000).unwrap(), 500, "never more than the top-up itself");
        assert_eq!(db.stability_top_ups_in_flight().unwrap()[0].offset_sats, 2_500);

        let claim = db.claim_stability_top_up("top-up", Some(2_500_000), None).unwrap().unwrap();
        assert_eq!((claim.booked_sats, claim.backing_sats_after), (0, Some(10_000)));
        assert_eq!(settlement_outcome(&db), "succeeded");
        assert!(db.stability_top_ups_in_flight().unwrap().is_empty());
        assert!(db.claim_stability_top_up("top-up", Some(2_500_000), None).unwrap().is_none());
    }

    #[test]
    fn released_top_up_frees_its_channel_and_is_still_booked_once_if_it_was_claimed_after_all() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel("physical", "stable", 10.0, 10_000, 5_000, None).unwrap();
        top_up_in_flight(&db, "stable");

        let record = serde_json::json!({ "payment_id": "top-up", "user_channel_id": "stable", "decision": "not_arrived", "dedup_key": "lsp:stability-top-up-released:top-up" });
        let ledger_records = |db: &Database| -> i64 {
            db.conn.lock().unwrap()
                .query_row("SELECT COUNT(*) FROM ledger_events WHERE event_type = 'STABILITY_TOP_UP_RELEASED'", [], |row| row.get(0))
                .unwrap()
        };
        assert_eq!(db.release_stability_top_up("top-up", &record).unwrap().as_deref(), Some("stable"));
        assert_eq!(ledger_records(&db), 1, "the decision is on record in the same transaction as the release");
        assert!(db.release_stability_top_up("top-up", &record).unwrap().is_none());
        assert_eq!(ledger_records(&db), 1);
        assert_eq!(settlement_outcome(&db), "released");
        assert!(db.stability_top_ups_in_flight().unwrap().is_empty());
        assert!(db.channels_with_pending_stability_payment().unwrap().is_empty());
        assert!(db.fail_stability_top_up("top-up").unwrap().is_none());
        assert!(db.booked_stability_top_up("top-up").unwrap().is_none());
        assert_eq!(db.offset_stability_top_up_on_the_way("stable", 1_000).unwrap(), 0, "a released top-up is no longer the one a pay-back comes out of");
        let saved = db.load_channel("stable").unwrap().unwrap();
        assert_eq!((saved.backing_sats, saved.native_sats), (10_000, 5_000), "a release changes no books");

        // The node reports it claimed after all: its sats did reach the user, so they are booked, once.
        let claim = db.claim_stability_top_up("top-up", Some(2_500_000), None).unwrap().unwrap();
        assert!(claim.after_release);
        assert_eq!(claim.backing_sats_after, Some(12_500));
        assert!(db.claim_stability_top_up("top-up", Some(2_500_000), None).unwrap().is_none());
        assert!(db.release_stability_top_up("top-up", &record).unwrap().is_none());
        assert_eq!(db.load_channel("stable").unwrap().unwrap().backing_sats, 12_500);
        assert_eq!(settlement_outcome(&db), "succeeded");
        assert_eq!(db.booked_stability_top_up("top-up").unwrap(), Some(("stable".to_owned(), 2_500)));
    }

    #[test]
    fn claimed_top_up_follows_a_channel_row_keyed_in_the_other_notation() {
        // (row key, id the top-up was recorded with): legacy hex against decimal, in both directions.
        for (row_key, top_up_key) in [("26", "0000000000000000000000000000001a"), ("0000000000000000000000000000001a", "26")] {
            let db = Database::open_in_memory().unwrap();
            db.save_channel("physical", row_key, 10.0, 10_000, 5_000, None).unwrap();
            db.save_channel("other", "27", 10.0, 7_000, 0, None).unwrap();
            top_up_in_flight(&db, top_up_key);

            let claim = db.claim_stability_top_up("top-up", None, None).unwrap().unwrap();
            assert_eq!(claim.backing_sats_after, Some(12_500), "row {row_key}");
            assert_eq!(db.load_channel(row_key).unwrap().unwrap().backing_sats, 12_500);
            assert_eq!(db.load_channel("27").unwrap().unwrap().backing_sats, 7_000);
        }
    }

    #[test]
    fn claimed_top_up_whose_channel_row_is_missing_stays_on_the_way() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel("other", "27", 10.0, 7_000, 0, None).unwrap();
        top_up_in_flight(&db, "stable");

        let claim = db.claim_stability_top_up("top-up", None, None).unwrap().unwrap();
        assert_eq!(claim.backing_sats_after, None);
        assert_eq!(settlement_outcome(&db), "pending", "settling it would let the same need be paid again");
        assert_eq!(db.stability_top_ups_in_flight().unwrap().len(), 1);
        assert_eq!(db.load_channel("27").unwrap().unwrap().backing_sats, 7_000);

        // Once the row exists the same claim books it.
        db.save_channel("physical", "stable", 10.0, 10_000, 5_000, None).unwrap();
        let claim = db.claim_stability_top_up("top-up", None, None).unwrap().unwrap();
        assert_eq!(claim.backing_sats_after, Some(12_500));
        assert_eq!(settlement_outcome(&db), "succeeded");
    }

    #[test]
    fn pending_stability_payments_are_listed_per_channel_for_both_bookings() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel("physical", "stable", 10.0, 10_000, 5_000, None).unwrap();
        db.save_channel("other", "27", 10.0, 7_000, 0, None).unwrap();
        db.record_settlement_with_channel("sync-payment", "sync", "stable").unwrap();
        assert!(db.channels_with_pending_stability_payment().unwrap().is_empty());

        top_up_in_flight(&db, "stable");
        db.record_stability_settlement_with_rollback(
            "old-top-up", "27", "other", 7_000, 8_000, 0, 10.0, 0, 1_000_000, "lsp_to_user", "counterparty", None,
        ).unwrap();
        let mut channels = db.channels_with_pending_stability_payment().unwrap();
        channels.sort();
        assert_eq!(channels, ["27", "stable"]);
        let legacy = db.legacy_stability_payments_pending().unwrap();
        assert_eq!(legacy.len(), 1);
        assert_eq!((legacy[0].0.as_str(), legacy[0].1.as_str()), ("old-top-up", "27"));
        assert!(legacy[0].2 > 0);

        db.fail_stability_top_up("top-up").unwrap();
        assert_eq!(db.channels_with_pending_stability_payment().unwrap(), ["27"]);
    }

    #[test]
    fn claimed_top_up_with_two_rows_for_the_same_id_stays_on_the_way() {
        let db = Database::open_in_memory().unwrap();
        // Neither row is keyed exactly as the top-up was recorded, and both read as channel 26.
        db.save_channel("physical", "26", 10.0, 10_000, 5_000, None).unwrap();
        db.save_channel("other", "0x1a", 10.0, 7_000, 0, None).unwrap();
        top_up_in_flight(&db, "0000000000000000000000000000001a");

        let claim = db.claim_stability_top_up("top-up", None, None).unwrap().unwrap();
        assert_eq!(claim.backing_sats_after, None, "booking either row would be a guess");
        assert_eq!(settlement_outcome(&db), "pending");
        assert_eq!(db.load_channel("26").unwrap().unwrap().backing_sats, 10_000);
        assert_eq!(db.load_channel("0x1a").unwrap().unwrap().backing_sats, 7_000);
    }

    #[test]
    fn a_new_channel_is_recorded_only_if_it_has_no_row() {
        let db = Database::open_in_memory().unwrap();
        assert!(db.insert_channel_if_absent("physical", "189476124653200987495269098788434301048", 40_000).unwrap());
        let record = db.load_channel("189476124653200987495269098788434301048").unwrap().unwrap();
        assert_eq!((record.expected_usd, record.backing_sats, record.native_sats), (0.0, 0, 40_000));

        db.save_channel("physical", "189476124653200987495269098788434301048", 50.0, 50_000, 0, Some("vip")).unwrap();
        db.mark_channel_closed("189476124653200987495269098788434301048").unwrap();
        assert!(!db.insert_channel_if_absent("physical", "189476124653200987495269098788434301048", 40_000).unwrap(), "a closed row is a row");
        assert!(!db.insert_channel_if_absent("spliced", "189476124653200987495269098788434301048", 40_000).unwrap(), "same id under a new channel id");
        assert!(!db.insert_channel_if_absent("physical", "other", 40_000).unwrap(), "same channel id under another key");
        let record = db.load_channel("189476124653200987495269098788434301048").unwrap().unwrap();
        assert_eq!((record.expected_usd, record.backing_sats, record.note.as_deref()), (50.0, 50_000, Some("vip")));
    }

    #[test]
    fn a_row_in_the_other_notation_counts_as_the_same_channel() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel("physical", "0x1a", 50.0, 50_000, 0, None).unwrap();
        assert!(!db.insert_channel_if_absent("spliced", "26", 40_000).unwrap());
        assert_eq!(db.load_channel_any_notation("26").unwrap().unwrap().expected_usd, 50.0);
        assert!(db.load_channel_any_notation("27").unwrap().is_none());
    }

    #[test]
    fn top_up_takes_the_id_the_node_gave_it() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel("physical", "stable", 10.0, 10_000, 5_000, None).unwrap();
        db.record_stability_top_up_in_flight("hash", "stable", "physical", 2_500, 10.0, 10_000, 5_000, 2_500_000, "lsp_to_user", "counterparty")
            .unwrap();

        assert!(db.rekey_stability_top_up("hash", "node-id").unwrap());
        assert_eq!(db.stability_top_ups_in_flight().unwrap()[0].payment_id, "node-id");
        assert!(db.claim_stability_top_up("node-id", Some(2_500_000), None).unwrap().is_some(), "the node's outcome events carry its id");
        assert_eq!(db.load_channel("stable").unwrap().unwrap().backing_sats, 12_500);
        assert!(!db.rekey_stability_top_up("node-id", "other").unwrap(), "only a top-up still on the way is rekeyed");
    }

    #[test]
    fn top_up_of_no_sats_is_not_recorded() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel("physical", "stable", 10.0, 10_000, 5_000, None).unwrap();
        assert!(!db
            .record_stability_top_up_in_flight("top-up", "stable", "physical", 0, 10.0, 10_000, 5_000, 0, "lsp_to_user", "counterparty")
            .unwrap());
        assert!(db.stability_top_ups_in_flight().unwrap().is_empty());
        assert!(!db.settlement_exists("top-up").unwrap());
    }

    #[test]
    fn claim_that_cannot_be_recorded_leaves_the_top_up_on_the_way() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel("physical", "stable", 10.0, 10_000, 5_000, None).unwrap();
        top_up_in_flight(&db, "stable");
        db.conn.lock().unwrap().execute_batch(
            "CREATE TRIGGER inject_claim_ledger_failure BEFORE INSERT ON ledger_events
             BEGIN SELECT RAISE(ABORT, 'injected ledger failure'); END;",
        ).unwrap();

        assert!(db.claim_stability_top_up("top-up", None, None).is_err());
        assert_eq!(db.load_channel("stable").unwrap().unwrap().backing_sats, 10_000);
        assert_eq!(settlement_outcome(&db), "pending");
    }

    const BOOKED_UID: u128 = 189_476_124_653_200_987_495_269_098_788_434_301_048;

    fn booked_changes(db: &Database) -> Vec<serde_json::Value> {
        let conn = db.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT detail_json FROM ledger_events WHERE event_type = 'BOOKED_BALANCE_CHANGED' ORDER BY id").unwrap();
        let rows = stmt.query_map([], |row| row.get::<_, String>(0)).unwrap();
        rows.map(|row| serde_json::from_str(&row.unwrap()).unwrap()).collect()
    }

    /// The claimed top-ups kept whole for a books pass, as (payment id, delta).
    fn kept_claims(db: &Database) -> Vec<(String, i64)> {
        db.deferred_lsp_payment_bookings(10).unwrap().into_iter().map(|kept| { let change = kept.change.unwrap(); assert_eq!((change.user_channel_id, change.reason), (BOOKED_UID, BookReason::TopUpClaimed)); (kept.payment_id, change.delta_msat) }).collect()
    }

    #[test]
    fn a_claimed_top_up_is_kept_whole_and_a_books_failure_never_fails_the_claim() {
        let db = Database::open_in_memory().unwrap();
        let uid = BOOKED_UID.to_string();
        db.save_channel("physical", &uid, 10.0, 10_000, 5_000, None).unwrap();
        assert!(db.anchor_booked_balance(BOOKED_UID, "physical", 15_000_000, 100_000, ForwardCursor::default(), serde_json::json!({})).unwrap());
        top_up_in_flight(&db, &uid);
        // The wallet paid 500 sats back while it was on the way: backing takes the rest, the user's side still gets all of it.
        assert_eq!(db.offset_stability_top_up_on_the_way(&uid, 500).unwrap(), 500);
        db.conn.lock().unwrap().execute_batch(
            "CREATE TRIGGER inject_books_failure BEFORE INSERT ON books_lsp_payment_deferred
             BEGIN SELECT RAISE(ABORT, 'injected books failure'); END;",
        ).unwrap();
        // The claim lands as on main; only its keeping is undone.
        assert_eq!(db.claim_stability_top_up("top-up", Some(2_500_000), None).unwrap().unwrap().booked_sats, 2_000);
        assert!(db.claim_stability_top_up("top-up", Some(2_500_000), None).unwrap().is_none());
        assert_eq!(settlement_outcome(&db), "succeeded");
        assert_eq!(db.load_channel(&uid).unwrap().unwrap().backing_sats, 12_000);
        assert!(kept_claims(&db).is_empty());
        db.conn.lock().unwrap().execute_batch("DROP TRIGGER inject_books_failure;").unwrap();

        // A claim whose keeping lands keeps the whole top-up, and moves no books until a pass books it.
        assert!(db
            .record_stability_top_up_in_flight("top-up-2", &uid, "physical", 2_500, 10.0, 12_000, 5_000, 2_500_000, "lsp_to_user", "counterparty")
            .unwrap());
        assert_eq!(db.claim_stability_top_up("top-up-2", Some(2_500_000), None).unwrap().unwrap().booked_sats, 2_500);
        assert_eq!(kept_claims(&db), [("top-up-2".to_owned(), 2_500_000)]);
        assert!(booked_changes(&db).is_empty());
        assert_eq!(db.booked_balance(BOOKED_UID).unwrap().unwrap().booked_user_msat, 15_000_000);
        assert_eq!(db.load_channel(&uid).unwrap().unwrap().backing_sats, 14_500);
    }

    #[test]
    fn a_claimed_top_up_keeps_its_whole_amount_when_a_pay_back_offset_part_of_it() {
        let db = Database::open_in_memory().unwrap();
        let uid = BOOKED_UID.to_string();
        db.save_channel("physical", &uid, 10.0, 10_000, 5_000, None).unwrap();
        assert!(db.anchor_booked_balance(BOOKED_UID, "physical", 15_000_000, 100_000, ForwardCursor::default(), serde_json::json!({})).unwrap());
        top_up_in_flight(&db, &uid);
        // 1,000 of the 2,500 sats came back before the claim: backing takes 1,500, the user's side still gets all 2,500.
        assert_eq!(db.offset_stability_top_up_on_the_way(&uid, 1_000).unwrap(), 1_000);
        assert_eq!(db.claim_stability_top_up("top-up", Some(2_500_000), None).unwrap().unwrap().booked_sats, 1_500);
        assert_eq!(kept_claims(&db), [("top-up".to_owned(), 2_500_000)]);
        assert_eq!(db.load_channel(&uid).unwrap().unwrap().backing_sats, 11_500);
    }

    #[test]
    fn a_claim_keeps_its_top_up_for_a_books_pass_and_books_that_are_not_open_refuse_it() {
        let db = Database::open_in_memory().unwrap();
        let uid = BOOKED_UID.to_string();
        db.save_channel("physical", &uid, 10.0, 10_000, 5_000, None).unwrap();
        let _capture = crate::audit::capture_test_guard();
        crate::audit::enable_test_capture();
        // Before the books start, the claim refuses it for good, as the anchor reads a balance that holds it.
        top_up_in_flight(&db, &uid);
        assert_eq!(db.claim_stability_top_up("top-up", Some(2_500_000), None).unwrap().unwrap().booked_sats, 2_500);
        assert!(kept_claims(&db).is_empty());
        assert!(db.books_key_written_at(BOOKED_UID, BookReason::TopUpClaimed, "top-up").unwrap().is_some());
        // On open books the send names no channel, so the claim keeps it whole, inside its transaction, for a books pass to list for.
        assert!(db.anchor_booked_balance(BOOKED_UID, "physical", 15_000_000, 100_000, ForwardCursor::default(), serde_json::json!({})).unwrap());
        assert!(db
            .record_stability_top_up_in_flight("top-up-2", &uid, "physical", 2_500, 10.0, 12_500, 5_000, 2_500_000, "lsp_to_user", "counterparty")
            .unwrap());
        assert_eq!(db.claim_stability_top_up("top-up-2", Some(2_500_000), None).unwrap().unwrap().booked_sats, 2_500);
        assert!(db.claim_stability_top_up("top-up-2", Some(2_500_000), None).unwrap().is_none(), "claimed");
        let events = crate::audit::drain_test_capture();
        crate::audit::disable_test_capture();
        assert!(booked_changes(&db).is_empty());
        assert_eq!(db.booked_balance(BOOKED_UID).unwrap().unwrap().booked_user_msat, 15_000_000);
        assert_eq!(db.load_channel(&uid).unwrap().unwrap().backing_sats, 15_000);
        assert!(!events.iter().any(|(name, _)| name == "BOOKED_BALANCE_SKIPPED"), "kept with nothing to report: {events:?}");
        let kept = db.deferred_lsp_payment_bookings(10).unwrap();
        assert_eq!(kept[0].change.as_ref().unwrap().detail, serde_json::json!({ "top_up_sats": 2_500, "amount_msat": 2_500_000 }));
        assert_eq!(kept_claims(&db), [("top-up-2".to_owned(), 2_500_000)]);
        assert_eq!(db.lsp_payment_kept_for(BOOKED_UID).unwrap(), (true, false), "it explains money above the books until a pass books it");
    }

    #[test]
    fn a_books_write_that_ends_the_claims_transaction_fails_the_claim_and_changes_nothing() {
        let db = Database::open_in_memory().unwrap();
        let uid = BOOKED_UID.to_string();
        db.save_channel("physical", &uid, 10.0, 10_000, 5_000, None).unwrap();
        assert!(db.anchor_booked_balance(BOOKED_UID, "physical", 15_000_000, 100_000, ForwardCursor::default(), serde_json::json!({})).unwrap());
        top_up_in_flight(&db, &uid);
        db.conn.lock().unwrap().execute_batch(
            "CREATE TRIGGER end_the_transaction BEFORE INSERT ON books_lsp_payment_deferred
             BEGIN SELECT RAISE(ROLLBACK, 'injected end of the transaction'); END;",
        ).unwrap();
        // The savepoint goes with the transaction, so the claim fails whole and is retried, never left half written.
        assert!(db.claim_stability_top_up("top-up", Some(2_500_000), None).is_err());
        assert_eq!(settlement_outcome(&db), "pending");
        assert_eq!(db.load_channel(&uid).unwrap().unwrap().backing_sats, 10_000);
        assert!(kept_claims(&db).is_empty());
        db.conn.lock().unwrap().execute_batch("DROP TRIGGER end_the_transaction;").unwrap();
        assert_eq!(db.claim_stability_top_up("top-up", Some(2_500_000), None).unwrap().unwrap().booked_sats, 2_500);
        assert_eq!(kept_claims(&db), [("top-up".to_owned(), 2_500_000)]);
        assert_eq!(db.load_channel(&uid).unwrap().unwrap().backing_sats, 12_500);
    }

    #[test]
    fn only_payments_the_lsp_sent_to_a_user_are_found_for_the_books() {
        let db = Database::open_in_memory().unwrap();
        let uid = BOOKED_UID.to_string();
        db.save_channel("physical", &uid, 10.0, 10_000, 5_000, None).unwrap();
        db.record_sync_payment("sync", &uid, 1).unwrap();
        db.record_settlement("trade", "trade").unwrap();
        assert!(db.persist_trade_rejection("trade", "trade-1", "hash", "physical", &uid, "02cd", "quote_expired", 100, "{}").unwrap());
        assert!(db.mark_trade_response_in_flight("trade", "reply").unwrap());
        db.claim_trade_fee_refund("trade", 5_000, "02cd", 100, Some("refund")).unwrap();
        db.record_trade_fee_refund_payment("trade", "refund").unwrap();
        assert!(db
            .record_stability_settlement_with_rollback("sent-the-old-way", &uid, "physical", 10_000, 12_500, 5_000, 10.0, 0, 2_500_000, "lsp_to_user", "counterparty", None)
            .unwrap());
        top_up_in_flight(&db, &uid);
        db.record_settlement_with_channel("pay-back", "stability", &uid).unwrap();
        for payment_id in ["sync", "reply", "refund", "sent-the-old-way"] {
            assert_eq!(db.lsp_payment_channel(payment_id).unwrap(), Some(BOOKED_UID), "{payment_id}");
        }
        // A top-up is booked by its claim, and the rest are payments the user sent or not stable payments at all.
        for payment_id in ["top-up", "pay-back", "trade", "elsewhere"] {
            assert_eq!(db.lsp_payment_channel(payment_id).unwrap(), None, "{payment_id}");
        }
        assert_eq!(db.get_settlement_channel("refund").unwrap(), None, "a refund's row names no channel, as on main");
        assert_eq!(db.get_settlement_channel("sync").unwrap(), Some(uid));
        // A trade response and a refund claim are found by their indexes, not by reading every decision or claim.
        for (sql, index) in [(LSP_PAYMENT_RESPONSE_SQL, "idx_trade_decisions_response_payment"), (LSP_PAYMENT_REFUND_SQL, "idx_trade_fee_refunds_refund_payment")] {
            let plan = query_plan(&db, sql);
            assert!(plan.iter().all(|step| !step.starts_with("SCAN")) && plan.iter().any(|step| step.contains(index)), "{plan:?}");
        }
    }

    /// SQLite's plan for `sql`, one step a line, with each of its parameters bound to NULL.
    fn query_plan(db: &Database, sql: &str) -> Vec<String> {
        let conn = db.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let nulls = vec![rusqlite::types::Null; stmt.parameter_count()];
        let plan = stmt.query_map(rusqlite::params_from_iter(nulls), |row| row.get(3)).unwrap().map(Result::unwrap).collect();
        plan
    }

    #[test]
    fn a_refund_writes_the_rows_main_writes_and_its_books_find_the_channel_by_its_claim() {
        let db = Database::open_in_memory().unwrap();
        let uid = BOOKED_UID.to_string();
        db.save_channel("physical", &uid, 10.0, 10_000, 5_000, None).unwrap();
        let trade = "6b9e2d5a8c1f4b7e0d3a6c9f2b5e8d1a4c7f0b3e6d9a2c5f8b1e4d7a0c3f6b9e";
        let refund = "e1a4d7b0c3f6e9a2d5b8c1f4e7a0d3b6c9f2e5a8d1b4c7f0e3a6d9b2c5f8e1a4";
        assert!(db.persist_trade_rejection(trade, "trade-1", "hash", "physical", &uid, "02cd", "quote_expired", 100, "{}").unwrap());
        db.claim_trade_fee_refund(trade, 5_000, "02cd", 100, Some(refund)).unwrap();
        db.record_trade_fee_refund_payment(trade, refund).unwrap();
        // Main's readers of the row see no channel: its label, its outcome's ledger row and the revenue built from them.
        let (labels, _) = db.list_settlement_labels_after(0).unwrap();
        let label = labels.iter().find(|label| label.payment_id == refund).unwrap();
        assert_eq!((label.kind.as_str(), label.user_channel_id.as_deref()), ("refund", None));
        assert!(db.mark_settlement_succeeded(refund, Some(5_000), None, Some("outbound")).unwrap());
        let detail: String = db.conn.lock().unwrap()
            .query_row("SELECT detail_json FROM ledger_events WHERE event_type = 'PAYMENT_SETTLED'", [], |row| row.get(0))
            .unwrap();
        let detail: serde_json::Value = serde_json::from_str(&detail).unwrap();
        assert_eq!((&detail["user_channel_id"], &detail["channel_id"]), (&serde_json::Value::Null, &serde_json::Value::Null));
        let refs: i64 = db.conn.lock().unwrap()
            .query_row(
                "SELECT COUNT(*) FROM ledger_event_refs r JOIN ledger_events e ON e.id = r.event_id
                 WHERE e.event_type = 'PAYMENT_SETTLED' AND r.role IN ('user_channel_id', 'channel_id')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(refs, 0);
        assert_eq!(db.lsp_payment_channel(refund).unwrap(), Some(BOOKED_UID), "the books find the channel by the refund's claim");
    }

    #[test]
    fn rows_keyed_in_hex_name_their_channel_for_the_books() {
        let db = Database::open_in_memory().unwrap();
        // A key in the hex notation, which reads only as hex.
        let hex_uid = format!("{BOOKED_UID:x}");
        assert!(hex_uid.parse::<u128>().is_err());
        db.save_channel("physical", &hex_uid, 10.0, 10_000, 5_000, None).unwrap();
        assert!(db.anchor_booked_balance(BOOKED_UID, "physical", 15_000_000, 100_000, ForwardCursor::default(), serde_json::json!({})).unwrap());
        let sync_id = "4f7ffbb6fcaf7fbf36bfe681075edc5156c1c7385e84e438764288c10eac123e";
        db.record_sync_payment(sync_id, &hex_uid, 1).unwrap();
        assert_eq!(db.lsp_payment_channel(sync_id).unwrap(), Some(BOOKED_UID));
        let now = chrono::Utc::now().timestamp();
        assert_eq!(db.channels_awaiting_lsp_payment(now - 3_600).unwrap().into_iter().collect::<Vec<_>>(), [BOOKED_UID]);
        top_up_in_flight(&db, &hex_uid);
        assert_eq!(db.claim_stability_top_up("top-up", Some(2_500_000), None).unwrap().unwrap().booked_sats, 2_500);
        assert_eq!(kept_claims(&db), [("top-up".to_owned(), 2_500_000)]);
    }

    #[test]
    fn a_books_record_logged_after_a_claim_or_a_close_waits_on_no_lock_the_write_held() {
        let db = Database::open_in_memory().unwrap();
        let uid = BOOKED_UID.to_string();
        db.save_channel("physical", &uid, 10.0, 10_000, 5_000, None).unwrap();
        assert!(db.anchor_booked_balance(BOOKED_UID, "physical", 15_000_000, 100_000, ForwardCursor::default(), serde_json::json!({})).unwrap());
        top_up_in_flight(&db, &uid);
        // As in the daemon, the books' records go to this database's own ledger; each step runs on a thread it may hang, that thread's ledger alone so a hang holds no other test.
        let in_time = |step: Box<dyn FnOnce() + Send>| {
            let ledger = db.clone();
            let (sent, done) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                crate::audit::set_thread_audit_ledger(ledger);
                step();
                let _ = sent.send(());
            });
            done.recv_timeout(std::time::Duration::from_secs(10)).is_ok()
        };
        // A books write that fails inside the claim is logged after the claim commits.
        db.conn.lock().unwrap().execute_batch("CREATE TRIGGER refuse_books_keep BEFORE INSERT ON books_lsp_payment_deferred BEGIN SELECT RAISE(ABORT, 'refused'); END;").unwrap();
        let claiming = db.clone();
        assert!(in_time(Box::new(move || assert!(claiming.claim_stability_top_up("top-up", Some(2_500_000), None).unwrap().is_some()))));
        // A books close that fails is logged after the close commits.
        db.conn.lock().unwrap().execute_batch("CREATE TRIGGER refuse_books_close BEFORE UPDATE ON booked_balances BEGIN SELECT RAISE(ABORT, 'refused'); END;").unwrap();
        let closing = db.clone();
        assert!(in_time(Box::new(move || closing.mark_channel_closed(&BOOKED_UID.to_string()).unwrap())));
        let logged: Vec<(String, String)> = db.conn.lock().unwrap()
            .prepare("SELECT event_type, detail_json FROM ledger_events WHERE event_type IN ('BOOKED_BALANCE_SKIPPED', 'DB_WRITE_FAILED') ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let logged: Vec<(String, serde_json::Value)> = logged.into_iter().map(|(event, detail)| (event, serde_json::from_str(&detail).unwrap())).collect();
        assert!(logged.iter().any(|(event, detail)| event == "DB_WRITE_FAILED" && detail["op"] == "book_claimed_top_up"), "{logged:?}");
        assert!(logged.iter().any(|(event, detail)| event == "DB_WRITE_FAILED" && detail["op"] == "close_booked_balance"), "{logged:?}");
    }

    #[test]
    fn channels_waiting_for_the_outcome_of_an_lsp_payment_are_found() {
        let db = Database::open_in_memory().unwrap();
        let (syncing, refunding, replying, old_way, idle): (u128, u128, u128, u128, u128) = (
            189_476_124_653_200_987_495_269_098_788_434_301_048,
            62_017_533_480_118_296_655_802_247_309_961_417_623,
            301_558_946_207_734_119_840_266_513_078_092_554_071,
            97_864_210_335_670_481_925_113_768_402_659_870_316,
            245_093_118_776_402_563_981_150_437_826_014_779_582,
        );
        let now = chrono::Utc::now().timestamp();
        let waiting = |db: &Database| {
            let mut found: Vec<u128> = db.channels_awaiting_lsp_payment(now - 3_600).unwrap().into_iter().collect();
            found.sort_unstable();
            found
        };
        let sorted = |mut uids: Vec<u128>| {
            uids.sort_unstable();
            uids
        };
        assert!(waiting(&db).is_empty());

        db.record_sync_payment("8a0f4c2e6b1d9e3f7a5c0b2d4e6f8a1c3e5b7d9f0a2c4e6b8d1f3a5c7e9b0d2f", &syncing.to_string(), 1).unwrap();
        let refund_trade = "3f9a6c1e8b2d7f4a0c5e9b3d1f6a8c2e4b7d0f9a3c6e1b8d5f2a7c4e0b9d6f13";
        let refund_id = "c4d7e0a3b6f9c2e5a8d1b4f7e0c3a6d9b2e5f8a1c4d7e0b3a6f9c2d5e8b1a4f7";
        assert!(db.persist_trade_rejection(refund_trade, "trade-1", "hash", "physical", &refunding.to_string(), "02cd", "quote_expired", now, "{}").unwrap());
        assert!(db.claim_trade_fee_refund(refund_trade, 5_000, "02cd", now, Some(refund_id)).unwrap().is_none());
        let reply_trade = "d2b5e8a1c4f7b0d3e6a9c2f5b8e1d4a7c0f3b6e9d2a5c8f1b4e7a0d3c6f9b2e5";
        let reply_id = "1e4b7d0a3c6f9e2b5d8a1c4f7b0e3d6a9c2f5e8b1d4a7c0f3e6b9d2a5c8f1e4b";
        assert!(db.persist_trade_rejection(reply_trade, "trade-2", "hash", "physical", &replying.to_string(), "02ef", "quote_expired", now, "{}").unwrap());
        assert!(db.mark_trade_response_in_flight(reply_trade, reply_id).unwrap());
        db.save_channel("physical", &old_way.to_string(), 10.0, 10_000, 5_000, None).unwrap();
        let old_way_id = "5b8e1d4a7c0f3b6e9d2a5c8f1b4e7a0d3c6f9b2e5d8a1c4f7b0e3d6a9c2f5e8b";
        assert!(db
            .record_stability_settlement_with_rollback(old_way_id, &old_way.to_string(), "physical", 10_000, 12_500, 5_000, 10.0, 0, 2_500_000, "lsp_to_user", "02ab", None)
            .unwrap());
        // A top-up booked on claim and a pay-back the user sent are no outcome to wait for here.
        top_up_in_flight(&db, &idle.to_string());
        db.record_settlement_with_channel("7c0f3b6e9d2a5c8f1b4e7a0d3c6f9b2e5d8a1c4f7b0e3d6a9c2f5e8b1d4a7c0f", "stability", &idle.to_string()).unwrap();
        assert_eq!(waiting(&db), sorted(vec![syncing, refunding, replying, old_way]), "a refund claimed but not yet recorded is open");

        db.record_trade_fee_refund_payment(refund_trade, refund_id).unwrap();
        assert!(waiting(&db).contains(&refunding), "and once recorded until its outcome");
        for payment_id in ["8a0f4c2e6b1d9e3f7a5c0b2d4e6f8a1c3e5b7d9f0a2c4e6b8d1f3a5c7e9b0d2f", refund_id, old_way_id] {
            assert!(db.mark_settlement_succeeded(payment_id, Some(1), None, Some("outbound")).unwrap(), "{payment_id}");
        }
        assert!(db.mark_trade_response_delivered(reply_id, now).unwrap());
        assert!(waiting(&db).is_empty());

        // A failed refund's row stays pending, so it stops counting an hour after it was claimed and sent.
        let failed_trade = "9e2b5d8a1c4f7b0e3d6a9c2f5e8b1d4a7c0f3e6b9d2a5c8f1e4b7d0a3c6f9e2b";
        let failed_id = "a6d9b2e5f8a1c4d7e0b3a6f9c2d5e8b1a4f7c0d3e6a9b2f5c8e1d4a7b0f3c6e9";
        assert!(db.persist_trade_rejection(failed_trade, "trade-3", "hash", "physical", &refunding.to_string(), "02cd", "quote_expired", now, "{}").unwrap());
        assert!(db.claim_trade_fee_refund(failed_trade, 5_000, "02cd", now, Some(failed_id)).unwrap().is_none());
        db.record_trade_fee_refund_payment(failed_trade, failed_id).unwrap();
        assert_eq!(waiting(&db), vec![refunding]);
        db.conn.lock().unwrap().execute("UPDATE trade_fee_refunds SET created_at = ?1 WHERE trade_payment_id = ?2", params![now - 7_200, failed_trade]).unwrap();
        assert!(waiting(&db).is_empty());

        // A SYNC, a top-up sent the old way and a trade response still pending an hour on stop counting too.
        let (sync_id, top_up_id) = ("2f7c4a9e1b6d3f8a5c0e7b2d9f4a1c6e3b8d5f0a7c2e9b4d1f6a3c8e5b0d7f2a", "b4e9d2a7c0f5b8e3d6a1c4f9b2e7d0a5c8f3b6e1d4a9c2f7b0e5d8a3c6f1b4e9");
        let (aged_trade, aged_reply) = ("e7a2d5f0b3c8e1a6d9f4b7c2e5a0d3f8b1c6e9a4d7f2b5c0e3a8d1f6b9c4e7a2", "0c5f8b3e6a1d4f9c2b7e0a5d8f3c6b1e4a9d2f7c0b5e8a3d6f1c4b9e2a7d0f5c");
        db.record_sync_payment(sync_id, &syncing.to_string(), 2).unwrap();
        assert!(db
            .record_stability_settlement_with_rollback(top_up_id, &old_way.to_string(), "physical", 12_500, 15_000, 5_000, 10.0, 0, 2_500_000, "lsp_to_user", "02ab", None)
            .unwrap());
        assert!(db.persist_trade_rejection(aged_trade, "trade-4", "hash", "physical", &replying.to_string(), "02ef", "quote_expired", now, "{}").unwrap());
        assert!(db.mark_trade_response_in_flight(aged_trade, aged_reply).unwrap());
        assert_eq!(waiting(&db), sorted(vec![syncing, replying, old_way]));
        let aged = now - 3_601;
        db.conn.lock().unwrap().execute("UPDATE settlement_payments SET recorded_at = ?1 WHERE payment_id IN (?2, ?3)", params![aged, sync_id, top_up_id]).unwrap();
        assert_eq!(waiting(&db), sorted(vec![replying]), "the settlements stop counting");
        db.conn.lock().unwrap().execute("UPDATE trade_decisions SET next_response_attempt_at = ?1 WHERE inbound_payment_id = ?2", params![aged, aged_trade]).unwrap();
        assert!(waiting(&db).is_empty(), "and so does the trade response");

        // Each part is read through an index, not by reading every settlement, claim or decision.
        let plan = query_plan(&db, LSP_PAYMENTS_AWAITED_SQL);
        assert!(plan.iter().all(|step| !step.starts_with("SCAN")), "{plan:?}");
        for index in ["idx_settlement_payments_pending", "idx_trade_fee_refunds_created", "idx_trade_decisions_response_due"] {
            assert!(plan.iter().any(|step| step.contains(index)), "{index}: {plan:?}");
        }
    }

    #[test]
    fn the_payments_of_money_from_the_lsp_to_a_channel_are_found_whatever_their_age() {
        let db = Database::open_in_memory().unwrap();
        let (refunding, old_way, syncing): (u128, u128, u128) = (
            62_017_533_480_118_296_655_802_247_309_961_417_623,
            97_864_210_335_670_481_925_113_768_402_659_870_316,
            189_476_124_653_200_987_495_269_098_788_434_301_048,
        );
        let long_ago = chrono::Utc::now().timestamp() - 30 * 86_400;
        let payment = |payment_id: Option<&str>, trade: Option<&str>, outcome: Option<&str>, since: i64| LspMoneyPayment {
            payment_id: payment_id.map(str::to_owned),
            trade_payment_id: trade.map(str::to_owned),
            outcome: outcome.map(str::to_owned),
            since,
            found_final: false,
        };
        // A refund claimed a month ago and never recorded as sent, and one claimed with no id, as a retake leaves it.
        let (claimed, unrecorded) = ("3f9a6c1e8b2d7f4a0c5e9b3d1f6a8c2e4b7d0f9a3c6e1b8d5f2a7c4e0b9d6f13", "c4d7e0a3b6f9c2e5a8d1b4f7e0c3a6d9b2e5f8a1c4d7e0b3a6f9c2d5e8b1a4f7");
        let retaken = "9e2b5d8a1c4f7b0e3d6a9c2f5e8b1d4a7c0f3e6b9d2a5c8f1e4b7d0a3c6f9e2b";
        for (trade, id) in [(claimed, Some(unrecorded)), (retaken, None)] {
            assert!(db.persist_trade_rejection(trade, trade, "hash", "physical", &format!("0x{refunding:x}"), "02cd", "quote_expired", long_ago, "{}").unwrap());
            assert!(db.claim_trade_fee_refund(trade, 5_000, "02cd", long_ago, id).unwrap().is_none());
        }
        // Every row is read here: none keyed, nor any claim with no id, is left out.
        let all = |db: &Database, uid: u128| db.lsp_money_payments(uid, i64::MIN, i64::MIN).unwrap().payments;
        let mut found = all(&db, refunding);
        found.sort_by(|a, b| a.trade_payment_id.cmp(&b.trade_payment_id));
        assert_eq!(found, [payment(Some(unrecorded), Some(claimed), None, long_ago), payment(None, Some(retaken), None, long_ago)], "a decision keyed in hex is the channel's too");
        db.record_trade_fee_refund_payment(claimed, unrecorded).unwrap();
        assert!(db.mark_settlement_succeeded(unrecorded, Some(5_000), None, Some("outbound")).unwrap());
        let landed_refund = all(&db, refunding).into_iter().find(|payment| payment.payment_id.as_deref() == Some(unrecorded));
        assert_eq!(landed_refund.and_then(|payment| payment.outcome), Some("succeeded".to_owned()), "a refund that landed is still found");
        // A top-up an older daemon sent is found pending and succeeded, never once failed; a SYNC carries no money.
        db.save_channel("physical", &old_way.to_string(), 10.0, 10_000, 5_000, None).unwrap();
        let (landed, lost) = ("5b8e1d4a7c0f3b6e9d2a5c8f1b4e7a0d3c6f9b2e5d8a1c4f7b0e3d6a9c2f5e8b", "7c0f3b6e9d2a5c8f1b4e7a0d3c6f9b2e5d8a1c4f7b0e3d6a9c2f5e8b1d4a7c0f");
        for payment_id in [landed, lost] {
            assert!(db
                .record_stability_settlement_with_rollback(payment_id, &old_way.to_string(), "physical", 10_000, 12_500, 5_000, 10.0, 0, 2_500_000, "lsp_to_user", "02ab", None)
                .unwrap());
        }
        assert_eq!(all(&db, old_way).len(), 2);
        assert!(db.mark_settlement_succeeded(landed, Some(2_500_000), None, Some("outbound")).unwrap());
        db.conn.lock().unwrap().execute("UPDATE settlement_payments SET outcome = 'failed' WHERE payment_id = ?1", params![lost]).unwrap();
        assert!(all(&db, old_way).is_empty(), "one whose outcome is in, with no key, is left out");
        // Once keyed, it is read only by a pass whose listing came at or before its key.
        let keyed = BookChange {
            user_channel_id: old_way, delta_msat: 2_500_000, reason: BookReason::LspPayment, evidence: landed.to_owned(),
            cursor: None, channel_value_sats: None, detail: serde_json::json!({}), peer_channels: None,
        };
        assert_eq!(db.book(&keyed).unwrap(), BookOutcome::NotAnchored);
        let keyed_at = db.books_key_written_at(old_way, BookReason::LspPayment, landed).unwrap().unwrap();
        let found = db.lsp_money_payments(old_way, keyed_at, i64::MIN).unwrap().payments;
        assert_eq!((found.len(), found[0].payment_id.as_deref(), found[0].outcome.as_deref(), found[0].trade_payment_id.as_deref()), (1, Some(landed), Some("succeeded"), None));
        assert!(db.lsp_money_payments(old_way, keyed_at + 1, i64::MIN).unwrap().payments.is_empty());
        db.record_sync_payment("8a0f4c2e6b1d9e3f7a5c0b2d4e6f8a1c3e5b7d9f0a2c4e6b8d1f3a5c7e9b0d2f", &syncing.to_string(), 1).unwrap();
        assert!(all(&db, syncing).is_empty());
        // One read finds every channel's, each as its own read finds them.
        let by_channel = db.lsp_money_payments_by_channel(keyed_at, i64::MIN).unwrap();
        assert_eq!(by_channel.len(), 2);
        for uid in [refunding, old_way] {
            assert_eq!(by_channel[&uid], db.lsp_money_payments(uid, keyed_at, i64::MIN).unwrap());
        }
        // Settlements are read through their indexes only; every refund claim is read, through an index narrower than its table, and each key through the ledger's.
        let plan = query_plan(&db, LSP_MONEY_PAYMENTS_SQL);
        assert!(plan.iter().any(|step| step.contains("idx_settlement_payments_legacy_top_ups")), "{plan:?}");
        assert!(plan.iter().any(|step| step.starts_with("SEARCH e USING INDEX sqlite_autoindex_ledger_events")), "{plan:?}");
        let narrow = |step: &String| step == "SCAN r USING COVERING INDEX idx_trade_fee_refunds_created" || step.starts_with("SCAN (subquery");
        assert!(plan.iter().all(|step| !step.starts_with("SCAN") || narrow(step)), "{plan:?}");
    }

    #[test]
    fn a_channels_payments_of_money_from_the_lsp_are_listed_oldest_first() {
        let db = Database::open_in_memory().unwrap();
        let uid: u128 = 97_864_210_335_670_481_925_113_768_402_659_870_316;
        let now = chrono::Utc::now().timestamp();
        // A top-up an older daemon sent three hours ago, then two refunds, the newer claimed first.
        db.save_channel("physical", &uid.to_string(), 10.0, 10_000, 5_000, None).unwrap();
        let top_up = "2d6a9f3c7e1b5d8a0c4f7b2e6d9a3c8f1e5b0d4a7c2f6e9b3d8a1c5f0e4b7d2a";
        assert!(db
            .record_stability_settlement_with_rollback(top_up, &uid.to_string(), "physical", 10_000, 12_500, 5_000, 10.0, 0, 2_500_000, "lsp_to_user", "02ab", None)
            .unwrap());
        db.conn.lock().unwrap().execute("UPDATE settlement_payments SET recorded_at = ?1 WHERE payment_id = ?2", params![now - 3 * 3_600, top_up]).unwrap();
        let refunds = [
            ("b1e4a7d0c3f6b9e2a5d8c1f4b7e0a3d6c9f2b5e8a1d4c7f0b3e6a9d2c5f8b1e4", "e7a0d3c6f9b2e5a8d1c4f7b0e3a6d9c2f5b8e1a4d7c0f3b6e9a2d5c8f1b4e7a0", now - 3_600),
            ("a8d1c4f7b0e3a6d9c2f5b8e1a4d7c0f3b6e9a2d5c8f1b4e7a0d3c6f9b2e5a8d1", "f3b6e9a2d5c8f1b4e7a0d3c6f9b2e5a8d1c4f7b0e3a6d9c2f5b8e1a4d7c0f3b6", now - 2 * 3_600),
        ];
        for (trade, refund, claimed_at) in refunds {
            assert!(db.persist_trade_rejection(trade, trade, "hash", "physical", &uid.to_string(), "02cd", "quote_expired", claimed_at, "{}").unwrap());
            assert!(db.claim_trade_fee_refund(trade, 5_000, "02cd", claimed_at, Some(refund)).unwrap().is_none());
        }
        let found: Vec<_> = db.lsp_money_payments(uid, i64::MIN, i64::MIN).unwrap().payments.into_iter().map(|payment| payment.payment_id.unwrap()).collect();
        assert_eq!(found, [top_up, refunds[1].1, refunds[0].1]);
    }

    #[test]
    fn a_read_of_payments_of_money_from_the_lsp_leaves_out_the_decided_and_stops_at_its_limit_a_channel() {
        let db = Database::open_in_memory().unwrap();
        let (busy, quiet): (u128, u128) = (211_480_337_906_142_558_017_334_920_651_778_403_119, 58_903_117_664_205_381_940_276_115_802_349_667_210);
        let now = chrono::Utc::now().timestamp();
        let id = |n: u64| (0..4).map(|k| format!("{:016x}", (n * 4 + k + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15))).collect::<String>();
        let claim = |n: u64, user_channel_id: &str, claimed_at: i64, refund_id: Option<&str>| {
            let trade = id(n);
            assert!(db.persist_trade_rejection(&trade, &trade, "hash", "physical", user_channel_id, "02cd", "quote_expired", claimed_at, "{}").unwrap());
            assert!(db.claim_trade_fee_refund(&trade, 5_000, "02cd", claimed_at, refund_id).unwrap().is_none());
        };
        // One refund more than a read takes for the busy channel, and one for the quiet channel.
        let limit = LSP_MONEY_PAYMENTS_PER_CHANNEL as u64;
        for n in 0..=limit {
            claim(n, &busy.to_string(), now - 600 + n as i64, Some(&id(1_000 + n)));
        }
        claim(limit + 1, &quiet.to_string(), now - 600, Some(&id(2_000)));
        let unknown_until = now - 14 * 86_400;
        let read = db.lsp_money_payments_by_channel(0, unknown_until).unwrap();
        assert_eq!((read[&busy].payments.len(), read[&busy].more, read[&busy].payments[0].since), (LSP_MONEY_PAYMENTS_PER_CHANNEL, true, now - 600), "the oldest first");
        assert_eq!((read[&quiet].payments.len(), read[&quiet].more), (1, false), "a busy channel leaves none of another's out");
        // The oldest found final leaves room for the newest.
        db.note_lsp_payment_final(&id(1_000), now - 600, false, "unknown").unwrap();
        let read = db.lsp_money_payments_by_channel(0, unknown_until).unwrap();
        assert_eq!((read[&busy].payments.len(), read[&busy].more, read[&busy].payments[0].since), (LSP_MONEY_PAYMENTS_PER_CHANNEL, false, now - 599));
        // A key is read only by a pass whose listing came at or before it.
        let refused = BookChange {
            user_channel_id: quiet, delta_msat: 5_000, reason: BookReason::LspPayment, evidence: id(2_000),
            cursor: None, channel_value_sats: None, detail: serde_json::json!({}), peer_channels: None,
        };
        assert_eq!(db.book(&refused).unwrap(), BookOutcome::NotAnchored);
        let keyed_at = db.books_key_written_at(quiet, BookReason::LspPayment, &id(2_000)).unwrap().unwrap();
        assert_eq!(db.lsp_money_payments(quiet, keyed_at, unknown_until).unwrap().payments.len(), 1);
        assert_eq!(db.lsp_money_payments(quiet, keyed_at + 1, unknown_until).unwrap(), LspMoneyPayments::default());
        // A claim with no id is read until main stops waiting on it.
        claim(limit + 2, &quiet.to_string(), unknown_until, None);
        assert_eq!(db.lsp_money_payments(quiet, i64::MAX, unknown_until).unwrap(), LspMoneyPayments::default());
        assert_eq!(db.lsp_money_payments(quiet, i64::MAX, unknown_until - 1).unwrap().payments.len(), 1);
        // A channel id not in the books' decimal form is read by the same rule, its key found under the decimal id.
        claim(limit + 3, &format!("0{quiet}"), now - 300, Some(&id(2_001)));
        let read = |since| db.lsp_money_payments(quiet, since, unknown_until).unwrap().payments.into_iter().map(|payment| payment.payment_id).collect::<Vec<_>>();
        assert!(read(i64::MAX).contains(&Some(id(2_001))), "a refund with no key is read");
        db.note_lsp_payment_final(&id(2_001), now - 300, false, "unknown").unwrap();
        assert!(!read(i64::MAX).contains(&Some(id(2_001))), "unless it was found final");
        let refused = BookChange { evidence: id(2_001), ..refused };
        assert_eq!(db.book(&refused).unwrap(), BookOutcome::NotAnchored);
        let keyed_at = db.books_key_written_at(quiet, BookReason::LspPayment, &id(2_001)).unwrap().unwrap();
        assert!(read(keyed_at).contains(&Some(id(2_001))));
        assert!(!read(keyed_at + 1).contains(&Some(id(2_001))));
    }

    #[test]
    fn old_settled_payments_under_a_hex_id_leave_room_and_a_pending_one_is_still_read() {
        let db = Database::open_in_memory().unwrap();
        let uid: u128 = 143_906_552_817_330_284_619_075_442_918_603_771_205;
        let hex = format!("{uid:032x}");
        db.save_channel("physical", &uid.to_string(), 10.0, 10_000, 5_000, None).unwrap();
        let id = |n: u64| (0..4).map(|k| format!("{:016x}", (n * 4 + k + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15))).collect::<String>();
        // More top-ups than a read takes, sent the old way under the hex id and landed, then a newer one still pending.
        let limit = LSP_MONEY_PAYMENTS_PER_CHANNEL as u64;
        let pending = id(limit + 1);
        for n in 0..=limit + 1 {
            assert!(db
                .record_stability_settlement_with_rollback(&id(n), &hex, "physical", 10_000, 12_500, 5_000, 10.0, 0, 2_500_000, "lsp_to_user", "02ab", None)
                .unwrap());
        }
        db.conn
            .lock()
            .unwrap()
            .execute("UPDATE settlement_payments SET outcome = 'succeeded', recorded_at = recorded_at - 1000 WHERE payment_id <> ?1", params![pending])
            .unwrap();
        let read = db.lsp_money_payments(uid, i64::MIN, i64::MIN).unwrap();
        assert_eq!((read.payments.len(), read.more, read.payments[0].payment_id.as_deref()), (1, false, Some(pending.as_str())), "landed ones with no key are left out");
        // A landed one the books keyed is read by a pass listed at or before its key, as in the decimal form.
        let landed = BookChange {
            user_channel_id: uid, delta_msat: 2_500_000, reason: BookReason::LspPayment, evidence: id(0),
            cursor: None, channel_value_sats: None, detail: serde_json::json!({}), peer_channels: None,
        };
        assert_eq!(db.book(&landed).unwrap(), BookOutcome::NotAnchored);
        let keyed_at = db.books_key_written_at(uid, BookReason::LspPayment, &id(0)).unwrap().unwrap();
        let read = |since| db.lsp_money_payments(uid, since, i64::MIN).unwrap().payments.into_iter().map(|payment| payment.payment_id.unwrap()).collect::<Vec<_>>();
        assert_eq!(read(keyed_at), [id(0), pending.clone()]);
        assert_eq!(read(keyed_at + 1), [pending]);
    }

    #[test]
    fn a_refund_found_final_stays_noted_until_its_claim_or_its_record_changes() {
        let db = Database::open_in_memory().unwrap();
        let uid: u128 = 62_017_533_480_118_296_655_802_247_309_961_417_623;
        let (trade, refund_id) = ("3f9a6c1e8b2d7f4a0c5e9b3d1f6a8c2e4b7d0f9a3c6e1b8d5f2a7c4e0b9d6f13", "c4d7e0a3b6f9c2e5a8d1b4f7e0c3a6d9b2e5f8a1c4d7e0b3a6f9c2d5e8b1a4f7");
        let claimed_at = chrono::Utc::now().timestamp() - 7_200;
        assert!(db.persist_trade_rejection(trade, trade, "hash", "physical", &uid.to_string(), "02cd", "quote_expired", claimed_at, "{}").unwrap());
        assert!(db.claim_trade_fee_refund(trade, 5_000, "02cd", claimed_at, Some(refund_id)).unwrap().is_none());
        // A refund found final is left out of the read, so it is not asked about again.
        let found = |db: &Database| db.lsp_money_payments(uid, i64::MIN, i64::MIN).unwrap().payments.into_iter().map(|p| (p.since, p.found_final)).collect::<Vec<_>>();
        assert_eq!(found(&db), [(claimed_at, false)]);
        // LDK holds no record of a send that never left, with none recorded.
        db.note_lsp_payment_final(refund_id, claimed_at, false, "unknown").unwrap();
        assert!(found(&db).is_empty());
        // A send under the same id recorded since is asked about again.
        db.record_trade_fee_refund_payment(trade, refund_id).unwrap();
        assert_eq!(found(&db), [(claimed_at, false)]);
        db.note_lsp_payment_final(refund_id, claimed_at, true, "failed").unwrap();
        assert!(found(&db).is_empty());
        // A retake moves the claim, so the resend under the same id is asked about again.
        assert!(db.retake_failed_trade_fee_refund(trade, refund_id, claimed_at + 60).unwrap());
        db.record_trade_fee_refund_payment(trade, refund_id).unwrap();
        assert_eq!(found(&db), [(claimed_at + 60, false)]);
        // The note lives apart from main's rows.
        let marked: i64 = db.conn.lock().unwrap().query_row("SELECT COUNT(*) FROM books_lsp_payment_final", [], |row| row.get(0)).unwrap();
        assert_eq!(marked, 1);
    }

    #[test]
    fn pending_pay_backs_are_added_up_per_channel_to_a_limit() {
        let db = Database::open_in_memory().unwrap();
        for n in 0..40 {
            let channel = if n % 2 == 0 { "AB01" } else { "cd02" };
            db.conn.lock().unwrap().execute(
                "INSERT INTO inbound_stability_settlements (settlement_id, payment_id, amount_msat, direction, envelope, channel_id, state, created_at) VALUES (?1, ?2, 1000, 'inbound', 'e', ?3, 'pending', ?4)",
                params![format!("s{n}"), format!("p{n}"), channel, n],
            ).unwrap();
        }
        assert_eq!(db.pending_inbound_stability_settlements(32).unwrap().len(), 32, "the retry still reads a page");
        assert_eq!(db.pay_backs_unbooked(None, "ab01", 20).unwrap(), Some((20, 20_000)), "either notation of the id");
        assert_eq!(db.pay_backs_unbooked(None, "CD02", 20).unwrap(), Some((20, 20_000)));
        assert_eq!(db.pay_backs_unbooked(None, "ab01", 19).unwrap(), None, "past the limit the sum is unknown");
        assert_eq!(db.pay_backs_unbooked(None, "ef03", 20).unwrap(), Some((0, 0)));
    }

    #[test]
    fn a_trade_response_in_flight_stops_counting_an_hour_after_it_was_sent() {
        let db = Database::open_in_memory().unwrap();
        let (stuck, fresh): (u128, u128) = (
            118_406_377_952_013_486_620_948_751_330_276_904_115,
            276_590_134_847_216_903_558_017_462_391_805_726_449,
        );
        let now = chrono::Utc::now().timestamp();
        let waiting = || {
            let mut found: Vec<u128> = db.channels_awaiting_lsp_payment(now - 3_600).unwrap().into_iter().collect();
            found.sort_unstable();
            found
        };
        // A response sent two hours ago whose outcome never came.
        let stuck_trade = "6c9f2b5e8a1d4c7f0b3e6a9d2c5f8b1e4a7d0c3f6b9e2a5d8c1f4b7e0a3d6c9f";
        assert!(db.persist_trade_rejection(stuck_trade, "trade-4", "hash", "physical", &stuck.to_string(), "02ef", "quote_expired", now - 7_200, "{}").unwrap());
        assert!(db.reserve_trade_response_attempt(stuck_trade, 0, now - 7_200).unwrap());
        assert!(db.mark_trade_response_in_flight(stuck_trade, "f0c3a6d9b2e5f8c1a4d7b0e3f6c9a2d5b8e1f4c7a0d3b6e9f2c5a8d1b4e7f0c3").unwrap());
        assert!(waiting().is_empty(), "no longer a payment that could still land");
        // One sent now still counts.
        let fresh_trade = "2a5d8b1e4c7f0a3d6b9e2c5f8a1d4b7e0c3f6a9d2b5e8c1f4a7d0b3e6c9f2a5d";
        assert!(db.persist_trade_rejection(fresh_trade, "trade-5", "hash", "physical", &fresh.to_string(), "02ef", "quote_expired", now, "{}").unwrap());
        assert!(db.reserve_trade_response_attempt(fresh_trade, 0, now).unwrap());
        assert!(db.mark_trade_response_in_flight(fresh_trade, "9d2c5f8b1e4a7d0c3f6b9e2a5d8c1f4b7e0a3d6c9f2b5e8a1d4c7f0b3e6a9d2c").unwrap());
        assert_eq!(waiting(), vec![fresh]);
    }

    #[test]
    fn generic_ledger_append_rolls_back_event_when_reference_insert_fails() {
        let db = Database::open_in_memory().unwrap();
        db.conn
            .lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER inject_reference_failure
                 BEFORE INSERT ON ledger_event_refs
                 BEGIN SELECT RAISE(ABORT, 'injected reference failure'); END;",
            )
            .unwrap();
        let draft = LedgerEventDraft::from_audit_event(
            "PAYMENT_SUCCESSFUL",
            serde_json::json!({"payment_id": "atomic-payment"}),
        );

        assert!(db.append_ledger_event(&draft).is_err());
        let event_count: i64 = db
            .conn
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM ledger_events", [], |row| row.get(0))
            .unwrap();
        assert_eq!(event_count, 0);
    }

    #[test]
    fn reconstructed_snapshots_suppress_only_consecutive_duplicates() {
        let db = Database::open_in_memory().unwrap();
        let snapshot = |state: &str| {
            LedgerEventDraft::from_audit_event(
                "PEER_RECONSTRUCTED",
                serde_json::json!({"node_id": "peer", "state": state}),
            )
        };

        assert!(db
            .append_reconstructed_event_if_changed("peer", "peer", "A", &snapshot("A"))
            .unwrap());
        assert!(!db
            .append_reconstructed_event_if_changed("peer", "peer", "A", &snapshot("A"))
            .unwrap());
        assert!(db
            .append_reconstructed_event_if_changed("peer", "peer", "B", &snapshot("B"))
            .unwrap());
        assert!(db
            .append_reconstructed_event_if_changed("peer", "peer", "A", &snapshot("A"))
            .unwrap());

        let event_count: i64 = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM ledger_events WHERE event_type = 'PEER_RECONSTRUCTED'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(event_count, 3);
    }

    #[test]
    fn unchanged_channel_saves_do_not_append_accounting_events() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel("physical", "stable", 10.0, 10_000, 5_000, None)
            .unwrap();
        db.conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE channels SET updated_at = 42 WHERE user_channel_id = 'stable'",
                [],
            )
            .unwrap();
        db.save_channel("physical", "stable", 10.0, 10_000, 5_000, None)
            .unwrap();
        assert!(db
            .save_channel_preserving_backing("physical", "stable", 10.0, 5_000, None)
            .unwrap());
        let unchanged_updated_at: i64 = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT updated_at FROM channels WHERE user_channel_id = 'stable'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(unchanged_updated_at, 42);
        db.save_channel("physical", "stable", 11.0, 11_000, 4_000, None)
            .unwrap();
        db.save_channel("physical", "stable", 10.0, 10_000, 5_000, None)
            .unwrap();

        let event_count: i64 = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM ledger_events
                 WHERE event_type = 'CHANNEL_ACCOUNTING_STATE_COMMITTED'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(event_count, 3);
    }

    #[test]
    fn desktop_stability_success_is_terminal_and_atomic() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel("physical", "stable", 10.0, 10_000, 5_000, None)
            .unwrap();
        db.record_pending_stability_payment(
            "payment",
            1_000_000,
            Some(1.0),
            100_000.0,
            "counterparty",
            "physical",
            "stable",
            10.0,
            10_000,
            9_000,
            5_000,
            None,
        )
        .unwrap();
        assert!(db
            .complete_pending_stability_payment("payment", "hash", Some(25))
            .unwrap());

        let payment_status: String = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT status FROM payments WHERE payment_id = 'payment'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(payment_status, "completed");
        let terminal = db
            .list_ledger_events(&LedgerQuery {
                identifier: Some("stable".to_owned()),
                status: Some("completed".to_owned()),
                limit: 20,
                ..Default::default()
            })
            .unwrap()
            .events
            .into_iter()
            .find(|event| event.event_type == "STABILITY_PAYMENT_SETTLED")
            .unwrap();
        assert_eq!(terminal.detail["payment_id"], "payment");
    }

    #[test]
    fn terminal_ledger_failure_leaves_settlements_pending() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel("physical", "stable", 10.0, 10_000, 5_000, None)
            .unwrap();
        db.record_pending_stability_payment(
            "desktop-payment",
            1_000_000,
            Some(1.0),
            100_000.0,
            "counterparty",
            "physical",
            "stable",
            10.0,
            10_000,
            9_000,
            5_000,
            None,
        )
        .unwrap();
        db.record_stability_settlement_with_rollback(
            "lsp-payment",
            "stable",
            "physical",
            9_000,
            8_000,
            5_000,
            10.0,
            0,
            1_000_000,
            "outbound",
            "counterparty",
            None,
        )
        .unwrap();
        db.conn
            .lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER inject_terminal_ledger_failure
                 BEFORE INSERT ON ledger_events
                 WHEN NEW.event_type IN ('PAYMENT_SETTLED', 'STABILITY_PAYMENT_SETTLED')
                 BEGIN SELECT RAISE(ABORT, 'injected terminal failure'); END;",
            )
            .unwrap();

        assert!(db
            .complete_pending_stability_payment("desktop-payment", "hash", None)
            .is_err());
        assert!(db
            .mark_settlement_succeeded("lsp-payment", Some(1_000_000), None, Some("outbound"))
            .is_err());
        let desktop_status: String = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT status FROM payments WHERE payment_id = 'desktop-payment'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let lsp_outcome: String = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT outcome FROM settlement_payments WHERE payment_id = 'lsp-payment'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(desktop_status, "pending");
        assert_eq!(lsp_outcome, "pending");
    }

    #[test]
    fn injected_ledger_failure_rolls_back_accounting_mutation() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel("physical", "stable", 10.0, 10_000, 5_000, None)
            .unwrap();
        {
            let conn = db.conn.lock().unwrap();
            conn.execute_batch(
                "CREATE TRIGGER inject_ledger_failure
                 BEFORE INSERT ON ledger_events
                 BEGIN SELECT RAISE(ABORT, 'injected ledger failure'); END;",
            )
            .unwrap();
        }
        assert!(db
            .save_channel("physical", "stable", 99.0, 99_000, 1_000, None)
            .is_err());
        let channel = db.load_channel("stable").unwrap().unwrap();
        assert_eq!(channel.expected_usd, 10.0);
        assert_eq!(channel.backing_sats, 10_000);
        assert_eq!(channel.native_sats, 5_000);
    }

    #[test]
    fn money_moving_terminal_events_have_channel_refs_and_balanced_snapshots() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel("physical", "stable", 10.0, 10_000, 5_000, None)
            .unwrap();
        assert!(db
            .apply_sync_if_newer("stable", 1, 12.0, 12_000, 3_000)
            .unwrap());
        assert!(db
            .record_payment_and_maybe_update_backing(
                Some("stability-payment"),
                "stability",
                "received",
                1_000_000,
                Some(1.0),
                Some(100_000.0),
                "completed",
                Some("stable"),
                Some(1_000),
            )
            .unwrap()
            .is_new);
        assert!(db
            .persist_outgoing_reconciliation(
                "outgoing-payment",
                None,
                Some(25),
                "physical",
                "stable",
                11.0,
                11_000,
                5_000,
                None,
                Some(100_000.0),
            )
            .unwrap());
        db.record_payment(
            Some("splice-tx"),
            "splice_out",
            "sent",
            1_000_000,
            None,
            Some(100_000.0),
            None,
            "pending",
            Some("splice-tx"),
            None,
        )
        .unwrap();
        assert!(db
            .persist_splice_reconciliation(
                "splice-tx",
                "physical-after-splice",
                "stable",
                10.0,
                10_000,
                6_000,
                None,
            )
            .unwrap());
        let events = db
            .list_ledger_events(&LedgerQuery {
                identifier: Some("stable".to_owned()),
                limit: 50,
                ..Default::default()
            })
            .unwrap()
            .events;
        for event_type in [
            "SYNC_V1_APPLIED",
            "STABILITY_PAYMENT_RECORDED",
            "PAYMENT_OUTGOING_RECONCILED",
            "SPLICE_RECONCILED",
        ] {
            let event = events.iter().find(|event| event.event_type == event_type).unwrap();
            assert!(event.refs.iter().any(|reference| reference.role == "user_channel_id"));
            for snapshot in [event.before.as_ref().unwrap(), event.after.as_ref().unwrap()] {
                assert_eq!(
                    snapshot.backing_sats.unwrap() + snapshot.native_sats.unwrap(),
                    snapshot.live_receiver_sats.unwrap(),
                    "unbalanced snapshot for {event_type}"
                );
            }
        }
    }

    #[test]
    fn queued_splice_is_one_per_channel_until_it_finishes() {
        let db = Database::open_in_memory().unwrap();
        let QueueSpliceOutcome::Queued(row) = db.queue_splice_in("7", "peer", 50_000, 100, 0, "", None).unwrap() else {
            panic!("first request queues")
        };
        assert_eq!((row.status.as_str(), row.amount_sats, row.attempts, row.pending_on_node), ("queued", 50_000, 0, false));
        // A second request while the first is open changes nothing.
        assert!(matches!(
            db.queue_splice_in("7", "peer", 60_000, 101, 0, "", None).unwrap(),
            QueueSpliceOutcome::Busy(busy) if busy.amount_sats == 50_000
        ));
        assert!(db.mark_queued_splice_waking("7", row.request_id, 102).unwrap().is_some());
        assert!(matches!(db.queue_splice_in("7", "peer", 60_000, 103, 0, "", None).unwrap(), QueueSpliceOutcome::Busy(_)));
        // A failed row is replaced by the next request, which gets a new request id.
        let failed = db.fail_queued_splice("7", row.request_id, "waking", "wake timeout", 104).unwrap().unwrap();
        assert_eq!((failed.status.as_str(), failed.attempts, failed.last_attempt_at), ("failed", 1, Some(104)));
        let QueueSpliceOutcome::Queued(replaced) = db.queue_splice_in("7", "peer", 60_000, 105, 0, "", None).unwrap() else {
            panic!("a failed row is replaced")
        };
        assert_eq!((replaced.amount_sats, replaced.attempts, replaced.status.as_str(), replaced.last_error), (60_000, 0, "queued", None));
        assert_ne!(replaced.request_id, row.request_id);
        assert_eq!(db.list_queued_splices().unwrap().len(), 1);
    }

    #[test]
    fn queued_splice_released_by_a_failure_event_is_not_replaced_inside_the_backoff() {
        let db = Database::open_in_memory().unwrap();
        let QueueSpliceOutcome::Queued(row) = db.queue_splice_in("7", "peer", 10_000, 100, 120, "failed event", None).unwrap() else {
            panic!("not queued")
        };
        db.mark_queued_splice_splicing("7", row.request_id, Some("aa:0"), 1_000, 500, 101).unwrap();
        db.fail_queued_splice("7", row.request_id, "splicing", "failed event", 102).unwrap();
        // The event may have been stale: inside the backoff the row waits for a signing, whatever the caller checked before.
        assert!(matches!(db.queue_splice_in("7", "peer", 20_000, 102 + 119, 120, "failed event", None).unwrap(), QueueSpliceOutcome::Revivable(ref held) if held.request_id == row.request_id));
        assert_eq!(db.load_queued_splice("7").unwrap().unwrap().request_id, row.request_id);
        // Another text is the node's refusal or the operator's release: replaced at once.
        let QueueSpliceOutcome::Queued(again) = db.queue_splice_in("7", "peer", 20_000, 102 + 119, 120, "some other answer", None).unwrap() else {
            panic!("not replaced")
        };
        assert_ne!(again.request_id, row.request_id);
        // And so is a row the event released longer ago than the backoff.
        db.mark_queued_splice_splicing("7", again.request_id, Some("bb:0"), 1_000, 500, 201).unwrap();
        db.fail_queued_splice("7", again.request_id, "splicing", "failed event", 202).unwrap();
        assert!(matches!(db.queue_splice_in("7", "peer", 20_000, 202 + 119, 120, "failed event", None).unwrap(), QueueSpliceOutcome::Revivable(_)));
        assert!(matches!(db.queue_splice_in("7", "peer", 20_000, 202 + 120, 120, "failed event", None).unwrap(), QueueSpliceOutcome::Queued(_)));
    }

    #[test]
    fn manual_splice_note_is_one_per_channel_until_it_is_cleared_and_keeps_a_request_off_its_funding() {
        let db = Database::open_in_memory().unwrap();
        assert!(db.load_manual_splice("7").unwrap().is_none());
        assert!(!db.clear_manual_splice("7").unwrap(), "nothing to clear");
        assert_eq!(db.note_manual_splice_unless("7", "aa:0", 100, |_| true).unwrap(), ManualNoteOutcome::Noted { existed: false }, "no row, so nothing holds the channel");
        assert_eq!(
            db.load_manual_splice("7").unwrap(),
            Some(ManualSplice { user_channel_id: "7".into(), channel_funding_txo: "aa:0".into(), made_at: 100 })
        );
        // A request on the funding the note was made on is refused inside the save; one on another funding, or with none seen, goes through.
        assert!(matches!(db.queue_splice_in("7", "peer", 10_000, 101, 0, "", Some("aa:0")).unwrap(), QueueSpliceOutcome::ManualPending(ref note) if note.made_at == 100));
        assert!(db.load_queued_splice("7").unwrap().is_none());
        let QueueSpliceOutcome::Queued(row) = db.queue_splice_in("7", "peer", 10_000, 102, 0, "", Some("bb:0")).unwrap() else { panic!("not queued") };
        // A later splice by hand replaces the note and says so, unless the channel's row holds the channel.
        assert_eq!(db.note_manual_splice_unless("7", "bb:1", 103, |held| held.request_id == row.request_id).unwrap(), ManualNoteOutcome::Blocked(row.clone()));
        assert_eq!(db.load_manual_splice("7").unwrap().map(|note| note.made_at), Some(100), "unchanged");
        assert_eq!(db.last_lsp_wallet_splice_at().unwrap(), Some(100), "a held press makes no splice-in, so the wallet is not marked");
        assert_eq!(db.note_manual_splice_unless("7", "bb:1", 104, |_| false).unwrap(), ManualNoteOutcome::Noted { existed: true });
        assert_eq!(db.last_lsp_wallet_splice_at().unwrap(), Some(104));
        assert_eq!(db.note_manual_splice_unless("8", "cc:0", 105, |_| false).unwrap(), ManualNoteOutcome::Noted { existed: false });
        assert_eq!(db.load_manual_splice("7").unwrap().map(|note| (note.channel_funding_txo, note.made_at)), Some(("bb:1".into(), 104)));
        assert!(db.clear_manual_splice("7").unwrap());
        assert!(db.load_manual_splice("7").unwrap().is_none());
        assert!(db.load_manual_splice("8").unwrap().is_some());
    }

    #[test]
    fn queued_splice_with_a_call_pending_on_the_node_blocks_a_new_request_until_it_is_cleared() {
        let db = Database::open_in_memory().unwrap();
        db.queue_splice_in("7", "peer", 50_000, 100, 0, "", None).unwrap();
        let request_id = db.load_queued_splice("7").unwrap().unwrap().request_id;
        assert!(db.last_lsp_wallet_splice_at().unwrap().is_none());
        let splicing = db.mark_queued_splice_splicing("7", request_id, Some("aa:0"), 500_000, 400_000, 101).unwrap().unwrap();
        assert_eq!(
            (splicing.status.as_str(), splicing.channel_funding_txo.as_deref(), splicing.channel_value_before, splicing.lsp_sats_before, splicing.pending_on_node),
            ("splicing", Some("aa:0"), Some(500_000), Some(400_000), true)
        );
        assert_eq!(db.last_lsp_wallet_splice_at().unwrap(), Some(101));
        assert!(db.mark_queued_splice_splicing("7", request_id, Some("aa:0"), 500_000, 400_000, 102).unwrap().is_none(), "no second call while pending");
        assert_eq!(db.last_lsp_wallet_splice_at().unwrap(), Some(101), "no call, so the wallet is not marked");
        // A timeout is not an answer from the node: the call stays pending through the stall and a cancel.
        let stalled = db.stall_queued_splice_pending("7", request_id, "no negotiation", 102).unwrap().unwrap();
        assert!((stalled.status.as_str(), stalled.pending_on_node) == ("stalled", true));
        assert!(db.stall_queued_splice_pending("7", request_id, "again", 103).unwrap().is_none(), "already stalled");
        assert!(matches!(db.queue_splice_in("7", "peer", 1, 103, 0, "", None).unwrap(), QueueSpliceOutcome::PendingOnNode(_)));
        let cancelled = db.cancel_queued_splice("7", Some("by the operator"), false, "the splice negotiation failed", 104).unwrap().unwrap();
        assert!(cancelled.pending_on_node);
        assert!(matches!(db.queue_splice_in("7", "peer", 1, 105, 0, "", None).unwrap(), QueueSpliceOutcome::PendingOnNode(_)));
        // The job keeps looking at the cancelled row for as long as its call may still lock, however long that takes.
        assert_eq!(db.list_open_queued_splices().unwrap().len(), 1);
        // Once the node answers, or the operator releases the row, a new request may replace it.
        db.clear_queued_splice_pending("7", request_id, "the node dropped it", 106).unwrap().unwrap();
        assert!(db.clear_queued_splice_pending("7", request_id, "again", 107).unwrap().is_none(), "already clear");
        assert!(db.list_open_queued_splices().unwrap().is_empty(), "nothing left to watch");
        assert!(matches!(db.queue_splice_in("7", "peer", 1, 108, 0, "", None).unwrap(), QueueSpliceOutcome::Queued(_)));
        let request_id = db.load_queued_splice("7").unwrap().unwrap().request_id;
        db.mark_queued_splice_splicing("7", request_id, Some("aa:0"), 500_000, 400_000, 109).unwrap().unwrap();
        db.cancel_queued_splice("7", Some("by the operator"), false, "the splice negotiation failed", 110).unwrap().unwrap();
        assert!(db.cancel_queued_splice("7", None, false, "the splice negotiation failed", 111).unwrap().is_none(), "already cancelled");
        let released = db.cancel_queued_splice("7", Some("released by the operator"), true, "the splice negotiation failed", 112).unwrap().unwrap();
        assert_eq!((released.status.as_str(), released.pending_on_node, released.last_error.as_deref()), ("cancelled", false, Some("released by the operator")));
        assert!(db.cancel_queued_splice("7", None, true, "the splice negotiation failed", 113).unwrap().is_none(), "nothing left to release");
        assert!(matches!(db.queue_splice_in("7", "peer", 1, 114, 0, "", None).unwrap(), QueueSpliceOutcome::Queued(_)));
    }

    #[test]
    fn only_refusals_in_a_row_are_counted_and_any_other_failure_ends_the_run() {
        let db = Database::open_in_memory().unwrap();
        db.queue_splice_in("7", "peer", 50_000, 100, 0, "", None).unwrap();
        let request_id = db.load_queued_splice("7").unwrap().unwrap().request_id;
        let call = |at| db.mark_queued_splice_splicing("7", request_id, Some("aa:0"), 500_000, 400_000, at).unwrap().unwrap();
        call(101);
        assert_eq!(db.refuse_queued_splice("7", request_id, "splicing", "splice_in: busy", 102).unwrap().unwrap().refusals, 1);
        call(103);
        let twice = db.refuse_queued_splice("7", request_id, "splicing", "splice_in: busy", 104).unwrap().unwrap();
        assert_eq!((twice.attempts, twice.refusals), (2, 2));
        db.mark_queued_splice_waking("7", request_id, 105).unwrap();
        let timed_out = db.fail_queued_splice("7", request_id, "waking", "the phone did not come online", 106).unwrap().unwrap();
        assert_eq!((timed_out.attempts, timed_out.refusals), (3, 0));
        db.queue_splice_in("7", "peer", 50_000, 200, 0, "", None).unwrap();
        assert_eq!(db.load_queued_splice("7").unwrap().unwrap().refusals, 0, "a new request starts with none");
    }

    #[test]
    fn a_queued_splices_table_from_before_the_refusals_column_gets_it() {
        let dir = tempfile::tempdir().unwrap();
        {
            let conn = Connection::open(dir.path().join(DB_FILENAME)).unwrap();
            conn.execute_batch(
                "CREATE TABLE queued_splices (
                    user_channel_id TEXT PRIMARY KEY, counterparty TEXT NOT NULL, amount_sats INTEGER NOT NULL,
                    status TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0, last_error TEXT, wake_note TEXT,
                    funding_txo TEXT, negotiated_at INTEGER, wake_sent_at INTEGER, last_attempt_at INTEGER,
                    channel_funding_txo TEXT, channel_value_before INTEGER, lsp_sats_before INTEGER,
                    pending_on_node INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL
                );
                INSERT INTO queued_splices (user_channel_id, counterparty, amount_sats, status, attempts, last_error, created_at, updated_at)
                VALUES ('7', 'peer', 50000, 'failed', 4, 'splice_in: busy', 100, 100);",
            )
            .unwrap();
        }
        let db = Database::open(dir.path()).unwrap();
        let row = db.load_queued_splice("7").unwrap().unwrap();
        assert_eq!((row.attempts, row.refusals), (4, 0));
    }

    #[test]
    fn a_signing_ends_the_stall_of_a_call_the_node_had_not_reported_but_not_one_already_signed() {
        let db = Database::open_in_memory().unwrap();
        db.queue_splice_in("7", "peer", 50_000, 100, 0, "", None).unwrap();
        let request_id = db.load_queued_splice("7").unwrap().unwrap().request_id;
        db.mark_queued_splice_splicing("7", request_id, Some("aa:0"), 500_000, 400_000, 101).unwrap();
        db.stall_queued_splice_pending("7", request_id, "the node has not reported the splice-in call", 700).unwrap().unwrap();
        let signed = db.note_queued_splice_negotiated("7", request_id, "bb:1", 701).unwrap().unwrap();
        assert_eq!((signed.status.as_str(), signed.last_error.as_deref(), signed.funding_txo.as_deref()), ("negotiated", None, Some("bb:1")));
        db.stall_queued_splice_pending("7", request_id, "a splice was signed (bb:1) but has not locked", 20_000).unwrap().unwrap();
        let replayed = db.note_queued_splice_negotiated("7", request_id, "bb:1", 20_001).unwrap().unwrap();
        assert_eq!(
            (replayed.status.as_str(), replayed.last_error.as_deref()),
            ("stalled", Some("a splice was signed (bb:1) but has not locked"))
        );
    }

    #[test]
    fn queued_splice_lifecycle_from_call_to_lock() {
        let db = Database::open_in_memory().unwrap();
        db.queue_splice_in("7", "peer", 50_000, 100, 0, "", None).unwrap();
        let request_id = db.load_queued_splice("7").unwrap().unwrap().request_id;
        // A negotiation seen before the call was made is not this row's.
        assert!(db.note_queued_splice_negotiated("7", request_id, "aa:0", 101).unwrap().is_none());
        assert!(db.revive_queued_splice_negotiated("7", request_id, "aa:0", "the splice negotiation failed", 101).unwrap().is_none(), "nothing failed to revive");
        assert!(db.mark_queued_splice_waking("7", request_id + 1, 102).unwrap().is_none(), "another request's id");
        db.mark_queued_splice_waking("7", request_id, 102).unwrap();
        db.mark_queued_splice_splicing("7", request_id, Some("aa:0"), 500_000, 400_000, 103).unwrap();
        assert!(db.mark_queued_splice_splicing("7", request_id + 1, Some("aa:0"), 500_000, 400_000, 103).unwrap().is_none(), "another request's id");
        let negotiated = db.note_queued_splice_negotiated("7", request_id, "bb:1", 104).unwrap().unwrap();
        assert_eq!((negotiated.status.as_str(), negotiated.funding_txo.as_deref(), negotiated.negotiated_at), ("negotiated", Some("bb:1"), Some(104)));
        // A push for a splice the node is finishing keeps the state.
        assert!(db.note_queued_splice_wake_sent("7", request_id + 1, 105).unwrap().is_none(), "another request's id");
        let pushed = db.note_queued_splice_wake_sent("7", request_id, 105).unwrap().unwrap();
        assert_eq!((pushed.status.as_str(), pushed.wake_sent_at), ("negotiated", Some(105)));
        let locked = db.mark_queued_splice_locked("7", request_id, "bb:1", 106).unwrap().unwrap();
        assert_eq!((locked.status.as_str(), locked.pending_on_node, locked.funding_txo.as_deref()), ("locked", false, Some("bb:1")));
        assert!(db.list_open_queued_splices().unwrap().is_empty());
        assert!(db.cancel_queued_splice("7", None, true, "the splice negotiation failed", 107).unwrap().is_none(), "a locked row stays locked");
        assert!(db.mark_queued_splice_locked("7", request_id, "bb:1", 108).unwrap().is_none());
        assert!(db.note_queued_splice_wake_sent("7", request_id, 109).unwrap().is_none());
        assert!(db.note_queued_splice_negotiated("7", request_id, "cc:0", 110).unwrap().is_none(), "a locked row records no negotiation");
        assert!(matches!(db.queue_splice_in("7", "peer", 1, 110, 0, "", None).unwrap(), QueueSpliceOutcome::Queued(_)));
    }

    #[test]
    fn queued_splice_failures_count_and_never_stall_the_row() {
        let db = Database::open_in_memory().unwrap();
        db.queue_splice_in("7", "peer", 50_000, 100, 0, "", None).unwrap();
        let request_id = db.load_queued_splice("7").unwrap().unwrap().request_id;
        // A failure applies only to the state it was seen in.
        assert!(db.fail_queued_splice("7", request_id, "splicing", "negotiation failed", 101).unwrap().is_none());
        db.mark_queued_splice_splicing("7", request_id, Some("aa:0"), 500_000, 400_000, 102).unwrap();
        let failed = db.fail_queued_splice("7", request_id, "splicing", "negotiation failed", 103).unwrap().unwrap();
        assert_eq!(
            (failed.status.as_str(), failed.attempts, failed.last_error.as_deref(), failed.pending_on_node),
            ("failed", 1, Some("negotiation failed"), false)
        );
        db.mark_queued_splice_splicing("7", request_id, Some("aa:0"), 500_000, 400_000, 104).unwrap();
        let again = db.fail_queued_splice("7", request_id, "splicing", "splice_in: no such peer", 105).unwrap().unwrap();
        assert_eq!((again.status.as_str(), again.attempts), ("failed", 2), "a failed try waits for its next one, however many failed");
        assert!(db.list_open_queued_splices().unwrap().iter().any(|row| row.status == "failed"));
        db.note_queued_splice_wake_issue("7", request_id + 1, "no push token", 106).unwrap();
        assert_eq!(db.load_queued_splice("7").unwrap().unwrap().wake_note, None, "another request's id");
        db.note_queued_splice_wake_issue("7", request_id, "no push token", 106).unwrap();
        let noted = db.load_queued_splice("7").unwrap().unwrap();
        assert_eq!((noted.wake_note.as_deref(), noted.last_error.as_deref()), (Some("no push token"), Some("splice_in: no such peer")));
        let cancelled = db.cancel_queued_splice("7", Some("channel closed"), false, "the splice negotiation failed", 107).unwrap().unwrap();
        assert_eq!((cancelled.status.as_str(), cancelled.last_error.as_deref(), cancelled.wake_note), ("cancelled", Some("channel closed"), None));
        // Nothing of it may still lock, so the job stops looking at it.
        assert!(db.list_open_queued_splices().unwrap().is_empty());
    }

    #[test]
    fn a_release_clears_a_pending_call_only_while_it_is_the_call_that_was_checked() {
        let db = Database::open_in_memory().unwrap();
        let QueueSpliceOutcome::Queued(row) = db.queue_splice_in("7", "peer", 50_000, 100, 0, "", None).unwrap() else { panic!("queued") };
        db.mark_queued_splice_splicing("7", row.request_id, Some("aa:0"), 500_000, 400_000, 101).unwrap();
        let failure = "the splice negotiation failed";
        // Another request, another call, or a call with another signing: left pending.
        for stale in [(99, 101, ""), (100, 0, ""), (100, 101, "bb:1")] {
            assert!(db.release_queued_splice("7", None, stale, failure, 102).unwrap().is_none(), "{stale:?}");
        }
        assert!(db.load_queued_splice("7").unwrap().unwrap().pending_on_node);
        // Signed since the operator looked: the call they checked had no signing.
        db.note_queued_splice_negotiated("7", row.request_id, "bb:1", 103).unwrap();
        assert!(db.release_queued_splice("7", None, (100, 101, ""), failure, 104).unwrap().is_none());
        let released = db.release_queued_splice("7", None, (100, 101, "bb:1"), failure, 105).unwrap().unwrap();
        assert_eq!(
            (released.status.as_str(), released.pending_on_node, released.last_error.as_deref(), released.funding_txo.as_deref()),
            ("cancelled", false, Some("released by the operator"), Some("bb:1")),
            "the signing stays on the row, so its splice is still known if it lands"
        );
        assert!(db.release_queued_splice("7", None, (100, 101, "bb:1"), failure, 106).unwrap().is_none(), "nothing left to release");

        // A row with no call pending has no call to check: it is cancelled whatever the request names.
        let QueueSpliceOutcome::Queued(_) = db.queue_splice_in("8", "peer", 1, 110, 0, "", None).unwrap() else { panic!("queued") };
        let cancelled = db.release_queued_splice("8", Some("by the operator"), (0, 0, ""), failure, 111).unwrap().unwrap();
        assert_eq!((cancelled.status.as_str(), cancelled.last_error.as_deref()), ("cancelled", Some("by the operator")));
        // A locked row stays locked.
        let QueueSpliceOutcome::Queued(row) = db.queue_splice_in("9", "peer", 1, 120, 0, "", None).unwrap() else { panic!("queued") };
        db.mark_queued_splice_splicing("9", row.request_id, Some("aa:0"), 500_000, 400_000, 121).unwrap();
        db.mark_queued_splice_locked("9", row.request_id, "cc:0", 122).unwrap();
        assert!(db.release_queued_splice("9", None, (120, 121, "cc:0"), failure, 123).unwrap().is_none());
    }

    #[test]
    fn queued_splice_negotiation_is_recorded_on_any_pending_row_and_revives_one_a_failure_released() {
        let db = Database::open_in_memory().unwrap();
        let QueueSpliceOutcome::Queued(row) = db.queue_splice_in("7", "peer", 50_000, 100, 0, "", None).unwrap() else { panic!("queued") };
        db.mark_queued_splice_splicing("7", row.request_id, Some("aa:0"), 500_000, 400_000, 101).unwrap();
        // A row stalled with its call pending records the outpoint, and the signing ends the stall.
        db.stall_queued_splice_pending("7", row.request_id, "no answer", 102).unwrap();
        let stalled = db.note_queued_splice_negotiated("7", row.request_id, "bb:1", 103).unwrap().unwrap();
        assert_eq!((stalled.status.as_str(), stalled.funding_txo.as_deref(), stalled.negotiated_at, stalled.pending_on_node), ("negotiated", Some("bb:1"), Some(103), true));
        // So does a cancelled one whose call is pending.
        db.cancel_queued_splice("7", Some("by the operator"), false, "the splice negotiation failed", 104).unwrap();
        let cancelled = db.note_queued_splice_negotiated("7", row.request_id, "cc:2", 105).unwrap().unwrap();
        assert_eq!((cancelled.status.as_str(), cancelled.funding_txo.as_deref(), cancelled.pending_on_node), ("cancelled", Some("cc:2"), true));
        // Released by the node's answer, it records the time of that answer; a plain cancel keeps that answer, and a revival keeps it cancelled, pending again.
        let cleared = db.clear_queued_splice_pending("7", row.request_id, "the splice negotiation failed", 106).unwrap().unwrap();
        assert_eq!((cleared.status.as_str(), cleared.pending_on_node, cleared.last_attempt_at), ("cancelled", false, Some(106)));
        assert!(db.cancel_queued_splice("7", Some("again"), false, "the splice negotiation failed", 106).unwrap().is_none(), "already cancelled, not released");
        assert_eq!(db.load_queued_splice("7").unwrap().unwrap().last_error.as_deref(), Some("the splice negotiation failed"));
        let held = db.revive_queued_splice_negotiated("7", row.request_id, "dd:0", "the splice negotiation failed", 107).unwrap().unwrap();
        assert_eq!((held.status.as_str(), held.pending_on_node, held.funding_txo.as_deref()), ("cancelled", true, Some("dd:0")));
        // Released by the operator, it records nothing and cannot be revived.
        db.cancel_queued_splice("7", None, true, "the splice negotiation failed", 108).unwrap();
        assert!(db.note_queued_splice_negotiated("7", row.request_id, "ee:0", 109).unwrap().is_none());
        assert!(db.revive_queued_splice_negotiated("7", row.request_id, "ee:0", "the splice negotiation failed", 109).unwrap().is_none());

        // A failed row with no call pending is revived: pending again, negotiated, its error gone.
        let QueueSpliceOutcome::Queued(row) = db.queue_splice_in("8", "peer", 1, 108, 0, "", None).unwrap() else { panic!("queued") };
        db.mark_queued_splice_splicing("8", row.request_id, Some("aa:0"), 500_000, 400_000, 109).unwrap();
        assert!(db.revive_queued_splice_negotiated("8", row.request_id, "bb:1", "the splice negotiation failed", 110).unwrap().is_none(), "a pending call is noted, not revived");
        db.fail_queued_splice("8", row.request_id, "splicing", "the splice negotiation failed", 111).unwrap();
        db.note_queued_splice_wake_issue("8", row.request_id, "no push token", 112).unwrap();
        assert!(db.revive_queued_splice_negotiated("8", row.request_id + 1, "bb:1", "the splice negotiation failed", 113).unwrap().is_none(), "another request's id");
        let revived = db.revive_queued_splice_negotiated("8", row.request_id, "bb:1", "the splice negotiation failed", 113).unwrap().unwrap();
        assert_eq!(
            (revived.status.as_str(), revived.pending_on_node, revived.funding_txo.as_deref(), revived.negotiated_at, revived.last_error, revived.wake_note, revived.attempts),
            ("negotiated", true, Some("bb:1"), Some(113), None, None, 1)
        );
        // The next call clears what it recorded.
        db.fail_queued_splice("8", row.request_id, "negotiated", "the splice negotiation failed", 114).unwrap();
        let called = db.mark_queued_splice_splicing("8", row.request_id, Some("aa:0"), 500_000, 400_000, 115).unwrap().unwrap();
        assert_eq!((called.funding_txo, called.negotiated_at), (None, None));

        // A plain cancel on a row still showing the node's answer keeps that answer, so the call can still be revived; a forced one records the release.
        let QueueSpliceOutcome::Queued(row) = db.queue_splice_in("9", "peer", 1, 120, 0, "", None).unwrap() else { panic!("queued") };
        db.mark_queued_splice_splicing("9", row.request_id, Some("aa:0"), 500_000, 400_000, 121).unwrap();
        db.fail_queued_splice("9", row.request_id, "splicing", "the splice negotiation failed", 122).unwrap();
        let cancelled = db.cancel_queued_splice("9", Some("by the operator"), false, "the splice negotiation failed", 123).unwrap().unwrap();
        assert_eq!((cancelled.status.as_str(), cancelled.last_error.as_deref()), ("cancelled", Some("the splice negotiation failed")));
        let held = db.revive_queued_splice_negotiated("9", row.request_id, "bb:1", "the splice negotiation failed", 124).unwrap().unwrap();
        assert_eq!((held.status.as_str(), held.pending_on_node), ("cancelled", true));
        let released = db.cancel_queued_splice("9", None, true, "the splice negotiation failed", 125).unwrap().unwrap();
        assert_eq!((released.pending_on_node, released.last_error.as_deref()), (false, Some("released by the operator")));
    }

    #[test]
    fn queued_splice_pending_row_takes_no_new_call_even_once_stalled() {
        let db = Database::open_in_memory().unwrap();
        let QueueSpliceOutcome::Queued(row) = db.queue_splice_in("7", "peer", 50_000, 100, 0, "", None).unwrap() else { panic!("queued") };
        db.mark_queued_splice_splicing("7", row.request_id, Some("aa:0"), 500_000, 400_000, 101).unwrap().unwrap();
        // The call timed out with no answer: the row stalls, but the call is still pending on the node.
        let stalled = db.stall_queued_splice_pending("7", row.request_id, "no answer", 102).unwrap().unwrap();
        assert_eq!((stalled.status.as_str(), stalled.pending_on_node), ("stalled", true));
        assert!(
            db.mark_queued_splice_splicing("7", row.request_id, Some("aa:0"), 500_000, 400_000, 103).unwrap().is_none(),
            "a stalled row with a pending call gets no second call"
        );
        // A never-called row can be stalled too, and then called when the phone shows up.
        let QueueSpliceOutcome::Queued(other) = db.queue_splice_in("8", "peer", 50_000, 104, 0, "", None).unwrap() else { panic!("queued") };
        assert!(db.stall_queued_splice("7", row.request_id, "never called", 105).unwrap().is_none(), "only rows without a pending call");
        let never = db.stall_queued_splice("8", other.request_id, "never called", 105).unwrap().unwrap();
        assert_eq!((never.status.as_str(), never.pending_on_node, never.last_error.as_deref()), ("stalled", false, Some("never called")));
        assert!(db.mark_queued_splice_splicing("8", never.request_id, Some("aa:0"), 500_000, 400_000, 106).unwrap().is_some());
        // So can a row pushed for a retry of a call the node answered.
        let QueueSpliceOutcome::Queued(woken) = db.queue_splice_in("9", "peer", 50_000, 107, 0, "", None).unwrap() else { panic!("queued") };
        db.mark_queued_splice_splicing("9", woken.request_id, Some("aa:0"), 500_000, 400_000, 108).unwrap().unwrap();
        db.fail_queued_splice("9", woken.request_id, "splicing", "splice_in: refused", 109).unwrap().unwrap();
        db.mark_queued_splice_waking("9", woken.request_id, 110).unwrap().unwrap();
        let held = db.stall_queued_splice("9", woken.request_id, "the node cannot say", 111).unwrap().unwrap();
        assert_eq!((held.status.as_str(), held.pending_on_node, held.channel_funding_txo.as_deref()), ("stalled", false, Some("aa:0")));
    }

    #[test]
    fn queued_splice_updates_for_a_replaced_request_leave_its_replacement_alone() {
        let db = Database::open_in_memory().unwrap();
        let QueueSpliceOutcome::Queued(old) = db.queue_splice_in("7", "peer", 50_000, 100, 0, "", None).unwrap() else { panic!("queued") };
        db.mark_queued_splice_splicing("7", old.request_id, Some("aa:0"), 500_000, 400_000, 101).unwrap().unwrap();
        db.fail_queued_splice("7", old.request_id, "splicing", "splice_in: refused", 102).unwrap().unwrap();
        // The operator's new request replaces the failed row while a pass still holds the old one.
        let QueueSpliceOutcome::Queued(new) = db.queue_splice_in("7", "peer", 60_000, 103, 0, "", None).unwrap() else { panic!("replaced") };
        assert_ne!(new.request_id, old.request_id);
        assert!(db.mark_queued_splice_locked("7", old.request_id, "bb:1", 104).unwrap().is_none(), "the old request's lock");
        assert!(db.fail_queued_splice("7", old.request_id, "queued", "late", 104).unwrap().is_none(), "the old request's failure");
        assert!(db.stall_queued_splice("7", old.request_id, "late", 104).unwrap().is_none(), "the old request's stall");
        assert!(db.clear_queued_splice_pending("7", old.request_id, "late", 104).unwrap().is_none(), "the old request's release");
        db.mark_queued_splice_splicing("7", new.request_id, Some("bb:1"), 550_000, 450_000, 105).unwrap().unwrap();
        assert!(db.stall_queued_splice_pending("7", old.request_id, "late", 106).unwrap().is_none(), "the old request's pending stall");
        let untouched = db.load_queued_splice("7").unwrap().unwrap();
        assert_eq!(
            (untouched.request_id, untouched.status.as_str(), untouched.amount_sats, untouched.attempts, untouched.pending_on_node, untouched.last_error),
            (new.request_id, "splicing", 60_000, 0, true, None)
        );
        let locked = db.mark_queued_splice_locked("7", new.request_id, "cc:2", 107).unwrap().unwrap();
        assert_eq!((locked.status.as_str(), locked.funding_txo.as_deref()), ("locked", Some("cc:2")));
    }

    #[test]
    fn queued_splice_channel_gone_ends_every_open_row() {
        let db = Database::open_in_memory().unwrap();
        let QueueSpliceOutcome::Queued(row) = db.queue_splice_in("7", "peer", 50_000, 100, 0, "", None).unwrap() else { panic!("queued") };
        db.mark_queued_splice_splicing("7", row.request_id, Some("aa:0"), 500_000, 400_000, 101).unwrap();
        // A listing without the channel cancels the row but keeps its call pending; the closed event releases it.
        let unlisted = db.close_queued_splice_channel("7", "not listed", false, 102).unwrap().unwrap();
        assert_eq!(
            (unlisted.status.as_str(), unlisted.last_error.as_deref(), unlisted.pending_on_node, unlisted.lsp_sats_before),
            ("cancelled", Some("not listed"), true, None)
        );
        assert!(db.close_queued_splice_channel("7", "not listed", false, 103).unwrap().is_none(), "already cancelled");
        assert_eq!(db.list_open_queued_splices().unwrap().len(), 1, "the job still watches for its lock");
        let closed = db.close_queued_splice_channel("7", "the channel closed", true, 104).unwrap().unwrap();
        assert_eq!((closed.status.as_str(), closed.last_error.as_deref(), closed.pending_on_node), ("cancelled", Some("not listed"), false));
        assert!(db.close_queued_splice_channel("7", "again", true, 105).unwrap().is_none(), "nothing left to end");
        assert!(db.list_open_queued_splices().unwrap().is_empty());
        // A cancelled row whose call may still lock is ended by the closed event too, keeping the operator's reason.
        let QueueSpliceOutcome::Queued(row) = db.queue_splice_in("8", "peer", 1, 106, 0, "", None).unwrap() else { panic!("queued") };
        db.mark_queued_splice_splicing("8", row.request_id, Some("aa:0"), 500_000, 400_000, 107).unwrap();
        db.cancel_queued_splice("8", Some("by the operator"), false, "the splice negotiation failed", 108).unwrap();
        let ended = db.close_queued_splice_channel("8", "the channel closed", true, 109).unwrap().unwrap();
        assert_eq!((ended.status.as_str(), ended.last_error.as_deref(), ended.pending_on_node), ("cancelled", Some("by the operator"), false));
        // A locked row is left alone.
        let QueueSpliceOutcome::Queued(row) = db.queue_splice_in("9", "peer", 1, 110, 0, "", None).unwrap() else { panic!("queued") };
        db.mark_queued_splice_locked("9", row.request_id, "bb:1", 111).unwrap();
        assert!(db.close_queued_splice_channel("9", "the channel closed", true, 112).unwrap().is_none());
    }

    #[test]
    fn a_splice_is_the_lsps_by_its_negotiation_its_queued_funding_or_a_note_newer_than_the_books() {
        let db = Database::open_in_memory().unwrap();
        let uid: u128 = 189476124653200987495269098788434301048;
        let key = uid.to_string();
        let channel_id = "c11ceecf75fcf7e365a0b9ff9c3432e5c296fec25e6f67834f5726e4d6e5ebaa";
        let peer = "02f79713acb95af7a3213f69f5d08d7c11abbfa2aa12f90025c818e41aac782324";
        let before = "be859468d6051544a13110383786b959c4d88a602c99dbc870ce9ffaa855e5e0:0";
        let negotiated = "18421e773d8d839b83196331d7687fb2681939520af61de5cb65fb39b04a8ff3:1";
        let users = "f39cc5760e8936073c8fb24e17ad8fb4573ced71a79e3ed4506f1a5a831ced27:1";
        let QueueSpliceOutcome::Queued(row) = db.queue_splice_in(&key, peer, 50_000, 100, 0, "", None).unwrap() else { panic!("queued") };
        db.mark_queued_splice_splicing(&key, row.request_id, Some(before), 100_000, 50_000, 101).unwrap();
        assert_eq!(db.lsp_splice_part(uid, negotiated, 100_000, 150_000).unwrap(), None, "no funding noted until the node negotiates");
        db.note_queued_splice_negotiated(&key, row.request_id, negotiated, 102).unwrap();
        assert_eq!(db.lsp_splice_part(uid, negotiated, 100_000, 150_000).unwrap(), Some(LspSplicePart::Queued(50_000)), "negotiated, before the job sees the lock");
        assert_eq!(db.lsp_splice_part(uid, users, 100_000, 150_000).unwrap(), None);
        assert_eq!(db.lsp_splice_part(uid, "", 100_000, 150_000).unwrap(), None);
        db.mark_queued_splice_locked(&key, row.request_id, negotiated, 103).unwrap();
        assert_eq!(db.lsp_splice_part(uid, negotiated, 100_000, 150_000).unwrap(), Some(LspSplicePart::Queued(50_000)), "and once locked");

        // The operator's splice-out by hand leaves no note or row, but the node reports a negotiation only to a node that contributed to it.
        let operator_out = "ad9d2d8d4526a8e59add5fed56bfd930b171452ed9b28db8be2e3e12154b9976:0";
        assert_eq!(db.lsp_splice_part(uid, operator_out, 150_000, 130_000).unwrap(), None);
        let reported = serde_json::json!({
            "channel_id": channel_id, "user_channel_id": key, "counterparty_node_id": peer, "funding_txo": operator_out,
            "dedup_key": format!("lsp:splice-negotiated:{key}:{operator_out}"),
        });
        db.append_ledger_event(&LedgerEventDraft::from_audit_event("SPLICE_NEGOTIATED", reported)).unwrap();
        assert_eq!(db.lsp_splice_part(uid, operator_out, 150_000, 130_000).unwrap(), Some(LspSplicePart::Unknown), "a negotiation holds no amount");
        assert_eq!(db.lsp_splice_part(uid, users, 150_000, 130_000).unwrap(), None, "a negotiation of another funding says nothing of this one");

        // A splice-in by hand counts only while the value grows onto new funding and its note is newer than the books and every splice booked on them.
        let now = chrono::Utc::now().timestamp();
        db.anchor_booked_balance(uid, channel_id, 50_000_000, 150_000, ForwardCursor::default(), serde_json::json!({})).unwrap();
        db.conn.lock().unwrap().execute("UPDATE booked_balances SET anchored_at_ms = ?1", params![(now - 7_200) * 1000]).unwrap();
        db.note_manual_splice_unless(&key, before, now - 10_800, |_| false).unwrap();
        assert_eq!(db.lsp_splice_part(uid, users, 150_000, 200_000).unwrap(), None, "a note older than the books is spent");
        db.note_manual_splice_unless(&key, before, now - 3_600, |_| false).unwrap();
        assert_eq!(db.lsp_splice_part(uid, users, 150_000, 200_000).unwrap(), Some(LspSplicePart::Unknown), "a note holds no amount");
        assert_eq!(db.lsp_splice_part(uid, users, 150_000, 130_000).unwrap(), None, "a splice-out inside the note's window is the user's");
        assert_eq!(db.lsp_splice_part(uid, before, 150_000, 200_000).unwrap(), None, "the note's own funding is no new funding");
        let splice = BookChange {
            user_channel_id: uid,
            delta_msat: 0,
            reason: BookReason::Splice,
            evidence: "4e3c1e43500e59fe492c8c2eb19f7ab8645a305d26770b548fd5e1ffea361bcf:1".into(),
            cursor: None,
            channel_value_sats: Some(200_000),
            detail: serde_json::json!({}),
            peer_channels: None,
        };
        db.book(&splice).unwrap();
        assert_eq!(db.lsp_splice_part(uid, users, 200_000, 250_000).unwrap(), None, "its splice is booked, so a later one is not it");
    }
}
