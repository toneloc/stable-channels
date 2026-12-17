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
    pub accepted_gap_msat: u64,
    /// Backing above the books and the live balance that the operator kept, so only growth beyond it counts.
    pub accepted_backing_gap_msat: u64,
    pub checked_at_ms: Option<i64>,
    /// Which figure a gap is; None without one, or on a check saved before it was recorded.
    pub gap_kind: Option<GapKind>,
    /// The booked figure this check was made against, so a reader can tell when a booking has moved the books since; None before the first check.
    pub booked_msat: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BookedBalance {
    pub user_channel_id: u128,
    pub channel_id: String,
    pub booked_user_msat: u64,
    pub channel_value_sats: u64,
    pub cursor: ForwardCursor,
    pub check: BooksCheck,
    pub closed_at: Option<i64>,
    /// Open channels the user's node had with the LSP at the last check; None before one was recorded.
    pub peer_channels: Option<u64>,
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
    /// Open channels the user's node has with the LSP, from a listing made for this change; a change whose channel comes from a record books only at Some(1).
    pub peer_channels: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BookOutcome {
    Applied { before_msat: u64, after_msat: u64 },
    /// The evidence was booked before, or refused as `ChannelAmbiguous`.
    AlreadyBooked,
    NotAnchored,
    /// The peer has other channels with the LSP, so a payment whose channel comes from a record may have used another; nothing is booked, and its evidence is refused for good.
    ChannelAmbiguous,
    /// The peer's channels could not be counted for a payment whose channel comes from a record; nothing is booked, and its evidence stays free for a later try.
    PeerCountUnknown,
}

impl BookOutcome {
    /// The reason a skipped booking is logged under, for an outcome that books nothing because of the peer's channels.
    pub fn peer_skip_reason(self) -> Option<&'static str> {
        match self {
            Self::ChannelAmbiguous => Some("channel_ambiguous"),
            Self::PeerCountUnknown => Some("peer_count_unknown"),
            _ => None,
        }
    }
}
/// A ledger row appended in a transaction, to be mirrored to the audit log after the commit.
type Committed = Option<(LedgerEventDraft, i64)>;

/// The row of a change the books took; only these count as booked.
pub(super) const BOOKED_EVENT: &str = "BOOKED_BALANCE_CHANGED";
/// The row that refuses a payment for good under its evidence key, written when the peer had a second channel at its booking.
const REFUSED_EVENT: &str = "BOOKED_BALANCE_REFUSED";

const COLUMNS: &str = "user_channel_id, channel_id, booked_user_msat, channel_value_sats,
    fwd_spent_msat, fwd_received_msat, fwd_spent_count, fwd_received_count,
    check_state, gap_direction, gap_msat, gap_first_seen_ms, gap_sightings, accepted_gap_msat,
    checked_at_ms, closed_at, accepted_backing_gap_msat, gap_kind, peer_channels, checked_booked_msat";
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
            accepted_gap_msat INTEGER NOT NULL DEFAULT 0,
            checked_at_ms INTEGER,
            anchored_at_ms INTEGER NOT NULL,
            updated_at_ms INTEGER NOT NULL,
            closed_at INTEGER,
            accepted_backing_gap_msat INTEGER NOT NULL DEFAULT 0,
            gap_kind TEXT,
            peer_channels INTEGER,
            checked_booked_msat INTEGER
        );",
    )
}

pub(super) fn table_exists(conn: &Connection) -> SqliteResult<bool> {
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
        booked_user_msat: to_u64(row.get(2)?),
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
            accepted_gap_msat: to_u64(row.get(13)?),
            accepted_backing_gap_msat: to_u64(row.get(16)?),
            checked_at_ms: row.get(14)?,
            gap_kind: row.get::<_, Option<String>>(17)?.as_deref().and_then(GapKind::parse),
            booked_msat: row.get::<_, Option<i64>>(19)?.map(to_u64),
        },
        closed_at: row.get(15)?,
        peer_channels: row.get::<_, Option<i64>>(18)?.map(to_u64),
    })
}

