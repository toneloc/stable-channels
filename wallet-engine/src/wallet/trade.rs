//! Trades: BTC to USD and back. The fee payment carries the request; only the LSP's signed answer moves the books.

use super::stability::{random_bytes, LOST_AFTER_SECS};
use super::Wallet;
use crate::control::{ControlMessage, Rejected, Sync, TradeRef};
use crate::money::{accepted_backing, plan_trade, quote_moved, within_balance, Side, TradeRefusal};
use crate::node::{payment_id_of, Keysend, PaymentState, SendFailure};
use crate::snapshot::{numbers, Notice};
use crate::store::settle::{self, InboxRow};
use crate::store::trades::{self, Trade, FEE_NOT_SENT};
use crate::store::{Change, Result, StoreError};
use serde_json::json;
use stable_channels::audit::audit_event;
use stable_channels::constants::{
    STABLE_CHANNEL_TLV_TYPE, TRADE_MESSAGE_TYPE, TRADE_RESPONSE_RETRY_WINDOW_SECS,
    TRADE_RESULT_TIMEOUT_SECS,
};
use stable_channels::trade::{request_hash, target_matches};

/// How long an accepted trade waits for the channel to show enough balance.
const BALANCE_WAIT_SECS: i64 = 300;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TradePlaced {
    pub trade_id: String,
    pub fee_payment_id: String,
}

impl Wallet {
    /// Sends a trade request. `Ok` means it is on its way, not that it was accepted.
    pub fn place_trade(
        &mut self,
        side: Side,
        cents: u64,
        reviewed_price: f64,
    ) -> Result<TradePlaced, TradeRefusal> {
        // The request names the new USD side itself, so it must start from books with nothing left to apply.
        self.apply_saved_work()?;
        let undecided = self.undecided()?;
        let (books, live) = self.open_channel()?.ok_or(TradeRefusal::NoChannel)?;
        if !live.usable {
            return Err(TradeRefusal::LspOffline);
        }
        if self
            .db
            .read(|conn| trades::open_trade(conn, &books.user_channel_id))?
            .is_some()
        {
            return Err(TradeRefusal::Unresolved);
        }
        let price = self.prices.trusted().ok_or(TradeRefusal::NoPrice)?;
        if quote_moved(reviewed_price, price) {
            return Err(TradeRefusal::PriceMoved);
        }
        let settling = undecided
            || self.waits_for_lsp_books(&books)?
            || self.db.unanswered_out()?.is_some()
            || self.db.saved_work()? > 0
            || books.backing_sats > live.receiver_sats;
        if settling {
            return Err(TradeRefusal::Settling);
        }
        let plan = plan_trade(&numbers(&books, &live), side, cents, price)?;

        let now = self.now();
        let trade_id = hex::encode(random_bytes()?);
        let payload = json!({
            "type": TRADE_MESSAGE_TYPE,
            "channel_id": live.channel_id,
            "user_channel_id": books.user_channel_id,
            "trade_id": trade_id,
            "expected_usd": plan.new_expected_usd,
            "quote_price": price,
            "ts": now.max(0) as u64,
        })
        .to_string();
        let preimage = random_bytes()?;
        let trade = Trade {
            trade_id,
            fee_payment_id: payment_id_of(&preimage),
            // Over the exact text that is signed and sent.
            request_hash: request_hash(payload.as_bytes()),
            user_channel_id: books.user_channel_id,
            side: side.as_str().to_string(),
            amount_usd: plan.amount_usd,
            amount_btc: plan.amount_btc,
            fee_usd: plan.fee_usd,
            fee_msat: plan.fee_msat,
            price,
            old_expected_usd: plan.old_expected_usd,
            new_expected_usd: plan.new_expected_usd,
            old_backing_sats: plan.old_backing_sats,
            new_backing_sats: plan.new_backing_sats,
            status: "prepared".to_string(),
            reason: None,
            created_at: now,
            updated_at: now,
        };
        let signature = self.node.sign(payload.as_bytes());
        let record = json!({"payload": payload, "signature": signature})
            .to_string()
            .into_bytes();
        self.db.write(|tx| trades::insert(tx, &trade))?;
        let fee = Keysend {
            preimage,
            amount_msat: plan.fee_msat,
            to: books.lsp_node_id,
            record_type: STABLE_CHANNEL_TLV_TYPE,
            record,
        };
        let refused = match self.node.keysend(&fee) {
            Ok(()) => None,
            // It may have left, so the trade stays open until the node or the LSP says more.
            Err(SendFailure::Unknown(error)) => {
                audit_event(
                    "TRADE_SEND_UNKNOWN",
                    json!({"trade_id": trade.trade_id, "error": error}),
                );
                None
            }
            Err(SendFailure::NotSent(error)) => Some(error),
        };
        let status = if refused.is_some() {
            "send_failed"
        } else {
            "sent"
        };
        // If this write fails the row stays prepared, and the next check asks the node about it.
        if let Err(error) =
            self.db
                .set_trade_status(&trade.trade_id, status, refused.as_deref(), now)
        {
            audit_event(
                "TRADE_STATUS_NOT_SAVED",
                json!({"trade_id": trade.trade_id, "error": error.to_string()}),
            );
        }
        match refused {
            Some(_) => Err(TradeRefusal::NotSent),
            None => Ok(TradePlaced {
                trade_id: trade.trade_id,
                fee_payment_id: trade.fee_payment_id,
            }),
        }
    }

