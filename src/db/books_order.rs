//! Order questions: forwards LDK counted whose events never came, which the books caught up away from their place. Each is recorded inside the books' own write and asked about until late events claim it back; it moves no money and holds nothing.

use std::collections::{HashMap, HashSet};

use rusqlite::{params, Connection, OptionalExtension, Result as SqliteResult, TransactionBehavior};

use super::booked_balance::{book_and_capture, draft, key_prefix, mirror, open_row, table_exists as books_table_exists, BookChange, BookOutcome, BookReason, BOOKED_EVENT};
use super::Database;
use crate::ledger::{self, LedgerEventDraft};

/// Clean passes after its last change before a waiting question opens.
pub const ORDER_QUIET_PASSES: i64 = 2;
/// Full passes a waiting question waits at most, so a busy node still opens it.
pub const ORDER_CAP_PASSES: i64 = 15;
/// Questions opened in one tick at most; the rest open on the next.
const OPENS_PER_TICK: usize = 20;
/// Claims and used marks a question keeps in its detail.
const KEPT: usize = 16;

type Committed = Option<(LedgerEventDraft, i64)>;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OrderSides {
    pub spent_msat: u64,
    pub received_msat: u64,
}

impl OrderSides {
    fn get(self, side: OrderSide) -> u64 {
        match side {
            OrderSide::Spent => self.spent_msat,
            OrderSide::Received => self.received_msat,
        }
    }

    fn set(&mut self, side: OrderSide, msat: u64) {
        match side {
            OrderSide::Spent => self.spent_msat = msat,
            OrderSide::Received => self.received_msat = msat,
        }
    }

    fn is_zero(self) -> bool {
        self.spent_msat == 0 && self.received_msat == 0
    }

    fn min(self, other: Self) -> Self {
        Self { spent_msat: self.spent_msat.min(other.spent_msat), received_msat: self.received_msat.min(other.received_msat) }
    }

    fn minus(self, other: Self) -> Self {
        Self { spent_msat: self.spent_msat.saturating_sub(other.spent_msat), received_msat: self.received_msat.saturating_sub(other.received_msat) }
    }

    fn plus(self, other: Self) -> Self {
        Self { spent_msat: self.spent_msat.saturating_add(other.spent_msat), received_msat: self.received_msat.saturating_add(other.received_msat) }
    }

    /// Whether these cover `other` on every side `other` has.
    fn covers(self, other: Self) -> bool {
        self.spent_msat >= other.spent_msat && self.received_msat >= other.received_msat
    }
}

/// Which side of the user's channel a forward moved: out of it (spent) or into it (received).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderSide {
    Spent,
    Received,
}

impl OrderSide {
    fn as_str(self) -> &'static str {
        match self {
            Self::Spent => "spent",
            Self::Received => "received",
        }
    }
}

/// What a forward's event showed of its amount: the part an earlier catch-up had booked, or an amount the books could not book.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seen {
    Covered(u64),
    Skipped(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForwardSeen {
    pub user_channel_id: u128,
    pub side: OrderSide,
    pub seen: Seen,
    pub received_ms: i64,
}

/// What one books pass read, for the settle step that follows it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrderPass {
    /// The ledger's last id, read before any of the pass's reads.
    pub tick_event_id: Option<i64>,
    /// The pass read the inbox and LDK's totals.
    pub full: bool,
    /// A full pass with nothing in the inbox.
    pub clean: bool,
    /// Channels whose catch-up step finished this pass, from totals not behind their cursor.
    pub finished: HashSet<u128>,
    /// Channels the pass caught up.
    pub caught_up: HashSet<u128>,
    /// Forwards waiting in the inbox on each channel with open books.
    pub queued: HashMap<u128, OrderSides>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OrderSettled {
    pub opened: usize,
    pub closed: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OrderQuestion {
    pub id: i64,
    pub user_channel_id: u128,
    pub channel_id: String,
    pub kind: String,
    pub state: String,
    pub version: i64,
    pub missed: OrderSides,
    pub outstanding: OrderSides,
    /// The lost forwards lie after this ledger row: C weighs every row of the channel from here up to its decision, and only after a pass with an empty inbox that follows the catch-up.
    pub from_event_id: Option<i64>,
    pub clean_passes: i64,
    pub ticks_waiting: i64,
    pub closed_reason: Option<String>,
    pub detail: serde_json::Value,
    pub created_ms: i64,
    pub opened_ms: Option<i64>,
    pub closed_ms: Option<i64>,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrderMark {
    pub user_channel_id: u128,
    pub event_id: i64,
    pub skipped: OrderSides,
    pub at_ms: i64,
}

const QUESTION_COLUMNS: &str = "id, user_channel_id, channel_id, kind, state, version, missed_spent_msat, missed_received_msat,
    outstanding_spent_msat, outstanding_received_msat, from_event_id, clean_passes, ticks_waiting,
    closed_reason, detail_json, created_ms, opened_ms, closed_ms";

fn ensure_tables(conn: &Connection) -> SqliteResult<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS books_order_questions (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            user_channel_id TEXT NOT NULL,
            channel_id TEXT NOT NULL,
            kind TEXT NOT NULL DEFAULT 'forward',
            state TEXT NOT NULL,
            live INTEGER CHECK (live IS NULL OR live = 1),
            version INTEGER NOT NULL DEFAULT 1,
            missed_spent_msat INTEGER NOT NULL DEFAULT 0,
            missed_received_msat INTEGER NOT NULL DEFAULT 0,
            outstanding_spent_msat INTEGER NOT NULL DEFAULT 0,
            outstanding_received_msat INTEGER NOT NULL DEFAULT 0,
            from_event_id INTEGER,
            clean_passes INTEGER NOT NULL DEFAULT 0,
            ticks_waiting INTEGER NOT NULL DEFAULT 0,
            closed_reason TEXT,
            detail_json TEXT NOT NULL DEFAULT '{}',
            created_ms INTEGER NOT NULL,
            opened_ms INTEGER,
            closed_ms INTEGER,
            updated_ms INTEGER NOT NULL,
            books_anchored_ms INTEGER NOT NULL DEFAULT 0,
            UNIQUE (live, user_channel_id, kind)
        );
        CREATE TABLE IF NOT EXISTS books_order_marks (
            scope TEXT PRIMARY KEY,
            event_id INTEGER NOT NULL,
            spent_msat INTEGER NOT NULL DEFAULT 0,
            received_msat INTEGER NOT NULL DEFAULT 0,
            at_ms INTEGER NOT NULL,
            books_anchored_ms INTEGER NOT NULL DEFAULT 0
        );",
    )
}

fn tables_exist(conn: &Connection) -> SqliteResult<bool> {
    conn.query_row("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'books_order_questions'", [], |_| Ok(()))
        .optional()
        .map(|row| row.is_some())
}

/// A stored detail as an object; anything else reads as empty, so a bad row cannot panic a write.
fn parse_detail(text: &str) -> serde_json::Value {
    serde_json::from_str::<serde_json::Value>(text).ok().filter(serde_json::Value::is_object).unwrap_or_else(|| serde_json::json!({}))
}

/// When the channel's open books were anchored, which tells them apart from earlier books; None without open books.
fn books_anchor(conn: &Connection, uid: &str) -> SqliteResult<Option<i64>> {
    if !books_table_exists(conn)? {
        return Ok(None);
    }
    conn.query_row("SELECT anchored_at_ms FROM booked_balances WHERE user_channel_id = ?1 AND closed_at IS NULL", params![uid], |row| row.get(0))
        .optional()
}

fn to_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn to_u64(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

fn sides(spent: i64, received: i64) -> OrderSides {
    OrderSides { spent_msat: to_u64(spent), received_msat: to_u64(received) }
}

/// Keeps the newest `KEPT` entries of a list in a question's detail.
fn push_kept(detail: &mut serde_json::Value, key: &str, entry: serde_json::Value) {
    if !detail.is_object() {
        *detail = serde_json::json!({});
    }
    let list = detail[key].as_array().cloned().unwrap_or_default();
    let mut list: Vec<serde_json::Value> = list.into_iter().rev().take(KEPT - 1).collect::<Vec<_>>().into_iter().rev().collect();
    list.push(entry);
    detail[key] = serde_json::Value::Array(list);
}

/// Runs the order writes under a savepoint inside the books' transaction: a statement error undoes only them and comes back as the inner error, and one that ended the whole transaction comes back as the outer error, failing the books' write with it.
fn in_savepoint(conn: &Connection, write: impl FnOnce(&Connection) -> SqliteResult<Vec<Committed>>) -> SqliteResult<Result<Vec<Committed>, rusqlite::Error>> {
    conn.execute_batch("SAVEPOINT books_order")?;
    match write(conn) {
        Ok(rows) => conn.execute_batch("RELEASE books_order").map(|()| Ok(rows)),
        Err(error) => {
            if conn.is_autocommit() {
                return Err(error);
            }
            conn.execute_batch("ROLLBACK TO books_order; RELEASE books_order")?;
            Ok(Err(error))
        }
    }
}

/// The open question of a channel, read for a change.
fn live_question(conn: &Connection, uid: &str) -> SqliteResult<Option<OrderQuestion>> {
    conn.query_row(
        &format!("SELECT {QUESTION_COLUMNS} FROM books_order_questions WHERE live = 1 AND user_channel_id = ?1 AND kind = 'forward'"),
        params![uid],
        read_question,
    )
    .optional()
}

fn question_detail(uid: &str, q: &OrderQuestion) -> serde_json::Value {
    let mut detail = q.detail.clone();
    for (key, value) in [
        ("question_id", serde_json::json!(q.id)),
        ("user_channel_id", serde_json::json!(uid)),
        ("version", serde_json::json!(q.version)),
        ("missed_spent_msat", serde_json::json!(q.missed.spent_msat)),
        ("missed_received_msat", serde_json::json!(q.missed.received_msat)),
        ("outstanding_spent_msat", serde_json::json!(q.outstanding.spent_msat)),
        ("outstanding_received_msat", serde_json::json!(q.outstanding.received_msat)),
        ("window_from_event_id", serde_json::json!(q.from_event_id)),
    ] {
        detail[key] = value;
    }
    detail
}

/// Appends one of the order ledger rows; a repeated key is a no-op.
#[allow(clippy::too_many_arguments)]
fn append(conn: &Connection, event: &str, severity: &str, key: String, uid: &str, channel_id: &str, detail: serde_json::Value, now: i64) -> SqliteResult<Committed> {
    let row = draft(event, severity, now, Some(key), uid, channel_id, detail);
    let appended = ledger::append_on_connection(conn, &row)?;
    Ok(appended.inserted.then_some((row, appended.event_id)))
}

fn closed_row(conn: &Connection, uid: &str, q: &OrderQuestion, reason: &str, now: i64) -> SqliteResult<Committed> {
    let mut detail = question_detail(uid, q);
    detail["reason"] = reason.into();
    detail["latency_ms"] = now.saturating_sub(q.created_ms).into();
    detail["opened_ms"] = q.opened_ms.into();
    append(conn, "BOOKED_BALANCE_ORDER_QUESTION_CLOSED", "info", format!("lsp:books-order:{uid}:{}:closed", q.id), uid, &q.channel_id, detail, now)
}

/// Claims part of a channel's question back: the forward's event came, so that part was only on its way. What the question does not hold is logged once a day.
fn claim(conn: &Connection, uid: &str, side: OrderSide, msat: u64, received_ms: i64, now: i64, rows: &mut Vec<Committed>) -> SqliteResult<()> {
    // A question of earlier books closes with them, so an event on the books open now never claims it.
    if let Some(anchored) = books_anchor(conn, uid)? {
        drop_other_books(conn, uid, anchored, now, rows)?;
    }
    let mut excess = msat;
    if let Some(mut q) = live_question(conn, uid)? {
        let have = q.outstanding.get(side);
        let take = msat.min(have);
        if take > 0 {
            excess -= take;
            q.outstanding.set(side, have - take);
            push_kept(&mut q.detail, "claims", serde_json::json!({ "side": side.as_str(), "msat": take, "received_ms": received_ms }));
            let closes = q.outstanding.is_zero();
            conn.execute(
                "UPDATE books_order_questions SET outstanding_spent_msat = ?2, outstanding_received_msat = ?3, version = version + 1,
                    clean_passes = CASE WHEN state = 'waiting' THEN 0 ELSE clean_passes END, detail_json = ?4, updated_ms = ?5,
                    state = CASE WHEN ?6 THEN 'closed' ELSE state END, live = CASE WHEN ?6 THEN NULL ELSE live END,
                    closed_reason = CASE WHEN ?6 THEN 'arrived_late' ELSE closed_reason END,
                    closed_ms = CASE WHEN ?6 THEN ?5 ELSE closed_ms END
                 WHERE id = ?1",
                params![q.id, to_i64(q.outstanding.spent_msat), to_i64(q.outstanding.received_msat), q.detail.to_string(), now, closes],
            )?;
            // Only a question that was asked gets a closing row; one that never opened was only an event on its way.
            if closes && q.opened_ms.is_some() {
                q.version = q.version.saturating_add(1);
                rows.push(closed_row(conn, uid, &q, "arrived_late", now)?);
            }
        }
    }
    if excess > 0 {
        let channel_id = open_row(conn, uid)?.map(|(channel_id, _)| channel_id).unwrap_or_default();
        let day = now / 1000 / 86_400;
        let detail = serde_json::json!({ "side": side.as_str(), "msat": excess, "received_ms": received_ms });
        rows.push(append(conn, "BOOKED_BALANCE_ORDER_CLAIM_UNMATCHED", "info", format!("lsp:books-order-unmatched:{uid}:{day}"), uid, &channel_id, detail, now)?);
    }
    Ok(())
}

/// Notes an amount the books could not book for a forward whose event came at `received_ms`, so the next catch-up does not ask about it; only open books get one.
fn skip(conn: &Connection, uid: &str, side: OrderSide, msat: u64, received_ms: i64, now: i64, rows: &mut Vec<Committed>) -> SqliteResult<()> {
    let Some(anchored) = books_anchor(conn, uid)?.filter(|_| msat > 0) else {
        return Ok(());
    };
    drop_other_books(conn, uid, anchored, now, rows)?;
    // A mark a catch-up already lies after no longer says where its amounts could be, so the new skip takes its place.
    if let Some((id_k, _, _)) = skip_mark(conn, uid)? {
        if caught_up_between(conn, uid, id_k, i64::MAX)? {
            conn.execute("DELETE FROM books_order_marks WHERE scope = ?1", params![uid])?;
        }
    }
    let at: i64 = conn.query_row("SELECT COALESCE(MAX(id), 0) FROM ledger_events", [], |row| row.get(0))?;
    let mut amounts = OrderSides::default();
    amounts.set(side, msat);
    conn.execute(
        "INSERT INTO books_order_marks (scope, event_id, spent_msat, received_msat, at_ms, books_anchored_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(scope) DO UPDATE SET spent_msat = spent_msat + excluded.spent_msat, received_msat = received_msat + excluded.received_msat",
        params![uid, at, to_i64(amounts.spent_msat), to_i64(amounts.received_msat), received_ms, anchored],
    )?;
    Ok(())
}

/// Closes a question whose books closed or were anchored again.
fn close_books_gone(conn: &Connection, uid: &str, mut q: OrderQuestion, now: i64, rows: &mut Vec<Committed>) -> SqliteResult<()> {
    conn.execute(
        "UPDATE books_order_questions SET state = 'closed', live = NULL, closed_reason = 'books_closed', closed_ms = ?2, updated_ms = ?2, version = version + 1 WHERE id = ?1",
        params![q.id, now],
    )?;
    q.version = q.version.saturating_add(1);
    if q.opened_ms.is_some() {
        rows.push(closed_row(conn, uid, &q, "books_closed", now)?);
    }
    Ok(())
}

/// Before the channel's books `anchored` take a skip or catch-up, closes the question and drops the mark of earlier books a settle has not yet cleared.
fn drop_other_books(conn: &Connection, uid: &str, anchored: i64, now: i64, rows: &mut Vec<Committed>) -> SqliteResult<()> {
    conn.execute("DELETE FROM books_order_marks WHERE scope = ?1 AND books_anchored_ms != ?2", params![uid, anchored])?;
    let other: Option<i64> =
        conn.query_row("SELECT books_anchored_ms FROM books_order_questions WHERE live = 1 AND user_channel_id = ?1 AND kind = 'forward'", params![uid], |row| row.get(0)).optional()?;
    if other.is_some_and(|other| other != anchored) {
        if let Some(q) = live_question(conn, uid)? {
            close_books_gone(conn, uid, q, now, rows)?;
        }
    }
    Ok(())
}

/// The channel's skip mark: its place, its amounts and when its first skip's event came.
fn skip_mark(conn: &Connection, uid: &str) -> SqliteResult<Option<(i64, OrderSides, i64)>> {
    conn.query_row("SELECT event_id, spent_msat, received_msat, at_ms FROM books_order_marks WHERE scope = ?1", params![uid], |row| {
        Ok((row.get(0)?, sides(row.get(1)?, row.get(2)?), row.get(3)?))
    })
    .optional()
}

/// Whether the books caught the channel up in a row after `after` and before `before`; read off the key's index, and only a booking counts, never a refusal under the same key.
fn caught_up_between(conn: &Connection, uid: &str, after: i64, before: i64) -> SqliteResult<bool> {
    let from = key_prefix(uid, BookReason::ForwardCatchUp);
    // ';' sorts right after ':', so the range holds exactly the keys with this prefix.
    let to = format!("{};", from.trim_end_matches(':'));
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM ledger_events WHERE dedup_key >= ?1 AND dedup_key < ?2 AND id > ?3 AND id < ?4 AND event_type = ?5)",
        params![from, to, after, before, BOOKED_EVENT],
        |row| row.get(0),
    )
}

