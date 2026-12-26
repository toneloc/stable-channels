//! Work that outlives an event: stability payments both ways and the LSP's messages.

use super::{Books, Result, WalletDb};
use rusqlite::{params, Connection, OptionalExtension};

#[derive(Clone, Debug, PartialEq)]
pub struct StabilityOut {
    pub payment_id: String,
    pub settlement_id: String,
    pub user_channel_id: String,
    pub sats: u64,
    pub price: f64,
    /// planned or sent (unanswered), succeeded, failed, never_left.
    pub status: String,
    pub created_at: i64,
}

const SELECT: &str =
    "SELECT payment_id, settlement_id, user_channel_id, sats, price, status, created_at FROM stability_out";

fn read(row: &rusqlite::Row) -> rusqlite::Result<StabilityOut> {
    Ok(StabilityOut {
        payment_id: row.get(0)?,
        settlement_id: row.get(1)?,
        user_channel_id: row.get(2)?,
        sats: row.get(3)?,
        price: row.get(4)?,
        status: row.get(5)?,
        created_at: row.get(6)?,
    })
}

pub fn plan_out(conn: &Connection, out: &StabilityOut) -> Result<()> {
    conn.execute(
        "INSERT INTO stability_out (payment_id, settlement_id, user_channel_id, sats, price, status, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![out.payment_id, out.settlement_id, out.user_channel_id, out.sats, out.price, out.status, out.created_at],
    )?;
    Ok(())
}

pub fn set_out_status(conn: &Connection, payment_id: &str, status: &str) -> Result<()> {
    conn.execute(
        "UPDATE stability_out SET status = ?2 WHERE payment_id = ?1",
        [payment_id, status],
    )?;
    Ok(())
}

pub fn out_by_id(conn: &Connection, payment_id: &str) -> Result<Option<StabilityOut>> {
    Ok(conn
        .query_row(
            &format!("{SELECT} WHERE payment_id = ?1"),
            [payment_id],
            read,
        )
        .optional()?)
}

impl WalletDb {
    /// The stability payment whose result is still open. There is never more than one.
    pub fn unanswered_out(&self) -> Result<Option<StabilityOut>> {
        let sql = format!("{SELECT} WHERE status IN ('planned', 'sent') LIMIT 1");
        self.read(|conn| Ok(conn.query_row(&sql, [], read).optional()?))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct StabilityIn {
    pub settlement_id: String,
    pub payment_id: String,
    pub user_channel_id: String,
    pub sats: u64,
}

/// False when the settlement was saved before.
pub fn save_in(conn: &Connection, credit: &StabilityIn, now: i64) -> Result<bool> {
    let added = conn.execute(
        "INSERT INTO stability_in (settlement_id, payment_id, user_channel_id, sats, received_at) VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT DO NOTHING",
        params![credit.settlement_id, credit.payment_id, credit.user_channel_id, credit.sats, now],
    )?;
    Ok(added == 1)
}

/// The payment that brought this settlement.
pub fn in_payment(conn: &Connection, settlement_id: &str) -> Result<Option<String>> {
    let sql = "SELECT payment_id FROM stability_in WHERE settlement_id = ?1";
    Ok(conn
        .query_row(sql, [settlement_id], |row| row.get(0))
        .optional()?)
}

pub fn credit_done(conn: &Connection, settlement_id: &str, now: i64) -> Result<()> {
    conn.execute(
        "UPDATE stability_in SET credited_at = ?2 WHERE settlement_id = ?1",
        params![settlement_id, now],
    )?;
    Ok(())
}

/// A signed LSP message that is not applied yet. Its signature was checked before it was saved.
#[derive(Clone, Debug, PartialEq)]
pub struct InboxRow {
    pub id: i64,
    pub user_channel_id: String,
    pub payload: String,
    pub received_at: i64,
}

pub fn save_message(
    conn: &Connection,
    payment_id: &str,
    user_channel_id: &str,
    payload: &str,
    now: i64,
) -> Result<()> {
    conn.execute(
        "INSERT INTO control_inbox (payment_id, user_channel_id, payload, received_at) VALUES (?1, ?2, ?3, ?4) ON CONFLICT (payment_id) DO NOTHING",
        params![payment_id, user_channel_id, payload, now],
    )?;
    Ok(())
}

pub fn message_done(conn: &Connection, id: i64, outcome: &str, now: i64) -> Result<()> {
    conn.execute(
        "UPDATE control_inbox SET done_at = ?2, outcome = ?3 WHERE id = ?1",
        params![id, now, outcome],
    )?;
    Ok(())
}

/// How long the LSP may take to confirm its books after a send that had no price here.
const LSP_BOOKS_WAIT_SECS: i64 = 3600;

pub fn start_waiting(conn: &Connection, payment_id: &str, books: &Books, now: i64) -> Result<()> {
    conn.execute(
        "INSERT INTO lsp_books_waits (id, user_channel_id, sync_version, created_at) VALUES (?1, ?2, ?3, ?4) ON CONFLICT (id) DO NOTHING",
        params![payment_id, books.user_channel_id, books.sync_version, now],
    )?;
    Ok(())
}

/// Whether the LSP's books are unknown because a send still waits for its confirmation.
pub fn is_waiting(conn: &Connection, user_channel_id: &str, now: i64) -> Result<bool> {
    let sql = "SELECT EXISTS (SELECT 1 FROM lsp_books_waits WHERE user_channel_id = ?1 AND created_at > ?2)";
    Ok(conn.query_row(
        sql,
        params![user_channel_id, now - LSP_BOOKS_WAIT_SECS],
        |row| row.get(0),
    )?)
}

/// A newer sync version is the LSP's confirmation.
pub fn stop_waiting(conn: &Connection, user_channel_id: &str, sync_version: u64) -> Result<()> {
    let sql = "DELETE FROM lsp_books_waits WHERE user_channel_id = ?1 AND sync_version < ?2";
    conn.execute(sql, params![user_channel_id, sync_version])?;
    Ok(())
}

impl WalletDb {
    pub fn waiting_credits(&self) -> Result<Vec<StabilityIn>> {
        self.read(|conn| {
            let mut statement = conn.prepare(
                "SELECT settlement_id, payment_id, user_channel_id, sats FROM stability_in WHERE credited_at IS NULL ORDER BY received_at, rowid",
            )?;
            let rows = statement.query_map([], |row| {
                Ok(StabilityIn {
                    settlement_id: row.get(0)?,
                    payment_id: row.get(1)?,
                    user_channel_id: row.get(2)?,
                    sats: row.get(3)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    pub fn waiting_messages(&self) -> Result<Vec<InboxRow>> {
        self.read(|conn| {
            let mut statement = conn.prepare(
                "SELECT id, user_channel_id, payload, received_at FROM control_inbox WHERE done_at IS NULL ORDER BY id",
            )?;
            let rows = statement.query_map([], |row| {
                Ok(InboxRow {
                    id: row.get(0)?,
                    user_channel_id: row.get(1)?,
                    payload: row.get(2)?,
                    received_at: row.get(3)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// How many saved messages and credits still wait to be applied.
    pub fn saved_work(&self) -> Result<usize> {
        Ok(self.waiting_credits()?.len() + self.waiting_messages()?.len())
    }
}