    /// False when the payment is not a trade's fee.
    pub(super) fn trade_fee_paid(&self, payment_id: &str) -> Result<bool> {
        let Some(trade) = self.db.trade_by_fee_payment(payment_id)? else {
            return Ok(false);
        };
        if matches!(
            trade.status.as_str(),
            "prepared" | "sent" | "send_failed" | "never_sent"
        ) {
            self.db
                .set_trade_status(&trade.trade_id, "fee_paid", None, self.now())?;
        }
        Ok(true)
    }

    /// False when the payment is not a trade's fee.
    pub(super) fn trade_fee_failed(
        &mut self,
        payment_id: &str,
        reason: Option<&str>,
    ) -> Result<bool> {
        let Some(trade) = self.db.trade_by_fee_payment(payment_id)? else {
            return Ok(false);
        };
        if matches!(
            trade.status.as_str(),
            "prepared" | "sent" | "never_sent" | "uncertain"
        ) {
            self.db
                .set_trade_status(&trade.trade_id, "send_failed", reason, self.now())?;
            self.notices.push(Notice::TradeFailed {
                message: FEE_NOT_SENT.to_string(),
            });
        }
        Ok(true)
    }

    /// Sorts out a trade whose event never came, then one whose answer never came.
    pub(super) fn resolve_trade(&mut self) -> Result<()> {
        let Some(books) = self.db.books()? else {
            return Ok(());
        };
        let open = |wallet: &Self| {
            wallet
                .db
                .read(|conn| trades::open_trade(conn, &books.user_channel_id))
        };
        let Some(trade) = open(self)? else {
            return Ok(());
        };
        let age = self.now() - trade.created_at;
        if matches!(trade.status.as_str(), "prepared" | "sent") && age >= LOST_AFTER_SECS {
            match self
                .node
                .payment(&trade.fee_payment_id)
                .map(|payment| payment.state)
            {
                Some(PaymentState::Succeeded) => {
                    self.trade_fee_paid(&trade.fee_payment_id)?;
                }
                Some(PaymentState::Failed) => {
                    self.trade_fee_failed(&trade.fee_payment_id, None)?;
                }
                Some(PaymentState::Pending) => (),
                // Saved, but the app stopped before the fee left.
                None if trade.status == "prepared" => {
                    self.db
                        .set_trade_status(&trade.trade_id, "never_sent", None, self.now())?;
                }
                None => (),
            }
        }
        let Some(trade) = open(self)? else {
            return Ok(());
        };
        if trade.status != "uncertain" && age >= TRADE_RESULT_TIMEOUT_SECS as i64 {
            self.db
                .set_trade_status(&trade.trade_id, "uncertain", None, self.now())?;
            self.notices.push(Notice::TradeUncertain);
        } else if trade.status == "uncertain" && age > TRADE_RESPONSE_RETRY_WINDOW_SECS as i64 {
            // The LSP has stopped sending its answer by now, so waiting longer would only block trading.
            self.db
                .set_trade_status(&trade.trade_id, "unanswered", None, self.now())?;
        }
        Ok(())
    }

