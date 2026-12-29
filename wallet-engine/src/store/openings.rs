//! Accounts opened with on-chain money, saved before the node is asked.

use super::{invalid_json, Result, WalletDb};
use crate::node::Outpoint;
use rusqlite::{params, Connection, Row};

#[derive(Clone, Debug, PartialEq)]
pub struct SavedOpening {
    pub id: i64,
    /// The whole on-chain balance it uses, the network fee included.
    pub sats: u64,
    /// asked, funded (its transaction exists), done, failed, cancelled.
    pub status: String,
    pub user_channel_id: Option<String>,
    pub channel_id: Option<String>,
    /// The output that holds the account's money.
    pub funding: Option<Outpoint>,
    pub cancel_asked: bool,
    pub created_at: i64,
    pub funded_at: Option<i64>,
}

const SELECT: &str = "SELECT id, sats, status, user_channel_id, channel_id, funding, cancel_asked, created_at, funded_at FROM openings";

fn read(row: &Row) -> rusqlite::Result<SavedOpening> {
    let funding: Option<String> = row.get(5)?;
    Ok(SavedOpening {
        id: row.get(0)?,
        sats: row.get(1)?,
        status: row.get(2)?,
        user_channel_id: row.get(3)?,
        channel_id: row.get(4)?,
        funding: funding
            .map(|text| serde_json::from_str(&text))
            .transpose()
            .map_err(|error| invalid_json(5, error))?,
        cancel_asked: row.get(6)?,
        created_at: row.get(7)?,
        funded_at: row.get(8)?,
    })
}

impl SavedOpening {
    /// The id of its row in the history.
    pub fn payment_id(&self) -> String {
        format!("opening-{}", self.id)
    }

    pub fn txid(&self) -> Option<&str> {
        self.funding.as_ref().map(|funding| funding.txid.as_str())
    }
}

pub fn insert(conn: &Connection, sats: u64, now: i64) -> Result<i64> {
    conn.execute(
        "INSERT INTO openings (sats, status, created_at) VALUES (?1, 'asked', ?2)",
        params![sats, now],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Saves everything that can change.
pub fn update(conn: &Connection, opening: &SavedOpening) -> Result<()> {
    let funding = opening.funding.as_ref();
    let funding = funding.map(|funding| serde_json::json!(funding).to_string());
    conn.execute(
        "UPDATE openings SET status = ?2, user_channel_id = ?3, channel_id = ?4, funding = ?5, cancel_asked = ?6, funded_at = ?7 WHERE id = ?1",
        params![opening.id, opening.status, opening.user_channel_id, opening.channel_id, funding, opening.cancel_asked, opening.funded_at],
    )?;
    Ok(())
}

impl WalletDb {
    /// The opening that has not ended yet.
    pub fn open_opening(&self) -> Result<Option<SavedOpening>> {
        let open = self.openings("status IN ('asked', 'funded')")?;
        Ok(open.into_iter().next())
    }

    /// Openings without an account whose transaction exists, so it can still get a block.
    pub fn ended_openings(&self) -> Result<Vec<SavedOpening>> {
        self.openings("status IN ('cancelled', 'failed') AND funding IS NOT NULL")
    }

    fn openings(&self, which: &str) -> Result<Vec<SavedOpening>> {
        self.read(|conn| {
            let sql = format!("{SELECT} WHERE {which} ORDER BY id DESC");
            let mut statement = conn.prepare(&sql)?;
            let rows = statement.query_map([], read)?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }
}
