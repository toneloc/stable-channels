//! Trades and where each one stands.

use super::{Result, WalletDb};
use rusqlite::{params, Connection, OptionalExtension, Row};
use stable_channels::trade::TradeRejectionReason;

#[derive(Clone, Debug, PartialEq)]
pub struct Trade {
    pub trade_id: String,
    pub fee_payment_id: String,
    pub request_hash: String,
    pub user_channel_id: String,
    /// buy (USD to BTC) or sell (BTC to USD).
    pub side: String,
    pub amount_usd: f64,
    pub amount_btc: f64,
    pub fee_usd: f64,
    pub fee_msat: u64,
    pub price: f64,
    pub old_expected_usd: f64,
    pub new_expected_usd: f64,
    pub old_backing_sats: u64,
    pub new_backing_sats: u64,
    /// Open: prepared, sent, fee_paid, uncertain. Done: accepted, rejected, send_failed, never_sent, unanswered.
    pub status: String,
    /// The LSP's reason code, or what the node said about the fee payment.
    pub reason: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// The fee payment did not arrive, so there is no trade.
pub(crate) const FEE_NOT_SENT: &str = "The trade could not be sent. No fee was paid.";
const NOT_PROCESSED: &str = "The provider could not process the trade.";
const NEVER_ANSWERED: &str = "The provider never answered this order.";

/// How a trade ended, or that it is still open. The texts are shown as they are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TradeOutcome {
    Waiting,
    /// The answer takes longer than it should. The trade may still be accepted.
    Delayed,
    Done,
    /// The LSP said no.
    Refused(&'static str),
    /// The LSP never decided.
    Failed(&'static str),
}

impl Trade {
    pub fn outcome(&self) -> TradeOutcome {
        outcome_of(&self.status, self.reason.as_deref())
    }
}

fn outcome_of(status: &str, reason: Option<&str>) -> TradeOutcome {
    match status {
        "prepared" | "sent" | "fee_paid" => TradeOutcome::Waiting,
        "accepted" => TradeOutcome::Done,
        "rejected" => TradeOutcome::Refused(
            reason
                .and_then(TradeRejectionReason::from_code)
                .map_or(NOT_PROCESSED, TradeRejectionReason::user_message),
        ),
        "send_failed" | "never_sent" => TradeOutcome::Failed(FEE_NOT_SENT),
        "unanswered" => TradeOutcome::Failed(NEVER_ANSWERED),
        _ => TradeOutcome::Delayed,
    }
}

const SELECT: &str = "SELECT trade_id, fee_payment_id, request_hash, user_channel_id, side, amount_usd, amount_btc, fee_usd, fee_msat, price, old_expected_usd, new_expected_usd, old_backing_sats, new_backing_sats, status, reason, created_at, updated_at FROM trades";

fn read(row: &Row) -> rusqlite::Result<Trade> {
    Ok(Trade {
        trade_id: row.get(0)?,
        fee_payment_id: row.get(1)?,
        request_hash: row.get(2)?,
        user_channel_id: row.get(3)?,
        side: row.get(4)?,
        amount_usd: row.get(5)?,
        amount_btc: row.get(6)?,
        fee_usd: row.get(7)?,
        fee_msat: row.get(8)?,
        price: row.get(9)?,
        old_expected_usd: row.get(10)?,
        new_expected_usd: row.get(11)?,
        old_backing_sats: row.get(12)?,
        new_backing_sats: row.get(13)?,
        status: row.get(14)?,
        reason: row.get(15)?,
        created_at: row.get(16)?,
        updated_at: row.get(17)?,
    })
}

pub fn insert(conn: &Connection, trade: &Trade) -> Result<()> {
    conn.execute(
        "INSERT INTO trades (trade_id, fee_payment_id, request_hash, user_channel_id, side, amount_usd, amount_btc, fee_usd, fee_msat, price, old_expected_usd, new_expected_usd, old_backing_sats, new_backing_sats, status, reason, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
        params![trade.trade_id, trade.fee_payment_id, trade.request_hash, trade.user_channel_id, trade.side, trade.amount_usd, trade.amount_btc, trade.fee_usd, trade.fee_msat, trade.price, trade.old_expected_usd, trade.new_expected_usd, trade.old_backing_sats, trade.new_backing_sats, trade.status, trade.reason, trade.created_at, trade.updated_at],
    )?;
    Ok(())
}

pub fn set_status(
    conn: &Connection,
    trade_id: &str,
    status: &str,
    reason: Option<&str>,
    now: i64,
) -> Result<()> {
    conn.execute(
        "UPDATE trades SET status = ?2, reason = ?3, updated_at = ?4 WHERE trade_id = ?1",
        params![trade_id, status, reason, now],
    )?;
    Ok(())
}

/// The trade on this channel whose result is still open.
pub fn open_trade(conn: &Connection, user_channel_id: &str) -> Result<Option<Trade>> {
    let sql = format!("{SELECT} WHERE user_channel_id = ?1 AND status IN ('prepared', 'sent', 'fee_paid', 'uncertain') ORDER BY created_at DESC LIMIT 1");
    Ok(conn.query_row(&sql, [user_channel_id], read).optional()?)
}

impl WalletDb {
    /// The newest trades first.
    pub fn trades(&self, limit: usize) -> Result<Vec<Trade>> {
        self.read(|conn| {
            let mut statement = conn.prepare(&format!(
                "{SELECT} ORDER BY created_at DESC, rowid DESC LIMIT ?1"
            ))?;
            let rows = statement.query_map([limit as i64], read)?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    pub fn trade_by_id(&self, trade_id: &str) -> Result<Option<Trade>> {
        self.read(|conn| {
            Ok(conn
                .query_row(&format!("{SELECT} WHERE trade_id = ?1"), [trade_id], read)
                .optional()?)
        })
    }

    pub fn trade_by_fee_payment(&self, payment_id: &str) -> Result<Option<Trade>> {
        let sql = format!("{SELECT} WHERE fee_payment_id = ?1");
        self.read(|conn| Ok(conn.query_row(&sql, [payment_id], read).optional()?))
    }

    pub fn set_trade_status(
        &self,
        trade_id: &str,
        status: &str,
        reason: Option<&str>,
        now: i64,
    ) -> Result<()> {
        self.write(|tx| set_status(tx, trade_id, status, reason, now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_state_has_a_result_to_show() {
        use TradeOutcome::{Delayed, Done, Failed, Refused, Waiting};
        let outcome = |status: &str, reason: Option<&str>| outcome_of(status, reason);
        for status in ["prepared", "sent", "fee_paid"] {
            assert_eq!(outcome(status, None), Waiting, "{status}");
        }
        assert_eq!(outcome("uncertain", None), Delayed);
        assert_eq!(outcome("accepted", None), Done);
        let Refused(text) = outcome("rejected", Some("quote_deviation")) else {
            panic!("a refusal");
        };
        assert!(text.contains("market moved"), "{text}");
        assert_eq!(
            outcome("rejected", Some("something the peer wrote")),
            Refused(NOT_PROCESSED)
        );
        assert_eq!(outcome("rejected", None), Refused(NOT_PROCESSED));
        for status in ["send_failed", "never_sent"] {
            assert_eq!(outcome(status, None), Failed(FEE_NOT_SENT), "{status}");
        }
        assert_eq!(outcome("unanswered", None), Failed(NEVER_ANSWERED));
        assert_eq!(
            outcome("a later version's word", None),
            Delayed,
            "an unknown state promises nothing"
        );
    }
}