    /// Applies the LSP's answer. None while it cannot be applied yet.
    pub(super) fn apply_answer(
        &mut self,
        row: &InboxRow,
        message: &ControlMessage,
    ) -> Result<Option<&'static str>> {
        let Some(named) = message.trade() else {
            return Ok(Some("not an answer"));
        };
        let trade = self.db.trade_by_id(&named.trade_id)?.filter(|trade| {
            let same = TradeRef {
                trade_id: trade.trade_id.clone(),
                fee_payment_id: trade.fee_payment_id.clone(),
                request_hash: trade.request_hash.clone(),
            };
            same == *named && trade.user_channel_id == row.user_channel_id
        });
        let Some(trade) = trade else {
            return Ok(Some("unknown trade"));
        };
        if matches!(trade.status.as_str(), "accepted" | "rejected") {
            return Ok(Some("already answered"));
        }
        match message {
            ControlMessage::Rejected(rejected) => self.trade_rejected(&trade, rejected).map(Some),
            ControlMessage::Sync(sync) => self.trade_accepted(row, &trade, sync),
        }
    }

    fn trade_rejected(&mut self, trade: &Trade, rejected: &Rejected) -> Result<&'static str> {
        self.db.set_trade_status(
            &trade.trade_id,
            "rejected",
            Some(rejected.reason.as_str()),
            self.now(),
        )?;
        self.notices.push(Notice::TradeRejected {
            message: rejected.reason.user_message().to_string(),
        });
        Ok("applied")
    }

    fn trade_accepted(
        &mut self,
        row: &InboxRow,
        trade: &Trade,
        sync: &Sync,
    ) -> Result<Option<&'static str>> {
        if !target_matches(trade.new_expected_usd, sync.expected_usd) {
            return Ok(Some("another target"));
        }
        let now = self.now();
        let undecided = self.undecided()? || self.splice_pending()?;
        let live = self.open_channel()?.map(|(_, live)| live.receiver_sats);
        // After a while the LSP's decision is followed even if the balance is short: it already holds the new target.
        let waited = now - row.received_at >= BALANCE_WAIT_SECS && !undecided;
        let applied = self.db.change_books(
            &trade.user_channel_id,
            "TRADE_ACCEPTED",
            now,
            |tx, books| {
                let detail =
                    json!({"trade_id": trade.trade_id, "side": trade.side, "price": trade.price});
                // Newer books already contain this trade.
                if sync.sync_version > books.sync_version {
                    let Some(live) = live else {
                        return Ok(Change::Leave(false));
                    };
                    let backing = accepted_backing(
                        trade.new_backing_sats,
                        trade.old_backing_sats,
                        books.backing_sats,
                        trade.old_expected_usd,
                        books.expected_usd,
                    );
                    if backing > live && !(waited && live > 0) {
                        return Ok(Change::Leave(false));
                    }
                    books.expected_usd = sync.expected_usd;
                    books.backing_sats = within_balance(backing, live, sync.backing_sats);
                    books.sync_version = sync.sync_version;
                    settle::stop_waiting(tx, &books.user_channel_id, sync.sync_version)?;
                }
                trades::set_status(tx, &trade.trade_id, "accepted", None, now)?;
                Ok(Change::Write(true, detail))
            },
        );
        match applied {
            Ok(true) => {
                let side = if trade.side == Side::Buy.as_str() {
                    Side::Buy
                } else {
                    Side::Sell
                };
                self.notices.push(Notice::TradeAccepted {
                    side,
                    amount_usd: trade.amount_usd,
                });
                Ok(Some("applied"))
            }
            Ok(false) => Ok(None),
            Err(StoreError::NoChannel) => Ok(Some("channel closed")),
            Err(error) => Err(error),
        }
    }
}

impl From<StoreError> for TradeRefusal {
    fn from(error: StoreError) -> Self {
        audit_event("TRADE_NOT_SAVED", json!({"error": error.to_string()}));
        TradeRefusal::NotSaved
    }
}

#[cfg(test)]
mod tests {
    use crate::destination::Destination;
    use crate::fake::{fake_signature, LSP, ME};
    use crate::money::{Side, TradeRefusal};
    use crate::node::*;
    use crate::snapshot::Notice;
    use crate::store::trades::Trade;
    use crate::wallet::tests::Rig;
    use serde_json::{json, Value};
    use stable_channels::constants::STABLE_CHANNEL_TLV_TYPE;
    use stable_channels::trade::request_hash;

    const PRICE: f64 = 100_000.0;

    /// Sells $10.00 of bitcoin: $50.00 becomes $59.90.
    fn sell(rig: &mut Rig) -> Trade {
        rig.wallet.place_trade(Side::Sell, 1_000, PRICE).unwrap();
        trade(rig)
    }

