//! Per-channel booked user balance, kept apart from the channel rows and created only on first anchor.

use rusqlite::{params, Connection, OptionalExtension, Result as SqliteResult, Row, TransactionBehavior};

use super::Database;
use crate::ledger::{self, LedgerCompleteness, LedgerEventDraft, LedgerRef};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ForwardCursor {
    pub spent_msat: u64,
    pub received_msat: u64,
    pub spent_count: u64,
    pub received_count: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CheckState {
    #[default]
    Ok,
    Watching,
    Paused,
}

impl CheckState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Watching => "watching",
            Self::Paused => "paused",
        }
    }

    fn parse(text: &str) -> Self {
        match text {
            "watching" => Self::Watching,
            "paused" => Self::Paused,
            _ => Self::Ok,
        }
    }
}

/// Below means the user holds less than the books say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GapDirection {
    Below,
    Above,
}

impl GapDirection {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Below => "below",
            Self::Above => "above",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "below" => Some(Self::Below),
            "above" => Some(Self::Above),
            _ => None,
        }
    }
}

/// Which figure a gap is: the user's balance under the books, the backing above them, or the user's balance above them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GapKind {
    Balance,
    Backing,
    Surplus,
}

impl GapKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Balance => "balance",
            Self::Backing => "backing",
            Self::Surplus => "surplus",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "balance" => Some(Self::Balance),
            "backing" => Some(Self::Backing),
            "surplus" => Some(Self::Surplus),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BooksCheck {
    pub state: CheckState,
    pub direction: Option<GapDirection>,
    pub gap_msat: u64,
    pub first_seen_ms: Option<i64>,
    pub sightings: u8,
    pub checked_at_ms: Option<i64>,
    /// Which figure a gap is; None without one, or on a check saved before it was recorded.
    pub gap_kind: Option<GapKind>,
    /// The booked figure this check was made against, so a reader can tell when a booking has moved the books since; None before the first check.
    pub booked_msat: Option<i64>,
    /// The gap below an operator kept, which a later gap below must pass before it counts; 0 when none is kept.
    pub kept_gap_msat: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BookedBalance {
    pub user_channel_id: u128,
    pub channel_id: String,
    /// Signed: a debit larger than the books takes them below zero, so the credit a missed event still owes nets against it.
    pub booked_user_msat: i64,
    pub channel_value_sats: u64,
    pub cursor: ForwardCursor,
    pub check: BooksCheck,
    pub closed_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BookReason {
    ForwardOut,
    ForwardIn,
    ForwardCatchUp,
    TopUpClaimed,
    LspPayment,
    SignedPayBack,
    InferredPayBack,
    TradeFee,
    Splice,
}

impl BookReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ForwardOut => "forward_out",
            Self::ForwardIn => "forward_in",
            Self::ForwardCatchUp => "forward_catch_up",
            Self::TopUpClaimed => "top_up_claimed",
            Self::LspPayment => "lsp_payment",
            Self::SignedPayBack => "signed_pay_back",
            Self::InferredPayBack => "inferred_pay_back",
            Self::TradeFee => "trade_fee",
            Self::Splice => "splice",
        }
    }

    /// Whether the channel comes from a record or a signed payload, not from the HTLC or listing that moved the money; such a payment can have used any of the peer's channels.
    pub fn channel_from_record(self) -> bool {
        matches!(self, Self::TopUpClaimed | Self::LspPayment | Self::SignedPayBack | Self::InferredPayBack | Self::TradeFee)
    }

    /// The reason `as_str` names, if any.
    pub fn parse(name: &str) -> Option<Self> {
        let all = [Self::ForwardOut, Self::ForwardIn, Self::ForwardCatchUp, Self::TopUpClaimed, Self::LspPayment, Self::SignedPayBack, Self::InferredPayBack, Self::TradeFee, Self::Splice];
        all.into_iter().find(|reason| reason.as_str() == name)
    }
}

/// What a listing made for a payment a record names shows of its peer: how many channels it has with the LSP, or that the payment's channel is not among them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerCount {
    Listed(u64),
    /// Two listings in a row answered without the payment's channel.
    Unlisted,
}

/// A payment kept for a books pass: a change kept whole when its booking found no count, or a payment from the LSP the pass reads again from its record.
#[derive(Debug, Clone)]
pub struct KeptPayment {
    pub payment_id: String,
    pub amount_msat: Option<u64>,
    pub change: Option<BookChange>,
    /// What the pass must check before it books the change: a signed pay-back's envelope.
    pub proof: Option<String>,
}

#[derive(Debug, Clone)]
pub struct BookChange {
    pub user_channel_id: u128,
    pub delta_msat: i64,
    pub reason: BookReason,
    pub evidence: String,
    pub cursor: Option<ForwardCursor>,
    pub channel_value_sats: Option<u64>,
    pub detail: serde_json::Value,
    /// What a listing made for this change shows of the peer, None when none could be made; a change whose channel comes from a record books only at one listed channel.
    pub peer_channels: Option<PeerCount>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BookOutcome {
    Applied { before_msat: i64, after_msat: i64 },
    /// The evidence was booked or refused before.
    AlreadyBooked,
    /// No open books; a payment a record names is refused for good under its evidence, as the books it could be added to start without it or have closed.
    NotAnchored,
    /// The peer has other channels with the LSP, so a payment whose channel comes from a record may have used another; nothing is booked, and its evidence is refused for good.
    ChannelAmbiguous,
    /// The peer's channels could not be counted for a payment whose channel comes from a record; nothing is booked yet, and the change is kept for a books pass, which books it once a listing answers.
    Kept,
    /// Two listings made for a payment whose channel comes from a record left its channel out; nothing is booked, and its evidence is refused for good.
    ChannelUnlisted,
    /// A payment a record names whose amount is not known; nothing is booked, and its evidence is refused for good.
    AmountUnknown,
}

impl BookOutcome {
    /// The reason a refused booking on open books is logged under; None for one booked, replayed or made without open books.
    pub fn peer_skip_reason(self) -> Option<&'static str> {
        match self {
            Self::ChannelAmbiguous => Some("channel_ambiguous"),
            Self::Kept => Some("kept"),
            Self::ChannelUnlisted => Some("channel_unlisted"),
            Self::AmountUnknown => Some("amount_unknown"),
            _ => None,
        }
    }
}
/// How an operator resolves a gap below: it was the user's spend, a payment to the LSP, or the books are kept as they stand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GapChoice {
    Spend,
    PaymentToLsp,
    Keep,
}

impl GapChoice {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Spend => "spend",
            Self::PaymentToLsp => "payment_to_lsp",
            Self::Keep => "keep",
        }
    }
}

/// What a resolution writes: the books with a fresh check and the gap it keeps, and the channel's allocation when it changes.
#[derive(Debug, Clone)]
pub struct GapResolution {
    pub choice: GapChoice,
    /// The books the resolution was worked out from; None for a row that could not be read, which is written again whole.
    pub booked_before_msat: Option<i64>,
    pub booked_after_msat: i64,
    pub kept_gap_msat: u64,
    /// How a row that could not be read is written again; None for open books paused below.
    pub rewrite: Option<BooksRewrite>,
    /// The channel's target, backing and native to save with the books; None leaves its row as it is.
    pub channel: Option<(f64, u64, u64)>,
    /// The channel's note, saved unchanged with its row.
    pub note: Option<String>,
    /// The figures the resolution was worked out from, written into its ledger row.
    pub detail: serde_json::Value,
}

/// A books row that could not be read, written again as an anchor writes one, from the same reads as the resolution.
#[derive(Debug, Clone)]
pub struct BooksRewrite {
    pub channel_id: String,
    pub channel_value_sats: u64,
    pub cursor: ForwardCursor,
    /// Payments from the LSP that landed in the balance the books start from without a key, each refused for good under its key so nothing books it again.
    pub landed: Vec<BookChange>,
}

/// A ledger row appended in a transaction, to be mirrored to the audit log after the commit.
type Committed = Option<(LedgerEventDraft, i64)>;

/// The row of a change the books took; only these count as booked.
const BOOKED_EVENT: &str = "BOOKED_BALANCE_CHANGED";
/// The row that refuses a payment a record names for good under its evidence key, so no later replay books it.
const REFUSED_EVENT: &str = "BOOKED_BALANCE_REFUSED";

const COLUMNS: &str = "user_channel_id, channel_id, booked_user_msat, channel_value_sats,
    fwd_spent_msat, fwd_received_msat, fwd_spent_count, fwd_received_count,
    check_state, gap_direction, gap_msat, gap_first_seen_ms, gap_sightings,
    checked_at_ms, closed_at, gap_kind, checked_booked_msat, kept_gap_msat";
fn create_table(conn: &Connection) -> SqliteResult<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS booked_balances (
            user_channel_id TEXT PRIMARY KEY,
            channel_id TEXT NOT NULL,
            booked_user_msat INTEGER NOT NULL,
            channel_value_sats INTEGER NOT NULL,
            fwd_spent_msat INTEGER NOT NULL,
            fwd_received_msat INTEGER NOT NULL,
            fwd_spent_count INTEGER NOT NULL,
            fwd_received_count INTEGER NOT NULL,
            check_state TEXT NOT NULL DEFAULT 'ok',
            gap_direction TEXT,
            gap_msat INTEGER NOT NULL DEFAULT 0,
            gap_first_seen_ms INTEGER,
            gap_sightings INTEGER NOT NULL DEFAULT 0,
            checked_at_ms INTEGER,
            anchored_at_ms INTEGER NOT NULL,
            updated_at_ms INTEGER NOT NULL,
            closed_at INTEGER,
            gap_kind TEXT,
            checked_booked_msat INTEGER,
            kept_gap_msat INTEGER NOT NULL DEFAULT 0
        );",
    )
}

/// Whether user channel ?1 has a payment from the LSP kept for a books pass, found by its index; a pay-back whose signature is still unchecked explains nothing.
const LSP_PAYMENT_KEPT_SQL: &str = "SELECT COALESCE(MAX(delta_msat IS NULL OR delta_msat > 0), 0), COALESCE(MAX(delta_msat < 0), 0)
     FROM books_lsp_payment_deferred WHERE user_channel_id IN (?1, '') AND proof IS NULL";

/// The books' note of each payment from the LSP that LDK found final, kept apart from main's rows: made when LDK reports it failed or holds no record of it past its grace, for the claim made at `claimed_at` with its send `recorded` or not.
pub(super) fn create_reads_table(conn: &Connection) -> SqliteResult<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS books_lsp_payment_final (
            payment_id TEXT PRIMARY KEY,
            claimed_at INTEGER NOT NULL,
            recorded INTEGER NOT NULL,
            status TEXT NOT NULL,
            marked_at_ms INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS books_lsp_payment_deferred (
            payment_id TEXT PRIMARY KEY,
            user_channel_id TEXT NOT NULL,
            amount_msat INTEGER,
            deferred_at_ms INTEGER NOT NULL,
            turn INTEGER NOT NULL,
            reason TEXT,
            delta_msat INTEGER,
            detail TEXT,
            proof TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_books_lsp_payment_deferred_channel ON books_lsp_payment_deferred(user_channel_id);
        CREATE INDEX IF NOT EXISTS idx_books_lsp_payment_deferred_turn ON books_lsp_payment_deferred(turn);
        CREATE INDEX IF NOT EXISTS idx_books_lsp_payment_deferred_unchecked ON books_lsp_payment_deferred(user_channel_id) WHERE proof IS NOT NULL;
        CREATE INDEX IF NOT EXISTS idx_books_lsp_payment_deferred_unchecked_turn ON books_lsp_payment_deferred(turn) WHERE proof IS NOT NULL;",
    )
}

/// Keeps a change whole after every payment kept so far; the last turn is read through the turn index.
const KEEP_CHANGE_SQL: &str = "INSERT INTO books_lsp_payment_deferred (payment_id, user_channel_id, deferred_at_ms, turn, reason, delta_msat, detail, proof)
     SELECT ?1, ?2, ?3, COALESCE(MAX(turn), 0) + 1, ?4, ?5, ?6, ?7 FROM books_lsp_payment_deferred WHERE 1
     ON CONFLICT(payment_id) DO NOTHING";

/// Keeps a payment from the LSP by its id after every payment kept so far; the last turn is read through the turn index.
const KEEP_PAYMENT_SQL: &str = "INSERT INTO books_lsp_payment_deferred (payment_id, user_channel_id, amount_msat, deferred_at_ms, turn)
     SELECT ?1, ?2, ?3, ?4, COALESCE(MAX(turn), 0) + 1 FROM books_lsp_payment_deferred WHERE 1
     ON CONFLICT(payment_id) DO NOTHING";

/// The payments kept for a books pass with nothing left to check, those tried longest ago first, read in the turn index's order with no sort.
const KEPT_BY_TURN_SQL: &str = "SELECT payment_id, amount_msat, user_channel_id, reason, delta_msat, detail, proof FROM books_lsp_payment_deferred WHERE proof IS NULL ORDER BY turn LIMIT ?1";

/// The pay-backs kept with their signature still unchecked, those tried longest ago first, read in their own index's order with no sort.
const UNCHECKED_BY_TURN_SQL: &str = "SELECT payment_id, amount_msat, user_channel_id, reason, delta_msat, detail, proof FROM books_lsp_payment_deferred WHERE proof IS NOT NULL ORDER BY turn LIMIT ?1";

/// How many pay-backs are kept with their signature unchecked, on channel ?1 and in all, read from their own index.
const UNCHECKED_COUNT_SQL: &str = "SELECT COALESCE(SUM(user_channel_id = ?1), 0), COUNT(*) FROM books_lsp_payment_deferred WHERE proof IS NOT NULL";

/// The pay-backs kept with their signature unchecked since before ?1, which are let go.
const UNCHECKED_EXPIRED_SQL: &str = "SELECT payment_id, amount_msat, user_channel_id, reason, delta_msat, detail, proof FROM books_lsp_payment_deferred WHERE proof IS NOT NULL AND deferred_at_ms < ?1 ORDER BY turn";

/// One payment kept for a books pass, by its id.
const KEPT_PAYMENT_SQL: &str = "SELECT payment_id, amount_msat, user_channel_id, reason, delta_msat, detail, proof FROM books_lsp_payment_deferred WHERE payment_id = ?1";

/// Moves a kept payment after every other; the last turn is read through the turn index.
const RETRY_LATER_SQL: &str = "UPDATE books_lsp_payment_deferred SET turn = (SELECT MAX(turn) FROM books_lsp_payment_deferred) + 1 WHERE payment_id = ?1";

/// A kept payment from a row of KEPT_BY_TURN_SQL or KEPT_PAYMENT_SQL.
fn kept_payment(row: &rusqlite::Row<'_>) -> SqliteResult<KeptPayment> {
    let (payment_id, amount_msat): (String, Option<i64>) = (row.get(0)?, row.get(1)?);
    let (uid, reason, delta_msat, detail): (String, Option<String>, Option<i64>, Option<String>) = (row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?);
    let change = match (uid.parse::<u128>().ok(), reason.as_deref().and_then(BookReason::parse), delta_msat) {
        (Some(user_channel_id), Some(reason), Some(delta_msat)) => Some(BookChange {
            user_channel_id,
            delta_msat,
            reason,
            evidence: payment_id.clone(),
            cursor: None,
            channel_value_sats: None,
            detail: detail.and_then(|detail| serde_json::from_str(&detail).ok()).unwrap_or_default(),
            peer_channels: None,
        }),
        _ => None,
    };
    Ok(KeptPayment { payment_id, amount_msat: amount_msat.map(|msat| u64::try_from(msat).unwrap_or(0)), change, proof: row.get(6)? })
}

fn table_exists(conn: &Connection) -> SqliteResult<bool> {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'booked_balances'",
        [],
        |_| Ok(()),
    )
    .optional()
    .map(|row| row.is_some())
}

fn to_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn to_u64(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

fn corrupt(index: usize, message: &str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, message.to_owned().into())
}

