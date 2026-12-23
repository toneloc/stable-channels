//! Closed channels, and channels that are being closed, until their money is back on-chain.

use super::{invalid_json, Result, WalletDb};
use crate::node::Outpoint;
use rusqlite::{params, Connection, Row};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SavedClose {
    pub user_channel_id: String,
    pub channel_id: String,
    /// Every output the close can spend: the channel's last funding and that of a splice that was not final.
    pub fundings: Vec<Outpoint>,
    /// The wallet's balance at the end.
    pub sats: u64,
    /// The user closed without the other side.
    pub alone: bool,
    /// Both sides signed the close, so its transaction pays the wallet directly.
    pub agreed: bool,
    pub asked_at: Option<i64>,
    /// When the node dropped the channel.
    pub closed_at: Option<i64>,
    pub reason: Option<String>,
    /// The funding that the closing transaction spends.
    pub spent: Option<Outpoint>,
    pub txid: Option<String>,
    pub height: Option<u32>,
    /// The wallet's own closing transaction and the one that raises its fee, in hex.
    pub own_txid: Option<String>,
    /// What it spends.
    pub own_funding: Option<Outpoint>,
    pub own_hex: Option<String>,
    pub bump_hex: Option<String>,
    pub tried_at: Option<i64>,
    pub sent_at: Option<i64>,
    pub own_seen_at: Option<i64>,
    /// Transactions of the node that bring the money to the on-chain wallet.
    pub sweeps: Vec<String>,
    /// When the node last listed the money; from then on `sats` is exact.
    pub seen_at: Option<i64>,
    pub done: bool,
}

const SELECT: &str = "SELECT user_channel_id, channel_id, fundings, sats, alone, agreed, asked_at, closed_at, reason, spent, txid, height, own_txid, own_hex, bump_hex, tried_at, sent_at, own_seen_at, sweeps, seen_at, done, own_funding FROM closes";

fn read(row: &Row) -> rusqlite::Result<SavedClose> {
    let fundings: String = row.get(2)?;
    let outpoint = |column: usize| {
        let text: Option<String> = row.get(column)?;
        text.map(|text| serde_json::from_str(&text))
            .transpose()
            .map_err(|error| invalid_json(column, error))
    };
    let sweeps: String = row.get(18)?;
    Ok(SavedClose {
        user_channel_id: row.get(0)?,
        channel_id: row.get(1)?,
        fundings: serde_json::from_str(&fundings).map_err(|error| invalid_json(2, error))?,
        sats: row.get(3)?,
        alone: row.get(4)?,
        agreed: row.get(5)?,
        asked_at: row.get(6)?,
        closed_at: row.get(7)?,
        reason: row.get(8)?,
        spent: outpoint(9)?,
        txid: row.get(10)?,
        height: row.get(11)?,
        own_txid: row.get(12)?,
        own_hex: row.get(13)?,
        bump_hex: row.get(14)?,
        tried_at: row.get(15)?,
        sent_at: row.get(16)?,
        own_seen_at: row.get(17)?,
        sweeps: serde_json::from_str(&sweeps).map_err(|error| invalid_json(18, error))?,
        seen_at: row.get(19)?,
        done: row.get(20)?,
        own_funding: outpoint(21)?,
    })
}

impl SavedClose {
    /// The id of its row in the history.
    pub fn payment_id(&self) -> String {
        format!("close-{}", self.user_channel_id)
    }
}

pub fn save(conn: &Connection, close: &SavedClose) -> Result<()> {
    let text = |outpoint: &Outpoint| serde_json::json!(outpoint).to_string();
    conn.execute(
        "INSERT OR REPLACE INTO closes (user_channel_id, channel_id, fundings, sats, alone, agreed, asked_at, closed_at, reason, spent, txid, height, own_txid, own_hex, bump_hex, tried_at, sent_at, own_seen_at, sweeps, seen_at, done, own_funding)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22)",
        params![close.user_channel_id, close.channel_id, serde_json::json!(close.fundings).to_string(), close.sats, close.alone, close.agreed, close.asked_at, close.closed_at, close.reason, close.spent.as_ref().map(text), close.txid, close.height, close.own_txid, close.own_hex, close.bump_hex, close.tried_at, close.sent_at, close.own_seen_at, serde_json::json!(close.sweeps).to_string(), close.seen_at, close.done, close.own_funding.as_ref().map(text)],
    )?;
    Ok(())
}

/// For a close that the node never started.
pub fn remove(conn: &Connection, user_channel_id: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM closes WHERE user_channel_id = ?1",
        [user_channel_id],
    )?;
    Ok(())
}

impl WalletDb {
    /// Closes whose money is not back yet, the newest first.
    pub fn open_closes(&self) -> Result<Vec<SavedClose>> {
        self.closes("done = 0")
    }

    pub fn close_of(&self, user_channel_id: &str) -> Result<Option<SavedClose>> {
        let all = self.closes("1")?.into_iter();
        Ok(all
            .into_iter()
            .find(|close| close.user_channel_id == user_channel_id))
    }

    fn closes(&self, which: &str) -> Result<Vec<SavedClose>> {
        self.read(|conn| {
            let sql = format!(
                "{SELECT} WHERE {which} ORDER BY COALESCE(closed_at, asked_at) DESC, rowid DESC"
            );
            let mut statement = conn.prepare(&sql)?;
            let rows = statement.query_map([], read)?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }
}