    fn trade(rig: &Rig) -> Trade {
        rig.db.trades(1).unwrap().remove(0)
    }

    fn status(rig: &Rig) -> String {
        trade(rig).status
    }

    fn fee_paid(rig: &mut Rig, trade: &Trade) {
        rig.push(NodeEvent::PaymentSucceeded {
            payment_id: trade.fee_payment_id.clone(),
            fee_msat: None,
        });
    }

    fn answer(rig: &mut Rig, id: &str, payload: Value) {
        let payload = payload.to_string();
        let record =
            json!({"payload": payload, "signature": fake_signature(payload.as_bytes(), LSP)})
                .to_string();
        rig.push(NodeEvent::PaymentReceived {
            payment_id: id.to_string(),
            amount_msat: 1,
            records: vec![(STABLE_CHANNEL_TLV_TYPE, record.into_bytes())],
        });
    }

    fn accepted(trade: &Trade, version: u64) -> Value {
        json!({"type": "SYNC_V1", "channel_id": "aa".repeat(32), "user_channel_id": "99", "expected_usd": trade.new_expected_usd, "backing_sats": 1, "sync_version": version,
            "trade_id": trade.trade_id, "trade_payment_id": trade.fee_payment_id, "request_hash": trade.request_hash})
    }

    fn rejected(trade: &Trade, reason: &str) -> Value {
        json!({"type": "TRADE_REJECTED_V1", "channel_id": "aa".repeat(32), "trade_id": trade.trade_id, "trade_payment_id": trade.fee_payment_id,
            "request_hash": trade.request_hash, "reason_code": reason, "decided_at": 1})
    }

    #[test]
    fn the_request_names_the_new_target_and_is_signed_as_hashed() {
        let mut rig = Rig::with_channel();
        let trade = sell(&mut rig);
        let sent = rig.node.sent().remove(0);
        assert_eq!(payment_id_of(&sent.preimage), trade.fee_payment_id);
        assert_eq!(
            (sent.amount_msat, sent.to.as_str(), sent.record_type),
            (99_000, LSP, STABLE_CHANNEL_TLV_TYPE)
        );
        let envelope: Value = serde_json::from_slice(&sent.record).unwrap();
        let payload = envelope["payload"].as_str().unwrap();
        assert_eq!(
            envelope["signature"],
            fake_signature(payload.as_bytes(), ME)
        );
        assert_eq!(trade.request_hash, request_hash(payload.as_bytes()));
        let request: Value = serde_json::from_str(payload).unwrap();
        assert_eq!(request["type"], "TRADE_V1");
        assert_eq!(request["channel_id"], "aa".repeat(32));
        assert_eq!(request["user_channel_id"], "7");
        assert_eq!(request["trade_id"], trade.trade_id);
        assert_eq!(request["quote_price"], PRICE);
        assert_eq!(request["ts"], rig.time());
        assert!((request["expected_usd"].as_f64().unwrap() - 59.9).abs() < 1e-9);
        assert_eq!(request.as_object().unwrap().len(), 7);
        assert_eq!(
            (trade.side.as_str(), trade.amount_usd, trade.status.as_str()),
            ("sell", 10.0, "sent")
        );
    }

    #[test]
    fn a_paid_fee_is_not_an_accepted_trade() {
        let mut rig = Rig::with_channel();
        let trade = sell(&mut rig);
        fee_paid(&mut rig, &trade);
        assert_eq!(
            (rig.sides(), status(&rig)),
            ((50.0, 50_000), "fee_paid".to_string())
        );
        assert_eq!(rig.wallet.take_notices(), []);
        assert!(
            rig.db.payments(10).unwrap().is_empty(),
            "the fee is part of the trade, not a payment of its own"
        );
    }

    #[test]
    fn an_accepted_trade_moves_the_books_once() {
        let mut rig = Rig::with_channel();
        let trade = sell(&mut rig);
        fee_paid(&mut rig, &trade);
        answer(&mut rig, "a1", accepted(&trade, 5));
        answer(&mut rig, "a2", accepted(&trade, 5));
        rig.restart();
        answer(&mut rig, "a1", accepted(&trade, 5));
        assert_eq!(rig.sides().1, 59_900);
        assert!((rig.sides().0 - 59.9).abs() < 1e-9);
        assert_eq!(
            (rig.books().sync_version, status(&rig)),
            (5, "accepted".to_string())
        );
        assert_eq!(rig.db.saved_work().unwrap(), 0);
        assert!(rig.db.payments(10).unwrap().is_empty());
    }