fn read_row(row: &Row) -> SqliteResult<BookedBalance> {
    let uid: String = row.get(0)?;
    let direction: Option<String> = row.get(9)?;
    Ok(BookedBalance {
        user_channel_id: uid.parse().map_err(|_| corrupt(0, "user_channel_id is not a number"))?,
        channel_id: row.get(1)?,
        booked_user_msat: row.get(2)?,
        channel_value_sats: to_u64(row.get(3)?),
        cursor: ForwardCursor {
            spent_msat: to_u64(row.get(4)?),
            received_msat: to_u64(row.get(5)?),
            spent_count: to_u64(row.get(6)?),
            received_count: to_u64(row.get(7)?),
        },
        check: BooksCheck {
            state: CheckState::parse(&row.get::<_, String>(8)?),
            direction: direction.as_deref().and_then(GapDirection::parse),
            gap_msat: to_u64(row.get(10)?),
            first_seen_ms: row.get(11)?,
            sightings: u8::try_from(row.get::<_, i64>(12)?).unwrap_or(u8::MAX),
            checked_at_ms: row.get(13)?,
            gap_kind: row.get::<_, Option<String>>(15)?.as_deref().and_then(GapKind::parse),
            booked_msat: row.get(16)?,
            kept_gap_msat: to_u64(row.get(17)?),
        },
        closed_at: row.get(14)?,
    })
}

fn draft(
    event_type: &str,
    severity: &str,
    now_ms: i64,
    dedup_key: Option<String>,
    uid: &str,
    channel_id: &str,
    mut detail: serde_json::Value,
) -> LedgerEventDraft {
    // The audit log copies only the detail, so the detail names the channel as the refs do.
    if let Some(fields) = detail.as_object_mut() {
        for (key, value) in [("channel_id", channel_id), ("user_channel_id", uid)] {
            if !value.is_empty() {
                fields.entry(key).or_insert_with(|| value.into());
            }
        }
    }
    LedgerEventDraft {
        event_type: event_type.to_owned(),
        category: "channel".to_owned(),
        severity: severity.to_owned(),
        status: "completed".to_owned(),
        source: "database".to_owned(),
        completeness: LedgerCompleteness::Observed,
        occurred_at_ms: now_ms,
        dedup_key,
        before: None,
        after: None,
        detail,
        refs: vec![LedgerRef::new("user_channel_id", uid), LedgerRef::new("channel_id", channel_id)],
    }
}

fn cursor_json(cursor: &ForwardCursor) -> serde_json::Value {
    serde_json::json!({
        "spent_msat": cursor.spent_msat,
        "received_msat": cursor.received_msat,
        "spent_count": cursor.spent_count,
        "received_count": cursor.received_count,
    })
}

fn merge_detail(base: &mut serde_json::Value, extra: &serde_json::Value) {
    if let (Some(base), Some(extra)) = (base.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            base.insert(key.clone(), value.clone());
        }
    }
}

fn open_row(conn: &Connection, uid: &str) -> SqliteResult<Option<(String, i64)>> {
    if !table_exists(conn)? {
        return Ok(None);
    }
    let row: Option<(String, i64)> = conn
        .query_row(
            "SELECT channel_id, booked_user_msat FROM booked_balances
             WHERE user_channel_id = ?1 AND closed_at IS NULL",
            params![uid],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(row)
}

/// The open books of `uid` read with every column, so a table an earlier build created fails here and books nothing; None without the table or an open row.
fn open_books(conn: &Connection, uid: &str) -> SqliteResult<Option<BookedBalance>> {
    if !table_exists(conn)? {
        return Ok(None);
    }
    conn.query_row(&format!("SELECT {COLUMNS} FROM booked_balances WHERE user_channel_id = ?1 AND closed_at IS NULL"), params![uid], read_row)
        .optional()
}

/// Writes `check` into the check columns of the books of `uid`.
fn write_check(conn: &Connection, uid: &str, check: &BooksCheck, now_ms: i64) -> SqliteResult<()> {
    conn.execute(
        "UPDATE booked_balances SET check_state = ?2, gap_direction = ?3, gap_msat = ?4,
             gap_first_seen_ms = ?5, gap_sightings = ?6,
             checked_at_ms = ?7, updated_at_ms = ?8, gap_kind = ?9, checked_booked_msat = ?10, kept_gap_msat = ?11
         WHERE user_channel_id = ?1",
        params![
            uid,
            check.state.as_str(),
            check.direction.map(GapDirection::as_str),
            to_i64(check.gap_msat),
            check.first_seen_ms,
            i64::from(check.sightings),
            check.checked_at_ms,
            now_ms,
            check.gap_kind.map(GapKind::as_str),
            check.booked_msat,
            to_i64(check.kept_gap_msat)
        ],
    )?;
    Ok(())
}

/// Lets go the pay-backs of channel `uid` kept with their signature unchecked, returning their ids.
fn let_go_unchecked_pay_backs_of(conn: &Connection, uid: &str) -> SqliteResult<Vec<String>> {
    let mut stmt = conn.prepare("DELETE FROM books_lsp_payment_deferred WHERE user_channel_id = ?1 AND proof IS NOT NULL RETURNING payment_id")?;
    let rows = stmt.query_map(params![uid], |row| row.get(0))?;
    rows.collect()
}

/// The start of every ledger key a change of `reason` to these books is written under.
fn key_prefix(uid: &str, reason: BookReason) -> String {
    format!("booked:{uid}:{}:", reason.as_str())
}

/// Whether a pass listed at `keyed_since_ms` still reads payment `payment` from the LSP to channel `uid`, by the rule `LSP_MONEY_PAYMENTS_SQL` applies to a row in the books' decimal form.
pub(super) fn lsp_money_payment_read(conn: &Connection, uid: u128, payment: &super::LspMoneyPayment, keyed_since_ms: i64) -> SqliteResult<bool> {
    let keyed_at = match &payment.payment_id {
        Some(id) => {
            let key = format!("{}{id}", key_prefix(&uid.to_string(), BookReason::LspPayment));
            conn.prepare_cached("SELECT occurred_at_ms FROM ledger_events WHERE dedup_key = ?1")?.query_row(params![key], |row| row.get::<_, i64>(0)).optional()?
        },
        None => None,
    };
    Ok(match keyed_at {
        Some(at) => at >= keyed_since_ms,
        None => !payment.found_final && (payment.trade_payment_id.is_some() || payment.outcome.as_deref() == Some("pending")),
    })
}

/// A channel's pending pay-backs, each with whether the books took it under a signed or inferred key; a refusal holds the key as well, but the books never took its pay-back.
const PAY_BACKS_UNBOOKED_SQL: &str = "SELECT s.amount_msat,
        EXISTS(SELECT 1 FROM ledger_events e WHERE e.dedup_key IN (?2 || s.payment_id, ?3 || s.payment_id) AND e.event_type = ?4)
    FROM inbound_stability_settlements s
    WHERE s.state = 'pending' AND lower(s.channel_id) = lower(?1)
    LIMIT ?5";

/// Whether a note made at `made_at` (unix seconds) is no older than the channel's open books and every splice booked on them.
pub(crate) fn noted_since_books(conn: &Connection, uid: &str, made_at: i64) -> SqliteResult<bool> {
    if !table_exists(conn)? {
        return Ok(false);
    }
    let anchored_at_ms: Option<i64> = conn
        .query_row(
            "SELECT anchored_at_ms FROM booked_balances WHERE user_channel_id = ?1 AND closed_at IS NULL",
            params![uid],
            |row| row.get(0),
        )
        .optional()?;
    let Some(anchored_at_ms) = anchored_at_ms else {
        return Ok(false);
    };
    // ';' sorts right after ':', so the range holds exactly the splice keys and is read off the key's index.
    let from = key_prefix(uid, BookReason::Splice);
    let to = format!("{};", from.trim_end_matches(':'));
    let last_splice_ms: Option<i64> = conn.query_row(
        "SELECT MAX(occurred_at_ms) FROM ledger_events WHERE dedup_key >= ?1 AND dedup_key < ?2 AND event_type = ?3",
        params![from, to, BOOKED_EVENT],
        |row| row.get(0),
    )?;
    Ok(made_at >= anchored_at_ms / 1000 && last_splice_ms.is_none_or(|ms| made_at >= ms / 1000))
}

/// The channel id the channel row of `uid` names, empty without one.
fn channel_row_id(conn: &Connection, uid: &str) -> SqliteResult<String> {
    let channel_id: Option<String> = conn.query_row("SELECT channel_id FROM channels WHERE user_channel_id = ?1", params![uid], |row| row.get(0)).optional()?;
    Ok(channel_id.unwrap_or_default())
}

/// The channel id of the closed books of `uid`; None when it has none.
fn closed_books_channel(conn: &Connection, uid: &str) -> SqliteResult<Option<String>> {
    if !table_exists(conn)? {
        return Ok(None);
    }
    conn.query_row("SELECT channel_id FROM booked_balances WHERE user_channel_id = ?1 AND closed_at IS NOT NULL", params![uid], |row| row.get(0)).optional()
}

/// Writes the row refusing `change` for good under `key`, returned for mirroring after the commit.
fn refuse(conn: &Connection, change: &BookChange, key: String, uid: &str, channel_id: &str, refused: &str, now_ms: i64) -> SqliteResult<Committed> {
    let mut detail = serde_json::json!({
        "reason": change.reason.as_str(),
        "evidence": change.evidence,
        "delta_msat": change.delta_msat,
        "refused": refused,
    });
    if let Some(PeerCount::Listed(count)) = change.peer_channels {
        detail["peer_channels"] = count.into();
    }
    merge_detail(&mut detail, &change.detail);
    let row = draft(REFUSED_EVENT, "info", now_ms, Some(key), uid, channel_id, detail);
    let appended = ledger::append_on_connection(conn, &row)?;
    Ok(appended.inserted.then_some((row, appended.event_id)))
}

/// Keeps `change` whole for a books pass, which books it as its event would have once a listing answers, after checking `proof` when given; one already kept stays as it is.
fn keep(conn: &Connection, change: &BookChange, uid: &str, proof: Option<&str>, now_ms: i64) -> SqliteResult<()> {
    conn.execute(KEEP_CHANGE_SQL, params![change.evidence, uid, now_ms, change.reason.as_str(), change.delta_msat, change.detail.to_string(), proof])?;
    Ok(())
}

/// Applies one change to the books and appends its ledger row, returned for mirroring after the commit; a repeated evidence key is a no-op.
pub(crate) fn book_and_capture(
    conn: &Connection,
    change: &BookChange,
    now_ms: i64,
) -> SqliteResult<(BookOutcome, Committed)> {
    capture(conn, change, None, now_ms)
}

/// As `book_and_capture`, for a payment a record names whose amount is not known: it is refused for good, unless its evidence was booked or refused before.
pub(crate) fn refuse_unknown_amount(conn: &Connection, change: &BookChange, now_ms: i64) -> SqliteResult<(BookOutcome, Committed)> {
    capture(conn, change, Some(BookOutcome::AmountUnknown), now_ms)
}

fn capture(conn: &Connection, change: &BookChange, refusal: Option<BookOutcome>, now_ms: i64) -> SqliteResult<(BookOutcome, Committed)> {
    let uid = change.user_channel_id.to_string();
    let key = format!("{}{}", key_prefix(&uid, change.reason), change.evidence);
    let record_named = change.reason.channel_from_record();
    if record_named {
        // A payment booked or refused before stays so, whatever has changed since.
        let booked: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM ledger_events WHERE dedup_key = ?1)", params![key], |row| row.get(0))?;
        if booked {
            return Ok((BookOutcome::AlreadyBooked, None));
        }
    }
    let Some(books) = open_books(conn, &uid)? else {
        if !record_named {
            return Ok((BookOutcome::NotAnchored, None));
        }
        // Books that start later read a balance that already holds the payment, and closed ones take nothing more, so a replay must find it refused.
        let (refused, channel_id) = match closed_books_channel(conn, &uid)? {
            Some(channel_id) => ("books_closed", channel_id),
            None => ("not_anchored", channel_row_id(conn, &uid)?),
        };
        return Ok((BookOutcome::NotAnchored, refuse(conn, change, key, &uid, &channel_id, refused, now_ms)?));
    };
    let (channel_id, before) = (books.channel_id, books.booked_user_msat);
    if record_named {
        // Only one channel listed for this change proves the payment used it; a later count may come after another channel closed, so a refusal takes the evidence key for good.
        let refused = match (refusal, change.peer_channels) {
            (Some(outcome), _) => Some(outcome),
            (None, Some(PeerCount::Listed(1))) => None,
            (None, Some(PeerCount::Listed(_))) => Some(BookOutcome::ChannelAmbiguous),
            (None, Some(PeerCount::Unlisted)) => Some(BookOutcome::ChannelUnlisted),
            // A listing with no answer proves nothing about the peer's channels, so the change waits for one that answers.
            (None, None) => {
                keep(conn, change, &uid, None, now_ms)?;
                return Ok((BookOutcome::Kept, None));
            }
        };
        if let Some(outcome) = refused {
            let reason = outcome.peer_skip_reason().unwrap_or("refused");
            return Ok((outcome, refuse(conn, change, key, &uid, &channel_id, reason, now_ms)?));
        }
    }
    // Never clamped at zero: the cursor and evidence move on with the change, so a debit the books could not hold is kept below zero, and the credit a missed event still owes nets against it.
    let after = before.saturating_add(change.delta_msat);
    let mut detail = serde_json::json!({
        "reason": change.reason.as_str(),
        "evidence": change.evidence,
        "delta_msat": change.delta_msat,
        "booked_before_msat": before,
        "booked_after_msat": after,
        "cursor": change.cursor.as_ref().map(cursor_json),
        "channel_value_sats": change.channel_value_sats,
    });
    merge_detail(&mut detail, &change.detail);
    let row = draft(BOOKED_EVENT, "info", now_ms, Some(key), &uid, &channel_id, detail);
    let appended = ledger::append_on_connection(conn, &row)?;
    if !appended.inserted {
        return Ok((BookOutcome::AlreadyBooked, None));
    }
    // A booking that moves the books leaves the last check made against other books, even when a later one moves them back.
    conn.execute(
        "UPDATE booked_balances SET booked_user_msat = ?2, updated_at_ms = ?3,
             checked_booked_msat = CASE WHEN ?4 THEN NULL ELSE checked_booked_msat END
         WHERE user_channel_id = ?1",
        params![uid, after, now_ms, change.delta_msat != 0],
    )?;
    if let Some(cursor) = &change.cursor {
        conn.execute(
            "UPDATE booked_balances SET fwd_spent_msat = ?2, fwd_received_msat = ?3,
                 fwd_spent_count = ?4, fwd_received_count = ?5 WHERE user_channel_id = ?1",
            params![
                uid,
                to_i64(cursor.spent_msat),
                to_i64(cursor.received_msat),
                to_i64(cursor.spent_count),
                to_i64(cursor.received_count)
            ],
        )?;
    }
    if let Some(value) = change.channel_value_sats {
        conn.execute(
            "UPDATE booked_balances SET channel_value_sats = ?2 WHERE user_channel_id = ?1",
            params![uid, to_i64(value)],
        )?;
    }
    Ok((BookOutcome::Applied { before_msat: before, after_msat: after }, Some((row, appended.event_id))))
}
/// Closes the books of a channel at `now` (milliseconds; `closed_at` is stored in unix seconds), returning the ledger row for mirroring after the commit; a missing table or row is not an error.
pub(crate) fn close_and_capture(conn: &Connection, user_channel_id: &str, now: i64) -> SqliteResult<Committed> {
    let Some((channel_id, booked)) = open_row(conn, user_channel_id)? else {
        return Ok(None);
    };
    conn.execute(
        "UPDATE booked_balances SET closed_at = ?2, updated_at_ms = ?3 WHERE user_channel_id = ?1",
        params![user_channel_id, now / 1000, now],
    )?;
    let row = draft(
        "BOOKED_BALANCE_CLOSED",
        "info",
        now,
        None,
        user_channel_id,
        &channel_id,
        serde_json::json!({ "user_channel_id": user_channel_id, "booked_user_msat": booked }),
    );
    let appended = ledger::append_on_connection(conn, &row)?;
    Ok(appended.inserted.then_some((row, appended.event_id)))
}