/// The ledger id read at the start of the channel's last pass that finished its catch-up with nothing of it waiting in the inbox.
fn pass_mark(conn: &Connection, uid: &str) -> SqliteResult<Option<i64>> {
    conn.query_row("SELECT event_id FROM books_order_marks WHERE scope = ?1", params![format!("pass:{uid}")], |row| row.get(0)).optional()
}

/// Adds a catch-up the books just booked as row `id_c` to the channel's question, after taking out what a skip mark explains.
fn record_catch_up(conn: &Connection, uid: &str, channel_id: &str, caught: OrderSides, id_c: i64, now: i64) -> SqliteResult<Vec<Committed>> {
    ensure_tables(conn)?;
    let mut rows = Vec::new();
    let anchored = books_anchor(conn, uid)?;
    if let Some(anchored) = anchored {
        drop_other_books(conn, uid, anchored, now, &mut rows)?;
    }
    let mut used = None;
    if let Some((id_k, mark, at_ms)) = skip_mark(conn, uid)? {
        conn.execute("DELETE FROM books_order_marks WHERE scope = ?1", params![uid])?;
        // A mark a failed record left behind belongs to an earlier catch-up, so it is dropped.
        if !caught_up_between(conn, uid, id_k, id_c)? {
            let adv = mark.min(caught);
            // The rest of the mark was booked by an earlier catch-up while its event was on its way.
            for side in [OrderSide::Spent, OrderSide::Received] {
                let rest = mark.minus(adv).get(side);
                if rest > 0 {
                    claim(conn, uid, side, rest, at_ms, now, &mut rows)?;
                }
            }
            used = Some((id_k, adv));
        }
    }
    let net = caught.minus(used.map(|(_, adv)| adv).unwrap_or_default());
    let used_entry = used.map(|(id_k, adv)| serde_json::json!({ "event_id": id_k, "spent_msat": adv.spent_msat, "received_msat": adv.received_msat }));
    match live_question(conn, uid)? {
        None if net.is_zero() => {}
        None => {
            let mut detail = serde_json::json!({});
            if let Some(entry) = used_entry {
                push_kept(&mut detail, "marks_used", entry);
            }
            conn.execute(
                "INSERT INTO books_order_questions (user_channel_id, channel_id, kind, state, live, missed_spent_msat, missed_received_msat,
                    outstanding_spent_msat, outstanding_received_msat, from_event_id, detail_json, created_ms, updated_ms, books_anchored_ms)
                 VALUES (?1, ?2, 'forward', 'waiting', 1, ?3, ?4, ?3, ?4, ?5, ?6, ?7, ?7, ?8)",
                params![uid, channel_id, to_i64(net.spent_msat), to_i64(net.received_msat), pass_mark(conn, uid)?, detail.to_string(), now, anchored.unwrap_or_default()],
            )?;
        }
        // A catch-up its mark explains in full changes nothing the question asks, so the mark is only noted on it.
        Some(mut q) if net.is_zero() => {
            if let Some(entry) = used_entry {
                push_kept(&mut q.detail, "marks_used", entry);
                conn.execute("UPDATE books_order_questions SET detail_json = ?2, updated_ms = ?3 WHERE id = ?1", params![q.id, q.detail.to_string(), now])?;
            }
        }
        Some(mut q) => {
            if let Some(entry) = used_entry {
                push_kept(&mut q.detail, "marks_used", entry);
            }
            q.missed = q.missed.plus(net);
            q.outstanding = q.outstanding.plus(net);
            q.version = q.version.saturating_add(1);
            conn.execute(
                "UPDATE books_order_questions SET missed_spent_msat = ?2, missed_received_msat = ?3, outstanding_spent_msat = ?4,
                    outstanding_received_msat = ?5, version = version + 1, detail_json = ?6, updated_ms = ?7,
                    clean_passes = CASE WHEN state = 'waiting' THEN 0 ELSE clean_passes END
                 WHERE id = ?1",
                params![
                    q.id,
                    to_i64(q.missed.spent_msat),
                    to_i64(q.missed.received_msat),
                    to_i64(q.outstanding.spent_msat),
                    to_i64(q.outstanding.received_msat),
                    q.detail.to_string(),
                    now
                ],
            )?;
            // An open question was already asked, so what it asks now is written again under its new version.
            if q.state == "open" {
                let detail = question_detail(uid, &q);
                rows.push(append(conn, "BOOKED_BALANCE_ORDER_QUESTION", "warning", format!("lsp:books-order:{uid}:{}:v{}", q.id, q.version), uid, &q.channel_id, detail, now)?);
            }
        }
    }
    Ok(rows)
}