    #[test]
    fn an_answer_before_the_fee_event_works() {
        let mut rig = Rig::with_channel();
        let trade = sell(&mut rig);
        rig.node.with(|node| node.in_flight = true);
        answer(&mut rig, "a1", accepted(&trade, 5));
        assert_eq!(status(&rig), "accepted");
        assert_eq!(
            rig.wallet.take_notices(),
            [Notice::TradeAccepted {
                side: Side::Sell,
                amount_usd: 10.0
            }]
        );
        fee_paid(&mut rig, &trade);
        assert_eq!(status(&rig), "accepted");
    }

    #[test]
    fn a_stability_payment_made_meanwhile_stays_booked() {
        let mut rig = Rig::with_channel();
        let trade = sell(&mut rig);
        fee_paid(&mut rig, &trade);
        rig.price.set(Some(110_000.0));
        rig.wallet.tick();
        let paid = payment_id_of(&rig.node.sent()[1].preimage);
        answer(&mut rig, "a1", accepted(&trade, 5));
        assert_eq!(status(&rig), "fee_paid", "one thing at a time");
        rig.push(NodeEvent::PaymentSucceeded {
            payment_id: paid,
            fee_msat: None,
        });
        assert_eq!(status(&rig), "accepted");
        assert_eq!(rig.sides().1, 59_900 - 4_545);
    }

    /// Sells dollars at $100,000 a bitcoin. The LSP's answer is late, and the price rises 10% first.
    fn sold_dollars_before_a_rise(cents: u64) -> (Rig, Trade) {
        let mut rig = Rig::with_channel();
        rig.wallet.place_trade(Side::Buy, cents, PRICE).unwrap();
        let trade = trade(&rig);
        fee_paid(&mut rig, &trade);
        rig.price.set(Some(110_000.0));
        rig.wait(3_600);
        rig.restart();
        rig.wallet.tick();
        (rig, trade)
    }

    /// The gain the wallet paid the LSP, in sats. The first payment is the trade's fee.
    fn gain_paid(rig: &mut Rig) -> Vec<u64> {
        let sent = rig.node.sent().split_off(1);
        for payment in &sent {
            rig.push(NodeEvent::PaymentSucceeded {
                payment_id: payment_id_of(&payment.preimage),
                fee_msat: None,
            });
        }
        sent.iter()
            .map(|payment| payment.amount_msat / 1000)
            .collect()
    }

    #[test]
    fn no_gain_is_paid_on_dollars_that_a_late_answer_may_have_sold() {
        let (mut rig, trade) = sold_dollars_before_a_rise(5_000);
        assert_eq!(gain_paid(&mut rig), [0; 0], "all $50.00 are sold");
        answer(&mut rig, "a1", accepted(&trade, 5));
        assert_eq!((rig.sides(), status(&rig)), ((0.0, 0), "accepted".into()));
    }

    #[test]
    fn the_gain_on_the_dollars_that_stay_is_paid_before_a_late_answer() {
        let (mut rig, trade) = sold_dollars_before_a_rise(2_500);
        // $27.50 against $25.00, not $55.00 against $50.00.
        assert_eq!(gain_paid(&mut rig), [2_272]);
        answer(&mut rig, "a1", accepted(&trade, 5));
        assert_eq!(rig.sides(), (25.0, 25_000 - 2_272));
    }

    #[test]
    fn the_rest_of_the_gain_is_paid_when_the_trade_is_rejected() {
        let (mut rig, trade) = sold_dollars_before_a_rise(2_500);
        assert_eq!(gain_paid(&mut rig), [2_272]);
        answer(&mut rig, "a1", rejected(&trade, "unsafe_allocation"));
        rig.wait(3_600);
        rig.wallet.tick();
        // $55.00 against $50.00.
        assert_eq!(gain_paid(&mut rig).iter().sum::<u64>(), 4_545);
    }

    #[test]
    fn a_rejection_leaves_the_books_and_shows_fixed_text() {
        let mut rig = Rig::with_channel();
        let trade = sell(&mut rig);
        fee_paid(&mut rig, &trade);
        answer(&mut rig, "a1", rejected(&trade, "quote_deviation"));
        assert_eq!(rig.sides(), (50.0, 50_000));
        assert_eq!(status(&rig), "rejected");
        let message = "The market moved outside the quote range. Refresh and retry.".to_string();
        assert_eq!(
            rig.wallet.take_notices(),
            [Notice::TradeRejected { message }]
        );
        rig.wallet.place_trade(Side::Sell, 1_000, PRICE).unwrap();
    }

