//! Channels whose data the node does not have, until their money is back on-chain.

use super::{invalid_json, Result, WalletDb};
use crate::node::Outpoint;
use rusqlite::{params, Connection, Row};

#[derive(Clone, Debug, PartialEq)]
pub struct LostChannel {
    pub funding: Outpoint,
    pub channel_id: Option<String>,
    /// searching (for what spent the funding), found (the wallet's output is known), swept, done.
    pub status: String,
    pub close_txid: Option<String>,
    pub vout: Option<u32>,
    pub sats: u64,
    pub key_index: Option<u16>,
    /// Kept, so that trying again does not use up addresses.
    pub address: Option<String>,
    pub sweep_txid: Option<String>,
    pub sweep_hex: Option<String>,
    pub attempts: u32,
    pub next_at: i64,
    pub created_at: i64,
}

const SELECT: &str = "SELECT funding, channel_id, status, close_txid, vout, sats, key_index, address, sweep_txid, sweep_hex, attempts, next_at, created_at FROM lost";

fn read(row: &Row) -> rusqlite::Result<LostChannel> {
    let funding: String = row.get(0)?;
    Ok(LostChannel {
        funding: serde_json::from_str(&funding).map_err(|error| invalid_json(0, error))?,
        channel_id: row.get(1)?,
        status: row.get(2)?,
        close_txid: row.get(3)?,
        vout: row.get(4)?,
        sats: row.get(5)?,
        key_index: row.get(6)?,
        address: row.get(7)?,
        sweep_txid: row.get(8)?,
        sweep_hex: row.get(9)?,
        attempts: row.get(10)?,
        next_at: row.get(11)?,
        created_at: row.get(12)?,
    })
}

impl LostChannel {
    pub fn new(funding: Outpoint, channel_id: Option<String>, now: i64) -> Self {
        Self {
            funding,
            channel_id,
            status: "searching".to_string(),
            close_txid: None,
            vout: None,
            sats: 0,
            key_index: None,
            address: None,
            sweep_txid: None,
            sweep_hex: None,
            attempts: 0,
            next_at: now,
            created_at: now,
        }
    }

    /// The wallet's output of the closing transaction.
    pub fn output(&self) -> Option<Outpoint> {
        let (txid, vout) = self.close_txid.clone().zip(self.vout)?;
        Some(Outpoint { txid, vout })
    }
}

fn key(funding: &Outpoint) -> String {
    serde_json::json!(funding).to_string()
}

/// A channel that is already being looked for stays as it is.
pub fn insert(conn: &Connection, new: &LostChannel) -> Result<()> {
    conn.execute(
        "INSERT INTO lost (funding, channel_id, status, sats, attempts, next_at, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) ON CONFLICT DO NOTHING",
        params![key(&new.funding), new.channel_id, new.status, new.sats, new.attempts, new.next_at, new.created_at],
    )?;
    Ok(())
}

/// Saves everything that can change.
pub fn update(conn: &Connection, lost: &LostChannel) -> Result<()> {
    conn.execute(
        "UPDATE lost SET channel_id = ?2, status = ?3, close_txid = ?4, vout = ?5, sats = ?6, key_index = ?7, address = ?8, sweep_txid = ?9, sweep_hex = ?10, attempts = ?11, next_at = ?12 WHERE funding = ?1",
        params![key(&lost.funding), lost.channel_id, lost.status, lost.close_txid, lost.vout, lost.sats, lost.key_index, lost.address, lost.sweep_txid, lost.sweep_hex, lost.attempts, lost.next_at],
    )?;
    Ok(())
}

/// Whether a channel with this id was ever lost.
pub fn has_channel(conn: &Connection, channel_id: &str) -> Result<bool> {
    let sql = "SELECT EXISTS (SELECT 1 FROM lost WHERE channel_id = ?1 OR json_extract(funding, '$.txid') || ':' || json_extract(funding, '$.vout') = ?1)";
    Ok(conn.query_row(sql, [channel_id], |row| row.get(0))?)
}

impl WalletDb {
    pub fn lost_channels(&self) -> Result<Vec<LostChannel>> {
        self.read(|conn| {
            let sql = format!("{SELECT} WHERE status <> 'done' ORDER BY created_at, rowid");
            let mut statement = conn.prepare(&sql)?;
            let rows = statement.query_map([], read)?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }
}
