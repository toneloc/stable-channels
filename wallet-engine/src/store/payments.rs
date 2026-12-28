//! Rows of the History screen, trades aside.

use super::{Result, WalletDb};
use rusqlite::{params, Connection, OptionalExtension, Row};

#[derive(Clone, Debug, PartialEq)]
pub struct Payment {
    pub payment_id: String,
    /// lightning, offer, stability, onchain, move_in, move_out or close.
    pub kind: String,
    /// sent, received or moved.
    pub direction: String,
    /// pending, completed or failed.
    pub status: String,
    pub amount_msat: u64,
    pub fee_msat: u64,
    /// BTC/USD at the time, when it was known.
    pub price: Option<f64>,
    /// How far the USD side fell for this payment.
    pub usd_deducted: Option<f64>,
    pub destination: Option<String>,
    pub txid: Option<String>,
    /// The block `txid` is in, once confirmed.
    pub height: Option<u32>,
    pub created_at: i64,
}

const SELECT: &str = "SELECT payment_id, kind, direction, status, amount_msat, fee_msat, price, usd_deducted, destination, txid, height, created_at FROM payments";

fn read(row: &Row) -> rusqlite::Result<Payment> {
    Ok(Payment {
        payment_id: row.get(0)?,
        kind: row.get(1)?,
        direction: row.get(2)?,
        status: row.get(3)?,
        amount_msat: row.get(4)?,
        fee_msat: row.get(5)?,
        price: row.get(6)?,
        usd_deducted: row.get(7)?,
        destination: row.get(8)?,
        txid: row.get(9)?,
        height: row.get(10)?,
        created_at: row.get(11)?,
    })
}

/// A payment that is already there stays as it is; false says so.
pub fn insert(conn: &Connection, payment: &Payment) -> Result<bool> {
    let added = conn.execute(
        "INSERT INTO payments (payment_id, kind, direction, status, amount_msat, fee_msat, price, usd_deducted, destination, txid, height, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12) ON CONFLICT (payment_id) DO NOTHING",
        params![payment.payment_id, payment.kind, payment.direction, payment.status, payment.amount_msat, payment.fee_msat, payment.price, payment.usd_deducted, payment.destination, payment.txid, payment.height, payment.created_at],
    )?;
    Ok(added == 1)
}

/// Saves a payment that is about to be sent. One that failed before may be sent again; false means it may not.
pub fn save_send(conn: &Connection, payment: &Payment) -> Result<bool> {
    if insert(conn, payment)? {
        return Ok(true);
    }
    let renewed = conn.execute(
        "UPDATE payments SET status = 'pending', amount_msat = ?2, price = ?3, created_at = ?4 WHERE payment_id = ?1 AND direction = 'sent' AND status = 'failed'",
        params![payment.payment_id, payment.amount_msat, payment.price, payment.created_at],
    )?;
    Ok(renewed == 1)
}

/// Marks a sent payment as completed, adding its row if it is missing.
pub fn complete(conn: &Connection, payment: &Payment) -> Result<()> {
    if !insert(conn, payment)? {
        conn.execute(
            "UPDATE payments SET status = 'completed', fee_msat = ?2 WHERE payment_id = ?1",
            params![payment.payment_id, payment.fee_msat],
        )?;
    }
    Ok(())
}

/// So many confirmations make an on-chain payment final for the wallet.
const FINAL_DEPTH: u32 = 3;

/// How many confirmations a transaction in this block has when `tip` is the newest one.
pub fn depth(height: Option<u32>, tip: u32) -> u32 {
    height.map_or(0, |height| (tip + 1).saturating_sub(height))
}

/// Whether a transaction in this block is final when `tip` is the newest one.
pub fn status_at(height: Option<u32>, tip: u32) -> &'static str {
    if depth(height, tip) >= FINAL_DEPTH {
        "completed"
    } else {
        "pending"
    }
}

/// Without a height it waits again: a block can be undone.
pub fn set_height(
    conn: &Connection,
    payment_id: &str,
    height: Option<u32>,
    status: &str,
) -> Result<()> {
    conn.execute(
        "UPDATE payments SET height = ?2, status = ?3 WHERE payment_id = ?1",
        params![payment_id, height, status],
    )?;
    Ok(())
}

/// The node knows the exact amount and fee of a transaction only after it saw it on the chain.
pub fn set_amounts(conn: &Connection, payment_id: &str, sats: u64, fee_sats: u64) -> Result<()> {
    conn.execute(
        "UPDATE payments SET amount_msat = ?2, fee_msat = ?3 WHERE payment_id = ?1",
        params![payment_id, sats * 1000, fee_sats * 1000],
    )?;
    Ok(())
}