    #[test]
    fn a_second_answer_changes_nothing() {
        for accepted_first in [true, false] {
            let mut rig = Rig::with_channel();
            let trade = sell(&mut rig);
            let mut answers = [accepted(&trade, 5), rejected(&trade, "quote_deviation")];
            if !accepted_first {
                answers.reverse();
            }
            let [first, second] = answers;
            answer(&mut rig, "a1", first);
            let before = (rig.sides(), status(&rig), rig.wallet.take_notices().len());
            answer(&mut rig, "a2", second);
            assert_eq!((rig.sides(), status(&rig)), (before.0, before.1));
            assert_eq!((before.2, rig.wallet.take_notices()), (1, vec![]));
        }
    }

    #[test]
    fn an_answer_that_names_other_terms_is_ignored() {
        let changes: [(&str, Value); 4] = [
            ("trade_id", json!("1".repeat(64))),
            ("trade_payment_id", json!("1".repeat(64))),
            ("request_hash", json!("1".repeat(64))),
            ("expected_usd", json!(70.0)),
        ];
        for (key, value) in changes {
            let mut rig = Rig::with_channel();
            let trade = sell(&mut rig);
            let mut payload = accepted(&trade, 5);
            payload[key] = value;
            answer(&mut rig, "a1", payload);
            assert_eq!(
                (rig.sides(), status(&rig)),
                ((50.0, 50_000), "sent".to_string()),
                "{key}"
            );
            assert_eq!(rig.db.saved_work().unwrap(), 0);
        }
    }

    #[test]
    fn an_accepted_trade_older_than_the_books_only_closes_the_trade() {
        let mut rig = Rig::with_channel();
        let trade = sell(&mut rig);
        let newer = json!({"type": "SYNC_V1", "channel_id": "aa".repeat(32), "user_channel_id": "99", "expected_usd": 40.0, "backing_sats": 40_000, "sync_version": 6});
        answer(&mut rig, "s6", newer);
        assert_eq!(rig.sides(), (40.0, 40_000));
        answer(&mut rig, "a1", accepted(&trade, 5));
        assert_eq!(
            (rig.sides(), status(&rig)),
            ((40.0, 40_000), "accepted".to_string())
        );
    }

    #[test]
    fn a_result_above_the_balance_waits_and_is_then_followed_as_far_as_it_goes() {
        let mut rig = Rig::with_channel();
        let trade = sell(&mut rig);
        rig.node.set_balance(55_000);
        answer(&mut rig, "a1", accepted(&trade, 5));
        assert_eq!(status(&rig), "sent");
        rig.wait(299);
        rig.wallet.tick();
        assert_eq!(status(&rig), "sent");
        rig.wait(1);
        rig.wallet.tick();
        assert_eq!(status(&rig), "accepted");
        assert_eq!(rig.sides().1, 55_000);
        assert!((rig.sides().0 - 59.9).abs() < 1e-9);
    }

    #[test]
    fn a_result_that_waited_behind_a_stuck_payment_ends_as_the_lsps() {
        for held in [60, 301, 3_600] {
            let mut rig = Rig::with_channel();
            rig.wallet.place_trade(Side::Sell, 10_000, PRICE).unwrap();
            let trade = trade(&rig);
            rig.node.set_balance(199_000);
            fee_paid(&mut rig, &trade);
            let payment_id = "cd".repeat(32);
            let to = Destination::Invoice {
                text: "invoice".into(),
                payment_id: payment_id.clone(),
                msat: None,
                expires_at: rig.time() + 86_400,
            };
            let review = rig.wallet.review_send(&to, Some(100_000)).unwrap();
            rig.wallet.send(&review).unwrap();
            rig.node.set_balance(99_000);
            rig.node.with(|node| node.in_flight = true);
            // The LSP accepted the trade when the balance was 199,000 sats.
            let mut result = accepted(&trade, 1);
            result["backing_sats"] = json!(149_000);
            answer(&mut rig, "a1", result);
            rig.wait(held);
            rig.wallet.tick();
            rig.node.with(|node| node.in_flight = false);
            rig.push(NodeEvent::PaymentSucceeded {
                payment_id,
                fee_msat: Some(0),
            });
            rig.wallet.tick();
            // The payment took 50,000 sats more than the bitcoin side had.
            let payload = json!({"type": "SYNC_V1", "channel_id": "aa".repeat(32), "user_channel_id": "99", "expected_usd": 99.0, "backing_sats": 99_000, "sync_version": 2});
            answer(&mut rig, "s2", payload);
            rig.wait(301);
            rig.wallet.tick();
            assert_eq!(rig.sides(), (99.0, 99_000), "held for {held} seconds");
            assert_eq!(status(&rig), "accepted");
        }
    }