fn record_seen(conn: &Connection, seen: &[ForwardSeen], now: i64) -> SqliteResult<Vec<Committed>> {
    ensure_tables(conn)?;
    let mut rows = Vec::new();
    for seen in seen {
        let uid = seen.user_channel_id.to_string();
        match seen.seen {
            Seen::Covered(msat) => claim(conn, &uid, seen.side, msat, seen.received_ms, now, &mut rows)?,
            Seen::Skipped(msat) => skip(conn, &uid, seen.side, msat, seen.received_ms, now, &mut rows)?,
        }
    }
    Ok(rows)
}

fn read_question(row: &rusqlite::Row) -> SqliteResult<OrderQuestion> {
    let uid: String = row.get(1)?;
    Ok(OrderQuestion {
        id: row.get(0)?,
        user_channel_id: uid.parse().unwrap_or_default(),
        channel_id: row.get(2)?,
        kind: row.get(3)?,
        state: row.get(4)?,
        version: row.get(5)?,
        missed: sides(row.get(6)?, row.get(7)?),
        outstanding: sides(row.get(8)?, row.get(9)?),
        from_event_id: row.get(10)?,
        clean_passes: row.get(11)?,
        ticks_waiting: row.get(12)?,
        closed_reason: row.get(13)?,
        detail: parse_detail(&row.get::<_, String>(14)?),
        created_ms: row.get(15)?,
        opened_ms: row.get(16)?,
        closed_ms: row.get(17)?,
    })
}

fn live_questions(conn: &Connection) -> SqliteResult<Vec<(OrderQuestion, i64)>> {
    let mut stmt = conn.prepare(&format!("SELECT {QUESTION_COLUMNS}, books_anchored_ms FROM books_order_questions WHERE live = 1 ORDER BY id"))?;
    let rows = stmt.query_map([], |row| Ok((read_question(row)?, row.get(18)?)))?;
    rows.collect()
}

/// Closes questions whose books are gone, uses up marks no catch-up took, opens waiting questions that stayed quiet, and keeps each channel's pass mark.
fn settle(conn: &Connection, pass: &OrderPass, now: i64) -> SqliteResult<(OrderSettled, Vec<Committed>)> {
    let mut settled = OrderSettled::default();
    let mut rows = Vec::new();
    if !tables_exist(conn)? {
        // Made once open books exist, so the first question already has a pass mark to start from.
        let open_books = books_table_exists(conn)? && conn.query_row("SELECT EXISTS (SELECT 1 FROM booked_balances WHERE closed_at IS NULL)", [], |row| row.get::<_, bool>(0))?;
        if !open_books {
            return Ok((settled, rows));
        }
        ensure_tables(conn)?;
    }
    // Books closed, gone or anchored again since are not the books a question or mark was about.
    let books_open = |uid: &str, anchored: i64| -> SqliteResult<bool> { Ok(books_anchor(conn, uid)? == Some(anchored)) };
    // A channel whose books closed or started again makes its question moot.
    for (q, anchored) in live_questions(conn)? {
        let uid = q.user_channel_id.to_string();
        if !books_open(&uid, anchored)? {
            close_books_gone(conn, &uid, q, now, &mut rows)?;
            settled.closed += 1;
        }
    }
    let marks: Vec<(String, i64, OrderSides, i64, i64)> = {
        let mut stmt = conn.prepare("SELECT scope, event_id, spent_msat, received_msat, at_ms, books_anchored_ms FROM books_order_marks")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, sides(row.get(2)?, row.get(3)?), row.get(4)?, row.get(5)?)))?;
        rows.collect::<SqliteResult<_>>()?
    };
    let mut pending = HashMap::new();
    for (scope, id_k, mark, at_ms, anchored) in marks {
        let (uid, is_pass) = match scope.strip_prefix("pass:") {
            Some(uid) => (uid.to_owned(), true),
            None => (scope.clone(), false),
        };
        if !books_open(&uid, anchored)? {
            conn.execute("DELETE FROM books_order_marks WHERE scope = ?1", params![scope])?;
            continue;
        }
        let parsed: u128 = uid.parse().unwrap_or_default();
        if is_pass {
            continue;
        }
        // A forward still queued on the channel may be the one the mark is for, so the mark waits for its event.
        if !pass.finished.contains(&parsed) || pass.queued.contains_key(&parsed) {
            pending.insert(parsed, mark);
            continue;
        }
        conn.execute("DELETE FROM books_order_marks WHERE scope = ?1", params![uid])?;
        // A pass that caught nothing up shows an earlier catch-up booked it while its event was on its way, unless a failed record left the mark behind.
        if !caught_up_between(conn, &uid, id_k, i64::MAX)? {
            for side in [OrderSide::Spent, OrderSide::Received] {
                if mark.get(side) > 0 {
                    claim(conn, &uid, side, mark.get(side), at_ms, now, &mut rows)?;
                }
            }
        }
    }
    // Marks are used before any question opens, so one whose event already came is never asked about.
    for (mut q, _) in live_questions(conn)? {
        if q.state != "waiting" {
            continue;
        }
        let uid = q.user_channel_id.to_string();
        let parsed = q.user_channel_id;
        // A mark still waiting may claim what it asks, so the question neither counts toward opening nor opens.
        if pending.get(&parsed).is_some_and(|mark: &OrderSides| [OrderSide::Spent, OrderSide::Received].into_iter().any(|side| mark.get(side) > 0 && q.outstanding.get(side) > 0)) {
            continue;
        }
        let (clean_passes, ticks_waiting) = (q.clean_passes, q.ticks_waiting);
        // Forwards still waiting that could be the ones on their way don't count toward the cap.
        let waits = pass.queued.get(&parsed).is_some_and(|queued| queued.covers(q.outstanding));
        let ticks = ticks_waiting.saturating_add(i64::from(pass.full && !waits));
        let clean = clean_passes.saturating_add(i64::from(pass.clean && !pass.caught_up.contains(&parsed)));
        if (clean >= ORDER_QUIET_PASSES || ticks >= ORDER_CAP_PASSES) && settled.opened < OPENS_PER_TICK {
            q.detail["settled"] = (clean >= ORDER_QUIET_PASSES).into();
            q.opened_ms = Some(now);
            q.version = q.version.saturating_add(1);
            conn.execute(
                "UPDATE books_order_questions SET state = 'open', opened_ms = ?2, clean_passes = ?3, ticks_waiting = ?4, detail_json = ?5, updated_ms = ?2, version = version + 1 WHERE id = ?1",
                params![q.id, now, clean, ticks, q.detail.to_string()],
            )?;
            let detail = question_detail(&uid, &q);
            rows.push(append(conn, "BOOKED_BALANCE_ORDER_QUESTION", "warning", format!("lsp:books-order:{uid}:{}", q.id), &uid, &q.channel_id, detail, now)?);
            settled.opened += 1;
        } else if (clean, ticks) != (clean_passes, ticks_waiting) {
            conn.execute(
                "UPDATE books_order_questions SET clean_passes = ?2, ticks_waiting = ?3, updated_ms = ?4 WHERE id = ?1",
                params![q.id, clean, ticks, now],
            )?;
        }
    }
    if let Some(position) = pass.tick_event_id {
        // A channel with a forward still waiting in the inbox, or one the pass did not finish, keeps its mark.
        for uid in pass.finished.iter().filter(|uid| !pass.queued.contains_key(uid)) {
            let uid = uid.to_string();
            let Some(anchored) = books_anchor(conn, &uid)? else { continue };
            conn.execute(
                "INSERT INTO books_order_marks (scope, event_id, at_ms, books_anchored_ms) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(scope) DO UPDATE SET event_id = excluded.event_id, at_ms = excluded.at_ms, books_anchored_ms = excluded.books_anchored_ms
                 WHERE event_id != excluded.event_id OR books_anchored_ms != excluded.books_anchored_ms",
                params![format!("pass:{uid}"), position, now, anchored],
            )?;
        }
    }
    Ok((settled, rows))
}

/// Live questions are read through the live index, so a long history of closed ones costs the list nothing.
fn list_query(live_only: bool) -> String {
    let filter = if live_only { "live = 1 AND (?1 IS NULL OR user_channel_id = ?1)" } else { "?1 IS NULL OR user_channel_id = ?1" };
    format!("SELECT {QUESTION_COLUMNS} FROM books_order_questions WHERE {filter} ORDER BY id")
}