/// Runs a books write inside the caller's transaction under a savepoint; a failure undoes only the books writes and comes back as the inner error, for logging once the connection is let go.
pub(super) fn best_effort_books<T>(conn: &Connection, write: impl FnOnce(&Connection) -> SqliteResult<T>) -> SqliteResult<SqliteResult<T>> {
    conn.execute_batch("SAVEPOINT books")?;
    match write(conn) {
        Ok(value) => conn.execute_batch("RELEASE books").map(|()| Ok(value)),
        Err(error) => conn.execute_batch("ROLLBACK TO books; RELEASE books").map(|()| Err(error)),
    }
}

/// Logs a books write that failed inside another write, which went ahead without it; the key changes once a day, so a lasting failure keeps one record a day.
pub(super) fn log_skipped_books(op: &str, user_channel_id: &str, error: &rusqlite::Error) {
    let day = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs() / 86_400;
    crate::audit::audit_event(
        "DB_WRITE_FAILED",
        serde_json::json!({
            "op": op, "context": "books", "user_channel_id": user_channel_id, "error": error.to_string(), "books_skipped": true,
            "dedup_key": format!("lsp:books-db:{op}:{user_channel_id}:{day}"),
        }),
    );
}

pub(super) fn mirror(entry: Committed) {
    if let Some((draft, event_id)) = entry {
        crate::audit::mirror_committed_ledger_event(&draft, event_id);
    }
}

/// Adds the kept gap to a books table an earlier build made, before the open checks its columns; a fresh database has no table yet, and a table that has the column keeps it.
pub(super) fn add_kept_gap_column(conn: &Connection) -> SqliteResult<()> {
    if !table_exists(conn)? {
        return Ok(());
    }
    match conn.execute_batch("ALTER TABLE booked_balances ADD COLUMN kept_gap_msat INTEGER NOT NULL DEFAULT 0") {
        Err(rusqlite::Error::SqliteFailure(_, Some(message))) if message.starts_with("duplicate column name") => Ok(()),
        added => added,
    }
}