    #[test]
    fn a_result_above_the_balance_waits_for_a_splice_to_end() {
        let mut rig = Rig::with_channel();
        let trade = sell(&mut rig);
        rig.splice("1f");
        rig.node.set_balance(55_000);
        answer(&mut rig, "a1", accepted(&trade, 5));
        rig.wait(600);
        rig.wallet.tick();
        assert_eq!(status(&rig), "sent");
        rig.splice_final("1f", 200_000);
        assert_eq!(status(&rig), "accepted");
        assert_eq!(rig.sides().1, trade.new_backing_sats);
    }

    #[test]
    fn a_refused_fee_payment_ends_the_trade() {
        let mut rig = Rig::with_channel();
        rig.node.with(|node| {
            node.keysend_answers
                .push_back(Err(SendFailure::NotSent("no route".to_string())))
        });
        let refused = rig
            .wallet
            .place_trade(Side::Sell, 1_000, PRICE)
            .unwrap_err();
        assert_eq!(refused, TradeRefusal::NotSent);
        assert_eq!(status(&rig), "send_failed");
        sell(&mut rig);
    }

    #[test]
    fn a_fee_payment_that_fails_later_ends_the_trade() {
        let mut rig = Rig::with_channel();
        let trade = sell(&mut rig);
        rig.push(NodeEvent::PaymentFailed {
            payment_id: trade.fee_payment_id,
            reason: None,
        });
        assert_eq!(status(&rig), "send_failed");
        assert!(matches!(
            rig.wallet.take_notices()[..],
            [Notice::TradeFailed { .. }]
        ));
        assert_eq!(rig.sides(), (50.0, 50_000));
        sell(&mut rig);
    }

    #[test]
    fn an_unknown_send_is_not_a_failed_trade() {
        let mut rig = Rig::with_channel();
        rig.node.with(|node| {
            node.keysend_answers
                .push_back(Err(SendFailure::Unknown("not saved".to_string())))
        });
        let trade = sell(&mut rig);
        assert_eq!(trade.status, "sent");
        assert_eq!(
            rig.wallet.place_trade(Side::Sell, 1_000, PRICE),
            Err(TradeRefusal::Unresolved)
        );
        answer(&mut rig, "a1", accepted(&trade, 5));
        assert_eq!(status(&rig), "accepted");
    }

    #[test]
    fn a_crash_before_the_fee_frees_trading_again() {
        let mut rig = Rig::with_channel();
        let trade = sell(&mut rig);
        rig.db
            .set_trade_status(&trade.trade_id, "prepared", None, rig.time())
            .unwrap();
        rig.restart();
        rig.wait(119);
        rig.wallet.tick();
        assert_eq!(
            rig.wallet.place_trade(Side::Sell, 1_000, PRICE),
            Err(TradeRefusal::Unresolved)
        );
        rig.wait(1);
        rig.wallet.tick();
        assert_eq!(status(&rig), "never_sent");
        // The fee had left after all: the signed answer still counts.
        answer(&mut rig, "a1", accepted(&trade, 5));
        assert_eq!(status(&rig), "accepted");
        assert_eq!(rig.sides().1, 59_900);
    }

    #[test]
    fn a_crash_after_the_fee_waits_for_the_answer() {
        let mut rig = Rig::with_channel();
        let trade = sell(&mut rig);
        rig.db
            .set_trade_status(&trade.trade_id, "prepared", None, rig.time())
            .unwrap();
        let view = PaymentView {
            state: PaymentState::Succeeded,
            amount_msat: None,
            fee_msat: None,
        };
        rig.node.with(|node| {
            node.payments.insert(trade.fee_payment_id.clone(), view);
        });
        rig.restart();
        rig.wait(120);
        rig.wallet.tick();
        assert_eq!(status(&rig), "fee_paid");
    }