pub(super) fn draft(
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

pub(super) fn open_row(conn: &Connection, uid: &str) -> SqliteResult<Option<(String, u64)>> {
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
    Ok(row.map(|(channel_id, booked)| (channel_id, to_u64(booked))))
}

/// The open books of `uid` read with every column, so a table an earlier build created fails here and books nothing; None without the table or an open row.
fn open_books(conn: &Connection, uid: &str) -> SqliteResult<Option<BookedBalance>> {
    if !table_exists(conn)? {
        return Ok(None);
    }
    conn.query_row(&format!("SELECT {COLUMNS} FROM booked_balances WHERE user_channel_id = ?1 AND closed_at IS NULL"), params![uid], read_row)
        .optional()
}

/// The start of every ledger key a change of `reason` to these books is written under.
pub(super) fn key_prefix(uid: &str, reason: BookReason) -> String {
    format!("booked:{uid}:{}:", reason.as_str())
}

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

/// Applies one change to the books and appends its ledger row, returned for mirroring after the commit; a repeated evidence key is a no-op.
pub(crate) fn book_and_capture(
    conn: &Connection,
    change: &BookChange,
    now_ms: i64,
) -> SqliteResult<(BookOutcome, Committed)> {
    let uid = change.user_channel_id.to_string();
    let Some(books) = open_books(conn, &uid)? else {
        return Ok((BookOutcome::NotAnchored, None));
    };
    let (channel_id, before) = (books.channel_id, books.booked_user_msat);
    let key = format!("{}{}", key_prefix(&uid, change.reason), change.evidence);
    if change.reason.channel_from_record() {
        // A payment already booked, or refused for a second channel, stays so whatever channels its peer has since.
        let booked: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM ledger_events WHERE dedup_key = ?1)", params![key], |row| row.get(0))?;
        if booked {
            return Ok((BookOutcome::AlreadyBooked, None));
        }
        if let Some(count) = change.peer_channels.filter(|count| books.peer_channels != Some(*count)) {
            conn.execute("UPDATE booked_balances SET peer_channels = ?2 WHERE user_channel_id = ?1", params![uid, to_i64(count)])?;
        }
        // Only a count listed for this change proves one channel, one stored by an earlier listing does not.
        match change.peer_channels {
            Some(1) => {}
            // A later count may come after the other channel closed, so the refusal takes the evidence key and no later try books the payment.
            Some(count) => {
                let mut detail = serde_json::json!({
                    "reason": change.reason.as_str(),
                    "evidence": change.evidence,
                    "delta_msat": change.delta_msat,
                    "refused": "channel_ambiguous",
                    "peer_channels": count,
                });
                merge_detail(&mut detail, &change.detail);
                let row = draft(REFUSED_EVENT, "info", now_ms, Some(key), &uid, &channel_id, detail);
                let appended = ledger::append_on_connection(conn, &row)?;
                return Ok((BookOutcome::ChannelAmbiguous, appended.inserted.then_some((row, appended.event_id))));
            }
            // The count could not be made, so the evidence stays free for a later try.
            None => return Ok((BookOutcome::PeerCountUnknown, None)),
        }
    }
    let wanted = i128::from(before) + i128::from(change.delta_msat);
    let after = u64::try_from(wanted.max(0)).unwrap_or(u64::MAX);
    let clamped = u64::try_from((-wanted).max(0)).unwrap_or(u64::MAX);
    let mut detail = serde_json::json!({
        "reason": change.reason.as_str(),
        "evidence": change.evidence,
        "delta_msat": change.delta_msat,
        "booked_before_msat": before,
        "booked_after_msat": after,
        "clamped_msat": clamped,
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
        params![uid, to_i64(after), now_ms, change.delta_msat != 0],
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

/// Logs a booking left unmade for `reason`, because the user's node has other channels with the LSP or they could not be counted, in the daemon's skipped-booking form: one record a day for each context, reason and channel.
pub(super) fn log_peer_skip(context: &str, reason: &str, user_channel_id: &str, channel_id: &str) {
    let day = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs() / 86_400;
    crate::audit::audit_event(
        "BOOKED_BALANCE_SKIPPED",
        serde_json::json!({
            "context": context, "reason": reason, "user_channel_id": user_channel_id, "channel_id": channel_id,
            "dedup_key": format!("lsp:books-skipped:{context}:{reason}:{channel_id}:{day}"),
        }),
    );
}

pub(super) fn mirror(entry: Committed) {
    if let Some((draft, event_id)) = entry {
        crate::audit::mirror_committed_ledger_event(&draft, event_id);
    }
}

impl Database {
    /// Creates the books for a channel, whose peer has `peer_channels` open channels with the LSP; false when an open row already exists.
    #[allow(clippy::too_many_arguments)]
    pub fn anchor_booked_balance(
        &self,
        uid: u128,
        channel_id: &str,
        user_msat: u64,
        channel_value_sats: u64,
        peer_channels: u64,
        cursor: ForwardCursor,
        detail: serde_json::Value,
    ) -> SqliteResult<bool> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        create_table(&tx)?;
        let uid = uid.to_string();
        if open_row(&tx, &uid)?.is_some() {
            return Ok(false);
        }
        let now_ms = chrono::Utc::now().timestamp_millis();
        tx.execute(
            "INSERT OR REPLACE INTO booked_balances
                (user_channel_id, channel_id, booked_user_msat, channel_value_sats,
                 fwd_spent_msat, fwd_received_msat, fwd_spent_count, fwd_received_count,
                 anchored_at_ms, updated_at_ms, peer_channels)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9, ?10)",
            params![
                uid,
                channel_id,
                to_i64(user_msat),
                to_i64(channel_value_sats),
                to_i64(cursor.spent_msat),
                to_i64(cursor.received_msat),
                to_i64(cursor.spent_count),
                to_i64(cursor.received_count),
                now_ms,
                to_i64(peer_channels)
            ],
        )?;
        let mut body = serde_json::json!({
            "booked_user_msat": user_msat,
            "channel_value_sats": channel_value_sats,
            "peer_channels": peer_channels,
            "cursor": cursor_json(&cursor),
        });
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

    /// Whether the books of `user_channel_id` already took the pay-back `payment_id`, signed or inferred.
    pub fn pay_back_booked(&self, user_channel_id: u128, payment_id: &str) -> SqliteResult<bool> {
        let uid = user_channel_id.to_string();
        let conn = self.conn.lock().unwrap();
        // A refusal holds the key as well, but the books never took its pay-back.
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM ledger_events WHERE dedup_key IN (?1, ?2) AND event_type = ?3)",
            params![
                format!("{}{payment_id}", key_prefix(&uid, BookReason::SignedPayBack)),
                format!("{}{payment_id}", key_prefix(&uid, BookReason::InferredPayBack)),
                BOOKED_EVENT
            ],
            |row| row.get(0),
        )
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

    /// Keeps how many open channels the user's node has with the LSP; books that are not open are left alone.
    pub fn save_books_peer_channels(&self, uid: u128, peer_channels: u64) -> SqliteResult<()> {
        let conn = self.conn.lock().unwrap();
        if !table_exists(&conn)? {
            return Ok(());
        }
        conn.execute(
            "UPDATE booked_balances SET peer_channels = ?2 WHERE user_channel_id = ?1 AND closed_at IS NULL AND peer_channels IS NOT ?2",
            params![uid.to_string(), to_i64(peer_channels)],
        )?;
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
        tx.execute(
            "UPDATE booked_balances SET check_state = ?2, gap_direction = ?3, gap_msat = ?4,
                 gap_first_seen_ms = ?5, gap_sightings = ?6, accepted_gap_msat = ?7,
                 checked_at_ms = ?8, updated_at_ms = ?9, accepted_backing_gap_msat = ?10, gap_kind = ?11, checked_booked_msat = ?12
             WHERE user_channel_id = ?1",
            params![
                uid,
                check.state.as_str(),
                check.direction.map(GapDirection::as_str),
                to_i64(check.gap_msat),
                check.first_seen_ms,
                i64::from(check.sightings),
                to_i64(check.accepted_gap_msat),
                check.checked_at_ms,
                now_ms,
                to_i64(check.accepted_backing_gap_msat),
                check.gap_kind.map(GapKind::as_str),
                check.booked_msat.map(to_i64)
            ],
        )?;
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
        db.anchor_booked_balance(UID, "abcd", msat, 100_000, 1, cursor(), serde_json::json!({})).unwrap()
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
            peer_channels: Some(1),
        }
    }

    fn events(db: &Database, event_type: &str) -> Vec<String> {
        let conn = db.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT detail_json FROM ledger_events WHERE event_type = ?1 ORDER BY id").unwrap();
        let rows = stmt.query_map(params![event_type], |row| row.get::<_, String>(0)).unwrap();
        rows.map(Result::unwrap).collect()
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
        assert!(!db.pay_back_booked(UID, "p1").unwrap());
        db.book(&BookChange { reason: BookReason::SignedPayBack, ..change(-2_000_000, "p1") }).unwrap();
        db.book(&BookChange { reason: BookReason::InferredPayBack, ..change(-1_000_000, "p2") }).unwrap();
        db.book(&change(1_000_000, "p3")).unwrap();
        assert!(db.pay_back_booked(UID, "p1").unwrap());
        assert!(db.pay_back_booked(UID, "p2").unwrap());
        assert!(!db.pay_back_booked(UID, "p3").unwrap(), "a payment to the user is no pay-back");
        assert!(!db.pay_back_booked(UID + 1, "p1").unwrap(), "another channel's books");
    }

    #[test]
    fn booking_without_books_creates_no_table() {
        let (_dir, db) = open();
        assert_eq!(db.book(&change(-10_000, "p1")).unwrap(), BookOutcome::NotAnchored);
        let conn = db.conn.lock().unwrap();
        assert!(!table_exists(&conn).unwrap());
    }

    #[test]
    fn a_spend_beyond_the_books_stops_at_zero() {
        let (_dir, db) = open();
        anchor(&db, 1_000);
        assert_eq!(
            db.book(&change(-5_000, "p1")).unwrap(),
            BookOutcome::Applied { before_msat: 1_000, after_msat: 0 }
        );
        let detail: serde_json::Value = serde_json::from_str(&events(&db, "BOOKED_BALANCE_CHANGED")[0]).unwrap();
        assert_eq!(detail["clamped_msat"], 4_000);
        assert_eq!(db.booked_balance(UID).unwrap().unwrap().booked_user_msat, 0);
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
            accepted_gap_msat: 0,
            accepted_backing_gap_msat: 0,
            checked_at_ms: Some(2_000),
            gap_kind: Some(GapKind::Balance),
            booked_msat: Some(50_000_000),
        };
        db.save_books_check(UID, &watching, None).unwrap();
        assert_eq!(db.booked_balance(UID).unwrap().unwrap().check, watching);
        assert!(events(&db, "BOOKED_BALANCE_MISMATCH").is_empty());
        let paused = BooksCheck { state: CheckState::Paused, sightings: 3, accepted_gap_msat: 500, accepted_backing_gap_msat: 700, gap_kind: Some(GapKind::Backing), ..watching };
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
        assert_eq!(db.book(&BookChange { peer_channels: Some(2), ..change(3_000_000, "refused") }).unwrap(), BookOutcome::ChannelAmbiguous);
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
        let with = |reason: BookReason, evidence: &str, peer_channels: Option<u64>| BookChange { reason, peer_channels, ..change(-10_000, evidence) };
        let record_keyed = [BookReason::TopUpClaimed, BookReason::LspPayment, BookReason::SignedPayBack, BookReason::InferredPayBack, BookReason::TradeFee];
        let from_the_htlc = [BookReason::ForwardOut, BookReason::ForwardIn, BookReason::ForwardCatchUp, BookReason::Splice];
        // The stored count still says one channel, as it does until the next tick after a second one opens.
        assert_eq!(db.booked_balance(UID).unwrap().unwrap().peer_channels, Some(1));
        for reason in record_keyed {
            assert_eq!(db.book(&with(reason, reason.as_str(), Some(2))).unwrap(), BookOutcome::ChannelAmbiguous, "{reason:?}");
        }
        assert_eq!(db.booked_balance(UID).unwrap().unwrap().peer_channels, Some(2), "the listed count is kept");
        assert_eq!(db.booked_balance(UID).unwrap().unwrap().booked_user_msat, 50_000_000);
        for reason in from_the_htlc {
            assert!(matches!(db.book(&with(reason, reason.as_str(), None)).unwrap(), BookOutcome::Applied { .. }), "{reason:?} names its own channel");
        }
        // A count that could not be listed proves nothing, whatever is stored, and is told apart from a second channel.
        db.save_books_peer_channels(UID, 1).unwrap();
        for reason in record_keyed {
            assert_eq!(db.book(&with(reason, "unlisted", None)).unwrap(), BookOutcome::PeerCountUnknown, "{reason:?}");
        }
        db.conn.lock().unwrap().execute("UPDATE booked_balances SET peer_channels = NULL", []).unwrap();
        assert_eq!(db.book(&with(BookReason::TradeFee, "unlisted", None)).unwrap(), BookOutcome::PeerCountUnknown, "nor does no count stored");
        assert_eq!(events(&db, "BOOKED_BALANCE_CHANGED").len(), from_the_htlc.len(), "no refusal booked anything");
        // Only a refusal for a second channel took its evidence, under its own row.
        let refused: Vec<serde_json::Value> = events(&db, "BOOKED_BALANCE_REFUSED").iter().map(|row| serde_json::from_str(row).unwrap()).collect();
        assert_eq!(refused.iter().map(|row| row["reason"].as_str().unwrap()).collect::<Vec<_>>(), record_keyed.map(BookReason::as_str));
        assert!(refused.iter().all(|row| row["refused"] == "channel_ambiguous" && row["peer_channels"] == 2 && row["delta_msat"] == -10_000));
        // One channel listed later books a payment whose count could not be made, never one refused for a second channel, which may have used it.
        db.save_books_peer_channels(UID, 2).unwrap();
        for reason in record_keyed {
            assert_eq!(db.book(&with(reason, reason.as_str(), Some(1))).unwrap(), BookOutcome::AlreadyBooked, "{reason:?} was refused for good");
            assert!(matches!(db.book(&with(reason, "unlisted", Some(1))).unwrap(), BookOutcome::Applied { .. }), "{reason:?}");
        }
        assert_eq!(db.booked_balance(UID).unwrap().unwrap().booked_user_msat, 50_000_000 - 9 * 10_000);
        assert_eq!(db.booked_balance(UID).unwrap().unwrap().peer_channels, Some(1));
        // A refused pay-back is not in the books, so it does not read as booked.
        assert!(!db.pay_back_booked(UID, BookReason::SignedPayBack.as_str()).unwrap());
        assert!(!db.pay_back_booked(UID, BookReason::InferredPayBack.as_str()).unwrap());
        assert!(db.pay_back_booked(UID, "unlisted").unwrap());
        // Replayed after a second channel opened, or with no count, a booked payment reads as booked, not as ambiguous.
        for (reason, peer_channels) in record_keyed.into_iter().flat_map(|reason| [(reason, Some(2)), (reason, None)]) {
            assert_eq!(db.book(&with(reason, "unlisted", peer_channels)).unwrap(), BookOutcome::AlreadyBooked, "{reason:?} {peer_channels:?}");
        }
        assert_eq!(events(&db, "BOOKED_BALANCE_REFUSED").len(), record_keyed.len(), "a booked payment is never refused after");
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
}