/// Resolves the books of `uid` as `resolution` says and appends its ledger row, with the rows refusing the landed payments a rewrite names, all for mirroring after the commit; None when the books are no longer as the resolution read them: open books paused below at the figure it read, or a row that still cannot be read.
fn resolve_and_capture(conn: &Connection, uid: &str, resolution: &GapResolution, now_ms: i64) -> SqliteResult<Option<Vec<Committed>>> {
    if !table_exists(conn)? {
        return Ok(None);
    }
    let read = conn.query_row(&format!("SELECT {COLUMNS} FROM booked_balances WHERE user_channel_id = ?1"), params![uid], read_row).optional();
    let after = resolution.booked_after_msat;
    let check = BooksCheck { checked_at_ms: Some(now_ms), booked_msat: Some(after), kept_gap_msat: resolution.kept_gap_msat, ..BooksCheck::default() };
    let mut entries = Vec::new();
    let mut body = serde_json::json!({});
    merge_detail(&mut body, &resolution.detail);
    let (channel_id, before, cursor) = match (&resolution.rewrite, read) {
        (None, Ok(Some(books)))
            if books.closed_at.is_none()
                && books.check.state == CheckState::Paused
                && books.check.direction == Some(GapDirection::Below)
                && resolution.booked_before_msat == Some(books.booked_user_msat) =>
        {
            conn.execute("UPDATE booked_balances SET booked_user_msat = ?2 WHERE user_channel_id = ?1", params![uid, after])?;
            write_check(conn, uid, &check, now_ms)?;
            (books.channel_id, Some(books.booked_user_msat), books.cursor)
        }
        // A row that still cannot be read is never parsed: it is written again whole, as an anchor writes one.
        (Some(rewrite), Err(_)) => {
            conn.execute("DELETE FROM booked_balances WHERE user_channel_id = ?1", params![uid])?;
            conn.execute(
                "INSERT INTO booked_balances
                    (user_channel_id, channel_id, booked_user_msat, channel_value_sats,
                     fwd_spent_msat, fwd_received_msat, fwd_spent_count, fwd_received_count,
                     anchored_at_ms, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
                params![
                    uid,
                    rewrite.channel_id,
                    after,
                    to_i64(rewrite.channel_value_sats),
                    to_i64(rewrite.cursor.spent_msat),
                    to_i64(rewrite.cursor.received_msat),
                    to_i64(rewrite.cursor.spent_count),
                    to_i64(rewrite.cursor.received_count),
                    now_ms
                ],
            )?;
            write_check(conn, uid, &check, now_ms)?;
            // The channel's kept payments landed in the balance the books start from, so none of them is booked again.
            let let_go = let_go_unchecked_pay_backs_of(conn, uid)?;
            let cleared: Vec<String> = {
                let mut stmt = conn.prepare("DELETE FROM books_lsp_payment_deferred WHERE user_channel_id = ?1 RETURNING payment_id")?;
                let rows = stmt.query_map(params![uid], |row| row.get(0))?;
                rows.collect::<SqliteResult<_>>()?
            };
            body["unchecked_pay_backs_let_go"] = serde_json::json!(let_go);
            body["kept_payments_cleared"] = serde_json::json!(cleared);
            for change in &rewrite.landed {
                let key = format!("{}{}", key_prefix(uid, change.reason), change.evidence);
                entries.push(refuse(conn, change, key, uid, &rewrite.channel_id, "books_rewritten", now_ms)?);
            }
            (rewrite.channel_id.clone(), None, rewrite.cursor)
        }
        _ => return Ok(None),
    };
    // The books' own figures are written over any the detail names, so the rows always add up to the books; a rewritten row starts the sum again.
    let own = serde_json::json!({
        "choice": resolution.choice.as_str(),
        "booked_before_msat": before,
        "booked_after_msat": after,
        "delta_msat": before.map(|before| after.saturating_sub(before)),
        "kept_gap_msat": resolution.kept_gap_msat,
        "cursor": cursor_json(&cursor),
    });
    merge_detail(&mut body, &own);
    let row = draft("BOOKED_BALANCE_RESOLVED", "info", now_ms, None, uid, &channel_id, body);
    let appended = ledger::append_on_connection(conn, &row)?;
    entries.push(appended.inserted.then_some((row, appended.event_id)));
    Ok(Some(entries))
}

/// Renames a books table an earlier build made without a column these books read, so the next anchor starts a fresh one, and returns its ledger row for mirroring; extra columns are kept, and the old keys still stop a payment the new books hold from booking again.
pub(super) fn set_aside_incomplete_table(conn: &Connection) -> SqliteResult<Committed> {
    if !table_exists(conn)? {
        return Ok(None);
    }
    let present: std::collections::HashSet<String> = {
        let mut stmt = conn.prepare("PRAGMA table_info(booked_balances)")?;
        let names = stmt.query_map([], |row| row.get::<_, String>(1))?;
        names.collect::<SqliteResult<_>>()?
    };
    let missing: Vec<&str> = COLUMNS.split(',').map(str::trim).chain(["anchored_at_ms", "updated_at_ms"]).filter(|name| !present.contains(*name)).collect();
    if missing.is_empty() {
        return Ok(None);
    }
    let now_ms = chrono::Utc::now().timestamp_millis();
    let renamed = format!("booked_balances_set_aside_{now_ms}");
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(&format!("ALTER TABLE booked_balances RENAME TO {renamed}"))?;
    let row = draft(
        "BOOKED_BALANCE_TABLE_SET_ASIDE",
        "warning",
        now_ms,
        None,
        "",
        "",
        serde_json::json!({ "renamed_to": renamed, "missing_columns": missing }),
    );
    let appended = ledger::append_on_connection(&tx, &row)?;
    tx.commit()?;
    Ok(appended.inserted.then_some((row, appended.event_id)))
}

impl Database {
    /// Creates the books for a channel; false when it already has a row, open or closed, which is kept as it is.
    pub fn anchor_booked_balance(
        &self,
        uid: u128,
        channel_id: &str,
        user_msat: u64,
        channel_value_sats: u64,
        cursor: ForwardCursor,
        detail: serde_json::Value,
    ) -> SqliteResult<bool> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        create_table(&tx)?;
        let uid = uid.to_string();
        // Closed books keep the keys of what they took, so new books on the same row could read those payments as booked.
        let exists: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM booked_balances WHERE user_channel_id = ?1)", params![uid], |row| row.get(0))?;
        if exists {
            return Ok(false);
        }
        let now_ms = chrono::Utc::now().timestamp_millis();
        tx.execute(
            "INSERT INTO booked_balances
                (user_channel_id, channel_id, booked_user_msat, channel_value_sats,
                 fwd_spent_msat, fwd_received_msat, fwd_spent_count, fwd_received_count,
                 anchored_at_ms, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
            params![
                uid,
                channel_id,
                to_i64(user_msat),
                to_i64(channel_value_sats),
                to_i64(cursor.spent_msat),
                to_i64(cursor.received_msat),
                to_i64(cursor.spent_count),
                to_i64(cursor.received_count),
                now_ms
            ],
        )?;
        let mut body = serde_json::json!({
            "booked_user_msat": user_msat,
            "channel_value_sats": channel_value_sats,
            "cursor": cursor_json(&cursor),
        });
        // A pay-back still unchecked landed in the balance the books start from, so it is let go rather than booked again.
        let let_go = let_go_unchecked_pay_backs_of(&tx, &uid)?;
        if !let_go.is_empty() {
            body["unchecked_pay_backs_let_go"] = serde_json::json!(let_go);
        }
        merge_detail(&mut body, &detail);
        let row = draft("BOOKED_BALANCE_ANCHORED", "info", now_ms, None, &uid, channel_id, body);
        let appended = ledger::append_on_connection(&tx, &row)?;
        tx.commit()?;
        mirror(appended.inserted.then_some((row, appended.event_id)));
        Ok(true)
    }

    pub fn booked_balance(&self, uid: u128) -> SqliteResult<Option<BookedBalance>> {
        let conn = self.conn.lock().unwrap();
        if !table_exists(&conn)? {
            return Ok(None);
        }
        conn.query_row(
            &format!("SELECT {COLUMNS} FROM booked_balances WHERE user_channel_id = ?1"),
            params![uid.to_string()],
            read_row,
        )
        .optional()
    }

    /// Open rows only.
    pub fn booked_balances(&self) -> SqliteResult<Vec<BookedBalance>> {
        let conn = self.conn.lock().unwrap();
        if !table_exists(&conn)? {
            return Ok(Vec::new());
        }
        let mut stmt = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM booked_balances WHERE closed_at IS NULL ORDER BY anchored_at_ms, user_channel_id"
        ))?;
        let rows = stmt.query_map([], read_row)?;
        rows.collect()
    }

    pub fn book(&self, change: &BookChange) -> SqliteResult<BookOutcome> {
        self.book_all(&[change]).map(|outcomes| outcomes[0])
    }

    /// How many pay-backs pending on `channel_id` the books of `uid` have not taken, and their msat, read from at most `limit` of them; None when more are pending.
    pub fn pay_backs_unbooked(&self, uid: Option<u128>, channel_id: &str, limit: usize) -> SqliteResult<Option<(usize, u64)>> {
        // With no books, no key is looked up, so every pay-back counts.
        let (signed, inferred) = uid
            .map(|uid| {
                let uid = uid.to_string();
                (key_prefix(&uid, BookReason::SignedPayBack), key_prefix(&uid, BookReason::InferredPayBack))
            })
            .unzip();
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(PAY_BACKS_UNBOOKED_SQL)?;
        let read = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
        let rows = stmt.query_map(params![channel_id, signed, inferred, BOOKED_EVENT, read], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, bool>(1)?)))?;
        let (mut seen, mut count, mut msat) = (0usize, 0usize, 0u64);
        for row in rows {
            let (amount_msat, booked) = row?;
            seen += 1;
            if seen > limit {
                return Ok(None);
            }
            // A pay-back the books took has left both them and the listing, so counting it as on its way would weigh it twice.
            if booked {
                continue;
            }
            count += 1;
            msat = msat.saturating_add(u64::try_from(amount_msat).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, amount_msat))?);
        }
        Ok(Some((count, msat)))
    }

    /// Books every change in one transaction, so either all of them land or none does; their outcomes in order.
    pub fn book_all(&self, changes: &[&BookChange]) -> SqliteResult<Vec<BookOutcome>> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        let mut outcomes = Vec::with_capacity(changes.len());
        let mut entries = Vec::with_capacity(changes.len());
        for change in changes {
            let (outcome, entry) = book_and_capture(&tx, change, now_ms)?;
            outcomes.push(outcome);
            entries.push(entry);
        }
        tx.commit()?;
        entries.into_iter().for_each(mirror);
        Ok(outcomes)
    }

    /// Refuses for good a payment a record names whose amount is not known, unless its evidence was booked or refused before; no open books refuse it as any payment before or after them.
    pub fn refuse_unknown_amount(&self, change: &BookChange) -> SqliteResult<BookOutcome> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (outcome, entry) = refuse_unknown_amount(&tx, change, chrono::Utc::now().timestamp_millis())?;
        tx.commit()?;
        mirror(entry);
        Ok(outcome)
    }

    /// When, in unix milliseconds, the books of `user_channel_id` booked or refused `reason` with `evidence`, so nothing books it again; None while it is free.
    pub fn books_key_written_at(&self, user_channel_id: u128, reason: BookReason, evidence: &str) -> SqliteResult<Option<i64>> {
        let key = format!("{}{evidence}", key_prefix(&user_channel_id.to_string(), reason));
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT occurred_at_ms FROM ledger_events WHERE dedup_key = ?1", params![key], |row| row.get(0)).optional()
    }

    /// The msat the books of `user_channel_id` moved by when they booked `reason` with `evidence`; None while it is free or was refused.
    pub fn booked_delta_msat(&self, user_channel_id: u128, reason: BookReason, evidence: &str) -> SqliteResult<Option<i64>> {
        let key = format!("{}{evidence}", key_prefix(&user_channel_id.to_string(), reason));
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT json_extract(detail_json, '$.delta_msat') FROM ledger_events WHERE dedup_key = ?1 AND event_type = ?2",
            params![key, BOOKED_EVENT],
            |row| row.get(0),
        )
        .optional()
    }

    /// Notes that LDK found payment `payment_id` from the LSP final, `status` failed or unknown, under the claim made at `claimed_at` with its send `recorded` or not, so the books stop asking about it until a retake or a recorded send; it replaces the note of an earlier claim.
    pub fn note_lsp_payment_final(&self, payment_id: &str, claimed_at: i64, recorded: bool, status: &str) -> SqliteResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO books_lsp_payment_final (payment_id, claimed_at, recorded, status, marked_at_ms) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(payment_id) DO UPDATE SET
                 claimed_at = excluded.claimed_at, recorded = excluded.recorded, status = excluded.status, marked_at_ms = excluded.marked_at_ms",
            params![payment_id, claimed_at, recorded, status, chrono::Utc::now().timestamp_millis()],
        )?;
        Ok(())
    }

    /// Keeps payment `payment_id` from the LSP to user channel `uid`, of `amount_msat` when known, for a books pass to book, as its peer's channels could not be listed or its booking failed; one already kept stays as it is. With no `uid`, as its record could not be read, it is kept under none, which every channel counts as its own until the pass reads the record again.
    pub fn defer_lsp_payment_booking(&self, payment_id: &str, uid: Option<u128>, amount_msat: Option<u64>) -> SqliteResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(KEEP_PAYMENT_SQL, params![payment_id, uid.map_or_else(String::new, |uid| uid.to_string()), amount_msat.map(to_i64), chrono::Utc::now().timestamp_millis()])?;
        Ok(())
    }

    /// Whether user channel `uid` has payments kept for a books pass that the books lack, as (any to the user, any to the LSP); a payment from the LSP read again from its record is one to the user, and one kept under no channel counts for every channel.
    pub fn lsp_payment_kept_for(&self, uid: u128) -> SqliteResult<(bool, bool)> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(LSP_PAYMENT_KEPT_SQL, params![uid.to_string()], |row| Ok((row.get(0)?, row.get(1)?)))
    }

    /// Keeps `change` whole for a books pass, which checks `proof` (a signed pay-back's envelope) before it books it, unless its channel already holds `per_channel` such unchecked pay-backs or all channels `in_all`; false when it is refused for that. One already kept stays as it is.
    pub fn keep_proven_change(&self, change: &BookChange, proof: &str, per_channel: usize, in_all: usize) -> SqliteResult<bool> {
        let conn = self.conn.lock().unwrap();
        let uid = change.user_channel_id.to_string();
        if conn.query_row("SELECT 1 FROM books_lsp_payment_deferred WHERE payment_id = ?1", params![change.evidence], |_| Ok(())).optional()?.is_some() {
            return Ok(true);
        }
        let (on_channel, all): (i64, i64) = conn.query_row(UNCHECKED_COUNT_SQL, params![uid], |row| Ok((row.get(0)?, row.get(1)?)))?;
        if to_u64(on_channel) >= per_channel as u64 || to_u64(all) >= in_all as u64 {
            return Ok(false);
        }
        keep(&conn, change, &uid, Some(proof), chrono::Utc::now().timestamp_millis())?;
        Ok(true)
    }

    /// Up to `limit` payments kept for a books pass to book with nothing left to check, those tried longest ago first.
    pub fn deferred_lsp_payment_bookings(&self, limit: usize) -> SqliteResult<Vec<KeptPayment>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(KEPT_BY_TURN_SQL)?;
        let rows = stmt.query_map(params![i64::try_from(limit).unwrap_or(i64::MAX)], kept_payment)?;
        rows.collect()
    }

    /// Up to `limit` pay-backs kept with their signature unchecked, those tried longest ago first.
    pub fn unchecked_pay_backs(&self, limit: usize) -> SqliteResult<Vec<KeptPayment>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(UNCHECKED_BY_TURN_SQL)?;
        let rows = stmt.query_map(params![i64::try_from(limit).unwrap_or(i64::MAX)], kept_payment)?;
        rows.collect()
    }

    /// Lets go every pay-back kept with its signature unchecked since before `before_ms`, and returns them.
    pub fn let_go_unchecked_pay_backs(&self, before_ms: i64) -> SqliteResult<Vec<KeptPayment>> {
        let conn = self.conn.lock().unwrap();
        let expired: Vec<KeptPayment> = {
            let mut stmt = conn.prepare(UNCHECKED_EXPIRED_SQL)?;
            let rows = stmt.query_map(params![before_ms], kept_payment)?;
            rows.collect::<SqliteResult<_>>()?
        };
        for kept in &expired {
            conn.execute("DELETE FROM books_lsp_payment_deferred WHERE payment_id = ?1", params![kept.payment_id])?;
        }
        Ok(expired)
    }

    /// Payment `payment_id`, if it is kept for a books pass.
    pub fn kept_lsp_payment(&self, payment_id: &str) -> SqliteResult<Option<KeptPayment>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(KEPT_PAYMENT_SQL, params![payment_id], kept_payment).optional()
    }

    /// Notes that a books pass tried payment `payment_id` again and could not book it yet, so the others are tried first next time.
    pub fn retry_deferred_lsp_payment_booking_later(&self, payment_id: &str) -> SqliteResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(RETRY_LATER_SQL, params![payment_id])?;
        Ok(())
    }

    /// Forgets payment `payment_id` kept for a books pass, once the pass has booked or refused it.
    pub fn drop_deferred_lsp_payment_booking(&self, payment_id: &str) -> SqliteResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM books_lsp_payment_deferred WHERE payment_id = ?1", params![payment_id])?;
        Ok(())
    }

    /// Writes the check columns; a transition, when given, is appended to the ledger in the same transaction.
    pub fn save_books_check(
        &self,
        uid: u128,
        check: &BooksCheck,
        transition: Option<(&'static str, serde_json::Value)>,
    ) -> SqliteResult<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let uid = uid.to_string();
        let Some((channel_id, _)) = open_row(&tx, &uid)? else {
            return Ok(());
        };
        let now_ms = chrono::Utc::now().timestamp_millis();
        write_check(&tx, &uid, check, now_ms)?;
        let mut entry = None;
        if let Some((event_type, detail)) = transition {
            let severity = if event_type == "BOOKED_BALANCE_MISMATCH" { "warning" } else { "info" };
            let row = draft(event_type, severity, now_ms, None, &uid, &channel_id, detail);
            let appended = ledger::append_on_connection(&tx, &row)?;
            entry = appended.inserted.then_some((row, appended.event_id));
        }
        tx.commit()?;
        mirror(entry);
        Ok(())
    }

    /// Resolves a gap below in one transaction: the books with a fresh check and the gap kept, the channel row when given, and the ledger row; false when the books are no longer as the resolution read them, so nothing is written.
    pub fn resolve_booked_gap(&self, uid: u128, channel_id: &str, resolution: &GapResolution) -> SqliteResult<bool> {
        let uid = uid.to_string();
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        let Some(entries) = resolve_and_capture(&tx, &uid, resolution, now_ms)? else {
            return Ok(false);
        };
        // Saved as a spend is, so the undo record of a top-up still on its way moves with the channel.
        let saved = match resolution.channel {
            Some((expected_usd, backing_sats, native_sats)) => super::save_channel_on(&tx, channel_id, &uid, expected_usd, backing_sats, native_sats, resolution.note.as_deref(), true, false)?.1,
            None => None,
        };
        tx.commit()?;
        drop(conn);
        mirror(saved);
        entries.into_iter().for_each(mirror);
        Ok(true)
    }

    /// Starts the open books of `uid` again in place from `user_msat`, the live balance, with the fresh `check`, while they still stand at `expected_booked_msat`, and appends a row counting it with `detail`; the cursor, value, anchor time and every key stay, and pay-backs still unchecked, which landed in that balance, are let go. False when the books moved or closed since they were read.
    pub fn restart_booked_balance(&self, uid: u128, expected_booked_msat: i64, user_msat: u64, check: &BooksCheck, detail: serde_json::Value) -> SqliteResult<bool> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let uid = uid.to_string();
        let Some(books) = open_books(&tx, &uid)?.filter(|books| books.booked_user_msat == expected_booked_msat) else {
            return Ok(false);
        };
        let (now_ms, after) = (chrono::Utc::now().timestamp_millis(), to_i64(user_msat));
        tx.execute("UPDATE booked_balances SET booked_user_msat = ?2 WHERE user_channel_id = ?1", params![uid, after])?;
        write_check(&tx, &uid, check, now_ms)?;
        // The books' own figures and cursor are written over any the detail names, so the rows always add up to the books.
        let mut body = serde_json::json!({});
        merge_detail(&mut body, &detail);
        let own = serde_json::json!({ "booked_before_msat": books.booked_user_msat, "booked_after_msat": after, "delta_msat": after.saturating_sub(books.booked_user_msat), "cursor": cursor_json(&books.cursor) });
        merge_detail(&mut body, &own);
        let let_go = let_go_unchecked_pay_backs_of(&tx, &uid)?;
        if !let_go.is_empty() {
            body["unchecked_pay_backs_let_go"] = serde_json::json!(let_go);
        }
        let row = draft("BOOKED_BALANCE_RESTARTED", "info", now_ms, None, &uid, &books.channel_id, body);
        let appended = ledger::append_on_connection(&tx, &row)?;
        tx.commit()?;
        mirror(appended.inserted.then_some((row, appended.event_id)));
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UID: u128 = 123_456_789_012_345_678_901_234_567_890;

    fn open() -> (tempfile::TempDir, Database) {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        (dir, db)
    }

    fn cursor() -> ForwardCursor {
        ForwardCursor { spent_msat: 7_000, received_msat: 9_000, spent_count: 2, received_count: 3 }
    }

    fn anchor(db: &Database, msat: u64) -> bool {
        db.anchor_booked_balance(UID, "abcd", msat, 100_000, cursor(), serde_json::json!({})).unwrap()
    }

    fn change(delta: i64, evidence: &str) -> BookChange {
        BookChange {
            user_channel_id: UID,
            delta_msat: delta,
            reason: BookReason::LspPayment,
            evidence: evidence.to_owned(),
            cursor: None,
            channel_value_sats: None,
            detail: serde_json::json!({}),
            peer_channels: Some(PeerCount::Listed(1)),
        }
    }

    fn events(db: &Database, event_type: &str) -> Vec<String> {
        let conn = db.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT detail_json FROM ledger_events WHERE event_type = ?1 ORDER BY id").unwrap();
        let rows = stmt.query_map(params![event_type], |row| row.get::<_, String>(0)).unwrap();
        rows.map(Result::unwrap).collect()
    }

    /// Whether the books of `uid` took the pay-back `payment_id`, read as the books pass reads it: pending alone on its channel, and left out of the sum.
    fn pay_back_booked(db: &Database, uid: u128, payment_id: &str) -> bool {
        let channel_id = format!("chan-{payment_id}");
        db.conn
            .lock()
            .unwrap()
            .execute(
                "INSERT OR IGNORE INTO inbound_stability_settlements (settlement_id, payment_id, channel_id, amount_msat, direction, envelope) VALUES (?1, ?1, ?2, 1000, 'user_to_lsp', '{}')",
                params![payment_id, channel_id],
            )
            .unwrap();
        db.pay_backs_unbooked(Some(uid), &channel_id, 1).unwrap() == Some((0, 0))
    }

    #[test]
    fn anchor_creates_the_row_once() {
        let (_dir, db) = open();
        assert!(anchor(&db, 50_000_000));
        assert!(!anchor(&db, 1));
        let books = db.booked_balance(UID).unwrap().unwrap();
        assert_eq!(books.user_channel_id, UID);
        assert_eq!(books.channel_id, "abcd");
        assert_eq!(books.booked_user_msat, 50_000_000);
        assert_eq!(books.channel_value_sats, 100_000);
        assert_eq!(books.cursor, cursor());
        assert_eq!(books.check, BooksCheck::default());
        assert_eq!(events(&db, "BOOKED_BALANCE_ANCHORED").len(), 1);
    }

    #[test]
    fn a_change_is_booked_once_per_evidence() {
        let (_dir, db) = open();
        anchor(&db, 50_000_000);
        assert_eq!(
            db.book(&change(-10_000, "p1")).unwrap(),
            BookOutcome::Applied { before_msat: 50_000_000, after_msat: 49_990_000 }
        );
        assert_eq!(db.book(&change(-10_000, "p1")).unwrap(), BookOutcome::AlreadyBooked);
        assert_eq!(db.booked_balance(UID).unwrap().unwrap().booked_user_msat, 49_990_000);
        assert_eq!(events(&db, "BOOKED_BALANCE_CHANGED").len(), 1);
    }

    #[test]
    fn a_change_no_record_names_is_booked_once_by_its_ledger_key_alone() {
        let (_dir, db) = open();
        anchor(&db, 50_000_000);
        // Nothing looks a splice or a forward up by its key before writing it, so the ledger's own key is all that stops a second booking.
        let splice = BookChange { reason: BookReason::Splice, channel_value_sats: Some(80_000), peer_channels: None, ..change(-20_000_000, "funding:1") };
        let moved = ForwardCursor { spent_msat: 7_010_500, spent_count: 3, ..cursor() };
        let forward = BookChange { reason: BookReason::ForwardOut, cursor: Some(moved), peer_channels: None, ..change(-10_500, "forward:1") };
        for booking in [&splice, &forward] {
            assert!(matches!(db.book(booking).unwrap(), BookOutcome::Applied { .. }), "{booking:?}");
        }
        let books = db.booked_balance(UID).unwrap().unwrap();
        assert_eq!((books.booked_user_msat, books.channel_value_sats, books.cursor), (29_989_500, 80_000, moved));
        for booking in [&splice, &forward] {
            assert_eq!(db.book(booking).unwrap(), BookOutcome::AlreadyBooked, "{booking:?}");
        }
        assert_eq!(db.booked_balance(UID).unwrap().unwrap(), books, "the second bookings moved nothing");
        assert_eq!(events(&db, "BOOKED_BALANCE_CHANGED").len(), 2);
    }

    #[test]
    fn a_pay_back_is_found_booked_by_its_payment_id_on_its_own_books() {
        let (_dir, db) = open();
        anchor(&db, 50_000_000);
        assert!(!pay_back_booked(&db, UID, "p1"));
        db.book(&BookChange { reason: BookReason::SignedPayBack, ..change(-2_000_000, "p1") }).unwrap();
        db.book(&BookChange { reason: BookReason::InferredPayBack, ..change(-1_000_000, "p2") }).unwrap();
        db.book(&change(1_000_000, "p3")).unwrap();
        assert!(pay_back_booked(&db, UID, "p1"));
        assert!(pay_back_booked(&db, UID, "p2"));
        assert!(!pay_back_booked(&db, UID, "p3"), "a payment to the user is no pay-back");
        assert!(!pay_back_booked(&db, UID + 1, "p1"), "another channel's books");
    }

    #[test]
    fn payments_kept_for_a_books_pass_are_kept_once_and_listed_those_tried_longest_ago_first() {
        let (_dir, db) = open();
        let (sync, refund, response) = (
            "9c2e5b8d1f4a7c0e3b6d9f2a5c8e1b4d7f0a3c6e9b2d5f8a1c4e7b0d3f6a9c2e",
            "4f7a0d3c6b9e2f5a8d1c4b7e0f3a6d9c2b5e8f1a4d7c0b3e6f9a2d5c8b1e4f7a",
            "d1e4b7a0c3f6e9b2d5a8c1f4e7b0a3d6c9f2e5b8a1d4c7f0b3e6a9d2c5f8b1e4",
        );
        const OTHER_UID: u128 = 987_654_321_098_765_432_109_876_543_210;
        assert_eq!(db.lsp_payment_kept_for(UID).unwrap(), (false, false));
        db.defer_lsp_payment_booking(sync, Some(UID), Some(1)).unwrap();
        db.defer_lsp_payment_booking(refund, Some(OTHER_UID), Some(2_150_000)).unwrap();
        db.defer_lsp_payment_booking(response, Some(UID), None).unwrap();
        // Kept again, a payment keeps its place, channel and amount.
        db.defer_lsp_payment_booking(sync, Some(OTHER_UID), Some(7)).unwrap();
        assert_eq!((db.lsp_payment_kept_for(UID).unwrap(), db.lsp_payment_kept_for(OTHER_UID).unwrap()), ((true, false), (true, false)), "money to the user");
        // A payment from the LSP is read again from its record, so nothing of its change is kept.
        assert!(db.deferred_lsp_payment_bookings(10).unwrap().iter().all(|kept| kept.change.is_none()));
        let kept = |limit| db.deferred_lsp_payment_bookings(limit).unwrap().into_iter().map(|kept| (kept.payment_id, kept.amount_msat)).collect::<Vec<_>>();
        assert_eq!(kept(10), [(sync.to_owned(), Some(1)), (refund.to_owned(), Some(2_150_000)), (response.to_owned(), None)]);
        assert_eq!(kept(2), [(sync.to_owned(), Some(1)), (refund.to_owned(), Some(2_150_000))]);
        // One tried and not booked goes behind the rest; one booked is gone.
        db.retry_deferred_lsp_payment_booking_later(sync).unwrap();
        assert_eq!(kept(10), [(refund.to_owned(), Some(2_150_000)), (response.to_owned(), None), (sync.to_owned(), Some(1))]);
        db.drop_deferred_lsp_payment_booking(refund).unwrap();
        db.retry_deferred_lsp_payment_booking_later(response).unwrap();
        assert_eq!(kept(10), [(sync.to_owned(), Some(1)), (response.to_owned(), None)]);
        assert_eq!(db.lsp_payment_kept_for(OTHER_UID).unwrap(), (false, false), "the other channel's one is gone");
        // A pay-back kept whole with its signature unchecked explains nothing and waits in its own queue.
        assert!(db.keep_proven_change(&BookChange { reason: BookReason::SignedPayBack, peer_channels: None, ..change(-2_000, "pay-back") }, "{}", 4, 64).unwrap());
        assert_eq!(db.lsp_payment_kept_for(UID).unwrap(), (true, false));
        assert!(db.deferred_lsp_payment_bookings(10).unwrap().iter().all(|kept| kept.proof.is_none()));
        assert_eq!(db.unchecked_pay_backs(10).unwrap().iter().map(|kept| (kept.payment_id.as_str(), kept.proof.as_deref())).collect::<Vec<_>>(), [("pay-back", Some("{}"))]);
        assert_eq!(db.kept_lsp_payment("pay-back").unwrap().unwrap().change.unwrap().delta_msat, -2_000);
        assert_eq!(db.kept_lsp_payment(response).unwrap().map(|kept| (kept.payment_id, kept.amount_msat)), Some((response.to_owned(), None)));
        assert!(db.kept_lsp_payment(refund).unwrap().is_none(), "dropped");
        db.drop_deferred_lsp_payment_booking("pay-back").unwrap();
        db.drop_deferred_lsp_payment_booking(sync).unwrap();
        db.drop_deferred_lsp_payment_booking(response).unwrap();
        assert_eq!(db.lsp_payment_kept_for(UID).unwrap(), (false, false));
        // One whose record could not be read is kept under no channel, so every channel counts it as money to the user that may be its own.
        let unread = "6b9e2d5a8c1f4b7e0d3a6c9f2b5e8d1a4c7f0b3e6d9a2c5f8b1e4d7a0c3f6b9e";
        db.defer_lsp_payment_booking(unread, None, Some(3_000)).unwrap();
        assert_eq!((db.lsp_payment_kept_for(UID).unwrap(), db.lsp_payment_kept_for(OTHER_UID).unwrap()), ((true, false), (true, false)));
        let kept_unread = db.kept_lsp_payment(unread).unwrap().unwrap();
        assert_eq!((kept_unread.amount_msat, kept_unread.change.is_none()), (Some(3_000), true), "the pass reads its record again");
        db.drop_deferred_lsp_payment_booking(unread).unwrap();
        let conn = db.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {LSP_PAYMENT_KEPT_SQL}")).unwrap();
        let plan: Vec<String> = stmt.query_map(params![UID.to_string()], |row| row.get(3)).unwrap().map(Result::unwrap).collect();
        assert!(plan.iter().any(|step| step.contains("idx_books_lsp_payment_deferred_channel")), "{plan:?}");
        assert!(!plan.iter().any(|step| step.starts_with("SCAN books_lsp_payment_deferred")), "{plan:?}");
    }

    #[test]
    fn pay_backs_kept_with_their_signature_unchecked_are_capped_a_channel_and_in_all_and_let_go_once_old() {
        let (_dir, db) = open();
        const OTHER_UID: u128 = 987_654_321_098_765_432_109_876_543_210;
        let pay_back = |uid: u128, n: usize| BookChange { user_channel_id: uid, reason: BookReason::SignedPayBack, peer_channels: None, ..change(-1_000, &format!("{uid:x}{n:032x}")) };
        for n in 0..2 {
            assert!(db.keep_proven_change(&pay_back(UID, n), "{}", 2, 3).unwrap());
        }
        assert!(!db.keep_proven_change(&pay_back(UID, 2), "{}", 2, 3).unwrap(), "the channel's cap");
        assert!(db.keep_proven_change(&pay_back(UID, 0), "{}", 2, 3).unwrap(), "one already kept stays");
        assert!(db.keep_proven_change(&pay_back(OTHER_UID, 0), "{}", 2, 3).unwrap());
        assert!(!db.keep_proven_change(&pay_back(OTHER_UID, 1), "{}", 2, 3).unwrap(), "the cap in all");
        // Payments from the LSP are kept whatever the unchecked pay-backs.
        db.defer_lsp_payment_booking("a6c1f4b7e0d3a6c9f2b5e8d1a4c7f0b3e6d9a2c5f8b1e4d7a0c3f6b9e2d5a8c1", Some(UID), Some(1)).unwrap();
        assert_eq!(db.deferred_lsp_payment_bookings(10).unwrap().len(), 1);
        assert_eq!(db.unchecked_pay_backs(2).unwrap().len(), 2, "their own limit");
        // Those kept since before the bound are let go; the rest stay.
        db.conn.lock().unwrap().execute("UPDATE books_lsp_payment_deferred SET deferred_at_ms = 1 WHERE payment_id = ?1", params![pay_back(UID, 0).evidence]).unwrap();
        let expired = db.let_go_unchecked_pay_backs(2).unwrap();
        assert_eq!(expired.iter().map(|kept| kept.payment_id.clone()).collect::<Vec<_>>(), [pay_back(UID, 0).evidence]);
        assert_eq!(db.unchecked_pay_backs(10).unwrap().len(), 2);
        assert!(db.keep_proven_change(&pay_back(UID, 3), "{}", 2, 4).unwrap(), "room again on the channel");
        let conn = db.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {UNCHECKED_COUNT_SQL}")).unwrap();
        let plan: Vec<String> = stmt.query_map(params![UID.to_string()], |row| row.get(3)).unwrap().map(Result::unwrap).collect();
        assert!(plan.iter().any(|step| step.contains("idx_books_lsp_payment_deferred_unchecked")), "{plan:?}");
    }

    #[test]
    fn books_anchored_on_a_channel_let_go_its_unchecked_pay_backs_which_landed_in_the_balance_they_start_from() {
        let (_dir, db) = open();
        const OTHER_UID: u128 = 987_654_321_098_765_432_109_876_543_210;
        let pay_back = |uid: u128, id: &str| BookChange { user_channel_id: uid, reason: BookReason::SignedPayBack, peer_channels: None, ..change(-1_000, id) };
        assert!(db.keep_proven_change(&pay_back(UID, "5d8a1c4f7b0e3d6a9c2f5b8e1d4a7c0f3b6e9d2a5c8f1b4e7a0d3c6f9b2e5d8a"), "{}", 4, 64).unwrap());
        assert!(db.keep_proven_change(&pay_back(OTHER_UID, "e3d6a9c2f5b8e1d4a7c0f3b6e9d2a5c8f1b4e7a0d3c6f9b2e5d8a1c4f7b0e3d6"), "{}", 4, 64).unwrap());
        anchor(&db, 1_000_000);
        assert_eq!(db.unchecked_pay_backs(10).unwrap().iter().map(|kept| kept.payment_id.as_str()).collect::<Vec<_>>(), ["e3d6a9c2f5b8e1d4a7c0f3b6e9d2a5c8f1b4e7a0d3c6f9b2e5d8a1c4f7b0e3d6"]);
        let conn = db.conn.lock().unwrap();
        let body: String = conn.query_row("SELECT detail_json FROM ledger_events WHERE event_type = 'BOOKED_BALANCE_ANCHORED'", [], |row| row.get(0)).unwrap();
        assert!(body.contains("5d8a1c4f7b0e3d6a9c2f5b8e1d4a7c0f3b6e9d2a5c8f1b4e7a0d3c6f9b2e5d8a"), "{body}");
    }

    #[test]
    fn a_claim_kept_whole_is_money_to_the_user() {
        let (_dir, db) = open();
        anchor(&db, 50_000_000);
        let claim = "b2bf64aa435be2145bd997b2d909639f48dbdbb42cdd0d2b5e65a39465506980";
        assert_eq!(db.book(&BookChange { reason: BookReason::TopUpClaimed, peer_channels: None, ..change(2_500_000, claim) }).unwrap(), BookOutcome::Kept);
        assert_eq!(db.lsp_payment_kept_for(UID).unwrap(), (true, false), "it explains money above the books until a pass books it");
    }

    #[test]
    fn payments_kept_for_a_books_pass_read_and_take_their_turns_through_the_turn_index() {
        let (_dir, db) = open();
        let conn = db.conn.lock().unwrap();
        for (sql, index) in [
            (KEEP_CHANGE_SQL, "idx_books_lsp_payment_deferred_turn"),
            (KEEP_PAYMENT_SQL, "idx_books_lsp_payment_deferred_turn"),
            (KEPT_BY_TURN_SQL, "idx_books_lsp_payment_deferred_turn"),
            (RETRY_LATER_SQL, "idx_books_lsp_payment_deferred_turn"),
            (UNCHECKED_BY_TURN_SQL, "idx_books_lsp_payment_deferred_unchecked_turn"),
            (UNCHECKED_EXPIRED_SQL, "idx_books_lsp_payment_deferred_unchecked_turn"),
        ] {
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let nulls = vec![rusqlite::types::Null; stmt.parameter_count()];
            let plan: Vec<String> = stmt.query_map(rusqlite::params_from_iter(nulls), |row| row.get(3)).unwrap().map(Result::unwrap).collect();
            assert!(plan.iter().any(|step| step.contains(index)), "{sql}: {plan:?}");
            assert!(!plan.iter().any(|step| step.contains("TEMP B-TREE")), "{sql}: {plan:?}");
        }
    }

    #[test]
    fn a_channels_pending_pay_backs_are_added_up_to_a_limit_and_found_by_its_index() {
        let (_dir, db) = open();
        anchor(&db, 50_000_000);
        for (n, channel_id) in ["AB01", "ab01", "ab01", "cd02"].into_iter().enumerate() {
            db.register_inbound_stability_settlement(&format!("s{n}"), &format!("p{n}"), channel_id, 1_000 * (n as u64 + 1), "user_to_lsp", "{}").unwrap();
        }
        db.book(&BookChange { reason: BookReason::SignedPayBack, ..change(-1_000, "p0") }).unwrap();
        assert_eq!(db.pay_backs_unbooked(Some(UID), "Ab01", 3).unwrap(), Some((2, 5_000)), "either notation of the id, less the one the books took");
        assert_eq!(db.pay_backs_unbooked(None, "ab01", 3).unwrap(), Some((3, 6_000)), "with no books every one counts");
        assert_eq!(db.pay_backs_unbooked(Some(UID), "ab01", 2).unwrap(), None, "past the limit, a booked one included, the sum is unknown");
        assert_eq!(db.pay_backs_unbooked(Some(UID), "ef03", 2).unwrap(), Some((0, 0)));
        let conn = db.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {PAY_BACKS_UNBOOKED_SQL}")).unwrap();
        let plan: Vec<String> = stmt.query_map(params!["ab01", "a", "b", BOOKED_EVENT, 3], |row| row.get(3)).unwrap().map(Result::unwrap).collect();
        assert!(plan.iter().any(|step| step.contains("idx_inbound_stability_settlements_pending_channel")), "{plan:?}");
        assert!(!plan.iter().any(|step| step.starts_with("SCAN")), "{plan:?}");
    }

    #[test]
    fn booking_without_books_creates_no_table() {
        let (_dir, db) = open();
        assert_eq!(db.book(&change(-10_000, "p1")).unwrap(), BookOutcome::NotAnchored);
        assert_eq!(events(&db, "BOOKED_BALANCE_REFUSED").len(), 1, "the payment is refused for good");
        let conn = db.conn.lock().unwrap();
        assert!(!table_exists(&conn).unwrap());
    }

    #[test]
    fn a_spend_beyond_the_books_takes_them_below_zero_and_a_later_credit_nets_against_it() {
        let (_dir, db) = open();
        anchor(&db, 1_000);
        assert_eq!(
            db.book(&change(-5_000, "p1")).unwrap(),
            BookOutcome::Applied { before_msat: 1_000, after_msat: -4_000 }
        );
        let detail: serde_json::Value = serde_json::from_str(&events(&db, "BOOKED_BALANCE_CHANGED")[0]).unwrap();
        assert_eq!((&detail["booked_before_msat"], &detail["booked_after_msat"]), (&serde_json::json!(1_000), &serde_json::json!(-4_000)));
        assert_eq!(db.booked_balance(UID).unwrap().unwrap().booked_user_msat, -4_000);
        // The credit a missed event owed comes later, and the books land where the payments put them.
        assert_eq!(db.book(&change(7_000, "r1")).unwrap(), BookOutcome::Applied { before_msat: -4_000, after_msat: 3_000 });
        assert_eq!(db.conn.lock().unwrap().execute("UPDATE booked_balances SET booked_user_msat = -2 WHERE user_channel_id = ?1", params![UID.to_string()]).unwrap(), 1);
        assert_eq!(db.booked_balance(UID).unwrap().unwrap().booked_user_msat, -2, "a figure below zero reads back as it was written");
        db.mark_channel_closed(&UID.to_string()).unwrap();
        let closed: serde_json::Value = serde_json::from_str(&events(&db, "BOOKED_BALANCE_CLOSED")[0]).unwrap();
        assert_eq!(closed["booked_user_msat"], -2, "the closing record keeps the signed figure");
    }

    #[test]
    fn the_check_state_is_kept_and_only_transitions_write_rows() {
        let (_dir, db) = open();
        anchor(&db, 50_000_000);
        let watching = BooksCheck {
            state: CheckState::Watching,
            direction: Some(GapDirection::Below),
            gap_msat: 12_000,
            first_seen_ms: Some(1_000),
            sightings: 1,
            checked_at_ms: Some(2_000),
            gap_kind: Some(GapKind::Balance),
            booked_msat: Some(50_000_000),
            kept_gap_msat: 0,
        };
        db.save_books_check(UID, &watching, None).unwrap();
        assert_eq!(db.booked_balance(UID).unwrap().unwrap().check, watching);
        assert!(events(&db, "BOOKED_BALANCE_MISMATCH").is_empty());
        let paused = BooksCheck { state: CheckState::Paused, sightings: 3, gap_kind: Some(GapKind::Backing), ..watching };
        db.save_books_check(UID, &paused, Some(("BOOKED_BALANCE_MISMATCH", serde_json::json!({"gap_msat": 12_000}))))
            .unwrap();
        assert_eq!(db.booked_balance(UID).unwrap().unwrap().check, paused);
        assert_eq!(events(&db, "BOOKED_BALANCE_MISMATCH").len(), 1);
    }

    #[test]
    fn a_booking_that_moves_the_books_leaves_the_last_check_made_against_other_books() {
        let (_dir, db) = open();
        anchor(&db, 50_000_000);
        let checked = |db: &Database| db.booked_balance(UID).unwrap().unwrap().check.booked_msat;
        let check = BooksCheck { direction: Some(GapDirection::Above), gap_msat: 3_000_000, checked_at_ms: Some(1_000), booked_msat: Some(50_000_000), ..Default::default() };
        db.save_books_check(UID, &check, None).unwrap();
        assert_eq!(checked(&db), Some(50_000_000));
        // A change of nothing, a replay and a refusal leave the books where the check found them.
        let splice = BookChange { reason: BookReason::Splice, channel_value_sats: Some(120_000), peer_channels: None, ..change(0, "funding:1") };
        assert!(matches!(db.book(&splice).unwrap(), BookOutcome::Applied { .. }));
        assert_eq!(db.book(&splice).unwrap(), BookOutcome::AlreadyBooked);
        assert_eq!(db.book(&BookChange { peer_channels: Some(PeerCount::Listed(2)), ..change(3_000_000, "refused") }).unwrap(), BookOutcome::ChannelAmbiguous);
        assert_eq!(checked(&db), Some(50_000_000));
        // Two bookings that cancel out bring the books back to the check's figure, but not its gap.
        assert!(matches!(db.book(&change(3_000_000, "in")).unwrap(), BookOutcome::Applied { .. }));
        assert_eq!(checked(&db), None);
        db.save_books_check(UID, &BooksCheck { booked_msat: Some(53_000_000), ..check.clone() }, None).unwrap();
        db.book_all(&[&change(3_000_000, "in-2"), &BookChange { reason: BookReason::ForwardOut, peer_channels: None, ..change(-3_000_000, "out-2") }]).unwrap();
        let books = db.booked_balance(UID).unwrap().unwrap();
        assert_eq!((books.booked_user_msat, books.check.booked_msat, books.check.gap_msat), (53_000_000, None, 3_000_000));
    }

    #[test]
    fn a_closed_channel_books_nothing_more() {
        let (_dir, db) = open();
        db.save_channel("abcd", &UID.to_string(), 10.0, 1_000, 0, None).unwrap();
        anchor(&db, 50_000_000);
        db.mark_channel_closed(&UID.to_string()).unwrap();
        assert_eq!(db.book(&change(-10_000, "p1")).unwrap(), BookOutcome::NotAnchored);
        assert!(db.booked_balances().unwrap().is_empty());
        let closed_at = db.booked_balance(UID).unwrap().unwrap().closed_at.unwrap();
        let channel_closed_at: i64 = db
            .conn
            .lock()
            .unwrap()
            .query_row("SELECT closed_at FROM channels WHERE user_channel_id = ?1", params![UID.to_string()], |row| row.get(0))
            .unwrap();
        assert!((closed_at - channel_closed_at).abs() <= 2);
        assert!((closed_at - chrono::Utc::now().timestamp()).abs() <= 5);
        assert_eq!(events(&db, "BOOKED_BALANCE_CLOSED").len(), 1);
    }

    #[test]
    fn a_channel_missing_from_a_listing_keeps_its_books_until_it_really_closes() {
        let (_dir, db) = open();
        db.save_channel("abcd", &UID.to_string(), 10.0, 1_000, 0, None).unwrap();
        anchor(&db, 50_000_000);
        db.mark_unlisted_channel_closed(&UID.to_string()).unwrap();
        assert!(db.load_all_channels().unwrap().is_empty(), "the channel row is soft-closed");
        assert_eq!(db.booked_balance(UID).unwrap().unwrap().closed_at, None);
        // The real close arrives after the row is already soft-closed.
        db.mark_channel_closed(&UID.to_string()).unwrap();
        assert!(db.booked_balance(UID).unwrap().unwrap().closed_at.is_some());
        db.mark_channel_closed(&UID.to_string()).unwrap();
        assert_eq!(events(&db, "BOOKED_BALANCE_CLOSED").len(), 1);
    }

    #[test]
    fn every_books_row_names_its_channel_in_the_detail_the_audit_log_copies() {
        let (_dir, db) = open();
        anchor(&db, 50_000_000);
        db.book(&change(-10_000, "p1")).unwrap();
        let paused = BooksCheck { state: CheckState::Paused, direction: Some(GapDirection::Below), gap_msat: 12_000, ..BooksCheck::default() };
        db.save_books_check(UID, &paused, Some(("BOOKED_BALANCE_MISMATCH", serde_json::json!({"channel_id": "kept"})))).unwrap();
        for event_type in ["BOOKED_BALANCE_ANCHORED", "BOOKED_BALANCE_CHANGED"] {
            let detail: serde_json::Value = serde_json::from_str(&events(&db, event_type)[0]).unwrap();
            assert_eq!((detail["channel_id"].as_str(), detail["user_channel_id"].as_str()), (Some("abcd"), Some(UID.to_string().as_str())), "{event_type}");
        }
        let mismatch: serde_json::Value = serde_json::from_str(&events(&db, "BOOKED_BALANCE_MISMATCH")[0]).unwrap();
        assert_eq!((mismatch["channel_id"].as_str(), mismatch["user_channel_id"].as_str()), (Some("kept"), Some(UID.to_string().as_str())));
    }

    #[test]
    fn the_books_survive_reopening_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let before = {
            let db = Database::open(dir.path()).unwrap();
            anchor(&db, 50_000_000);
            db.book(&change(-10_000, "p1")).unwrap();
            db.booked_balance(UID).unwrap().unwrap()
        };
        let db = Database::open(dir.path()).unwrap();
        assert_eq!(db.booked_balance(UID).unwrap().unwrap(), before);
    }

    #[test]
    fn changes_booked_together_land_together_or_not_at_all() {
        let (_dir, db) = open();
        anchor(&db, 50_000_000);
        let (out, into) = (change(-10_000, "out"), change(4_000, "in"));
        assert_eq!(
            db.book_all(&[&out, &into]).unwrap(),
            [BookOutcome::Applied { before_msat: 50_000_000, after_msat: 49_990_000 }, BookOutcome::Applied { before_msat: 49_990_000, after_msat: 49_994_000 }]
        );
        assert_eq!(db.book_all(&[&out, &into]).unwrap(), [BookOutcome::AlreadyBooked, BookOutcome::AlreadyBooked]);
        // The second write is refused, so the first is undone with it.
        db.conn.lock().unwrap().execute_batch("CREATE TRIGGER refuse_second BEFORE INSERT ON ledger_events WHEN NEW.detail_json LIKE '%\"evidence\":\"in-2\"%' BEGIN SELECT RAISE(ABORT, 'refused'); END;").unwrap();
        assert!(db.book_all(&[&change(-10_000, "out-2"), &change(4_000, "in-2")]).is_err());
        assert_eq!(db.booked_balance(UID).unwrap().unwrap().booked_user_msat, 49_994_000);
        assert_eq!(events(&db, "BOOKED_BALANCE_CHANGED").len(), 2);
        // Alone, the first books now, so it was not booked before.
        assert_eq!(db.book(&change(-10_000, "out-2")).unwrap(), BookOutcome::Applied { before_msat: 49_994_000, after_msat: 49_984_000 });
    }

    #[test]
    fn a_payment_named_by_a_record_is_booked_only_on_a_count_of_one_listed_for_it() {
        let (_dir, db) = open();
        anchor(&db, 50_000_000);
        let with = |reason: BookReason, evidence: &str, peer_channels: Option<PeerCount>| BookChange { reason, peer_channels, ..change(-10_000, evidence) };
        let record_keyed = [BookReason::TopUpClaimed, BookReason::LspPayment, BookReason::SignedPayBack, BookReason::InferredPayBack, BookReason::TradeFee];
        let from_the_htlc = [BookReason::ForwardOut, BookReason::ForwardIn, BookReason::ForwardCatchUp, BookReason::Splice];
        // A second channel listed and a channel two listings left out each refuse the payment for good.
        let refusals = [
            ("ambiguous", Some(PeerCount::Listed(2)), BookOutcome::ChannelAmbiguous, "channel_ambiguous"),
            ("unlisted", Some(PeerCount::Unlisted), BookOutcome::ChannelUnlisted, "channel_unlisted"),
        ];
        for reason in record_keyed {
            for (evidence, peer_channels, outcome, _) in refusals {
                assert_eq!(db.book(&with(reason, evidence, peer_channels)).unwrap(), outcome, "{reason:?} {evidence}");
            }
            // A count that could not be made keeps the change whole for a books pass, once, and refuses nothing.
            let uncounted = format!("uncounted-{}", reason.as_str());
            let detail = serde_json::json!({ "amount_msat": 10_000, "settlement_id": "s-7" });
            for _ in 0..2 {
                assert_eq!(db.book(&BookChange { detail: detail.clone(), ..with(reason, &uncounted, None) }).unwrap(), BookOutcome::Kept, "{reason:?}");
            }
            let kept = db.deferred_lsp_payment_bookings(10).unwrap().into_iter().find(|kept| kept.payment_id == uncounted).unwrap().change.unwrap();
            assert_eq!((kept.user_channel_id, kept.delta_msat, kept.reason, kept.evidence.as_str(), kept.peer_channels), (UID, -10_000, reason, uncounted.as_str(), None));
            assert_eq!(kept.detail, detail);
        }
        assert_eq!(db.deferred_lsp_payment_bookings(10).unwrap().len(), record_keyed.len());
        assert_eq!(db.booked_balance(UID).unwrap().unwrap().booked_user_msat, 50_000_000);
        for reason in from_the_htlc {
            assert!(matches!(db.book(&with(reason, reason.as_str(), None)).unwrap(), BookOutcome::Applied { .. }), "{reason:?} names its own channel");
        }
        assert_eq!(events(&db, "BOOKED_BALANCE_CHANGED").len(), from_the_htlc.len(), "no refusal booked anything");
        let refused: Vec<serde_json::Value> = events(&db, "BOOKED_BALANCE_REFUSED").iter().map(|row| serde_json::from_str(row).unwrap()).collect();
        assert_eq!(refused.len(), record_keyed.len() * refusals.len());
        for (row, (reason, (evidence, peer_channels, _, refused_as))) in refused.iter().zip(record_keyed.iter().flat_map(|reason| refusals.iter().map(move |refusal| (reason, *refusal)))) {
            assert_eq!((row["reason"].as_str(), row["evidence"].as_str(), row["refused"].as_str(), &row["delta_msat"]), (Some(reason.as_str()), Some(evidence), Some(refused_as), &serde_json::json!(-10_000)));
            assert_eq!(row["peer_channels"], if peer_channels == Some(PeerCount::Listed(2)) { serde_json::json!(2) } else { serde_json::Value::Null });
        }
        // One channel listed later never books a refused payment, which may have used another channel that has closed since.
        for reason in record_keyed {
            for (evidence, ..) in refusals {
                assert_eq!(db.book(&with(reason, evidence, Some(PeerCount::Listed(1)))).unwrap(), BookOutcome::AlreadyBooked, "{reason:?} {evidence} was refused for good");
            }
            assert!(matches!(db.book(&with(reason, "one", Some(PeerCount::Listed(1)))).unwrap(), BookOutcome::Applied { .. }), "{reason:?}");
        }
        assert_eq!(db.booked_balance(UID).unwrap().unwrap().booked_user_msat, 50_000_000 - 9 * 10_000);
        // A refused pay-back is not in the books, so it does not read as booked.
        assert!(!pay_back_booked(&db, UID, "ambiguous"));
        assert!(pay_back_booked(&db, UID, "one"));
        // Replayed after a second channel opened, or with no count, a booked payment reads as booked, not as refused.
        for (reason, peer_channels) in record_keyed.into_iter().flat_map(|reason| [(reason, Some(PeerCount::Listed(2))), (reason, None), (reason, Some(PeerCount::Unlisted))]) {
            assert_eq!(db.book(&with(reason, "one", peer_channels)).unwrap(), BookOutcome::AlreadyBooked, "{reason:?} {peer_channels:?}");
        }
        assert_eq!(events(&db, "BOOKED_BALANCE_REFUSED").len(), record_keyed.len() * refusals.len(), "a booked payment is never refused after");
    }

    #[test]
    fn a_payment_named_by_a_record_before_or_after_its_books_is_refused_for_good() {
        let (_dir, db) = open();
        db.save_channel("abcd", &UID.to_string(), 10.0, 1_000, 0, None).unwrap();
        let record_keyed = [BookReason::TopUpClaimed, BookReason::LspPayment, BookReason::SignedPayBack, BookReason::InferredPayBack, BookReason::TradeFee];
        // Before the books start, a payment is in the balance they will start from, so it takes its key and never books on them.
        for reason in record_keyed {
            assert_eq!(db.book(&BookChange { reason, ..change(2_000_000, "before") }).unwrap(), BookOutcome::NotAnchored, "{reason:?}");
        }
        let forward = BookChange { reason: BookReason::ForwardIn, peer_channels: None, ..change(2_000_000, "1:1:0:2000000") };
        assert_eq!(db.book(&forward).unwrap(), BookOutcome::NotAnchored);
        let refused: Vec<serde_json::Value> = events(&db, "BOOKED_BALANCE_REFUSED").iter().map(|row| serde_json::from_str(row).unwrap()).collect();
        assert_eq!(refused.len(), record_keyed.len(), "a forward names no record, so it takes no key");
        assert!(refused.iter().all(|row| row["refused"] == "not_anchored" && row["channel_id"] == "abcd" && row["delta_msat"] == 2_000_000));
        anchor(&db, 50_000_000);
        for reason in record_keyed {
            assert_eq!(db.book(&BookChange { reason, ..change(2_000_000, "before") }).unwrap(), BookOutcome::AlreadyBooked, "{reason:?} replayed after the anchor");
        }
        assert_eq!(db.booked_balance(UID).unwrap().unwrap().booked_user_msat, 50_000_000);
        // Once the books close, a late payment takes its key too, under the books' channel.
        db.mark_channel_closed(&UID.to_string()).unwrap();
        assert_eq!(db.book(&change(2_000_000, "after")).unwrap(), BookOutcome::NotAnchored);
        let closed: serde_json::Value = serde_json::from_str(events(&db, "BOOKED_BALANCE_REFUSED").last().unwrap()).unwrap();
        assert_eq!((closed["refused"].as_str(), closed["evidence"].as_str()), (Some("books_closed"), Some("after")));
        assert!(events(&db, "BOOKED_BALANCE_CHANGED").is_empty());
    }

    #[test]
    fn a_payment_whose_amount_is_unknown_is_refused_for_good() {
        let (_dir, db) = open();
        assert_eq!(db.refuse_unknown_amount(&change(0, "early")).unwrap(), BookOutcome::NotAnchored, "no books refuse it as any payment before them");
        anchor(&db, 50_000_000);
        assert_eq!(db.refuse_unknown_amount(&BookChange { reason: BookReason::TradeFee, ..change(0, "fee") }).unwrap(), BookOutcome::AmountUnknown);
        assert_eq!(BookOutcome::AmountUnknown.peer_skip_reason(), Some("amount_unknown"));
        // The amount learned later books nothing, nor does the payment refused before the books.
        assert_eq!(db.book(&BookChange { reason: BookReason::TradeFee, ..change(-5_000, "fee") }).unwrap(), BookOutcome::AlreadyBooked);
        assert_eq!(db.book(&change(5_000, "early")).unwrap(), BookOutcome::AlreadyBooked);
        // A payment booked before is never refused after.
        assert!(matches!(db.book(&change(5_000, "known")).unwrap(), BookOutcome::Applied { .. }));
        assert_eq!(db.refuse_unknown_amount(&change(0, "known")).unwrap(), BookOutcome::AlreadyBooked);
        let refused: Vec<String> = events(&db, "BOOKED_BALANCE_REFUSED").iter().map(|row| serde_json::from_str::<serde_json::Value>(row).unwrap()["refused"].as_str().unwrap().to_owned()).collect();
        assert_eq!(refused, ["not_anchored", "amount_unknown"]);
        assert_eq!(db.booked_balance(UID).unwrap().unwrap().booked_user_msat, 50_005_000);
    }

    #[test]
    fn an_anchor_never_replaces_a_row() {
        let (_dir, db) = open();
        db.save_channel("abcd", &UID.to_string(), 10.0, 1_000, 0, None).unwrap();
        anchor(&db, 50_000_000);
        db.book(&change(-10_000, "p1")).unwrap();
        db.mark_channel_closed(&UID.to_string()).unwrap();
        let closed = db.booked_balance(UID).unwrap().unwrap();
        assert!(!anchor(&db, 70_000_000), "closed books are kept, keys and all");
        assert_eq!(db.booked_balance(UID).unwrap().unwrap(), closed);
        assert_eq!(events(&db, "BOOKED_BALANCE_ANCHORED").len(), 1);
    }

    #[test]
    fn a_books_table_an_earlier_build_created_books_and_checks_nothing() {
        let (_dir, db) = open();
        anchor(&db, 50_000_000);
        // The table as the build before the check kept its booked figure created it.
        db.conn.lock().unwrap().execute_batch("ALTER TABLE booked_balances DROP COLUMN checked_booked_msat;").unwrap();
        assert!(db.booked_balance(UID).is_err());
        assert!(db.booked_balances().is_err());
        for reason in [BookReason::LspPayment, BookReason::ForwardOut, BookReason::Splice] {
            assert!(db.book(&BookChange { reason, ..change(-10_000, reason.as_str()) }).is_err(), "{reason:?}");
        }
        assert!(events(&db, "BOOKED_BALANCE_CHANGED").is_empty());
    }

    #[test]
    fn a_books_table_missing_a_column_is_set_aside_when_the_database_opens() {
        for missing in ["checked_booked_msat", "gap_kind"] {
            let dir = tempfile::tempdir().unwrap();
            {
                let db = Database::open(dir.path()).unwrap();
                anchor(&db, 50_000_000);
                db.book(&change(-10_000, "p1")).unwrap();
                db.conn.lock().unwrap().execute_batch(&format!("ALTER TABLE booked_balances DROP COLUMN {missing};")).unwrap();
            }
            let db = Database::open(dir.path()).unwrap();
            assert_eq!(db.booked_balance(UID).unwrap(), None, "{missing}: the books start afresh");
            let set_aside: Vec<serde_json::Value> = events(&db, "BOOKED_BALANCE_TABLE_SET_ASIDE").iter().map(|row| serde_json::from_str(row).unwrap()).collect();
            assert_eq!(set_aside.len(), 1);
            assert_eq!(set_aside[0]["missing_columns"], serde_json::json!([missing]));
            let renamed = set_aside[0]["renamed_to"].as_str().unwrap().to_owned();
            let kept: i64 = db.conn.lock().unwrap().query_row(&format!("SELECT COUNT(*) FROM {renamed}"), [], |row| row.get(0)).unwrap();
            assert_eq!(kept, 1, "the old table is kept for the operator");
            // New books start from a balance that holds what the old ones took, so its key still stops it.
            assert!(anchor(&db, 49_990_000));
            assert_eq!(db.book(&change(-10_000, "p1")).unwrap(), BookOutcome::AlreadyBooked);
            assert_eq!(db.booked_balance(UID).unwrap().unwrap().booked_user_msat, 49_990_000);
            drop(db);
            let db = Database::open(dir.path()).unwrap();
            assert_eq!(events(&db, "BOOKED_BALANCE_TABLE_SET_ASIDE").len(), 1, "a complete table is kept");
        }
    }

    #[test]
    fn a_books_table_with_columns_an_earlier_build_kept_still_books() {
        let dir = tempfile::tempdir().unwrap();
        {
            let db = Database::open(dir.path()).unwrap();
            anchor(&db, 50_000_000);
            db.conn
                .lock()
                .unwrap()
                .execute_batch("ALTER TABLE booked_balances ADD COLUMN peer_channels INTEGER; ALTER TABLE booked_balances ADD COLUMN accepted_gap_msat INTEGER NOT NULL DEFAULT 0;")
                .unwrap();
        }
        let db = Database::open(dir.path()).unwrap();
        assert!(events(&db, "BOOKED_BALANCE_TABLE_SET_ASIDE").is_empty());
        assert!(matches!(db.book(&change(-10_000, "p1")).unwrap(), BookOutcome::Applied { .. }));
        db.save_books_check(UID, &BooksCheck { checked_at_ms: Some(1_000), ..Default::default() }, None).unwrap();
        assert_eq!(db.booked_balance(UID).unwrap().unwrap().booked_user_msat, 49_990_000);
        // A channel anchored on such a table writes only the columns these books use.
        assert!(db.anchor_booked_balance(UID + 1, "efgh", 1_000, 100_000, cursor(), serde_json::json!({})).unwrap());
    }

    /// A fresh check of books started again at `booked_msat`.
    fn fresh(booked_msat: i64) -> BooksCheck {
        BooksCheck { checked_at_ms: Some(4_000), booked_msat: Some(booked_msat), ..BooksCheck::default() }
    }

    fn rows(db: &Database, event_type: &str) -> Vec<serde_json::Value> {
        events(db, event_type).iter().map(|row| serde_json::from_str(row).unwrap()).collect()
    }

    #[test]
    fn a_restart_starts_open_books_again_in_place() {
        let (_dir, db) = open();
        anchor(&db, 50_000_000);
        db.book(&change(-10_000, "p1")).unwrap();
        let paused = BooksCheck {
            state: CheckState::Paused,
            direction: Some(GapDirection::Below),
            gap_msat: 19_990_000,
            first_seen_ms: Some(1_000),
            sightings: 3,
            checked_at_ms: Some(3_000),
            gap_kind: Some(GapKind::Balance),
            booked_msat: Some(49_990_000),
            kept_gap_msat: 0,
        };
        db.save_books_check(UID, &paused, None).unwrap();
        let before = db.booked_balance(UID).unwrap().unwrap();
        let anchored_at_ms = |db: &Database| -> i64 {
            db.conn.lock().unwrap().query_row("SELECT anchored_at_ms FROM booked_balances WHERE user_channel_id = ?1", params![UID.to_string()], |row| row.get(0)).unwrap()
        };
        let anchored_at = anchored_at_ms(&db);
        assert!(db.restart_booked_balance(UID, 49_990_000, 30_000_000, &fresh(30_000_000), serde_json::json!({ "gap_kind": "balance", "effect": "log_only" })).unwrap());
        assert_eq!(db.booked_balance(UID).unwrap().unwrap(), BookedBalance { booked_user_msat: 30_000_000, check: fresh(30_000_000), ..before }, "the same open row, with its channel, value and cursor");
        assert_eq!(anchored_at_ms(&db), anchored_at);
        let restarted = rows(&db, "BOOKED_BALANCE_RESTARTED");
        assert_eq!(restarted.len(), 1);
        let row = &restarted[0];
        assert_eq!((&row["booked_before_msat"], &row["booked_after_msat"], &row["delta_msat"]), (&serde_json::json!(49_990_000), &serde_json::json!(30_000_000), &serde_json::json!(-19_990_000)));
        assert_eq!((&row["gap_kind"], &row["effect"], &row["cursor"]), (&serde_json::json!("balance"), &serde_json::json!("log_only"), &cursor_json(&cursor())));
        assert_eq!((row["channel_id"].as_str(), row["user_channel_id"].as_str()), (Some("abcd"), Some(UID.to_string().as_str())));
        assert!(row.get("unchecked_pay_backs_let_go").is_none());
        // Every key stays, so what the books took is never taken again, and the restart books nothing.
        assert_eq!(db.book(&change(-10_000, "p1")).unwrap(), BookOutcome::AlreadyBooked);
        assert_eq!((events(&db, "BOOKED_BALANCE_ANCHORED").len(), events(&db, "BOOKED_BALANCE_CHANGED").len()), (1, 1));
        assert_eq!(db.book(&change(5_000, "p2")).unwrap(), BookOutcome::Applied { before_msat: 30_000_000, after_msat: 30_005_000 });
    }

    #[test]
    fn a_restart_against_books_that_moved_or_closed_writes_nothing() {
        let (_dir, db) = open();
        assert!(!db.restart_booked_balance(UID, 50_000_000, 30_000_000, &fresh(30_000_000), serde_json::json!({})).unwrap(), "no books");
        assert!(!table_exists(&db.conn.lock().unwrap()).unwrap(), "and none are made");
        db.save_channel("abcd", &UID.to_string(), 10.0, 1_000, 0, None).unwrap();
        anchor(&db, 50_000_000);
        // A booking since the books were read moved them, so the restart read for them is left to the next check.
        db.book(&change(-10_000, "p1")).unwrap();
        let moved = db.booked_balance(UID).unwrap().unwrap();
        assert!(!db.restart_booked_balance(UID, 50_000_000, 30_000_000, &fresh(30_000_000), serde_json::json!({})).unwrap());
        assert_eq!(db.booked_balance(UID).unwrap().unwrap(), moved);
        db.mark_channel_closed(&UID.to_string()).unwrap();
        let closed = db.booked_balance(UID).unwrap().unwrap();
        assert!(!db.restart_booked_balance(UID, 49_990_000, 30_000_000, &fresh(30_000_000), serde_json::json!({})).unwrap(), "closed books");
        assert_eq!(db.booked_balance(UID).unwrap().unwrap(), closed);
        assert!(events(&db, "BOOKED_BALANCE_RESTARTED").is_empty());
    }

    #[test]
    fn a_restart_lets_go_the_unchecked_pay_backs_its_balance_holds() {
        let (_dir, db) = open();
        const OTHER_UID: u128 = 987_654_321_098_765_432_109_876_543_210;
        let pay_back = |uid: u128, id: &str| BookChange { user_channel_id: uid, reason: BookReason::SignedPayBack, peer_channels: None, ..change(-1_000, id) };
        let (own, other) = ("7b0e3d6a9c2f5b8e1d4a7c0f3b6e9d2a5c8f1b4e7a0d3c6f9b2e5d8a1c4f7b0e", "c2f5b8e1d4a7c0f3b6e9d2a5c8f1b4e7a0d3c6f9b2e5d8a1c4f7b0e3d6a9c2f5");
        let refund = "1e4b7d0a3c6f9e2b5d8a1c4f7e0b3d6a9c2f5e8b1d4a7c0f3e6b9d2a5c8f1e4b";
        anchor(&db, 50_000_000);
        assert!(db.keep_proven_change(&pay_back(UID, own), "{}", 4, 64).unwrap());
        assert!(db.keep_proven_change(&pay_back(OTHER_UID, other), "{}", 4, 64).unwrap());
        db.defer_lsp_payment_booking(refund, Some(UID), Some(2_150_000)).unwrap();
        // A restart refused for books that moved lets nothing go.
        assert!(!db.restart_booked_balance(UID, 1, 48_000_000, &fresh(48_000_000), serde_json::json!({})).unwrap());
        assert_eq!(db.unchecked_pay_backs(10).unwrap().len(), 2);
        assert!(db.restart_booked_balance(UID, 50_000_000, 48_000_000, &fresh(48_000_000), serde_json::json!({})).unwrap());
        assert_eq!(db.unchecked_pay_backs(10).unwrap().iter().map(|kept| kept.payment_id.as_str()).collect::<Vec<_>>(), [other], "another channel's stays");
        assert_eq!(db.deferred_lsp_payment_bookings(10).unwrap().iter().map(|kept| kept.payment_id.as_str()).collect::<Vec<_>>(), [refund], "a payment kept for a pass is no unchecked pay-back");
        assert_eq!(rows(&db, "BOOKED_BALANCE_RESTARTED")[0]["unchecked_pay_backs_let_go"], serde_json::json!([own]));
    }

    #[test]
    fn the_books_stay_the_sum_of_their_rows_across_a_restart() {
        let (_dir, db) = open();
        anchor(&db, 50_000_000);
        db.book(&change(-10_000, "p1")).unwrap();
        db.book(&change(2_150_000, "r1")).unwrap();
        assert!(db.restart_booked_balance(UID, 52_140_000, 30_000_000, &fresh(30_000_000), serde_json::json!({})).unwrap());
        db.book(&change(-1_000_000, "p2")).unwrap();
        // Again, up to a balance above the books, with a detail whose own figure never replaces the books' one.
        assert!(db.restart_booked_balance(UID, 29_000_000, 45_500_000, &fresh(45_500_000), serde_json::json!({ "delta_msat": 0 })).unwrap());
        db.book(&change(7_000, "r2")).unwrap();
        let anchored = rows(&db, "BOOKED_BALANCE_ANCHORED")[0]["booked_user_msat"].as_i64().unwrap();
        let (changed, restarted) = (rows(&db, "BOOKED_BALANCE_CHANGED"), rows(&db, "BOOKED_BALANCE_RESTARTED"));
        assert_eq!(restarted.iter().map(|row| row["delta_msat"].as_i64().unwrap()).collect::<Vec<_>>(), [-22_140_000, 16_500_000]);
        let deltas: i64 = changed.iter().chain(&restarted).map(|row| row["delta_msat"].as_i64().unwrap()).sum();
        let booked = db.booked_balance(UID).unwrap().unwrap().booked_user_msat;
        assert_eq!((anchored + deltas, booked), (45_507_000, 45_507_000));
    }

    #[test]
    fn a_restart_keeps_the_anchor_time_a_splice_note_is_weighed_against() {
        let (_dir, db) = open();
        anchor(&db, 50_000_000);
        // Books anchored a minute ago, and a splice note made half a minute ago.
        let now_secs = chrono::Utc::now().timestamp();
        db.conn.lock().unwrap().execute("UPDATE booked_balances SET anchored_at_ms = ?2 WHERE user_channel_id = ?1", params![UID.to_string(), (now_secs - 60) * 1000]).unwrap();
        let noted = |db: &Database, made_at: i64| noted_since_books(&db.conn.lock().unwrap(), &UID.to_string(), made_at).unwrap();
        assert!(noted(&db, now_secs - 30) && !noted(&db, now_secs - 61));
        assert!(db.restart_booked_balance(UID, 50_000_000, 30_000_000, &fresh(30_000_000), serde_json::json!({})).unwrap());
        assert!(noted(&db, now_secs - 30), "a note made since the anchor is still weighed against the books started again");
        assert!(!noted(&db, now_secs - 61));
    }

    #[test]
    fn the_books_table_holds_only_the_columns_the_books_use() {
        let columns = |conn: &Connection| -> std::collections::BTreeSet<String> {
            let mut stmt = conn.prepare("PRAGMA table_info(booked_balances)").unwrap();
            let names = stmt.query_map([], |row| row.get::<_, String>(1)).unwrap();
            names.map(Result::unwrap).collect()
        };
        let used: std::collections::BTreeSet<String> = COLUMNS.split(',').map(|name| name.trim().to_owned()).chain(["anchored_at_ms".to_owned(), "updated_at_ms".to_owned()]).collect();
        let db = Database::open_in_memory().unwrap();
        anchor(&db, 50_000_000);
        assert_eq!(columns(&db.conn.lock().unwrap()), used);
    }

    #[test]
    fn a_books_write_that_ends_the_transaction_is_handed_back_as_the_outer_error() {
        let (_dir, db) = open();
        anchor(&db, 50_000_000);
        db.conn.lock().unwrap().execute_batch("CREATE TRIGGER end_the_transaction BEFORE INSERT ON ledger_events WHEN NEW.event_type LIKE 'BOOKED_BALANCE_%' BEGIN SELECT RAISE(ROLLBACK, 'ended'); END;").unwrap();
        let mut conn = db.conn.lock().unwrap();
        let tx = conn.transaction().unwrap();
        let booked = best_effort_books(&tx, |conn| book_and_capture(conn, &change(-10_000, "p1"), 1_000));
        assert!(booked.is_err(), "the caller's write has lost its transaction, so it must not go on");
    }

    #[test]
    fn a_books_failure_inside_a_claim_or_close_is_rolled_back_alone() {
        let (_dir, db) = open();
        anchor(&db, 50_000_000);
        db.conn.lock().unwrap().execute_batch("CREATE TRIGGER refuse_books BEFORE INSERT ON ledger_events WHEN NEW.event_type LIKE 'BOOKED_BALANCE_%' BEGIN SELECT RAISE(ABORT, 'refused'); END;").unwrap();
        {
            let mut conn = db.conn.lock().unwrap();
            let tx = conn.transaction().unwrap();
            tx.execute("CREATE TABLE outer_write (id INTEGER PRIMARY KEY)", []).unwrap();
            let booked = best_effort_books(&tx, |conn| {
                conn.execute("UPDATE booked_balances SET booked_user_msat = 1 WHERE user_channel_id = ?1", params![UID.to_string()])?;
                book_and_capture(conn, &change(-10_000, "p1"), 1_000)
            });
            assert!(booked.unwrap().is_err(), "the books write fails and is handed back");
            let closed = best_effort_books(&tx, |conn| close_and_capture(conn, &UID.to_string(), 2_000));
            assert!(closed.unwrap().is_err());
            tx.execute("INSERT INTO outer_write (id) VALUES (7)", []).unwrap();
            tx.commit().unwrap();
            let kept: i64 = conn.query_row("SELECT id FROM outer_write", [], |row| row.get(0)).unwrap();
            assert_eq!(kept, 7, "the write around them commits");
        }
        let books = db.booked_balance(UID).unwrap().unwrap();
        assert_eq!((books.booked_user_msat, books.closed_at), (50_000_000, None), "only the books writes are undone");
        assert!(events(&db, "BOOKED_BALANCE_CHANGED").is_empty());
        // A close of the channel row still lands; its books stay open.
        db.save_channel("abcd", &UID.to_string(), 10.0, 1_000, 0, None).unwrap();
        db.mark_channel_closed(&UID.to_string()).unwrap();
        assert!(db.load_all_channels().unwrap().is_empty());
        assert_eq!(db.booked_balance(UID).unwrap().unwrap().closed_at, None);
    }

    #[test]
    fn a_fresh_database_opens_without_a_books_table() {
        let dir = tempfile::tempdir().unwrap();
        for _ in 0..2 {
            let db = Database::open(dir.path()).unwrap();
            assert!(!table_exists(&db.conn.lock().unwrap()).unwrap(), "the first anchor makes it");
            assert!(events(&db, "BOOKED_BALANCE_TABLE_SET_ASIDE").is_empty());
        }
        let db = Database::open(dir.path()).unwrap();
        assert!(anchor(&db, 50_000_000));
        assert_eq!(db.booked_balance(UID).unwrap().unwrap().check.kept_gap_msat, 0);
    }

    #[test]
    fn a_log_only_books_table_gains_the_kept_gap_without_being_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        {
            let db = Database::open(dir.path()).unwrap();
            anchor(&db, 50_000_000);
            db.book(&change(-10_000, "p1")).unwrap();
            // The table as the log-only books made it.
            db.conn.lock().unwrap().execute_batch("ALTER TABLE booked_balances DROP COLUMN kept_gap_msat;").unwrap();
        }
        for _ in 0..2 {
            let db = Database::open(dir.path()).unwrap();
            assert!(events(&db, "BOOKED_BALANCE_TABLE_SET_ASIDE").is_empty());
            let books = db.booked_balance(UID).unwrap().unwrap();
            assert_eq!((books.booked_user_msat, books.check.kept_gap_msat), (49_990_000, 0));
            assert_eq!(db.book(&change(-10_000, "p1")).unwrap(), BookOutcome::AlreadyBooked);
        }
    }

    /// Open books paused on a gap below of 20,000 sats, against books of `booked_msat`.
    fn pause_below(db: &Database, booked_msat: i64) {
        let paused = BooksCheck {
            state: CheckState::Paused,
            direction: Some(GapDirection::Below),
            gap_msat: 20_000_000,
            first_seen_ms: Some(1_000),
            sightings: 2,
            checked_at_ms: Some(2_000),
            gap_kind: Some(GapKind::Balance),
            booked_msat: Some(booked_msat),
            kept_gap_msat: 0,
        };
        db.save_books_check(UID, &paused, None).unwrap();
    }

    fn resolution(choice: GapChoice, before_msat: Option<i64>, after_msat: i64) -> GapResolution {
        GapResolution {
            choice,
            booked_before_msat: before_msat,
            booked_after_msat: after_msat,
            kept_gap_msat: 0,
            rewrite: None,
            channel: None,
            note: None,
            detail: serde_json::json!({ "token_id": "9f2c41d7", "reason": "matched the wallet's history" }),
        }
    }

    fn saved_channel(db: &Database) -> (f64, u64, u64) {
        let row = db.load_channel(&UID.to_string()).unwrap().unwrap();
        (row.expected_usd, row.backing_sats, row.native_sats)
    }

    #[test]
    fn a_spend_resolution_writes_books_channel_and_row_in_one_transaction() {
        let (_dir, db) = open();
        db.save_channel("abcd", &UID.to_string(), 50.0, 50_000, 0, Some("vip")).unwrap();
        anchor(&db, 50_000_000);
        pause_below(&db, 50_000_000);
        let paused = db.booked_balance(UID).unwrap().unwrap();
        let spend = GapResolution { channel: Some((30.0, 30_000, 0)), note: Some("vip".to_owned()), ..resolution(GapChoice::Spend, Some(50_000_000), 30_000_000) };
        // A ledger row that cannot be written leaves the books and the channel as they were.
        db.conn.lock().unwrap().execute_batch("CREATE TRIGGER refuse_resolved BEFORE INSERT ON ledger_events WHEN NEW.event_type = 'BOOKED_BALANCE_RESOLVED' BEGIN SELECT RAISE(ABORT, 'refused'); END;").unwrap();
        assert!(db.resolve_booked_gap(UID, "abcd", &spend).is_err());
        assert_eq!(db.booked_balance(UID).unwrap().unwrap(), paused);
        assert_eq!(saved_channel(&db), (50.0, 50_000, 0));
        db.conn.lock().unwrap().execute_batch("DROP TRIGGER refuse_resolved;").unwrap();
        assert!(db.resolve_booked_gap(UID, "abcd", &spend).unwrap());
        let books = db.booked_balance(UID).unwrap().unwrap();
        assert_eq!((books.booked_user_msat, books.cursor, books.channel_value_sats), (30_000_000, cursor(), 100_000));
        assert_eq!((books.check.state, books.check.direction, books.check.gap_msat, books.check.sightings, books.check.kept_gap_msat), (CheckState::Ok, None, 0, 0, 0));
        assert_eq!(saved_channel(&db), (30.0, 30_000, 0));
        assert_eq!(db.load_channel(&UID.to_string()).unwrap().unwrap().note.as_deref(), Some("vip"));
        let resolved = rows(&db, "BOOKED_BALANCE_RESOLVED");
        assert_eq!(resolved.len(), 1);
        let row = &resolved[0];
        assert_eq!((&row["choice"], &row["token_id"], &row["reason"]), (&serde_json::json!("spend"), &serde_json::json!("9f2c41d7"), &serde_json::json!("matched the wallet's history")));
        assert_eq!((&row["booked_before_msat"], &row["booked_after_msat"], &row["delta_msat"]), (&serde_json::json!(50_000_000), &serde_json::json!(30_000_000), &serde_json::json!(-20_000_000)));
        assert_eq!((row["channel_id"].as_str(), row["user_channel_id"].as_str()), (Some("abcd"), Some(UID.to_string().as_str())));
        assert_eq!(rows(&db, "CHANNEL_ACCOUNTING_STATE_COMMITTED").last().unwrap()["expected_usd"], serde_json::json!(30.0));
        // The books are no longer paused, so the same resolution again writes nothing.
        assert!(!db.resolve_booked_gap(UID, "abcd", &spend).unwrap());
        assert_eq!(rows(&db, "BOOKED_BALANCE_RESOLVED").len(), 1);
    }

    #[test]
    fn keeping_stores_the_gap_and_lifts_the_pause() {
        let (dir, db) = open();
        db.save_channel("abcd", &UID.to_string(), 50.0, 50_000, 0, None).unwrap();
        anchor(&db, 50_000_000);
        let keep = GapResolution { kept_gap_msat: 20_000_000, ..resolution(GapChoice::Keep, Some(50_000_000), 50_000_000) };
        // Books not paused below have nothing to resolve.
        assert!(!db.resolve_booked_gap(UID, "abcd", &keep).unwrap());
        db.save_books_check(UID, &BooksCheck { state: CheckState::Paused, direction: Some(GapDirection::Above), gap_kind: Some(GapKind::Surplus), ..Default::default() }, None).unwrap();
        assert!(!db.resolve_booked_gap(UID, "abcd", &keep).unwrap());
        pause_below(&db, 50_000_000);
        // Books that moved since the resolution read them are left for a fresh preview.
        assert!(!db.resolve_booked_gap(UID, "abcd", &GapResolution { booked_before_msat: Some(49_000_000), ..keep.clone() }).unwrap());
        assert!(db.resolve_booked_gap(UID, "abcd", &keep).unwrap());
        let books = db.booked_balance(UID).unwrap().unwrap();
        assert_eq!((books.booked_user_msat, books.check.state, books.check.direction, books.check.gap_msat, books.check.kept_gap_msat), (50_000_000, CheckState::Ok, None, 0, 20_000_000));
        assert_eq!(saved_channel(&db), (50.0, 50_000, 0), "the channel is left as it is");
        let row = &rows(&db, "BOOKED_BALANCE_RESOLVED")[0];
        assert_eq!((&row["choice"], &row["delta_msat"], &row["kept_gap_msat"]), (&serde_json::json!("keep"), &serde_json::json!(0), &serde_json::json!(20_000_000)));
        // A later check carries the kept gap, and a reopened database still reads it.
        db.save_books_check(UID, &BooksCheck { checked_at_ms: Some(9_000), ..books.check.clone() }, None).unwrap();
        assert_eq!(Database::open(dir.path()).unwrap().booked_balance(UID).unwrap().unwrap().check.kept_gap_msat, 20_000_000);
    }

    #[test]
    fn an_unreadable_row_is_rewritten_as_an_anchor_and_clears_its_kept_marks() {
        let (_dir, db) = open();
        const OTHER_UID: u128 = 987_654_321_098_765_432_109_876_543_210;
        let pay_back = |uid: u128, id: &str| BookChange { user_channel_id: uid, reason: BookReason::SignedPayBack, peer_channels: None, ..change(-1_000, id) };
        let (own, other) = ("3d6a9c2f5b8e1d4a7c0f3b6e9d2a5c8f1b4e7a0d3c6f9b2e5d8a1c4f7b0e3d6a", "b8e1d4a7c0f3b6e9d2a5c8f1b4e7a0d3c6f9b2e5d8a1c4f7b0e3d6a9c2f5b8e1");
        let (kept, landed) = ("5c8f1e4b7d0a3c6f9e2b5d8a1c4f7e0b3d6a9c2f5e8b1d4a7c0f3e6b9d2a5c8f", "e0b3d6a9c2f5e8b1d4a7c0f3e6b9d2a5c8f1e4b7d0a3c6f9e2b5d8a1c4f7e0b3");
        db.save_channel("abcd", &UID.to_string(), 50.0, 50_000, 0, None).unwrap();
        anchor(&db, 50_000_000);
        assert!(db.keep_proven_change(&pay_back(UID, own), "{}", 4, 64).unwrap());
        assert!(db.keep_proven_change(&pay_back(OTHER_UID, other), "{}", 4, 64).unwrap());
        db.defer_lsp_payment_booking(kept, Some(UID), Some(2_150_000)).unwrap();
        // A check column an earlier write left unreadable, so the row is never parsed.
        db.conn.lock().unwrap().execute("UPDATE booked_balances SET gap_sightings = 'many', booked_user_msat = 1 WHERE user_channel_id = ?1", params![UID.to_string()]).unwrap();
        assert!(db.booked_balance(UID).is_err());
        let totals = ForwardCursor { spent_msat: 91_000, received_msat: 43_000, spent_count: 6, received_count: 4 };
        let rewrite = BooksRewrite { channel_id: "abcd".to_owned(), channel_value_sats: 120_000, cursor: totals, landed: vec![change(1_500_000, landed)] };
        let spend = GapResolution { rewrite: Some(rewrite), channel: Some((30.0, 30_000, 0)), ..resolution(GapChoice::Spend, None, 30_000_000) };
        assert!(db.resolve_booked_gap(UID, "abcd", &spend).unwrap());
        let books = db.booked_balance(UID).unwrap().unwrap();
        assert_eq!(books, BookedBalance { user_channel_id: UID, channel_id: "abcd".to_owned(), booked_user_msat: 30_000_000, channel_value_sats: 120_000, cursor: totals, check: books.check.clone(), closed_at: None });
        assert_eq!((books.check.state, books.check.direction, books.check.gap_msat, books.check.sightings, books.check.kept_gap_msat), (CheckState::Ok, None, 0, 0, 0));
        assert_eq!(saved_channel(&db), (30.0, 30_000, 0));
        // The channel's kept marks landed in the balance the books start from, so they are cleared; another channel's stay.
        assert_eq!(db.unchecked_pay_backs(10).unwrap().iter().map(|kept| kept.payment_id.as_str()).collect::<Vec<_>>(), [other]);
        assert!(db.deferred_lsp_payment_bookings(10).unwrap().is_empty());
        // A payment that landed with no key is refused for good, so nothing books it on books that hold it.
        assert_eq!(db.book(&change(1_500_000, landed)).unwrap(), BookOutcome::AlreadyBooked);
        let refused = rows(&db, "BOOKED_BALANCE_REFUSED");
        assert_eq!((refused.len(), &refused[0]["evidence"], &refused[0]["refused"]), (1, &serde_json::json!(landed), &serde_json::json!("books_rewritten")));
        let row = &rows(&db, "BOOKED_BALANCE_RESOLVED")[0];
        assert_eq!((&row["booked_before_msat"], &row["booked_after_msat"], &row["cursor"]), (&serde_json::Value::Null, &serde_json::json!(30_000_000), &cursor_json(&totals)));
        assert_eq!((&row["unchecked_pay_backs_let_go"], &row["kept_payments_cleared"]), (&serde_json::json!([own]), &serde_json::json!([kept])));
        assert_eq!(db.book(&change(-10_000, "p1")).unwrap(), BookOutcome::Applied { before_msat: 30_000_000, after_msat: 29_990_000 });
        // A row that reads is never written over as one that cannot.
        assert!(!db.resolve_booked_gap(UID, "abcd", &spend).unwrap());
        assert_eq!(rows(&db, "BOOKED_BALANCE_RESOLVED").len(), 1);
    }

    #[test]
    fn the_books_stay_the_sum_of_their_rows_across_a_resolution() {
        let (_dir, db) = open();
        db.save_channel("abcd", &UID.to_string(), 50.0, 50_000, 0, None).unwrap();
        anchor(&db, 50_000_000);
        db.book(&change(-10_000, "p1")).unwrap();
        pause_below(&db, 49_990_000);
        assert!(db.resolve_booked_gap(UID, "abcd", &GapResolution { channel: Some((30.0, 30_000, 0)), ..resolution(GapChoice::Spend, Some(49_990_000), 30_000_000) }).unwrap());
        db.book(&change(-1_000_000, "p2")).unwrap();
        pause_below(&db, 29_000_000);
        assert!(db.resolve_booked_gap(UID, "abcd", &GapResolution { kept_gap_msat: 4_000_000, ..resolution(GapChoice::Keep, Some(29_000_000), 29_000_000) }).unwrap());
        db.book(&change(7_000, "r2")).unwrap();
        let anchored = rows(&db, "BOOKED_BALANCE_ANCHORED")[0]["booked_user_msat"].as_i64().unwrap();
        let (changed, resolved) = (rows(&db, "BOOKED_BALANCE_CHANGED"), rows(&db, "BOOKED_BALANCE_RESOLVED"));
        assert_eq!(resolved.iter().map(|row| row["delta_msat"].as_i64().unwrap()).collect::<Vec<_>>(), [-19_990_000, 0]);
        let deltas: i64 = changed.iter().chain(&resolved).map(|row| row["delta_msat"].as_i64().unwrap()).sum();
        assert_eq!((anchored + deltas, db.booked_balance(UID).unwrap().unwrap().booked_user_msat), (29_007_000, 29_007_000));
        // A row rewritten from the balance starts the sum again at its resolution.
        db.conn.lock().unwrap().execute("UPDATE booked_balances SET gap_sightings = 'many' WHERE user_channel_id = ?1", params![UID.to_string()]).unwrap();
        let rewrite = BooksRewrite { channel_id: "abcd".to_owned(), channel_value_sats: 100_000, cursor: cursor(), landed: Vec::new() };
        assert!(db.resolve_booked_gap(UID, "abcd", &GapResolution { rewrite: Some(rewrite), ..resolution(GapChoice::Keep, None, 28_000_000) }).unwrap());
        db.book(&change(-2_000, "p3")).unwrap();
        let restarted = rows(&db, "BOOKED_BALANCE_RESOLVED").last().unwrap()["booked_after_msat"].as_i64().unwrap();
        let later: i64 = rows(&db, "BOOKED_BALANCE_CHANGED").last().unwrap()["delta_msat"].as_i64().unwrap();
        assert_eq!((restarted + later, db.booked_balance(UID).unwrap().unwrap().booked_user_msat), (27_998_000, 27_998_000));
    }
}