pub fn by_txid(conn: &Connection, txid: &str) -> Result<Option<Payment>> {
    let sql = format!("{SELECT} WHERE txid = ?1 ORDER BY id LIMIT 1");
    Ok(conn.query_row(&sql, [txid], read).optional()?)
}

/// For a payment that the node never started.
pub fn remove(conn: &Connection, payment_id: &str) -> Result<()> {
    conn.execute("DELETE FROM payments WHERE payment_id = ?1", [payment_id])?;
    Ok(())
}

pub fn set_tx(conn: &Connection, payment_id: &str, txid: Option<&str>, status: &str) -> Result<()> {
    conn.execute(
        "UPDATE payments SET txid = COALESCE(?2, txid), status = ?3 WHERE payment_id = ?1",
        params![payment_id, txid, status],
    )?;
    Ok(())
}

/// For a move that turned out not to be in its transaction.
pub fn clear_tx(conn: &Connection, payment_id: &str) -> Result<()> {
    conn.execute(
        "UPDATE payments SET txid = NULL, height = NULL WHERE payment_id = ?1",
        [payment_id],
    )?;
    Ok(())
}

/// Keeps a transaction that belongs to a move or a close from getting a row of its own.
pub fn hide_tx(conn: &Connection, txid: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM payments WHERE txid = ?1 AND kind = 'onchain'",
        [txid],
    )?;
    conn.execute(
        "INSERT INTO hidden_txs (txid) VALUES (?1) ON CONFLICT DO NOTHING",
        [txid],
    )?;
    Ok(())
}

pub fn is_hidden(conn: &Connection, txid: &str) -> Result<bool> {
    let sql = "SELECT EXISTS (SELECT 1 FROM hidden_txs WHERE txid = ?1)";
    Ok(conn.query_row(sql, [txid], |row| row.get(0))?)
}

pub fn set_status(conn: &Connection, payment_id: &str, status: &str) -> Result<()> {
    conn.execute(
        "UPDATE payments SET status = ?2 WHERE payment_id = ?1",
        [payment_id, status],
    )?;
    Ok(())
}

pub fn add_usd_deducted(conn: &Connection, payment_id: &str, usd: f64) -> Result<()> {
    conn.execute(
        "UPDATE payments SET usd_deducted = COALESCE(usd_deducted, 0) + ?2 WHERE payment_id = ?1",
        params![payment_id, usd],
    )?;
    Ok(())
}

impl WalletDb {
    /// The newest payments first.
    pub fn payments(&self, limit: usize) -> Result<Vec<Payment>> {
        self.read(|conn| {
            let mut statement = conn.prepare(&format!(
                "{SELECT} ORDER BY created_at DESC, id DESC LIMIT ?1"
            ))?;
            let rows = statement.query_map([limit as i64], read)?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    pub fn payment_by_id(&self, payment_id: &str) -> Result<Option<Payment>> {
        let sql = format!("{SELECT} WHERE payment_id = ?1");
        self.read(|conn| Ok(conn.query_row(&sql, [payment_id], read).optional()?))
    }

    /// Lightning payments whose result is still open.
    pub fn pending_sends(&self) -> Result<Vec<Payment>> {
        self.read(|conn| {
            let mut statement = conn.prepare(&format!(
                "{SELECT} WHERE status = 'pending' AND direction = 'sent' AND kind IN ('lightning', 'offer') ORDER BY id"
            ))?;
            let rows = statement.query_map([], read)?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Payments whose transaction is not final yet, and finished moves whose block is not known yet.
    pub fn unconfirmed(&self) -> Result<Vec<Payment>> {
        self.read(|conn| {
            let mut statement = conn.prepare(&format!(
                "{SELECT} WHERE txid IS NOT NULL AND (status = 'pending' OR status = 'completed' AND kind = 'move_in' AND height IS NULL) ORDER BY id"
            ))?;
            let rows = statement.query_map([], read)?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// The newest move into the channel, or opening of one, that has a transaction.
    pub fn last_moved_in(&self) -> Result<Option<Payment>> {
        let sql = format!("{SELECT} WHERE kind = 'move_in' AND txid IS NOT NULL AND status <> 'failed' ORDER BY id DESC LIMIT 1");
        self.read(|conn| Ok(conn.query_row(&sql, [], read).optional()?))
    }

    /// The id of the newest payment out of the channel that arrived.
    pub fn last_sent(&self) -> Result<Option<String>> {
        let sql = "SELECT payment_id FROM payments WHERE status = 'completed' AND direction = 'sent' AND kind IN ('lightning', 'offer', 'move_out') ORDER BY created_at DESC, id DESC LIMIT 1";
        self.read(|conn| Ok(conn.query_row(sql, [], |row| row.get(0)).optional()?))
    }
}
