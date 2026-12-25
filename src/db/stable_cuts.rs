//! Balance-check cuts, and cuts a payment or splice made in doubt, that an operator can review, read from the ledger rows that record them; no table of their own.

use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Result};
use serde_json::Value;

use crate::ledger::{self, LedgerEventDraft};

/// The ledger row a balance-check cut writes, as does a cut a payment or splice made while the node's figures were in doubt.
pub const STABLE_CUT_EVENT: &str = "BACKSTOP_STABLE_DEDUCTED";
/// The ledger row that closes one cut, whatever the choice.
pub const STABLE_CUT_REVIEWED_EVENT: &str = "STABLE_CUT_REVIEWED";

/// The doubt of a balance-check cut made while a splice-out waited to lock.
pub const SPLICE_NOT_LOCKED: &str = "splice_not_locked";

/// Cut rows this version wrote as reviewable, live rows only, that no review row names yet.
const OPEN_CUTS: &str = "SELECT e.id, e.occurred_at_ms, e.detail_json FROM ledger_events e
     WHERE e.event_type = 'BACKSTOP_STABLE_DEDUCTED' AND e.completeness = 'observed'
       AND json_extract(e.detail_json, '$.reviewable') = 1
       AND NOT EXISTS (SELECT 1 FROM ledger_events r WHERE r.dedup_key = 'lsp:stable-cut-reviewed:' || e.id)";

fn init(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_stable_cut_ledger_scan
            ON ledger_events(id) WHERE event_type = 'BACKSTOP_STABLE_DEDUCTED';",
    )
}

/// The key that lets one cut be reviewed once.
fn review_key(cut_id: i64) -> String {
    format!("lsp:stable-cut-reviewed:{cut_id}")
}

/// A balance-check cut no review has closed.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenStableCut {
    /// The ledger id of the cut's row, which a review names.
    pub id: i64,
    pub occurred_at_ms: i64,
    pub channel_id: String,
    pub user_channel_id: String,
    /// Backing before the cut less backing after it.
    pub sats_deducted: u64,
    pub usd_deducted: f64,
    /// The BTC price the cut was made at; 0 where the row stored none.
    pub btc_price: f64,
    /// The channel's target and backing as the cut left them.
    pub expected_usd_after: f64,
    pub backing_sats_after: u64,
    /// What made the cut, "forward" or "splice"; None for the balance check.
    pub source: Option<String>,
    /// Why the cut may be more than the user spent; None for a balance-check cut with nothing else to say.
    pub doubt: Option<String>,
    /// The channel's value when the cut was made, stored for one made beside a splice-out: the funding that splice-out replaces.
    pub channel_value_sats: Option<u64>,
}

/// A row whose figures cannot be read is no open cut, nor is one that took under one cent, whatever its mark.
fn cut_from_row(id: i64, occurred_at_ms: i64, json: &str) -> Option<OpenStableCut> {
    let detail: Value = serde_json::from_str(json).ok()?;
    let usd_deducted = detail.get("usd_deducted")?.as_f64().filter(|usd| crate::stable::at_least_one_cent(*usd))?;
    Some(OpenStableCut {
        id,
        occurred_at_ms,
        channel_id: detail.get("channel_id")?.as_str()?.to_owned(),
        user_channel_id: detail.get("user_channel_id")?.as_str()?.to_owned(),
        sats_deducted: detail.get("sats_deducted")?.as_u64()?,
        usd_deducted,
        btc_price: detail.get("btc_price").and_then(Value::as_f64).filter(|price| price.is_finite() && *price > 0.0).unwrap_or(0.0),
        expected_usd_after: detail.get("new_expected_usd")?.as_f64()?,
        backing_sats_after: detail.get("new_backing_sats")?.as_u64()?,
        source: detail.get("source").and_then(Value::as_str).map(str::to_owned),
        doubt: detail.get("doubt").and_then(Value::as_str).map(str::to_owned),
        channel_value_sats: detail.get("channel_value_sats").and_then(Value::as_u64),
    })
}

