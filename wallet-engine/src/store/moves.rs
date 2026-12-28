//! Splices: moves between the chain and the channel, saved before the node is asked.

use super::{Result, WalletDb};
use crate::node::Outpoint;
use rusqlite::{params, Connection, Row};

#[derive(Clone, Debug, PartialEq)]
pub struct Move {
    pub id: i64,
    pub user_channel_id: String,
    /// in, out, or lsp for a splice of the other side.
    pub kind: String,
    /// What moves; 0 when it is not known.
    pub sats: u64,
    /// asked, pending (signed, not final), done, failed, timed_out (no answer, but one may still come).
    pub status: String,
    /// The channel's funding when it started. The move is final when the channel has another one.
    pub funding_before: String,
    pub receiver_before: u64,
    /// Both sides of the channel together.
    pub value_before: u64,
    pub funding: Option<Outpoint>,
    pub created_at: i64,
}

const SELECT: &str = "SELECT id, user_channel_id, kind, sats, status, funding_before, receiver_before, value_before, txid, vout, created_at FROM moves";

fn read(row: &Row) -> rusqlite::Result<Move> {
    let txid: Option<String> = row.get(8)?;
    let vout: Option<u32> = row.get(9)?;
    Ok(Move {
        id: row.get(0)?,
        user_channel_id: row.get(1)?,
        kind: row.get(2)?,
        sats: row.get(3)?,
        status: row.get(4)?,
        funding_before: row.get(5)?,
        receiver_before: row.get(6)?,
        value_before: row.get(7)?,
        funding: txid.zip(vout).map(|(txid, vout)| Outpoint { txid, vout }),
        created_at: row.get(10)?,
    })
}

impl Move {
    pub fn is_mine(&self) -> bool {
        self.kind != "lsp"
    }

    pub fn is_open(&self) -> bool {
        matches!(self.status.as_str(), "asked" | "pending")
    }

    /// The id of its row in the history.
    pub fn payment_id(&self) -> String {
        format!("move-{}", self.id)
    }
}

/// Returns the new move's id; the given one is ignored.
pub fn insert(conn: &Connection, new: &Move) -> Result<i64> {
    conn.execute(
        "INSERT INTO moves (user_channel_id, kind, sats, status, funding_before, receiver_before, value_before, txid, vout, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![new.user_channel_id, new.kind, new.sats, new.status, new.funding_before, new.receiver_before, new.value_before, new.funding.as_ref().map(|funding| &funding.txid), new.funding.as_ref().map(|funding| funding.vout), new.created_at],
    )?;
    Ok(conn.last_insert_rowid())
}

/// For a move that the node never started.
pub fn remove(conn: &Connection, id: i64) -> Result<()> {
    conn.execute("DELETE FROM moves WHERE id = ?1", [id])?;
    Ok(())
}

pub fn set_status(conn: &Connection, id: i64, status: &str) -> Result<()> {
    conn.execute(
        "UPDATE moves SET status = ?2 WHERE id = ?1",
        params![id, status],
    )?;
    Ok(())
}

pub fn set_funding(conn: &Connection, id: i64, funding: &Outpoint, status: &str) -> Result<()> {
    conn.execute(
        "UPDATE moves SET txid = ?2, vout = ?3, status = ?4 WHERE id = ?1",
        params![id, funding.txid, funding.vout, status],
    )?;
    Ok(())
}

/// Another splice became final first, so this one now starts from the new funding.
pub fn start_from(
    conn: &Connection,
    id: i64,
    funding: &Outpoint,
    receiver_sats: u64,
    value_sats: u64,
) -> Result<()> {
    conn.execute(
        "UPDATE moves SET funding_before = ?2, receiver_before = ?3, value_before = ?4 WHERE id = ?1",
        params![id, funding.to_string(), receiver_sats, value_sats],
    )?;
    Ok(())
}

/// The transaction was the LSP's, so the node starts this move only now.
pub fn ask_again(conn: &Connection, id: i64, now: i64) -> Result<()> {
    conn.execute(
        "UPDATE moves SET txid = NULL, vout = NULL, status = 'asked', created_at = ?2 WHERE id = ?1",
        params![id, now],
    )?;
    Ok(())
}

impl WalletDb {
    /// The newest moves of a channel first; without a channel those of all.
    pub fn moves(&self, user_channel_id: Option<&str>) -> Result<Vec<Move>> {
        self.read(|conn| {
            let sql =
                format!("{SELECT} WHERE user_channel_id = COALESCE(?1, user_channel_id) ORDER BY id DESC LIMIT 100");
            let mut statement = conn.prepare(&sql)?;
            let rows = statement.query_map([user_channel_id], read)?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    pub fn open_moves(&self) -> Result<Vec<Move>> {
        self.read(|conn| {
            let sql = format!("{SELECT} WHERE status IN ('asked', 'pending') ORDER BY id");
            let mut statement = conn.prepare(&sql)?;
            let rows = statement.query_map([], read)?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }
}