impl Database {
    /// Books a catch-up and adds it to the channel's order question in one transaction; an order failure comes back beside the books' outcome and undoes only the order part.
    pub fn book_catch_up(&self, change: &BookChange, caught: OrderSides) -> SqliteResult<(BookOutcome, Option<rusqlite::Error>)> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = chrono::Utc::now().timestamp_millis();
        let (outcome, entry) = book_and_capture(&tx, change, now)?;
        let mut rows = Vec::new();
        let mut order_error = None;
        if let (BookOutcome::Applied { .. }, Some((row, id_c))) = (outcome, entry.as_ref()) {
            let uid = change.user_channel_id.to_string();
            let channel_id = row.refs.iter().find(|r| r.role == "channel_id").map(|r| r.value.clone()).unwrap_or_default();
            match in_savepoint(&tx, |conn| record_catch_up(conn, &uid, &channel_id, caught, *id_c, now))? {
                Ok(written) => rows = written,
                Err(error) => order_error = Some(error),
            }
        }
        tx.commit()?;
        mirror(entry);
        rows.into_iter().for_each(mirror);
        Ok((outcome, order_error))
    }

    /// Books a forward's sides and records what its event showed in one transaction; with no changes it records only that.
    pub fn book_forward(&self, changes: &[&BookChange], seen: &[ForwardSeen]) -> SqliteResult<Option<rusqlite::Error>> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = chrono::Utc::now().timestamp_millis();
        let mut entries = Vec::with_capacity(changes.len());
        for change in changes {
            entries.push(book_and_capture(&tx, change, now)?.1);
        }
        let mut rows = Vec::new();
        let mut order_error = None;
        if !seen.is_empty() {
            match in_savepoint(&tx, |conn| record_seen(conn, seen, now))? {
                Ok(written) => rows = written,
                Err(error) => order_error = Some(error),
            }
        }
        tx.commit()?;
        entries.into_iter().for_each(mirror);
        rows.into_iter().for_each(mirror);
        Ok(order_error)
    }

    /// Runs after every regular tick, whatever the pass read.
    pub fn settle_order_questions(&self, pass: &OrderPass) -> SqliteResult<OrderSettled> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (settled, rows) = settle(&tx, pass, chrono::Utc::now().timestamp_millis())?;
        tx.commit()?;
        rows.into_iter().for_each(mirror);
        Ok(settled)
    }

    /// The ledger's last row id, read before a books pass reads anything.
    pub fn ledger_last_event_id(&self) -> SqliteResult<i64> {
        self.conn.lock().unwrap().query_row("SELECT COALESCE(MAX(id), 0) FROM ledger_events", [], |row| row.get(0))
    }

    /// Order questions oldest first, of one channel or all; only waiting and open ones with `live_only`.
    pub fn books_order_questions(&self, uid: Option<u128>, live_only: bool) -> SqliteResult<Vec<OrderQuestion>> {
        let conn = self.conn.lock().unwrap();
        if !tables_exist(&conn)? {
            return Ok(Vec::new());
        }
        let mut stmt = conn.prepare(&list_query(live_only))?;
        let rows = stmt.query_map(params![uid.map(|uid| uid.to_string())], read_question)?;
        rows.collect()
    }

    /// Skip marks waiting for their channel's next catch-up.
    #[cfg(test)]
    pub fn books_order_marks(&self) -> SqliteResult<Vec<OrderMark>> {
        let conn = self.conn.lock().unwrap();
        if !tables_exist(&conn)? {
            return Ok(Vec::new());
        }
        let mut stmt = conn.prepare("SELECT scope, event_id, spent_msat, received_msat, at_ms FROM books_order_marks WHERE scope NOT LIKE 'pass%' ORDER BY scope")?;
        let rows = stmt.query_map([], |row| {
            Ok(OrderMark {
                user_channel_id: row.get::<_, String>(0)?.parse().unwrap_or_default(),
                event_id: row.get(1)?,
                skipped: sides(row.get(2)?, row.get(3)?),
                at_ms: row.get(4)?,
            })
        })?;
        rows.collect()
    }

    /// The channel's pass mark: where a later catch-up's forwards on it can have been, at the earliest.
    #[cfg(test)]
    pub fn books_order_pass_mark(&self, uid: u128) -> SqliteResult<Option<i64>> {
        let conn = self.conn.lock().unwrap();
        if !tables_exist(&conn)? {
            return Ok(None);
        }
        pass_mark(&conn, &uid.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::super::booked_balance::{close_and_capture, ForwardCursor};
    use super::*;

    const UID: u128 = 123_456_789_012_345_678_901_234_567_890;
    const OTHER: u128 = 98_765_432_109_876_543_210_987_654_321;

    fn open() -> (tempfile::TempDir, Database) {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        (dir, db)
    }

    fn anchor(db: &Database, uid: u128) {
        assert!(db.anchor_booked_balance(uid, &format!("chan{}", uid % 1000), 60_000_000, 100_000, 1, ForwardCursor::default(), serde_json::json!({})).unwrap());
    }

    fn sides_of(spent: u64, received: u64) -> OrderSides {
        OrderSides { spent_msat: spent, received_msat: received }
    }

    /// A catch-up as A's pass books it, with its cursor after.
    fn catch_up(db: &Database, uid: u128, cursor: &mut ForwardCursor, spent: u64, received: u64) -> (BookOutcome, Option<rusqlite::Error>) {
        cursor.spent_msat += spent;
        cursor.received_msat += received;
        let change = BookChange {
            user_channel_id: uid,
            delta_msat: received as i64 - spent as i64,
            reason: BookReason::ForwardCatchUp,
            evidence: format!("{}:{}", cursor.spent_msat, cursor.received_msat),
            cursor: Some(*cursor),
            channel_value_sats: None,
            detail: serde_json::json!({ "spent_msat": spent, "received_msat": received }),
            peer_channels: None,
        };
        db.book_catch_up(&change, sides_of(spent, received)).unwrap()
    }

    /// A catch-up booked the way main's books do, with no order record, as when the record failed.
    fn plain_catch_up(db: &Database, cursor: &mut ForwardCursor, received: u64) {
        cursor.received_msat += received;
        let change = BookChange {
            user_channel_id: UID,
            delta_msat: received as i64,
            reason: BookReason::ForwardCatchUp,
            evidence: format!("{}:{}", cursor.spent_msat, cursor.received_msat),
            cursor: Some(*cursor),
            channel_value_sats: None,
            detail: serde_json::json!({}),
            peer_channels: None,
        };
        assert!(matches!(db.book(&change).unwrap(), BookOutcome::Applied { .. }));
    }

    fn seen(db: &Database, uid: u128, side: OrderSide, seen: Seen) -> Option<rusqlite::Error> {
        db.book_forward(&[], &[ForwardSeen { user_channel_id: uid, side, seen, received_ms: 1_000 }]).unwrap()
    }

    fn live(db: &Database) -> Vec<OrderQuestion> {
        db.books_order_questions(None, true).unwrap()
    }

    fn ledger_count(db: &Database, event: &str) -> i64 {
        db.conn.lock().unwrap().query_row("SELECT COUNT(*) FROM ledger_events WHERE event_type = ?1", params![event], |row| row.get(0)).unwrap()
    }

    fn cursor_of(db: &Database, uid: u128) -> ForwardCursor {
        db.booked_balance(uid).unwrap().unwrap().cursor
    }

    fn clean_pass(uids: &[u128]) -> OrderPass {
        OrderPass { full: true, clean: true, finished: uids.iter().copied().collect(), ..Default::default() }
    }

    #[test]
    fn opening_the_database_creates_no_order_tables() {
        let (_dir, db) = open();
        assert!(!tables_exist(&db.conn.lock().unwrap()).unwrap());
        assert!(db.books_order_questions(None, false).unwrap().is_empty());
        assert!(db.books_order_marks().unwrap().is_empty());
        // With no open books, a tick makes nothing either.
        db.settle_order_questions(&clean_pass(&[])).unwrap();
        assert!(!tables_exist(&db.conn.lock().unwrap()).unwrap());
        anchor(&db, UID);
        db.settle_order_questions(&OrderPass { tick_event_id: Some(7), ..clean_pass(&[UID]) }).unwrap();
        assert!(tables_exist(&db.conn.lock().unwrap()).unwrap(), "open books make the tables at the first tick");
        assert_eq!(db.books_order_pass_mark(UID).unwrap(), Some(7));
    }

    #[test]
    fn a_catch_up_makes_a_waiting_question_from_the_channels_pass_mark() {
        let (_dir, db) = open();
        anchor(&db, UID);
        db.settle_order_questions(&OrderPass { tick_event_id: Some(1), ..clean_pass(&[UID]) }).unwrap();
        let mut cursor = ForwardCursor::default();
        let (outcome, error) = catch_up(&db, UID, &mut cursor, 0, 10_000_000);
        assert!(matches!(outcome, BookOutcome::Applied { .. }) && error.is_none());
        let q = &live(&db)[0];
        assert_eq!((q.state.as_str(), q.missed, q.outstanding), ("waiting", sides_of(0, 10_000_000), sides_of(0, 10_000_000)));
        assert_eq!(q.from_event_id, Some(1));
        assert_eq!(q.channel_id, "chan890");
    }

    #[test]
    fn a_second_catch_up_folds_and_an_open_question_stays_open() {
        let (_dir, db) = open();
        anchor(&db, UID);
        let mut cursor = ForwardCursor::default();
        catch_up(&db, UID, &mut cursor, 0, 4_000_000);
        db.settle_order_questions(&clean_pass(&[UID])).unwrap();
        assert_eq!(live(&db)[0].clean_passes, 1);
        catch_up(&db, UID, &mut cursor, 2_000_000, 0);
        let q = &live(&db)[0];
        assert_eq!((q.clean_passes, q.missed, q.version), (0, sides_of(2_000_000, 4_000_000), 2), "a fold restarts the quiet count");
        for _ in 0..2 {
            db.settle_order_questions(&clean_pass(&[UID])).unwrap();
        }
        assert_eq!(live(&db)[0].state, "open");
        catch_up(&db, UID, &mut cursor, 1_000_000, 0);
        let q = &live(&db)[0];
        assert_eq!((q.state.as_str(), q.outstanding), ("open", sides_of(3_000_000, 4_000_000)), "an open question takes the fold and stays open");
        assert_eq!(db.books_order_questions(None, false).unwrap().len(), 1, "one question per channel");
    }

    #[test]
    fn claims_close_a_question_and_only_an_opened_one_gets_a_closing_row() {
        let (_dir, db) = open();
        anchor(&db, UID);
        let mut cursor = ForwardCursor::default();
        catch_up(&db, UID, &mut cursor, 5_000_000, 0);
        assert!(seen(&db, UID, OrderSide::Received, Seen::Covered(5_000_000)).is_none());
        assert_eq!(live(&db)[0].outstanding, sides_of(5_000_000, 0), "a claim on the other side takes nothing");
        assert_eq!(ledger_count(&db, "BOOKED_BALANCE_ORDER_CLAIM_UNMATCHED"), 1);
        seen(&db, UID, OrderSide::Spent, Seen::Covered(2_000_000));
        let q = &live(&db)[0];
        assert_eq!((q.outstanding, q.version), (sides_of(3_000_000, 0), 2));
        seen(&db, UID, OrderSide::Spent, Seen::Covered(3_000_000));
        assert!(live(&db).is_empty());
        let closed = &db.books_order_questions(None, false).unwrap()[0];
        assert_eq!(closed.closed_reason.as_deref(), Some("arrived_late"));
        assert_eq!(ledger_count(&db, "BOOKED_BALANCE_ORDER_QUESTION_CLOSED"), 0, "an event on its way gets no closing row");
        // An opened question that its late event closes does get one.
        catch_up(&db, UID, &mut cursor, 1_000_000, 0);
        for _ in 0..2 {
            db.settle_order_questions(&clean_pass(&[UID])).unwrap();
        }
        assert_eq!(ledger_count(&db, "BOOKED_BALANCE_ORDER_QUESTION"), 1);
        seen(&db, UID, OrderSide::Spent, Seen::Covered(1_500_000));
        assert_eq!(ledger_count(&db, "BOOKED_BALANCE_ORDER_QUESTION_CLOSED"), 1);
        assert_eq!(db.books_order_questions(None, false).unwrap().len(), 2, "closed rows stay side by side");
        // The excess and a claim with no question each fall under the same daily row.
        assert_eq!(ledger_count(&db, "BOOKED_BALANCE_ORDER_CLAIM_UNMATCHED"), 1);
    }

    #[test]
    fn skip_marks_explain_their_catch_up_and_the_rest_claims() {
        let (_dir, db) = open();
        anchor(&db, UID);
        let mut cursor = ForwardCursor::default();
        seen(&db, UID, OrderSide::Spent, Seen::Skipped(3_000_000));
        assert_eq!(db.books_order_marks().unwrap()[0].skipped, sides_of(3_000_000, 0));
        // A trade fee booked between the mark and its catch-up is not a catch-up, nor is one refused for a second channel, so the mark still explains it.
        let fee = BookChange {
            user_channel_id: UID,
            delta_msat: -1_000,
            reason: BookReason::TradeFee,
            evidence: "trade-7f3a".into(),
            cursor: None,
            channel_value_sats: None,
            detail: serde_json::json!({}),
            peer_channels: Some(1),
        };
        assert!(matches!(db.book(&fee).unwrap(), BookOutcome::Applied { .. }));
        let refused = BookChange { evidence: "trade-9c1e".into(), peer_channels: Some(2), ..fee.clone() };
        assert_eq!(db.book(&refused).unwrap(), BookOutcome::ChannelAmbiguous);
        catch_up(&db, UID, &mut cursor, 3_000_000, 0);
        assert!(live(&db).is_empty(), "a skipped forward's place is known");
        assert!(db.books_order_marks().unwrap().is_empty());
        // A mark larger than its catch-up: the rest was in an earlier catch-up, so it claims.
        catch_up(&db, UID, &mut cursor, 2_000_000, 0);
        seen(&db, UID, OrderSide::Spent, Seen::Skipped(2_500_000));
        catch_up(&db, UID, &mut cursor, 1_000_000, 0);
        let q = &live(&db)[0];
        assert_eq!(q.outstanding, sides_of(500_000, 0), "1,000 of the mark explains the new catch-up and 1,500 claims");
        assert_eq!(q.detail["marks_used"][0]["spent_msat"], 1_000_000);
        assert_eq!(q.version, 2, "only the claim makes a new version, as the catch-up its mark explains asks nothing new");
    }

    #[test]
    fn a_claim_that_empties_one_side_leaves_the_other_asked_about() {
        let (_dir, db) = open();
        anchor(&db, UID);
        catch_up(&db, UID, &mut ForwardCursor::default(), 10_500, 7_000);
        assert!(seen(&db, UID, OrderSide::Spent, Seen::Covered(10_500)).is_none());
        let q = live(&db);
        assert_eq!((q.len(), q[0].outstanding), (1, sides_of(0, 7_000)), "the receipt is still outstanding");
    }

    #[test]
    fn an_error_after_a_partial_order_write_undoes_all_of_it() {
        let (_dir, db) = open();
        anchor(&db, UID);
        catch_up(&db, UID, &mut ForwardCursor::default(), 5_000_000, 0);
        for _ in 0..2 {
            db.settle_order_questions(&clean_pass(&[UID])).unwrap();
        }
        let before = live(&db);
        assert_eq!(before[0].state, "open");
        // The claim's update goes through, then its closing row is refused.
        db.conn.lock().unwrap()
            .execute_batch("CREATE TRIGGER refuse_closed BEFORE INSERT ON ledger_events WHEN NEW.event_type = 'BOOKED_BALANCE_ORDER_QUESTION_CLOSED' BEGIN SELECT RAISE(ABORT, 'refused'); END;")
            .unwrap();
        assert!(seen(&db, UID, OrderSide::Spent, Seen::Covered(5_000_000)).is_some());
        assert_eq!(live(&db), before, "the claim's update is undone with the refused row");
        assert_eq!(db.books_order_questions(None, false).unwrap().len(), 1);
    }

    #[test]
    fn a_stale_mark_gives_way_to_a_new_skip() {
        let (_dir, db) = open();
        anchor(&db, UID);
        let mut cursor = ForwardCursor::default();
        seen(&db, UID, OrderSide::Received, Seen::Skipped(1_000_000));
        let first = db.books_order_marks().unwrap()[0].event_id;
        // The catch-up that booked the first skip, whose record failed, then a second skip.
        plain_catch_up(&db, &mut cursor, 1_000_000);
        seen(&db, UID, OrderSide::Received, Seen::Skipped(2_000_000));
        let mark = db.books_order_marks().unwrap()[0];
        assert!(mark.event_id > first && mark.skipped == sides_of(0, 2_000_000), "a mark a catch-up lies after gives way to the new skip: {mark:?}");
        // The catch-up of the second skip's forward is explained by it, so nothing is asked.
        catch_up(&db, UID, &mut cursor, 0, 2_000_000);
        assert!(live(&db).is_empty() && db.books_order_marks().unwrap().is_empty());
    }

    #[test]
    fn a_new_skip_behind_a_stale_mark_still_claims_its_question_at_settle() {
        let (_dir, db) = open();
        anchor(&db, UID);
        let mut cursor = ForwardCursor::default();
        // A catch-up asks about 2,000 sats received; then another forward's skip is marked and booked by a catch-up whose record failed.
        catch_up(&db, UID, &mut cursor, 0, 2_000_000);
        seen(&db, UID, OrderSide::Received, Seen::Skipped(1_000_000));
        plain_catch_up(&db, &mut cursor, 1_000_000);
        // The asked-about forward's event comes and is skipped: its mark claims the question at the next settle.
        seen(&db, UID, OrderSide::Received, Seen::Skipped(2_000_000));
        db.settle_order_questions(&clean_pass(&[UID])).unwrap();
        assert!(live(&db).is_empty(), "the event came, so the question closes unasked");
        assert!(db.books_order_marks().unwrap().is_empty());
    }

    #[test]
    fn a_marks_remainder_is_claimed_with_its_skips_receive_time() {
        let (_dir, db) = open();
        anchor(&db, UID);
        let mut cursor = ForwardCursor::default();
        catch_up(&db, UID, &mut cursor, 0, 2_000_000);
        // A skip of 3,000 sats whose event came at 1,000 ms, then a catch-up of 1,000: the other 2,000 claim the question.
        seen(&db, UID, OrderSide::Received, Seen::Skipped(3_000_000));
        catch_up(&db, UID, &mut cursor, 0, 1_000_000);
        let all = db.books_order_questions(None, false).unwrap();
        assert_eq!((all.len(), all[0].closed_reason.as_deref()), (1, Some("arrived_late")));
        assert_eq!(all[0].detail["claims"], serde_json::json!([{ "side": "received", "msat": 2_000_000, "received_ms": 1_000 }]));
    }

    #[test]
    fn a_skip_on_books_anchored_again_does_not_add_to_the_old_mark() {
        let (_dir, db) = open();
        anchor(&db, UID);
        seen(&db, UID, OrderSide::Received, Seen::Skipped(1_000_000));
        close_and_capture(&db.conn.lock().unwrap(), &UID.to_string(), chrono::Utc::now().timestamp_millis()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(3));
        anchor(&db, UID);
        seen(&db, UID, OrderSide::Received, Seen::Skipped(2_000_000));
        assert_eq!(db.books_order_marks().unwrap()[0].skipped, sides_of(0, 2_000_000));
    }

    #[test]
    fn a_catch_up_on_books_anchored_again_takes_nothing_from_the_old_books() {
        let (_dir, db) = open();
        anchor(&db, UID);
        catch_up(&db, UID, &mut ForwardCursor::default(), 0, 4_000_000);
        let old = live(&db)[0].id;
        seen(&db, UID, OrderSide::Spent, Seen::Skipped(1_000_000));
        close_and_capture(&db.conn.lock().unwrap(), &UID.to_string(), chrono::Utc::now().timestamp_millis()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(3));
        anchor(&db, UID);
        // No settle ran since the books started again, so the old question and mark are still there.
        catch_up(&db, UID, &mut ForwardCursor::default(), 1_000_000, 0);
        let all = db.books_order_questions(None, false).unwrap();
        let closed = all.iter().find(|q| q.id == old).unwrap();
        assert_eq!((closed.closed_reason.as_deref(), closed.missed), (Some("books_closed"), sides_of(0, 4_000_000)));
        let q = live(&db);
        assert_eq!((q.len(), q[0].outstanding), (1, sides_of(1_000_000, 0)), "the old mark explains nothing on the new books");
        assert!(db.books_order_marks().unwrap().is_empty());
    }

    #[test]
    fn a_late_event_on_books_anchored_again_leaves_the_old_question_to_close_with_its_books() {
        let (_dir, db) = open();
        anchor(&db, UID);
        catch_up(&db, UID, &mut ForwardCursor::default(), 0, 4_000_000);
        for _ in 0..2 {
            db.settle_order_questions(&clean_pass(&[UID])).unwrap();
        }
        assert_eq!(live(&db)[0].state, "open");
        close_and_capture(&db.conn.lock().unwrap(), &UID.to_string(), chrono::Utc::now().timestamp_millis()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(3));
        anchor(&db, UID);
        // No settle ran since the books started again; an event on the new books shows as much as the old question asks.
        assert!(seen(&db, UID, OrderSide::Received, Seen::Covered(4_000_000)).is_none());
        let all = db.books_order_questions(None, false).unwrap();
        assert_eq!((all.len(), all[0].closed_reason.as_deref(), all[0].outstanding), (1, Some("books_closed"), sides_of(0, 4_000_000)));
        let reason: String = db.conn.lock().unwrap()
            .query_row("SELECT json_extract(detail_json, '$.reason') FROM ledger_events WHERE event_type = 'BOOKED_BALANCE_ORDER_QUESTION_CLOSED'", [], |row| row.get(0))
            .unwrap();
        assert_eq!(reason, "books_closed");
        assert_eq!(ledger_count(&db, "BOOKED_BALANCE_ORDER_CLAIM_UNMATCHED"), 1, "the new books had no question to claim");
    }

    #[test]
    fn a_refusal_under_a_catch_up_key_is_never_taken_for_a_catch_up() {
        let (_dir, db) = open();
        anchor(&db, UID);
        catch_up(&db, UID, &mut ForwardCursor::default(), 0, 2_000_000);
        seen(&db, UID, OrderSide::Received, Seen::Skipped(2_000_000));
        // The books refuse only record-named payments today, so this row stands in for any refusal the key range could meet.
        {
            let conn = db.conn.lock().unwrap();
            let key = format!("{}0:0:0:9000000", key_prefix(&UID.to_string(), BookReason::ForwardCatchUp));
            let row = draft("BOOKED_BALANCE_REFUSED", "info", 1, Some(key), &UID.to_string(), "chan890", serde_json::json!({}));
            assert!(ledger::append_on_connection(&conn, &row).unwrap().inserted);
        }
        db.settle_order_questions(&clean_pass(&[UID])).unwrap();
        assert!(live(&db).is_empty(), "no catch-up came after the mark, so it claims the question");
        assert!(db.books_order_marks().unwrap().is_empty());
    }

    #[test]
    fn skip_marks_of_one_channel_add_up() {
        let (_dir, db) = open();
        anchor(&db, UID);
        seen(&db, UID, OrderSide::Spent, Seen::Skipped(1_000_000));
        seen(&db, UID, OrderSide::Spent, Seen::Skipped(2_000_000));
        seen(&db, UID, OrderSide::Received, Seen::Skipped(500_000));
        assert_eq!(db.books_order_marks().unwrap()[0].skipped, sides_of(3_000_000, 500_000));
        catch_up(&db, UID, &mut ForwardCursor::default(), 3_000_000, 500_000);
        assert!(live(&db).is_empty() && db.books_order_marks().unwrap().is_empty(), "together they explain the whole catch-up");
    }

    #[test]
    fn a_mark_waits_while_a_forward_on_its_channel_is_queued() {
        let (_dir, db) = open();
        anchor(&db, UID);
        catch_up(&db, UID, &mut ForwardCursor::default(), 1_000_000, 0);
        seen(&db, UID, OrderSide::Spent, Seen::Skipped(1_000_000));
        let queued = HashMap::from([(UID, sides_of(1_000_000, 0))]);
        db.settle_order_questions(&OrderPass { queued, ..clean_pass(&[UID]) }).unwrap();
        assert_eq!((db.books_order_marks().unwrap().len(), live(&db)[0].outstanding), (1, sides_of(1_000_000, 0)), "the queued forward may be the one the mark is for");
        db.settle_order_questions(&clean_pass(&[UID])).unwrap();
        assert!(db.books_order_marks().unwrap().is_empty() && live(&db).is_empty(), "with nothing queued the mark claims");
    }

    #[test]
    fn a_mark_on_the_other_side_claims_and_the_catch_up_is_still_asked_about() {
        let (_dir, db) = open();
        anchor(&db, UID);
        let mut cursor = ForwardCursor::default();
        // A spend's mark meets a catch-up of receipts: the mark claims with no question to take it, and the receipts are asked about.
        seen(&db, UID, OrderSide::Spent, Seen::Skipped(1_000_000));
        catch_up(&db, UID, &mut cursor, 0, 2_000_000);
        assert_eq!(ledger_count(&db, "BOOKED_BALANCE_ORDER_CLAIM_UNMATCHED"), 1);
        assert_eq!(live(&db)[0].outstanding, sides_of(0, 2_000_000));
    }

    #[test]
    fn a_pass_with_no_catch_up_turns_a_mark_into_a_claim_unless_a_catch_up_came_after_it() {
        let (_dir, db) = open();
        anchor(&db, UID);
        let mut cursor = ForwardCursor::default();
        catch_up(&db, UID, &mut cursor, 3_000_000, 0);
        seen(&db, UID, OrderSide::Spent, Seen::Skipped(3_000_000));
        db.settle_order_questions(&OrderPass { finished: [UID].into(), ..Default::default() }).unwrap();
        assert!(live(&db).is_empty() && db.books_order_marks().unwrap().is_empty(), "the skipped event was the one on its way");
        // A mark whose catch-up was booked without its record (the record failed) is dropped and claims nothing.
        catch_up(&db, UID, &mut cursor, 0, 4_000_000);
        seen(&db, UID, OrderSide::Received, Seen::Skipped(1_000_000));
        plain_catch_up(&db, &mut cursor, 1_000_000);
        db.settle_order_questions(&OrderPass { finished: [UID].into(), ..Default::default() }).unwrap();
        assert_eq!(live(&db)[0].outstanding, sides_of(0, 4_000_000), "a stale mark claims nothing");
        assert!(db.books_order_marks().unwrap().is_empty());
        // The same holds when the next catch-up meets it.
        seen(&db, UID, OrderSide::Received, Seen::Skipped(1_000_000));
        plain_catch_up(&db, &mut cursor, 1_000_000);
        catch_up(&db, UID, &mut cursor, 0, 2_000_000);
        let q = &live(&db)[0];
        assert_eq!(q.outstanding, sides_of(0, 6_000_000), "the stale mark explains nothing and claims nothing");
        assert!(q.detail.get("marks_used").is_none());
    }

    #[test]
    fn skip_marks_are_only_for_open_books() {
        let (_dir, db) = open();
        seen(&db, UID, OrderSide::Spent, Seen::Skipped(3_000_000));
        assert!(db.books_order_marks().unwrap().is_empty(), "no books");
        anchor(&db, UID);
        close_and_capture(&db.conn.lock().unwrap(), &UID.to_string(), chrono::Utc::now().timestamp_millis()).unwrap();
        seen(&db, UID, OrderSide::Spent, Seen::Skipped(3_000_000));
        assert!(db.books_order_marks().unwrap().is_empty(), "closed books");
    }

    #[test]
    fn at_most_twenty_questions_open_in_a_tick() {
        let (_dir, db) = open();
        let uids: Vec<u128> = (1..=21).map(|n| UID + n).collect();
        for &uid in &uids {
            anchor(&db, uid);
            catch_up(&db, uid, &mut ForwardCursor::default(), 0, 1_000_000);
        }
        for _ in 0..2 {
            db.settle_order_questions(&clean_pass(&uids)).unwrap();
        }
        let open = |db: &Database| db.books_order_questions(None, true).unwrap().into_iter().filter(|q| q.state == "open").count();
        assert_eq!(open(&db), 20);
        db.settle_order_questions(&clean_pass(&uids)).unwrap();
        assert_eq!(open(&db), 21, "the rest open on the next tick");
    }

    #[test]
    fn the_quiet_rule_and_the_cap_open_a_waiting_question() {
        let (_dir, db) = open();
        anchor(&db, UID);
        let mut cursor = ForwardCursor::default();
        catch_up(&db, UID, &mut cursor, 0, 4_000_000);
        // The pass that caught it up does not count, nor does one with events in the inbox.
        db.settle_order_questions(&OrderPass { caught_up: [UID].into(), ..clean_pass(&[UID]) }).unwrap();
        db.settle_order_questions(&OrderPass { clean: false, ..clean_pass(&[UID]) }).unwrap();
        let q = &live(&db)[0];
        assert_eq!((q.state.as_str(), q.clean_passes, q.ticks_waiting), ("waiting", 0, 2));
        db.settle_order_questions(&clean_pass(&[UID])).unwrap();
        assert_eq!(live(&db)[0].state, "waiting");
        assert_eq!(db.settle_order_questions(&clean_pass(&[UID])).unwrap().opened, 1);
        let q = &live(&db)[0];
        assert_eq!((q.state.as_str(), q.detail["settled"].as_bool()), ("open", Some(true)));
        // A busy node opens on the cap; passes that are not full, or whose waiting forwards could be the ones on their way, don't count.
        anchor(&db, OTHER);
        let mut other = ForwardCursor::default();
        catch_up(&db, OTHER, &mut other, 0, 1_000_000);
        let busy = OrderPass { full: true, ..Default::default() };
        let covered = OrderPass { queued: [(OTHER, sides_of(0, 1_000_000))].into(), ..busy.clone() };
        db.settle_order_questions(&OrderPass::default()).unwrap();
        db.settle_order_questions(&covered).unwrap();
        for _ in 0..ORDER_CAP_PASSES - 1 {
            db.settle_order_questions(&busy).unwrap();
        }
        let waiting: Vec<_> = live(&db).into_iter().filter(|q| q.user_channel_id == OTHER).collect();
        assert_eq!((waiting[0].state.as_str(), waiting[0].ticks_waiting), ("waiting", ORDER_CAP_PASSES - 1));
        db.settle_order_questions(&busy).unwrap();
        let q = live(&db).into_iter().find(|q| q.user_channel_id == OTHER).unwrap();
        assert_eq!((q.state.as_str(), q.detail["settled"].as_bool()), ("open", Some(false)));
    }

    #[test]
    fn a_mark_used_in_the_tick_the_cap_is_reached_closes_its_question_unasked() {
        let (_dir, db) = open();
        anchor(&db, UID);
        catch_up(&db, UID, &mut ForwardCursor::default(), 10_500, 0);
        let busy = OrderPass { full: true, finished: [UID].into(), ..Default::default() };
        for _ in 0..ORDER_CAP_PASSES - 1 {
            db.settle_order_questions(&busy).unwrap();
        }
        assert_eq!(live(&db)[0].ticks_waiting, ORDER_CAP_PASSES - 1);
        // Its event came while the books could not be read, so a mark holds it.
        seen(&db, UID, OrderSide::Spent, Seen::Skipped(10_500));
        assert_eq!(db.settle_order_questions(&busy).unwrap().opened, 0);
        let q = &db.books_order_questions(None, false).unwrap()[0];
        assert_eq!((q.closed_reason.as_deref(), q.opened_ms), (Some("arrived_late"), None));
        assert_eq!((ledger_count(&db, "BOOKED_BALANCE_ORDER_QUESTION"), ledger_count(&db, "BOOKED_BALANCE_ORDER_QUESTION_CLOSED")), (0, 0));
    }

    #[test]
    fn a_queued_forward_that_cannot_cover_the_question_does_not_stop_the_cap() {
        let (_dir, db) = open();
        anchor(&db, UID);
        catch_up(&db, UID, &mut ForwardCursor::default(), 1_000, 0);
        let busy = |queued: OrderSides| OrderPass { full: true, queued: [(UID, queued)].into(), ..Default::default() };
        // A forward on the other side, or one too small, is not the one on its way.
        for (n, queued) in [sides_of(0, 500), sides_of(500, 0)].into_iter().enumerate() {
            db.settle_order_questions(&busy(queued)).unwrap();
            assert_eq!(live(&db)[0].ticks_waiting, n as i64 + 1, "{queued:?}");
        }
        db.settle_order_questions(&busy(sides_of(1_000, 0))).unwrap();
        assert_eq!(live(&db)[0].ticks_waiting, 2, "one that covers it holds the count");
    }

    #[test]
    fn a_question_a_waiting_mark_may_claim_neither_counts_nor_opens() {
        let (_dir, db) = open();
        anchor(&db, UID);
        anchor(&db, OTHER);
        catch_up(&db, UID, &mut ForwardCursor::default(), 10_500, 0);
        catch_up(&db, OTHER, &mut ForwardCursor::default(), 10_500, 0);
        // Their events came while the books could not be read; only UID's mark is on the side its question asks about.
        seen(&db, UID, OrderSide::Spent, Seen::Skipped(10_500));
        seen(&db, OTHER, OrderSide::Received, Seen::Skipped(5_000));
        // Neither channel finishes a pass, or a forward that cannot cover the question waits on it, so the marks wait.
        let unfinished = OrderPass { full: true, clean: true, ..Default::default() };
        let queued = OrderPass { clean: false, queued: [(UID, sides_of(0, 1)), (OTHER, sides_of(0, 1))].into(), ..clean_pass(&[UID, OTHER]) };
        for _ in 0..ORDER_CAP_PASSES {
            db.settle_order_questions(&unfinished).unwrap();
            db.settle_order_questions(&queued).unwrap();
        }
        assert_eq!(db.books_order_marks().unwrap().len(), 2);
        let held = live(&db).into_iter().find(|q| q.user_channel_id == UID).unwrap();
        assert_eq!((held.state.as_str(), held.clean_passes, held.ticks_waiting), ("waiting", 0, 0));
        let other = live(&db).into_iter().find(|q| q.user_channel_id == OTHER).unwrap();
        assert_eq!(other.state, "open", "a mark that cannot claim from it does not hold it");
        db.settle_order_questions(&clean_pass(&[UID])).unwrap();
        let q = db.books_order_questions(Some(UID), false).unwrap().remove(0);
        assert_eq!((q.closed_reason.as_deref(), q.opened_ms), (Some("arrived_late"), None));
        assert_eq!(ledger_count(&db, "BOOKED_BALANCE_ORDER_QUESTION"), 1, "only the other channel's question was asked");
    }

    #[test]
    fn closed_or_restarted_books_close_their_question_and_drop_marks() {
        let (_dir, db) = open();
        anchor(&db, UID);
        let mut cursor = ForwardCursor::default();
        catch_up(&db, UID, &mut cursor, 0, 4_000_000);
        seen(&db, UID, OrderSide::Spent, Seen::Skipped(1_000_000));
        close_and_capture(&db.conn.lock().unwrap(), &UID.to_string(), chrono::Utc::now().timestamp_millis()).unwrap();
        assert_eq!(db.settle_order_questions(&OrderPass::default()).unwrap().closed, 1);
        assert_eq!(db.books_order_questions(None, false).unwrap()[0].closed_reason.as_deref(), Some("books_closed"));
        assert!(db.books_order_marks().unwrap().is_empty());
    }

    #[test]
    fn a_claim_restarts_the_quiet_count_and_a_fold_a_mark_explains_does_not() {
        let (_dir, db) = open();
        anchor(&db, UID);
        let mut cursor = ForwardCursor::default();
        catch_up(&db, UID, &mut cursor, 0, 4_000_000);
        db.settle_order_questions(&clean_pass(&[UID])).unwrap();
        assert_eq!(live(&db)[0].clean_passes, 1);
        seen(&db, UID, OrderSide::Received, Seen::Covered(1_000_000));
        assert_eq!(live(&db)[0].clean_passes, 0, "a late event shows events still arriving");
        db.settle_order_questions(&clean_pass(&[UID])).unwrap();
        // A catch-up its skip mark fully explains adds nothing to ask about.
        seen(&db, UID, OrderSide::Spent, Seen::Skipped(2_000_000));
        catch_up(&db, UID, &mut cursor, 2_000_000, 0);
        let q = &live(&db)[0];
        assert_eq!((q.clean_passes, q.outstanding), (1, sides_of(0, 3_000_000)));
    }

    #[test]
    fn books_anchored_again_close_the_question_and_its_marks() {
        let (_dir, db) = open();
        anchor(&db, UID);
        let mut cursor = ForwardCursor::default();
        catch_up(&db, UID, &mut cursor, 0, 4_000_000);
        seen(&db, UID, OrderSide::Spent, Seen::Skipped(1_000_000));
        close_and_capture(&db.conn.lock().unwrap(), &UID.to_string(), chrono::Utc::now().timestamp_millis()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(3));
        anchor(&db, UID);
        db.settle_order_questions(&OrderPass::default()).unwrap();
        assert!(live(&db).is_empty() && db.books_order_marks().unwrap().is_empty());
        assert_eq!(db.books_order_questions(None, false).unwrap()[0].closed_reason.as_deref(), Some("books_closed"));
        // The anchor is compared, not the clock: a question made after the books restarted stays.
        catch_up(&db, UID, &mut ForwardCursor::default(), 0, 1_000_000);
        db.conn.lock().unwrap().execute("UPDATE booked_balances SET anchored_at_ms = anchored_at_ms - 60000, closed_at = NULL", []).unwrap();
        db.conn.lock().unwrap().execute("UPDATE books_order_questions SET books_anchored_ms = books_anchored_ms - 60000, created_ms = 0 WHERE live = 1", []).unwrap();
        db.settle_order_questions(&OrderPass::default()).unwrap();
        assert_eq!(live(&db).len(), 1, "a clock that stepped back does not close it");
    }

    #[test]
    fn a_mark_of_the_new_books_outlives_the_old_books_question() {
        let (_dir, db) = open();
        anchor(&db, UID);
        catch_up(&db, UID, &mut ForwardCursor::default(), 0, 4_000_000);
        close_and_capture(&db.conn.lock().unwrap(), &UID.to_string(), chrono::Utc::now().timestamp_millis()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(3));
        anchor(&db, UID);
        seen(&db, UID, OrderSide::Spent, Seen::Skipped(1_000_000));
        db.settle_order_questions(&OrderPass::default()).unwrap();
        assert!(live(&db).is_empty(), "the old books' question closes");
        assert_eq!(db.books_order_marks().unwrap().len(), 1, "the new books' mark stays");
    }

    #[test]
    fn a_fold_into_an_open_question_writes_its_row_again() {
        let (_dir, db) = open();
        anchor(&db, UID);
        let mut cursor = ForwardCursor::default();
        catch_up(&db, UID, &mut cursor, 0, 1_000_000);
        for _ in 0..2 {
            db.settle_order_questions(&clean_pass(&[UID])).unwrap();
        }
        assert_eq!((live(&db)[0].state.as_str(), ledger_count(&db, "BOOKED_BALANCE_ORDER_QUESTION")), ("open", 1));
        catch_up(&db, UID, &mut cursor, 2_000_000, 0);
        let q = &live(&db)[0];
        let row: serde_json::Value = db.conn.lock().unwrap()
            .query_row("SELECT detail_json FROM ledger_events WHERE event_type = 'BOOKED_BALANCE_ORDER_QUESTION' ORDER BY id DESC LIMIT 1", [], |row| row.get::<_, String>(0))
            .map(|text| serde_json::from_str(&text).unwrap())
            .unwrap();
        assert_eq!(ledger_count(&db, "BOOKED_BALANCE_ORDER_QUESTION"), 2);
        assert_eq!((&row["version"], &row["missed_spent_msat"], &row["outstanding_spent_msat"]), (&serde_json::json!(q.version), &serde_json::json!(2_000_000), &serde_json::json!(2_000_000)));
    }

    #[test]
    fn a_catch_up_its_mark_explains_leaves_an_open_question_as_asked() {
        let (_dir, db) = open();
        anchor(&db, UID);
        let mut cursor = ForwardCursor::default();
        catch_up(&db, UID, &mut cursor, 0, 1_000_000);
        for _ in 0..2 {
            db.settle_order_questions(&clean_pass(&[UID])).unwrap();
        }
        let asked = live(&db)[0].clone();
        assert_eq!((asked.state.as_str(), ledger_count(&db, "BOOKED_BALANCE_ORDER_QUESTION")), ("open", 1));
        seen(&db, UID, OrderSide::Spent, Seen::Skipped(2_000_000));
        catch_up(&db, UID, &mut cursor, 2_000_000, 0);
        let q = &live(&db)[0];
        assert_eq!((q.version, q.outstanding, ledger_count(&db, "BOOKED_BALANCE_ORDER_QUESTION")), (asked.version, asked.outstanding, 1));
        assert_eq!(q.detail["marks_used"].as_array().map(Vec::len), Some(1), "the mark is still noted");
        assert!(db.books_order_marks().unwrap().is_empty());
    }

    #[test]
    fn a_fold_leaves_the_questions_from_where_it_was() {
        let (_dir, db) = open();
        anchor(&db, UID);
        db.settle_order_questions(&OrderPass { tick_event_id: Some(100), ..clean_pass(&[UID]) }).unwrap();
        let mut cursor = ForwardCursor::default();
        catch_up(&db, UID, &mut cursor, 0, 1_000_000);
        for _ in 0..2 {
            db.settle_order_questions(&clean_pass(&[UID])).unwrap();
        }
        // The channel's pass mark moves on before a second loss folds in.
        db.settle_order_questions(&OrderPass { tick_event_id: Some(140), ..clean_pass(&[UID]) }).unwrap();
        assert_eq!(db.books_order_pass_mark(UID).unwrap(), Some(140));
        catch_up(&db, UID, &mut cursor, 2_000_000, 0);
        let q = &live(&db)[0];
        assert_eq!((q.state.as_str(), q.from_event_id, q.outstanding), ("open", Some(100), sides_of(2_000_000, 1_000_000)));
        let row: serde_json::Value = db.conn.lock().unwrap()
            .query_row("SELECT detail_json FROM ledger_events WHERE event_type = 'BOOKED_BALANCE_ORDER_QUESTION' ORDER BY id DESC LIMIT 1", [], |row| row.get::<_, String>(0))
            .map(|text| serde_json::from_str(&text).unwrap())
            .unwrap();
        assert_eq!((&row["version"], &row["window_from_event_id"]), (&serde_json::json!(q.version), &serde_json::json!(100)));
    }

    #[test]
    fn marks_of_closed_books_are_dropped_with_no_question() {
        let (_dir, db) = open();
        anchor(&db, UID);
        seen(&db, UID, OrderSide::Spent, Seen::Skipped(1_000_000));
        db.settle_order_questions(&OrderPass::default()).unwrap();
        assert_eq!(db.books_order_marks().unwrap().len(), 1, "a pass that did not finish the channel keeps it");
        close_and_capture(&db.conn.lock().unwrap(), &UID.to_string(), chrono::Utc::now().timestamp_millis()).unwrap();
        db.settle_order_questions(&OrderPass::default()).unwrap();
        assert!(db.books_order_marks().unwrap().is_empty());
    }

    #[test]
    fn settle_leaves_an_open_question_as_it_opened() {
        let (_dir, db) = open();
        anchor(&db, UID);
        catch_up(&db, UID, &mut ForwardCursor::default(), 0, 4_000_000);
        db.settle_order_questions(&clean_pass(&[UID])).unwrap();
        let waiting = live(&db)[0].version;
        assert_eq!(db.settle_order_questions(&clean_pass(&[UID])).unwrap().opened, 1);
        let q = live(&db)[0].clone();
        assert_eq!((q.state.as_str(), q.version), ("open", waiting + 1), "opening is a change");
        std::thread::sleep(std::time::Duration::from_millis(3));
        for _ in 0..3 {
            assert_eq!(db.settle_order_questions(&clean_pass(&[UID])).unwrap(), OrderSettled::default());
        }
        let again = &live(&db)[0];
        assert_eq!((again.opened_ms, again.version, again.clean_passes), (q.opened_ms, q.version, q.clean_passes));
        assert_eq!(ledger_count(&db, "BOOKED_BALANCE_ORDER_QUESTION"), 1);
    }

    #[test]
    fn a_detail_that_is_not_an_object_reads_as_empty() {
        let (_dir, db) = open();
        anchor(&db, UID);
        catch_up(&db, UID, &mut ForwardCursor::default(), 0, 4_000_000);
        db.conn.lock().unwrap().execute("UPDATE books_order_questions SET detail_json = '[1]'", []).unwrap();
        assert_eq!(live(&db)[0].detail, serde_json::json!({}));
        seen(&db, UID, OrderSide::Received, Seen::Covered(1_000_000));
        db.conn.lock().unwrap().execute("UPDATE books_order_questions SET detail_json = '\"x\"'", []).unwrap();
        for _ in 0..2 {
            db.settle_order_questions(&clean_pass(&[UID])).unwrap();
        }
        let q = &live(&db)[0];
        assert_eq!((q.state.as_str(), q.detail["settled"].as_bool()), ("open", Some(true)));
    }

    #[test]
    fn each_channel_moves_its_own_pass_mark_when_it_finished_with_nothing_waiting() {
        let (_dir, db) = open();
        anchor(&db, UID);
        anchor(&db, OTHER);
        db.settle_order_questions(&OrderPass { tick_event_id: Some(5), ..clean_pass(&[UID, OTHER]) }).unwrap();
        let queued = HashMap::from([(UID, sides_of(1_000, 0))]);
        db.settle_order_questions(&OrderPass { tick_event_id: Some(9), queued, ..clean_pass(&[UID, OTHER]) }).unwrap();
        assert_eq!((db.books_order_pass_mark(UID).unwrap(), db.books_order_pass_mark(OTHER).unwrap()), (Some(5), Some(9)), "a forward waiting holds back only its channel");
        db.settle_order_questions(&OrderPass { tick_event_id: Some(12), ..clean_pass(&[UID]) }).unwrap();
        assert_eq!((db.books_order_pass_mark(UID).unwrap(), db.books_order_pass_mark(OTHER).unwrap()), (Some(12), Some(9)), "a channel the pass did not finish keeps its mark");
        db.settle_order_questions(&OrderPass { tick_event_id: None, ..clean_pass(&[UID]) }).unwrap();
        assert_eq!(db.books_order_pass_mark(UID).unwrap(), Some(12), "no position read, no mark");
        let mut cursor = ForwardCursor::default();
        catch_up(&db, OTHER, &mut cursor, 1_000, 0);
        assert_eq!(db.books_order_questions(Some(OTHER), true).unwrap()[0].from_event_id, Some(9), "a catch-up starts its window at its own channel's mark");
        close_and_capture(&db.conn.lock().unwrap(), &OTHER.to_string(), chrono::Utc::now().timestamp_millis()).unwrap();
        db.settle_order_questions(&clean_pass(&[])).unwrap();
        assert_eq!(db.books_order_pass_mark(OTHER).unwrap(), None, "closed books drop their pass mark");
        assert!(db.books_order_marks().unwrap().is_empty(), "pass marks are not skip marks");
    }

    #[test]
    fn a_statement_error_in_the_question_undoes_only_it() {
        let (_dir, db) = open();
        anchor(&db, UID);
        db.settle_order_questions(&clean_pass(&[UID])).unwrap();
        db.conn.lock().unwrap().execute_batch("CREATE TRIGGER refuse BEFORE INSERT ON books_order_questions BEGIN SELECT RAISE(ABORT, 'refused'); END;").unwrap();
        let mut cursor = ForwardCursor::default();
        let (outcome, error) = catch_up(&db, UID, &mut cursor, 0, 4_000_000);
        assert!(matches!(outcome, BookOutcome::Applied { .. }));
        assert!(error.unwrap().to_string().contains("refused"), "the original error comes back");
        assert_eq!(cursor_of(&db, UID), cursor, "the books' catch-up committed");
        assert!(live(&db).is_empty());
    }

    #[test]
    fn an_error_that_ends_the_transaction_fails_the_books_write_too() {
        let (_dir, db) = open();
        anchor(&db, UID);
        db.settle_order_questions(&clean_pass(&[UID])).unwrap();
        db.conn.lock().unwrap().execute_batch("CREATE TRIGGER refuse BEFORE INSERT ON books_order_questions BEGIN SELECT RAISE(ROLLBACK, 'gone'); END;").unwrap();
        let mut cursor = ForwardCursor::default();
        let change = BookChange {
            user_channel_id: UID,
            delta_msat: 4_000_000,
            reason: BookReason::ForwardCatchUp,
            evidence: "0:4000000".into(),
            cursor: Some(ForwardCursor { received_msat: 4_000_000, ..cursor }),
            channel_value_sats: None,
            detail: serde_json::json!({}),
            peer_channels: None,
        };
        let error = db.book_catch_up(&change, sides_of(0, 4_000_000)).unwrap_err();
        assert!(error.to_string().contains("gone"));
        assert_eq!(cursor_of(&db, UID), cursor, "nothing committed");
        db.conn.lock().unwrap().execute_batch("DROP TRIGGER refuse;").unwrap();
        let (outcome, error) = catch_up(&db, UID, &mut cursor, 0, 4_000_000);
        assert!(matches!(outcome, BookOutcome::Applied { .. }) && error.is_none(), "the next pass books and records it");
        assert_eq!(live(&db).len(), 1);
    }

    #[test]
    fn one_live_question_per_channel_and_any_number_closed() {
        let (_dir, db) = open();
        anchor(&db, UID);
        let mut cursor = ForwardCursor::default();
        catch_up(&db, UID, &mut cursor, 0, 1_000_000);
        let conn = db.conn.lock().unwrap();
        let insert = |live: Option<i64>| {
            conn.execute(
                "INSERT INTO books_order_questions (user_channel_id, channel_id, state, live, created_ms, updated_ms) VALUES (?1, 'c', 'closed', ?2, 0, 0)",
                params![UID.to_string(), live],
            )
        };
        assert!(insert(Some(1)).is_err(), "a second live question is refused");
        assert!(insert(Some(2)).is_err(), "live is 1 or nothing");
        assert!(insert(None).is_ok() && insert(None).is_ok());
    }

    #[test]
    fn counters_at_their_limits_saturate() {
        let (_dir, db) = open();
        anchor(&db, UID);
        catch_up(&db, UID, &mut ForwardCursor::default(), 0, 1_000_000);
        db.conn.lock().unwrap().execute("UPDATE books_order_questions SET clean_passes = ?1, ticks_waiting = ?1, created_ms = ?2", params![i64::MAX, i64::MIN]).unwrap();
        db.settle_order_questions(&clean_pass(&[])).unwrap();
        let q = &live(&db)[0];
        assert_eq!((q.state.as_str(), q.clean_passes, q.ticks_waiting), ("open", i64::MAX, i64::MAX));
        assert!(seen(&db, UID, OrderSide::Received, Seen::Covered(1_000_000)).is_none());
        let latency: i64 = db.conn.lock().unwrap()
            .query_row("SELECT json_extract(detail_json, '$.latency_ms') FROM ledger_events WHERE event_type = 'BOOKED_BALANCE_ORDER_QUESTION_CLOSED'", [], |row| row.get(0))
            .unwrap();
        assert_eq!(latency, i64::MAX);
    }

    #[test]
    fn the_live_list_reads_through_the_live_index() {
        let (_dir, db) = open();
        anchor(&db, UID);
        catch_up(&db, UID, &mut ForwardCursor::default(), 0, 1_000_000);
        let conn = db.conn.lock().unwrap();
        for uid in [None, Some(UID.to_string())] {
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {}", list_query(true))).unwrap();
            let plan: Vec<String> = stmt.query_map(params![uid], |row| row.get(3)).unwrap().collect::<SqliteResult<_>>().unwrap();
            assert!(plan.iter().any(|step| step.contains("USING INDEX")) && !plan.iter().any(|step| step.starts_with("SCAN books_order_questions")), "{plan:?}");
        }
    }
}