fn open_cut(conn: &Connection, cut_id: i64) -> Result<Option<OpenStableCut>> {
    let row: Option<(i64, i64, String)> = conn
        .query_row(&format!("{OPEN_CUTS} AND e.id = ?1"), params![cut_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .optional()?;
    Ok(row.and_then(|(id, occurred_at_ms, json)| cut_from_row(id, occurred_at_ms, &json)))
}

/// One review of one open cut, stored whole or not at all.
#[derive(Debug, Clone)]
pub struct StableCutReview<'a> {
    pub cut_id: i64,
    /// The key of the channel's row.
    pub user_channel_id: &'a str,
    /// The row's target, backing and native sats as the reviewer read them; a give-back applies only to a row still holding them.
    pub read: (f64, u64, u64),
    /// What a give-back leaves in their place; None when the cut stands.
    pub give_back: Option<(f64, u64, u64)>,
    /// The detail of the `STABLE_CUT_REVIEWED` row.
    pub detail: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StableCutReviewOutcome {
    /// Stored, under this ledger id.
    Reviewed(i64),
    /// No open cut has this id: unknown, not reviewable, or reviewed already.
    NotOpen,
    /// The channel's row is closed, missing, or no longer holds what the reviewer read.
    ChannelChanged,
}

impl super::Database {
    /// Every open cut, oldest first.
    pub fn open_stable_cuts(&self) -> Result<Vec<OpenStableCut>> {
        let conn = self.conn.lock().unwrap();
        init(&conn)?;
        let mut stmt = conn.prepare(&format!("{OPEN_CUTS} ORDER BY e.id"))?;
        let rows = stmt
            .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, String>(2)?)))?
            .collect::<Result<Vec<_>>>()?;
        Ok(rows.into_iter().filter_map(|(id, occurred_at_ms, json)| cut_from_row(id, occurred_at_ms, &json)).collect())
    }

    /// The open cut with this ledger id, if it is one.
    pub fn open_stable_cut(&self, cut_id: i64) -> Result<Option<OpenStableCut>> {
        open_cut(&self.conn.lock().unwrap(), cut_id)
    }

    /// The first accepted trade or operator edit after the cut under any of the channel's ids: its event type. An edit is known by its ledger row, a trade by that row or by the decision stored with its books.
    pub fn target_set_after_stable_cut(&self, cut_id: i64, channel_ids: &[&str]) -> Result<Option<String>> {
        if channel_ids.is_empty() {
            return Ok(None);
        }
        let conn = self.conn.lock().unwrap();
        // Read first, so a cut whose time cannot be read is an error and not a channel without trades.
        let cut_second: i64 = conn.query_row("SELECT occurred_at_ms / 1000 FROM ledger_events WHERE id = ?1", params![cut_id], |row| row.get(0))?;
        let marks = vec!["?"; channel_ids.len()].join(", ");
        let sql = format!(
            "SELECT e.event_type FROM ledger_event_refs r JOIN ledger_events e ON e.id = r.event_id
             WHERE r.value IN ({marks}) AND r.role IN ('user_channel_id', 'channel_id') AND r.event_id > ?
               AND e.event_type IN ('TRADE_ACCEPTED', 'STABLE_EDITED')
             ORDER BY r.event_id LIMIT 1"
        );
        let ids = || channel_ids.iter().map(|id| rusqlite::types::Value::from((*id).to_owned()));
        let recorded: Option<String> = conn.query_row(&sql, params_from_iter(ids().chain([rusqlite::types::Value::from(cut_id)])), |row| row.get(0)).optional()?;
        if recorded.is_some() {
            return Ok(recorded);
        }
        // A trade's ledger row is written after its save and may be missing; its decision is not, and one of the cut's second or later counts as after the cut unless the trade's own ledger row precedes it.
        let sql = format!(
            "SELECT 1 FROM trade_decisions d
             WHERE d.outcome = 'accepted' AND d.decided_at >= ? AND (d.user_channel_id IN ({marks}) OR d.channel_id IN ({marks}))
               AND NOT EXISTS (SELECT 1 FROM ledger_event_refs r JOIN ledger_events e ON e.id = r.event_id
                               WHERE r.role = 'trade_id' AND r.value = d.trade_id AND r.event_id < ? AND e.event_type = 'TRADE_ACCEPTED')
             LIMIT 1"
        );
        let values = [rusqlite::types::Value::from(cut_second)].into_iter().chain(ids()).chain(ids()).chain([rusqlite::types::Value::from(cut_id)]);
        let decided: Option<i64> = conn.query_row(&sql, params_from_iter(values), |row| row.get(0)).optional()?;
        Ok(decided.map(|_| "TRADE_ACCEPTED".to_owned()))
    }

    /// Sats of the channel's top-ups an operator released as not arrived, which a late claim would still add to its backing.
    pub fn released_top_up_sats(&self, channel_ids: &[&str]) -> Result<u64> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT user_channel_id, top_up_sats - COALESCE(top_up_offset_sats, 0) FROM settlement_payments
             WHERE kind = 'stability' AND outcome = 'released' AND top_up_sats IS NOT NULL AND user_channel_id IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))?.collect::<Result<Vec<_>>>()?;
        // A row may name the channel in the other notation of its id.
        let wanted: Vec<u128> = channel_ids.iter().filter_map(|id| super::user_channel_id_value(id)).collect();
        let of_channel = |id: &str| channel_ids.contains(&id) || super::user_channel_id_value(id).is_some_and(|value| wanted.contains(&value));
        Ok(rows.iter().filter(|(id, _)| of_channel(id)).map(|(_, sats)| (*sats).max(0) as u64).sum())
    }

    /// Stores one review in one transaction: the cut is still open, its review row is new, and the channel row is open and, for a give-back, as the reviewer read it. Anything else stores nothing.
    pub fn review_stable_cut(&self, review: &StableCutReview<'_>) -> Result<StableCutReviewOutcome> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let mut stored = None;
        let result = (|| {
            if open_cut(&conn, review.cut_id)?.is_none() {
                return Ok(StableCutReviewOutcome::NotOpen);
            }
            let open_rows: i64 = conn.query_row(
                "SELECT COUNT(*) FROM channels WHERE user_channel_id = ?1 AND closed_at IS NULL",
                params![review.user_channel_id],
                |row| row.get(0),
            )?;
            if open_rows != 1 {
                return Ok(StableCutReviewOutcome::ChannelChanged);
            }
            let mut draft = LedgerEventDraft::from_audit_event(STABLE_CUT_REVIEWED_EVENT, review.detail.clone());
            draft.dedup_key = Some(review_key(review.cut_id));
            let outcome = ledger::append_on_connection(&conn, &draft)?;
            if !outcome.inserted {
                return Ok(StableCutReviewOutcome::NotOpen);
            }
            if let Some((expected_usd, backing_sats, native_sats)) = review.give_back {
                // An UPDATE of the open row only: a save that inserts or reopens could bring a closed channel back.
                let updated = conn.execute(
                    "UPDATE channels SET expected_usd = ?1, stable_sats = ?2, native_sats = ?3, updated_at = strftime('%s', 'now')
                     WHERE user_channel_id = ?4 AND closed_at IS NULL
                       AND expected_usd = ?5 AND stable_sats = ?6 AND native_sats = ?7",
                    params![expected_usd, backing_sats as i64, native_sats as i64, review.user_channel_id, review.read.0, review.read.1 as i64, review.read.2 as i64],
                )?;
                if updated != 1 {
                    return Ok(StableCutReviewOutcome::ChannelChanged);
                }
            }
            stored = Some(draft);
            Ok(StableCutReviewOutcome::Reviewed(outcome.event_id))
        })();
        match result {
            Ok(StableCutReviewOutcome::Reviewed(event_id)) => {
                super::finish_transaction(&conn, Ok(()))?;
                if let Some(draft) = stored {
                    crate::audit::committed_event(&draft, event_id);
                }
                Ok(StableCutReviewOutcome::Reviewed(event_id))
            },
            // A refusal may follow the review row's insert, so every one of them rolls back.
            refused => {
                let _ = conn.execute_batch("ROLLBACK");
                refused
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;

    const CHANNEL: &str = "f9634c603646c60b0df9f07c3011708652125915c80300a9bb8fb37c9c0de05b";
    const UID: &str = "189476124653200987495269098788434301048";
    const OTHER_CHANNEL: &str = "7c1d0e6b2a9f4c3e8d5b0a1f6e2c9d4b3a8f7e6d5c4b3a2918f7e6d5c4b3a291";
    const OTHER_UID: &str = "274877906944000000000000000000000000017";
    const UID_HEX: &str = "8e8bc63363189f0aa1326f0eab595078";
    const PEER: &str = "03d5a1c94f7e2b6803a9e4c17f52d0b8e63a1f9c7d4b2e805a6c3f1e9d7b4a2c68";
    const CUT_SECOND: i64 = 1_797_948_127;

    fn cut_detail(channel: &str, uid: &str, sats: u64, usd: f64, target_after: f64, backing_after: u64) -> Value {
        serde_json::json!({
            "channel_id": channel, "user_channel_id": uid, "their_sats": backing_after, "received_msat": 0,
            "usd_deducted": usd, "sats_deducted": sats, "reviewable": true,
            "new_expected_usd": target_after, "new_backing_sats": backing_after,
        })
    }

    /// A $1,000 channel on 1,000,000 sats cut by 100,000 sats and $100, as the balance check stores it.
    fn db_with_a_cut() -> (Database, i64) {
        let db = Database::open_in_memory().unwrap();
        db.save_channel(CHANNEL, UID, 1_000.0, 1_000_000, 0, None).unwrap();
        let cut = LedgerEventDraft::from_audit_event(STABLE_CUT_EVENT, cut_detail(CHANNEL, UID, 100_000, 100.0, 900.0, 900_000));
        db.save_channel_with_event(CHANNEL, UID, 900.0, 900_000, 0, None, &cut).unwrap();
        let id = db.open_stable_cuts().unwrap()[0].id;
        (db, id)
    }

    fn books(db: &Database, uid: &str) -> (f64, u64, u64) {
        let row = db.load_channel(uid).unwrap().unwrap();
        (row.expected_usd, row.backing_sats, row.native_sats)
    }

    fn count(db: &Database, event: &str) -> i64 {
        db.conn.lock().unwrap().query_row("SELECT COUNT(*) FROM ledger_events WHERE event_type = ?1", params![event], |row| row.get(0)).unwrap()
    }

    fn ledger_size(db: &Database) -> (i64, i64) {
        let conn = db.conn.lock().unwrap();
        (conn.query_row("SELECT COUNT(*) FROM ledger_events", [], |row| row.get(0)).unwrap(), conn.query_row("SELECT COUNT(*) FROM ledger_event_refs", [], |row| row.get(0)).unwrap())
    }

    fn give_back(cut_id: i64, read: (f64, u64, u64), new: (f64, u64, u64)) -> StableCutReview<'static> {
        StableCutReview { cut_id, user_channel_id: UID, read, give_back: Some(new), detail: serde_json::json!({ "cut_id": cut_id, "channel_id": CHANNEL, "user_channel_id": UID, "choice": "not_a_spend" }) }
    }

    fn confirm(cut_id: i64) -> StableCutReview<'static> {
        StableCutReview { cut_id, user_channel_id: UID, read: (900.0, 900_000, 0), give_back: None, detail: serde_json::json!({ "cut_id": cut_id, "channel_id": CHANNEL, "user_channel_id": UID, "choice": "spend" }) }
    }

    #[test]
    fn a_cut_saved_with_its_channel_row_is_listed_with_its_figures() {
        let (db, id) = db_with_a_cut();
        assert_eq!(books(&db, UID), (900.0, 900_000, 0));
        let cuts = db.open_stable_cuts().unwrap();
        assert_eq!(cuts.len(), 1);
        let cut = &cuts[0];
        assert_eq!((cut.id, cut.channel_id.as_str(), cut.user_channel_id.as_str()), (id, CHANNEL, UID));
        assert_eq!((cut.sats_deducted, cut.usd_deducted, cut.expected_usd_after, cut.backing_sats_after), (100_000, 100.0, 900.0, 900_000));
        assert!(cut.occurred_at_ms > 0);
        assert_eq!(db.open_stable_cut(id).unwrap().as_ref(), Some(cut));
        assert_eq!(db.open_stable_cut(id + 1_000).unwrap(), None);
    }

    #[test]
    fn the_cut_row_and_the_channel_row_are_stored_together_or_not_at_all() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel(CHANNEL, UID, 1_000.0, 1_000_000, 0, None).unwrap();
        let cut = LedgerEventDraft::from_audit_event(STABLE_CUT_EVENT, cut_detail(CHANNEL, UID, 100_000, 100.0, 900.0, 900_000));
        for (trigger, failure) in [
            ("reject_cut_row", "CREATE TRIGGER reject_cut_row BEFORE INSERT ON ledger_events WHEN NEW.event_type = 'BACKSTOP_STABLE_DEDUCTED' BEGIN SELECT RAISE(ABORT, 'forced cut row failure'); END;"),
            ("reject_books", "CREATE TRIGGER reject_books BEFORE UPDATE ON channels BEGIN SELECT RAISE(ABORT, 'forced channel failure'); END;"),
        ] {
            db.conn.lock().unwrap().execute_batch(failure).unwrap();
            let before = ledger_size(&db);
            assert!(db.save_channel_with_event(CHANNEL, UID, 900.0, 900_000, 0, None, &cut).is_err(), "{trigger}");
            assert_eq!(books(&db, UID), (1_000.0, 1_000_000, 0), "{trigger}: the channel row is not saved without the cut's row");
            assert_eq!(ledger_size(&db), before, "{trigger}: nor any ledger row without the channel row");
            assert!(db.open_stable_cuts().unwrap().is_empty(), "{trigger}");
            db.conn.lock().unwrap().execute_batch(&format!("DROP TRIGGER {trigger}")).unwrap();
        }
        db.save_channel_with_event(CHANNEL, UID, 900.0, 900_000, 0, None, &cut).unwrap();
        assert_eq!(books(&db, UID), (900.0, 900_000, 0));
        assert_eq!((count(&db, STABLE_CUT_EVENT), db.open_stable_cuts().unwrap().len()), (1, 1));
    }

    #[test]
    fn rows_that_are_not_this_versions_live_cuts_are_never_listed() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel(CHANNEL, UID, 900.0, 900_000, 0, None).unwrap();
        // A cut an earlier version wrote: no sats figure and no mark.
        let old = serde_json::json!({ "channel_id": CHANNEL, "user_channel_id": UID, "their_sats": 900_000, "received_msat": 0, "usd_deducted": 100.0, "new_expected_usd": 900.0, "new_backing_sats": 900_000 });
        db.append_ledger_event(&LedgerEventDraft::from_audit_event(STABLE_CUT_EVENT, old)).unwrap();
        // The mark on another event, a mark that is not `true`, and a marked cut with a figure missing.
        db.append_ledger_event(&LedgerEventDraft::from_audit_event("FORWARDED_STABLE_DEDUCTED", cut_detail(CHANNEL, UID, 100_000, 100.0, 900.0, 900_000))).unwrap();
        let mut unmarked = cut_detail(CHANNEL, UID, 100_000, 100.0, 900.0, 900_000);
        unmarked["reviewable"] = serde_json::json!("true");
        db.append_ledger_event(&LedgerEventDraft::from_audit_event(STABLE_CUT_EVENT, unmarked)).unwrap();
        let mut partial = cut_detail(CHANNEL, UID, 100_000, 100.0, 900.0, 900_000);
        partial.as_object_mut().unwrap().remove("sats_deducted");
        let partial_id = db.append_ledger_event(&LedgerEventDraft::from_audit_event(STABLE_CUT_EVENT, partial)).unwrap().event_id;
        // The audit file of an older daemon, imported: its lines are history, whatever they carry.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit_log.txt");
        let line = serde_json::json!({ "ts": "2026-12-20T10:15:00Z", "event": STABLE_CUT_EVENT, "ledger_id": 4_127, "data": cut_detail(CHANNEL, UID, 100_000, 100.0, 900.0, 900_000) });
        std::fs::write(&path, format!("{line}\n")).unwrap();
        assert_eq!(db.import_legacy_audit_log(&path).unwrap().imported, 1);
        assert_eq!(count(&db, STABLE_CUT_EVENT), 4);

        assert!(db.open_stable_cuts().unwrap().is_empty());
        assert_eq!(db.open_stable_cut(partial_id).unwrap(), None);
        let imported: i64 = db.conn.lock().unwrap().query_row("SELECT id FROM ledger_events WHERE completeness = 'legacy'", [], |row| row.get(0)).unwrap();
        assert_eq!(db.review_stable_cut(&confirm(imported)).unwrap(), StableCutReviewOutcome::NotOpen);
        assert_eq!(db.review_stable_cut(&give_back(partial_id, (900.0, 900_000, 0), (1_000.0, 1_000_000, 0))).unwrap(), StableCutReviewOutcome::NotOpen);
        assert_eq!(books(&db, UID), (900.0, 900_000, 0));
        assert_eq!(count(&db, STABLE_CUT_REVIEWED_EVENT), 0);
    }

    #[test]
    fn a_give_back_is_stored_once_with_the_channel_row() {
        let (db, id) = db_with_a_cut();
        let review = give_back(id, (900.0, 900_000, 0), (998.039, 998_039, 1_961));
        assert!(matches!(db.review_stable_cut(&review).unwrap(), StableCutReviewOutcome::Reviewed(row) if row > id));
        assert_eq!(books(&db, UID), (998.039, 998_039, 1_961));
        assert!(db.open_stable_cuts().unwrap().is_empty());
        let (key, detail): (String, String) = db.conn.lock().unwrap().query_row("SELECT dedup_key, detail_json FROM ledger_events WHERE event_type = 'STABLE_CUT_REVIEWED'", [], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
        assert_eq!(key, format!("lsp:stable-cut-reviewed:{id}"));
        assert_eq!(serde_json::from_str::<Value>(&detail).unwrap()["choice"], "not_a_spend");

        // The same review again, the other choice, and a review that read the new row: none stores anything.
        let size = ledger_size(&db);
        for again in [review, confirm(id), give_back(id, (998.039, 998_039, 1_961), (1_096.078, 1_096_078, 0))] {
            assert_eq!(db.review_stable_cut(&again).unwrap(), StableCutReviewOutcome::NotOpen);
            assert_eq!(books(&db, UID), (998.039, 998_039, 1_961));
            assert_eq!(ledger_size(&db), size);
        }
        assert_eq!(count(&db, STABLE_CUT_REVIEWED_EVENT), 1);
    }

    #[test]
    fn confirming_a_cut_closes_it_and_moves_nothing() {
        let (db, id) = db_with_a_cut();
        assert!(matches!(db.review_stable_cut(&confirm(id)).unwrap(), StableCutReviewOutcome::Reviewed(_)));
        assert_eq!(books(&db, UID), (900.0, 900_000, 0));
        assert!(db.open_stable_cuts().unwrap().is_empty());
        assert_eq!(db.review_stable_cut(&give_back(id, (900.0, 900_000, 0), (1_000.0, 1_000_000, 0))).unwrap(), StableCutReviewOutcome::NotOpen);
        assert_eq!(books(&db, UID), (900.0, 900_000, 0));
        assert_eq!(count(&db, STABLE_CUT_REVIEWED_EVENT), 1);
    }

    #[test]
    fn a_review_row_that_is_not_new_stores_nothing() {
        let (db, id) = db_with_a_cut();
        // Another row takes the review's key between the open check and the insert, as a write that check did not see.
        let aside = LedgerEventDraft { dedup_key: Some("held-aside".to_owned()), ..LedgerEventDraft::from_audit_event("PAYMENT_SETTLED", serde_json::json!({ "payment_id": "3f9a6c1e8b2d7f4a" })) };
        assert!(db.append_ledger_event(&aside).unwrap().inserted);
        db.conn.lock().unwrap().execute_batch(&format!(
            "CREATE TRIGGER take_key BEFORE INSERT ON ledger_events WHEN NEW.event_type = 'STABLE_CUT_REVIEWED'
             BEGIN UPDATE ledger_events SET dedup_key = 'lsp:stable-cut-reviewed:{id}' WHERE dedup_key = 'held-aside'; END;"
        )).unwrap();
        assert!(db.open_stable_cut(id).unwrap().is_some(), "the cut reads as open until the insert");
        let size = ledger_size(&db);

        assert_eq!(db.review_stable_cut(&give_back(id, (900.0, 900_000, 0), (1_000.0, 1_000_000, 0))).unwrap(), StableCutReviewOutcome::NotOpen);
        assert_eq!(books(&db, UID), (900.0, 900_000, 0), "a review whose row was not inserted moves nothing");
        assert_eq!((ledger_size(&db), count(&db, STABLE_CUT_REVIEWED_EVENT)), (size, 0));

        // With the key free the same review is stored.
        db.conn.lock().unwrap().execute_batch("DROP TRIGGER take_key").unwrap();
        assert!(matches!(db.review_stable_cut(&give_back(id, (900.0, 900_000, 0), (1_000.0, 1_000_000, 0))).unwrap(), StableCutReviewOutcome::Reviewed(_)));
        assert_eq!(books(&db, UID), (1_000.0, 1_000_000, 0));
    }

    #[test]
    fn a_review_applies_only_to_the_open_row_it_read() {
        let (db, id) = db_with_a_cut();
        // The row moved since the reviewer read it.
        assert_eq!(db.review_stable_cut(&give_back(id, (900.0, 899_000, 0), (1_000.0, 1_000_000, 0))).unwrap(), StableCutReviewOutcome::ChannelChanged);
        assert_eq!(db.review_stable_cut(&give_back(id, (900.5, 900_000, 0), (1_000.0, 1_000_000, 0))).unwrap(), StableCutReviewOutcome::ChannelChanged);
        assert_eq!(db.review_stable_cut(&give_back(id, (900.0, 900_000, 7), (1_000.0, 1_000_000, 0))).unwrap(), StableCutReviewOutcome::ChannelChanged);
        // A row under another key that holds the same figures is not the channel's.
        db.save_channel(OTHER_CHANNEL, OTHER_UID, 900.0, 900_000, 0, None).unwrap();
        assert_eq!(db.review_stable_cut(&StableCutReview { user_channel_id: "189476124653200987495269098788434301049", ..give_back(id, (900.0, 900_000, 0), (1_000.0, 1_000_000, 0)) }).unwrap(), StableCutReviewOutcome::ChannelChanged);
        assert_eq!((books(&db, UID), books(&db, OTHER_UID)), ((900.0, 900_000, 0), (900.0, 900_000, 0)));
        assert_eq!(count(&db, STABLE_CUT_REVIEWED_EVENT), 0, "a refusal after the review row's insert rolls the row back");
        assert_eq!(db.open_stable_cuts().unwrap().len(), 1);

        // A closed channel takes neither choice, and its row stays closed.
        db.mark_channel_closed(UID).unwrap();
        let size = ledger_size(&db);
        for review in [give_back(id, (900.0, 900_000, 0), (1_000.0, 1_000_000, 0)), confirm(id)] {
            assert_eq!(db.review_stable_cut(&review).unwrap(), StableCutReviewOutcome::ChannelChanged);
        }
        assert_eq!(books(&db, UID), (900.0, 900_000, 0));
        assert_eq!(ledger_size(&db), size);
        assert!(db.load_all_channels().unwrap().iter().all(|row| row.user_channel_id != UID), "the closed row is not reopened");
        assert_eq!(books(&db, OTHER_UID), (900.0, 900_000, 0));
    }

    #[test]
    fn each_cut_is_reviewed_by_its_own_id() {
        let (db, first) = db_with_a_cut();
        let cut = LedgerEventDraft::from_audit_event(STABLE_CUT_EVENT, cut_detail(CHANNEL, UID, 50_000, 45.0, 855.0, 850_000));
        db.save_channel_with_event(CHANNEL, UID, 855.0, 850_000, 0, None, &cut).unwrap();
        let second = db.open_stable_cuts().unwrap()[1].id;
        assert!(second > first);
        assert!(matches!(db.review_stable_cut(&give_back(second, (855.0, 850_000, 0), (900.0, 900_000, 0))).unwrap(), StableCutReviewOutcome::Reviewed(_)));
        assert_eq!(db.open_stable_cuts().unwrap().iter().map(|cut| cut.id).collect::<Vec<_>>(), vec![first]);
        assert!(matches!(db.review_stable_cut(&StableCutReview { read: (900.0, 900_000, 0), ..confirm(first) }).unwrap(), StableCutReviewOutcome::Reviewed(_)));
        assert!(db.open_stable_cuts().unwrap().is_empty());
        assert_eq!(count(&db, STABLE_CUT_REVIEWED_EVENT), 2);
    }

    #[test]
    fn a_trade_or_an_edit_after_the_cut_is_found_by_any_of_the_channels_ids() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel(CHANNEL, UID, 1_000.0, 1_000_000, 0, None).unwrap();
        let trade = |uid: &str, channel: &str, target: f64| LedgerEventDraft::from_audit_event("TRADE_ACCEPTED", serde_json::json!({ "user_channel_id": uid, "channel_id": channel, "expected_usd": target }));
        // A trade and an edit before the cut do not count.
        db.append_ledger_event(&trade(UID, CHANNEL, 1_000.0)).unwrap();
        db.append_ledger_event(&LedgerEventDraft::from_audit_event("STABLE_EDITED", serde_json::json!({ "user_channel_id": UID, "channel_id": CHANNEL, "target_usd": 1_000.0 }))).unwrap();
        let cut = LedgerEventDraft::from_audit_event(STABLE_CUT_EVENT, cut_detail(CHANNEL, UID, 100_000, 100.0, 900.0, 900_000));
        db.save_channel_with_event(CHANNEL, UID, 900.0, 900_000, 0, None, &cut).unwrap();
        let id = db.open_stable_cuts().unwrap()[0].id;
        let ids = [UID, CHANNEL];
        assert_eq!(db.target_set_after_stable_cut(id, &ids).unwrap(), None);
        // Nor does another channel's trade, or another event of this one.
        db.append_ledger_event(&trade(OTHER_UID, OTHER_CHANNEL, 40.0)).unwrap();
        db.append_ledger_event(&LedgerEventDraft::from_audit_event("TRADE_REJECTION_QUEUED", serde_json::json!({ "user_channel_id": UID, "channel_id": CHANNEL }))).unwrap();
        assert_eq!(db.target_set_after_stable_cut(id, &ids).unwrap(), None);
        assert_eq!(db.target_set_after_stable_cut(id, &[]).unwrap(), None);
        assert_eq!(db.target_set_after_stable_cut(id, &[OTHER_UID]).unwrap().as_deref(), Some("TRADE_ACCEPTED"), "the ids select the channel");

        let edit = db.append_ledger_event(&LedgerEventDraft::from_audit_event("STABLE_EDITED", serde_json::json!({ "user_channel_id": UID, "channel_id": CHANNEL, "target_usd": 950.0 }))).unwrap().event_id;
        db.append_ledger_event(&trade(UID, CHANNEL, 940.0)).unwrap();
        assert_eq!(db.target_set_after_stable_cut(id, &ids).unwrap().as_deref(), Some("STABLE_EDITED"), "the first of them");
        assert_eq!(db.target_set_after_stable_cut(edit, &ids).unwrap().as_deref(), Some("TRADE_ACCEPTED"));
        assert_eq!(db.target_set_after_stable_cut(id, &[CHANNEL]).unwrap().as_deref(), Some("STABLE_EDITED"), "the channel id alone finds it");
        assert_eq!(db.target_set_after_stable_cut(id, &[UID]).unwrap().as_deref(), Some("STABLE_EDITED"));
    }

    /// The trade's own transaction: its decision and the channel's new books, with no ledger row.
    fn accept_trade(db: &Database, payment: &str, trade: &str, channel: &str, uid: &str, target: f64, backing: u64, decided_at: i64) {
        let version = db.candidate_sync_version(uid).unwrap();
        assert!(db.persist_trade_acceptance(payment, trade, "c1f04e9a7b3d", channel, uid, PEER, target, backing, 0, version, decided_at, "{}").unwrap());
    }

    #[test]
    fn an_accepted_trade_is_found_by_its_stored_decision_where_its_ledger_row_was_never_written() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel(CHANNEL, UID, 1_000.0, 1_000_000, 0, None).unwrap();
        db.save_channel(OTHER_CHANNEL, OTHER_UID, 500.0, 500_000, 0, None).unwrap();
        // A trade decided the second before the cut is older than the cut, and so is one of the cut's own second whose ledger row precedes the cut's.
        accept_trade(&db, "6e2b90d4f1a7", "trade-3f8a61c2", CHANNEL, UID, 990.0, 990_000, CUT_SECOND - 1);
        accept_trade(&db, "17c5e8b2a0d9", "trade-e61b0c35", CHANNEL, UID, 1_000.0, 1_000_000, CUT_SECOND);
        db.append_ledger_event(&LedgerEventDraft::from_audit_event("TRADE_ACCEPTED", serde_json::json!({ "user_channel_id": UID, "channel_id": CHANNEL, "trade_id": "trade-e61b0c35" }))).unwrap();
        let mut cut = LedgerEventDraft::from_audit_event(STABLE_CUT_EVENT, cut_detail(CHANNEL, UID, 100_000, 100.0, 900.0, 900_000));
        cut.occurred_at_ms = CUT_SECOND * 1000 + 450;
        db.save_channel_with_event(CHANNEL, UID, 900.0, 900_000, 0, None, &cut).unwrap();
        let id = db.open_stable_cuts().unwrap()[0].id;
        let ids = [UID, CHANNEL];
        assert_eq!(db.target_set_after_stable_cut(id, &ids).unwrap(), None);
        // Neither a later trade of another channel nor a refused one of this channel sets this target.
        accept_trade(&db, "a94c07e3b5d2", "trade-7d10b4e9", OTHER_CHANNEL, OTHER_UID, 480.0, 480_000, CUT_SECOND + 30);
        assert!(db.persist_trade_rejection("0b7f3a9e6c41", "trade-52c8e0a7", "c1f04e9a7b3d", CHANNEL, UID, PEER, "quote_expired", CUT_SECOND + 31, "{}").unwrap());
        assert_eq!(db.target_set_after_stable_cut(id, &ids).unwrap(), None);
        assert_eq!(db.target_set_after_stable_cut(id, &[OTHER_CHANNEL]).unwrap().as_deref(), Some("TRADE_ACCEPTED"), "the ids select the channel");
        // One decided in the cut's own second cannot be told from one after it, so it counts.
        accept_trade(&db, "d38e15a0c7f6", "trade-9a4e27f1", CHANNEL, UID, 940.0, 940_000, CUT_SECOND);
        assert_eq!(count(&db, "TRADE_ACCEPTED"), 1, "no ledger row tells of this trade");
        assert_eq!(db.target_set_after_stable_cut(id, &ids).unwrap().as_deref(), Some("TRADE_ACCEPTED"));
        assert_eq!(db.target_set_after_stable_cut(id, &[UID]).unwrap().as_deref(), Some("TRADE_ACCEPTED"));
        assert_eq!(db.target_set_after_stable_cut(id, &[CHANNEL]).unwrap().as_deref(), Some("TRADE_ACCEPTED"));
    }

    #[test]
    fn a_marked_cut_that_took_under_one_cent_is_no_open_cut_and_one_of_one_cent_is() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel(CHANNEL, UID, 0.0, 100_000, 0, None).unwrap();
        // Rows a build that marked every cut would have left: a dip that took no dollars, and two that took a fraction of a cent.
        for (sats, usd, backing_after) in [(40_000, 0.0, 60_000), (9, 0.009, 59_991), (10, 0.009999999999990905, 59_981)] {
            let cut = LedgerEventDraft::from_audit_event(STABLE_CUT_EVENT, cut_detail(CHANNEL, UID, sats, usd, 0.0, backing_after));
            db.save_channel_with_event(CHANNEL, UID, 0.0, backing_after, 0, None, &cut).unwrap();
        }
        assert_eq!(count(&db, STABLE_CUT_EVENT), 3, "each row is written all the same");
        assert!(db.open_stable_cuts().unwrap().is_empty());
        let ids: Vec<i64> = {
            let conn = db.conn.lock().unwrap();
            let mut stmt = conn.prepare("SELECT id FROM ledger_events WHERE event_type = 'BACKSTOP_STABLE_DEDUCTED' ORDER BY id").unwrap();
            let ids = stmt.query_map([], |row| row.get(0)).unwrap().map(Result::unwrap).collect();
            ids
        };
        for id in ids {
            assert_eq!(db.open_stable_cut(id).unwrap(), None);
            assert_eq!(db.review_stable_cut(&confirm(id)).unwrap(), StableCutReviewOutcome::NotOpen);
            assert_eq!(db.review_stable_cut(&give_back(id, (0.0, 59_981, 0), (0.009, 59_990, 0))).unwrap(), StableCutReviewOutcome::NotOpen);
        }
        assert_eq!((books(&db, UID), count(&db, STABLE_CUT_REVIEWED_EVENT)), ((0.0, 59_981, 0), 0));
        // One cent is the least a cut takes to be one for review.
        let cut = LedgerEventDraft::from_audit_event(STABLE_CUT_EVENT, cut_detail(OTHER_CHANNEL, OTHER_UID, 10, 0.01, 99.99, 99_990));
        db.save_channel_with_event(OTHER_CHANNEL, OTHER_UID, 99.99, 99_990, 0, None, &cut).unwrap();
        let open = db.open_stable_cuts().unwrap();
        assert_eq!(open.iter().map(|cut| (cut.sats_deducted, cut.usd_deducted)).collect::<Vec<_>>(), [(10, 0.01)]);
        let review = StableCutReview { user_channel_id: OTHER_UID, ..confirm(open[0].id) };
        assert!(matches!(db.review_stable_cut(&review).unwrap(), StableCutReviewOutcome::Reviewed(_)));
    }

    #[test]
    fn a_cut_lists_the_btc_price_its_row_stored_and_zero_for_a_row_without_one() {
        let db = Database::open_in_memory().unwrap();
        db.save_channel(CHANNEL, UID, 512.37, 600_000, 0, None).unwrap();
        // The cut took the last $512.37 of the target with all 600,000 sats at $93,500; its dollars over its sats would say $85,395.
        let mut detail = cut_detail(CHANNEL, UID, 600_000, 512.37, 0.0, 0);
        detail["btc_price"] = serde_json::json!(93_500.0);
        db.save_channel_with_event(CHANNEL, UID, 0.0, 0, 0, None, &LedgerEventDraft::from_audit_event(STABLE_CUT_EVENT, detail)).unwrap();
        let cut = db.open_stable_cuts().unwrap().remove(0);
        assert_eq!((cut.btc_price, cut.sats_deducted, cut.usd_deducted), (93_500.0, 600_000, 512.37));
        assert_eq!(db.open_stable_cut(cut.id).unwrap().unwrap().btc_price, 93_500.0);
        // A row with no price, or with one that is no price, lists none.
        let (db, id) = db_with_a_cut();
        assert_eq!(db.open_stable_cut(id).unwrap().unwrap().btc_price, 0.0);
        for no_price in [serde_json::json!(null), serde_json::json!("93500"), serde_json::json!(-93_500.0), serde_json::json!(0.0)] {
            let mut detail = cut_detail(OTHER_CHANNEL, OTHER_UID, 40_000, 37.4, 430.0, 460_000);
            detail["btc_price"] = no_price.clone();
            db.save_channel_with_event(OTHER_CHANNEL, OTHER_UID, 430.0, 460_000, 0, None, &LedgerEventDraft::from_audit_event(STABLE_CUT_EVENT, detail)).unwrap();
            assert_eq!(db.open_stable_cuts().unwrap().last().unwrap().btc_price, 0.0, "{no_price}");
        }
    }

    #[test]
    fn a_trade_cannot_be_ruled_out_for_a_cut_whose_time_cannot_be_read() {
        let (db, id) = db_with_a_cut();
        assert!(db.target_set_after_stable_cut(id + 40, &[UID, CHANNEL]).is_err(), "no row holds the time to compare with");
    }

    #[test]
    fn a_top_up_released_as_not_arrived_is_counted_for_its_channel_until_a_late_claim_books_it() {
        let (db, _) = db_with_a_cut();
        db.save_channel(OTHER_CHANNEL, OTHER_UID, 500.0, 500_000, 0, None).unwrap();
        let send = |payment: &str, uid: &str, channel: &str, sats: u64| {
            assert!(db.record_stability_top_up_in_flight(payment, uid, channel, sats, 900.0, 900_000, 0, sats * 1000, "lsp_to_user", PEER).unwrap());
        };
        let release = |payment: &str| assert!(db.release_stability_top_up(payment, &serde_json::json!({ "payment_id": payment, "arrived": false })).unwrap().is_some());
        send("4f6a1d83c05e", UID, CHANNEL, 18_367);
        // The wallet paid 367 of its sats back, so a claim would book the rest.
        assert_eq!(db.offset_stability_top_up_on_the_way(UID, 367).unwrap(), 367);
        send("b72e09f5a3c1", UID, CHANNEL, 2_250);
        send("e05c7a2d9b48", OTHER_UID, OTHER_CHANNEL, 7_100);
        let ids = [UID, CHANNEL];
        assert_eq!(db.released_top_up_sats(&ids).unwrap(), 0, "a top-up still pending is not a released one");
        release("4f6a1d83c05e");
        release("e05c7a2d9b48");
        assert_eq!(db.released_top_up_sats(&ids).unwrap(), 18_000);
        assert_eq!(db.released_top_up_sats(&[UID_HEX]).unwrap(), 18_000, "the id's other notation is the same channel");
        assert_eq!(db.released_top_up_sats(&[OTHER_UID]).unwrap(), 7_100);
        assert_eq!(db.released_top_up_sats(&[]).unwrap(), 0);
        release("b72e09f5a3c1");
        assert_eq!(db.released_top_up_sats(&ids).unwrap(), 20_250);
        // The first one did arrive: its claim books it, and it is no longer waited for.
        assert_eq!(db.claim_stability_top_up("4f6a1d83c05e", Some(18_367_000), None).unwrap().unwrap().booked_sats, 18_000);
        assert_eq!(books(&db, UID).1, 918_000);
        assert_eq!(db.released_top_up_sats(&ids).unwrap(), 2_250);
    }
}