    #[test]
    fn no_answer_for_15_minutes_is_uncertain_and_a_late_one_still_counts() {
        let mut rig = Rig::with_channel();
        let trade = sell(&mut rig);
        fee_paid(&mut rig, &trade);
        rig.wait(899);
        rig.wallet.tick();
        assert_eq!(status(&rig), "fee_paid");
        rig.wait(1);
        rig.wallet.tick();
        assert_eq!(
            (status(&rig), rig.wallet.take_notices()),
            ("uncertain".to_string(), vec![Notice::TradeUncertain])
        );
        assert_eq!(
            rig.wallet.place_trade(Side::Sell, 1_000, PRICE),
            Err(TradeRefusal::Unresolved)
        );
        answer(&mut rig, "a1", accepted(&trade, 5));
        assert_eq!(status(&rig), "accepted");
    }

    #[test]
    fn an_answer_that_never_comes_blocks_trading_for_two_weeks_not_forever() {
        let mut rig = Rig::with_channel();
        let trade = sell(&mut rig);
        fee_paid(&mut rig, &trade);
        rig.wait(14 * 86_400);
        rig.wallet.tick();
        assert_eq!(
            rig.wallet.place_trade(Side::Sell, 1_000, PRICE),
            Err(TradeRefusal::Unresolved)
        );
        rig.wait(1);
        rig.wallet.tick();
        assert_eq!(status(&rig), "unanswered");
        sell(&mut rig);
    }

    #[test]
    fn a_trade_is_refused_before_anything_is_sent() {
        let cases: [(TradeRefusal, fn(&mut Rig)); 7] = [
            (TradeRefusal::NoChannel, |rig| {
                rig.node.with(|node| node.channels.clear())
            }),
            (TradeRefusal::LspOffline, |rig| {
                rig.node.with(|node| node.channels[0].usable = false)
            }),
            (TradeRefusal::NoPrice, |rig| rig.price.set(None)),
            (TradeRefusal::PriceMoved, |rig| {
                rig.price.set(Some(100_501.0))
            }),
            (TradeRefusal::NoAmount, |_| ()),
            (TradeRefusal::Settling, |rig| {
                // A send is on its way, and nobody knows yet whether it takes from the USD side.
                rig.node.with(|node| node.in_flight = true);
            }),
            (TradeRefusal::Settling, |rig| {
                rig.price.set(Some(110_000.0));
                rig.wallet.tick();
                rig.price.set(Some(PRICE));
            }),
        ];
        for (expected, prepare) in cases {
            let mut rig = Rig::with_channel();
            prepare(&mut rig);
            let sent = rig.node.sent().len();
            let cents = if expected == TradeRefusal::NoAmount {
                0
            } else {
                1_000
            };
            assert_eq!(
                rig.wallet.place_trade(Side::Sell, cents, PRICE),
                Err(expected.clone())
            );
            assert_eq!(
                (rig.node.sent().len(), rig.db.trades(10).unwrap().len()),
                (sent, 0),
                "{expected}"
            );
        }
    }

    #[test]
    fn a_saved_target_change_comes_before_a_new_trade() {
        let mut rig = Rig::with_channel();
        rig.price.set(None);
        let sync = json!({"type": "SYNC_V1", "channel_id": "aa".repeat(32), "user_channel_id": "99", "expected_usd": 40.0, "backing_sats": 40_000, "sync_version": 6});
        answer(&mut rig, "s6", sync);
        rig.price.set(Some(PRICE));
        let trade = sell(&mut rig);
        assert_eq!(
            (trade.old_expected_usd, trade.old_backing_sats),
            (40.0, 40_000)
        );
    }

    #[test]
    fn buying_everything_back_closes_the_usd_side() {
        let mut rig = Rig::with_channel();
        rig.wallet.place_trade(Side::Buy, 5_000, PRICE).unwrap();
        let trade = trade(&rig);
        fee_paid(&mut rig, &trade);
        answer(&mut rig, "a1", accepted(&trade, 5));
        assert_eq!(rig.sides(), (0.0, 0));
        assert_eq!(rig.wallet.snapshot().unwrap().open_trade, None);
    }

    #[test]
    fn the_snapshot_shows_the_open_trade() {
        let mut rig = Rig::with_channel();
        let trade = sell(&mut rig);
        assert_eq!(rig.wallet.snapshot().unwrap().open_trade, Some(trade));
    }
}
