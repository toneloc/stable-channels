//! What arrives over Lightning: stability payments, the LSP's messages and ordinary bitcoin.
//!
//! Everything is saved first and applied when it can be, so no event waits for a price or a balance.

use super::Wallet;
use crate::control::{ControlMessage, Signed, Sync};
use crate::money::{stability_credit, sync_backing, SyncInput, SyncOutcome};
use crate::snapshot::Notice;
use crate::store::payments::{self, Payment};
use crate::store::settle::{self, InboxRow, StabilityIn};
use crate::store::{Change, Result, StoreError};
use serde_json::json;
use stable_channels::audit::audit_event;
use stable_channels::constants::{
    MAX_SIGNED_STABILITY_TLV_VALUE_BYTES, SIGNED_STABILITY_TLV_TYPE, STABLE_CHANNEL_TLV_TYPE,
    TRADE_RESPONSE_RETRY_WINDOW_SECS,
};
use stable_channels::stable::{
    parse_stability_payment_payload, parse_stability_signed_envelope, stability_payment_is_fresh,
    StabilityPaymentDirection, StabilityPaymentPayload,
};

/// Ordinary LSP messages travel on a payment of exactly this size.
const MESSAGE_MSAT: u64 = 1;

impl Wallet {
    pub(super) fn payment_received(
        &mut self,
        payment_id: &str,
        amount_msat: u64,
        records: &[(u64, Vec<u8>)],
    ) -> Result<()> {
        let record = |kind| {
            records
                .iter()
                .find(|record| record.0 == kind)
                .map(|record| &record.1[..])
        };
        if let Some(payload) = record(SIGNED_STABILITY_TLV_TYPE)
            .and_then(|raw| self.stability_message(raw, amount_msat))
        {
            if self.save_stability(payment_id, &payload)? {
                return Ok(());
            }
        }
        if let Some(raw) = record(STABLE_CHANNEL_TLV_TYPE) {
            self.save_message(payment_id, amount_msat, raw)?;
        }
        if amount_msat < 1000 {
            return Ok(());
        }
        let row = self.received("lightning", payment_id, amount_msat);
        if self.db.write(|tx| payments::insert(tx, &row))? {
            self.notices.push(Notice::PaymentReceived {
                sats: amount_msat / 1000,
            });
        }
        Ok(())
    }

    /// Applies what was saved earlier and can be applied now, oldest first.
    pub(super) fn apply_saved_work(&mut self) -> Result<()> {
        // A stability payment on its way is about to change the backing, so other changes of the books wait for it.
        let held = self.db.unanswered_out()?.is_some();
        if !held {
            self.apply_credits()?;
        }
        for row in self.db.waiting_messages()? {
            self.apply_message(&row, held)?;
        }
        Ok(())
    }

    /// The signed facts of a stability payment, or None when any of them does not hold.
    fn stability_message(&self, raw: &[u8], amount_msat: u64) -> Option<StabilityPaymentPayload> {
        if raw.len() > MAX_SIGNED_STABILITY_TLV_VALUE_BYTES {
            return None;
        }
        let envelope = parse_stability_signed_envelope(std::str::from_utf8(raw).ok()?)?;
        let payload = parse_stability_payment_payload(&envelope.payload)?;
        let books = self.db.books().ok()??;
        let holds = payload.direction == StabilityPaymentDirection::LspToUser
            && payload.amount_msat == amount_msat
            && payload.channel_id == books.channel_id
            && stability_payment_is_fresh(&payload, self.now().max(0) as u64)
            && self.node.verify(
                envelope.payload.as_bytes(),
                &envelope.signature,
                &books.lsp_node_id,
            );
        if !holds {
            audit_event(
                "STABILITY_MESSAGE_REFUSED",
                json!({"settlement_id": payload.settlement_id}),
            );
        }
        holds.then_some(payload)
    }

    /// False when this settlement already came with another payment, which makes the new one ordinary bitcoin.
    fn save_stability(&self, payment_id: &str, payload: &StabilityPaymentPayload) -> Result<bool> {
        let Some(books) = self.db.books()? else {
            return Ok(false);
        };
        let credit = StabilityIn {
            settlement_id: payload.settlement_id.clone(),
            payment_id: payment_id.to_string(),
            user_channel_id: books.user_channel_id,
            sats: payload.amount_msat / 1000,
        };
        let row = self.received("stability", payment_id, payload.amount_msat);
        self.db.write(|tx| {
            if !settle::save_in(tx, &credit, self.now())? {
                return Ok(
                    settle::in_payment(tx, &credit.settlement_id)?.as_deref() == Some(payment_id)
                );
            }
            payments::insert(tx, &row)?;
            Ok(true)
        })
    }

    fn apply_credits(&self) -> Result<()> {
        for credit in self.db.waiting_credits()? {
            let now = self.now();
            let price = self.prices.trusted();
            let applied = self.db.change_books(&credit.user_channel_id, "STABILITY_RECEIVED", now, |tx, books| {
                let backing = price
                    .and_then(|price| stability_credit(books.backing_sats, books.expected_usd, price, credit.sats));
                let Some(backing) = backing else { return Ok(Change::Leave(())) };
                books.backing_sats = backing;
                settle::credit_done(tx, &credit.settlement_id, now)?;
                Ok(Change::Write((), json!({"settlement_id": credit.settlement_id, "sats": credit.sats, "price": price})))
            });
            match applied {
                Err(StoreError::NoChannel) => self
                    .db
                    .write(|tx| settle::credit_done(tx, &credit.settlement_id, now))?,
                other => other?,
            }
        }
        Ok(())
    }

    /// Checks who signed a message and which channel it is for, then keeps its exact text.
    fn save_message(&self, payment_id: &str, amount_msat: u64, raw: &[u8]) -> Result<()> {
        let refuse = |why: &str| {
            audit_event(
                "LSP_MESSAGE_REFUSED",
                json!({"payment_id": payment_id, "why": why}),
            )
        };
        let Some(signed) = Signed::parse(raw) else {
            refuse("unreadable");
            return Ok(());
        };
        let Some(message) = signed.message() else {
            refuse("not a message this wallet knows");
            return Ok(());
        };
        let Some(books) = self
            .db
            .books()?
            .filter(|books| books.channel_id == message.channel_id())
        else {
            refuse("not for the open channel");
            return Ok(());
        };
        if message.trade().is_none() && amount_msat != MESSAGE_MSAT {
            refuse("wrong amount");
            return Ok(());
        }
        if !self.node.verify(
            signed.payload.as_bytes(),
            &signed.signature,
            &books.lsp_node_id,
        ) {
            refuse("not signed by the LSP");
            return Ok(());
        }
        self.db.write(|tx| {
            settle::save_message(
                tx,
                payment_id,
                &books.user_channel_id,
                &signed.payload,
                self.now(),
            )
        })
    }

    fn apply_message(&mut self, row: &InboxRow, held: bool) -> Result<()> {
        let message = Signed {
            payload: row.payload.clone(),
            signature: String::new(),
        }
        .message();
        let too_old = (self.now() - row.received_at) > TRADE_RESPONSE_RETRY_WINDOW_SECS as i64;
        let outcome = match message {
            Some(ControlMessage::Sync(_)) if held => None,
            Some(ControlMessage::Sync(sync)) if sync.trade.is_none() => {
                match self.apply_sync(row, &sync) {
                    Err(StoreError::NoChannel) => Some("channel closed"),
                    other => other?,
                }
            }
            Some(answer) => self.apply_answer(row, &answer)?,
            None => Some("unreadable"),
        };
        match outcome.or(too_old.then_some("too old")) {
            Some(outcome) => self
                .db
                .write(|tx| settle::message_done(tx, row.id, outcome, self.now())),
            None => Ok(()),
        }
    }

    /// None while it cannot be applied yet.
    fn apply_sync(&self, row: &InboxRow, sync: &Sync) -> Result<Option<&'static str>> {
        // An undecided send hides sats that may come back, and the lowest balance would cut the backing for good.
        let hidden = self.undecided()?;
        let splice = self.splice_pending()?;
        let Some((_, live)) = self.open_channel()? else {
            return Ok(self.db.books()?.is_none().then_some("channel closed"));
        };
        let now = self.now();
        let price = self.prices.trusted();
        self.db.change_books(
            &row.user_channel_id,
            "SYNC_APPLIED",
            self.now(),
            |tx, books| {
                if sync.sync_version <= books.sync_version {
                    return Ok(Change::Leave(Some("out of date")));
                }
                if hidden {
                    return Ok(Change::Leave(None));
                }
                let outcome = sync_backing(&SyncInput {
                    target_usd: sync.expected_usd,
                    peer_backing: sync.backing_sats,
                    live_sats: live.receiver_sats,
                    price,
                    expected_usd: books.expected_usd,
                    backing_sats: books.backing_sats,
                    answers_waiting_send: settle::is_waiting(tx, &books.user_channel_id, now)?,
                });
                let SyncOutcome::Backing(backing) = outcome else {
                    return Ok(Change::Leave(None));
                };
                // Cut to a balance that a splice shows too low.
                if splice && backing == live.receiver_sats {
                    return Ok(Change::Leave(None));
                }
                books.expected_usd = sync.expected_usd;
                books.backing_sats = backing;
                books.sync_version = sync.sync_version;
                settle::stop_waiting(tx, &books.user_channel_id, sync.sync_version)?;
                Ok(Change::Write(
                    Some("applied"),
                    json!({"lsp_backing_sats": sync.backing_sats, "price": price}),
                ))
            },
        )
    }

    fn received(&self, kind: &str, payment_id: &str, amount_msat: u64) -> Payment {
        Payment {
            payment_id: payment_id.to_string(),
            kind: kind.to_string(),
            direction: "received".to_string(),
            status: "completed".to_string(),
            amount_msat,
            fee_msat: 0,
            price: self.prices.trusted(),
            usd_deducted: None,
            destination: None,
            txid: None,
            height: None,
            created_at: self.now(),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::fake::{channel_closed, fake_signature, LSP};
    use crate::node::*;
    use crate::snapshot::Notice;
    use crate::wallet::tests::Rig;
    use serde_json::{json, Value};
    use stable_channels::constants::{SIGNED_STABILITY_TLV_TYPE, STABLE_CHANNEL_TLV_TYPE};

    fn signed_by(payload: &str, signer: &str) -> Vec<u8> {
        json!({"payload": payload, "signature": fake_signature(payload.as_bytes(), signer)})
            .to_string()
            .into_bytes()
    }

    fn receive(rig: &mut Rig, id: &str, amount_msat: u64, record: Option<(u64, Vec<u8>)>) {
        rig.push(NodeEvent::PaymentReceived {
            payment_id: id.to_string(),
            amount_msat,
            records: record.into_iter().collect(),
        });
    }

    fn sync_payload(expected_usd: f64, backing_sats: u64, version: u64) -> Value {
        json!({"type": "SYNC_V1", "channel_id": "aa".repeat(32), "user_channel_id": "99", "expected_usd": expected_usd, "backing_sats": backing_sats, "sync_version": version})
    }

    fn sync(rig: &mut Rig, expected_usd: f64, backing_sats: u64, version: u64) {
        let record = signed_by(
            &sync_payload(expected_usd, backing_sats, version).to_string(),
            LSP,
        );
        receive(
            rig,
            &format!("sync-{version}"),
            1,
            Some((STABLE_CHANNEL_TLV_TYPE, record)),
        );
    }

    fn stability_payload(rig: &Rig, settlement: &str, sats: u64) -> Value {
        let now = rig.time();
        json!({"type": "STABILITY_PAYMENT_V1", "settlement_id": settlement.repeat(64), "channel_id": "aa".repeat(32), "amount_msat": sats * 1000,
            "direction": "lsp_to_user", "expected_usd": 50.0, "created_at": now, "expires_at": now + 14 * 86_400})
    }

    fn stability(rig: &mut Rig, id: &str, settlement: &str, sats: u64) {
        let record = signed_by(&stability_payload(rig, settlement, sats).to_string(), LSP);
        receive(
            rig,
            id,
            sats * 1000,
            Some((SIGNED_STABILITY_TLV_TYPE, record)),
        );
    }

    #[test]
    fn an_ordinary_payment_is_bitcoin() {
        let mut rig = Rig::with_channel();
        rig.node.set_balance(210_000);
        receive(&mut rig, "p1", 10_000_000, None);
        assert_eq!(rig.sides(), (50.0, 50_000));
        assert_eq!(
            rig.wallet.take_notices(),
            [Notice::PaymentReceived { sats: 10_000 }]
        );
        receive(&mut rig, "p1", 10_000_000, None);
        assert_eq!(rig.wallet.take_notices(), []);
        let history = rig.db.payments(10).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(
            (
                history[0].kind.as_str(),
                history[0].direction.as_str(),
                history[0].price
            ),
            ("lightning", "received", Some(100_000.0))
        );
    }

    #[test]
    fn a_stability_payment_holds_the_usd_side_up() {
        let mut rig = Rig::with_channel();
        rig.price.set(Some(90_000.0));
        rig.node.set_balance(205_555);
        stability(&mut rig, "p1", "1", 5_555);
        assert_eq!(rig.sides(), (50.0, 55_555));
        let history = rig.db.payments(10).unwrap();
        assert_eq!(
            (history[0].kind.as_str(), history[0].direction.as_str()),
            ("stability", "received")
        );
        assert_eq!(
            rig.wallet.take_notices(),
            [],
            "it is not a payment somebody made"
        );
    }

    #[test]
    fn the_same_settlement_is_credited_once() {
        let mut rig = Rig::with_channel();
        rig.price.set(Some(80_000.0));
        rig.node.set_balance(212_000);
        stability(&mut rig, "p1", "1", 6_000);
        stability(&mut rig, "p1", "1", 6_000);
        rig.restart();
        stability(&mut rig, "p1", "1", 6_000);
        assert_eq!(rig.sides(), (50.0, 56_000));
        // The same signed message on another payment is bitcoin, not a second credit.
        stability(&mut rig, "p2", "1", 6_000);
        assert_eq!(rig.sides(), (50.0, 56_000));
        let kinds: Vec<_> = rig
            .db
            .payments(10)
            .unwrap()
            .into_iter()
            .map(|row| row.kind)
            .collect();
        assert_eq!(kinds, ["lightning", "stability"]);
    }

    #[test]
    fn a_stability_payment_without_a_price_is_credited_later() {
        let mut rig = Rig::with_channel();
        rig.price.set(None);
        rig.node.set_balance(205_555);
        stability(&mut rig, "p1", "1", 5_555);
        assert_eq!(rig.sides(), (50.0, 50_000));
        assert_eq!(
            rig.unhandled(),
            0,
            "it is saved, so nothing waits behind it"
        );
        rig.restart();
        rig.price.set(Some(90_000.0));
        rig.wallet.tick();
        rig.wallet.tick();
        assert_eq!(rig.sides(), (50.0, 55_555));
    }

    #[test]
    fn a_credit_is_given_while_the_books_are_above_the_balance() {
        let mut rig = Rig::with_channel();
        rig.price.set(Some(90_000.0));
        // A withdrawal the books have not seen yet took most of the channel.
        rig.node.set_balance(45_000);
        rig.node.with(|node| node.in_flight = true);
        stability(&mut rig, "p1", "1", 5_000);
        assert_eq!(rig.sides(), (50.0, 55_000));
    }

    #[test]
    fn a_stability_payment_that_does_not_check_out_is_ordinary_bitcoin() {
        let breaks: [(&str, fn(&mut Value)); 5] = [
            ("another channel", |p| {
                p["channel_id"] = json!("bb".repeat(32))
            }),
            ("another amount", |p| p["amount_msat"] = json!(7_000_000)),
            ("the wrong direction", |p| {
                p["direction"] = json!("user_to_lsp")
            }),
            ("expired", |p| {
                p["created_at"] = json!(1_700_000_000);
                p["expires_at"] = json!(1_700_000_100);
            }),
            ("another type", |p| {
                p["type"] = json!("STABILITY_PAYMENT_V2")
            }),
        ];
        for (name, change) in breaks {
            let mut rig = Rig::with_channel();
            rig.price.set(Some(90_000.0));
            let mut payload = stability_payload(&rig, "1", 5_000);
            change(&mut payload);
            let record = signed_by(&payload.to_string(), LSP);
            receive(
                &mut rig,
                "p1",
                5_000_000,
                Some((SIGNED_STABILITY_TLV_TYPE, record)),
            );
            assert_eq!(rig.sides(), (50.0, 50_000), "{name}");
            assert_eq!(rig.db.payments(10).unwrap()[0].kind, "lightning", "{name}");
        }
        let mut rig = Rig::with_channel();
        rig.price.set(Some(90_000.0));
        let forged = signed_by(
            &stability_payload(&rig, "1", 5_000).to_string(),
            "03someone",
        );
        receive(
            &mut rig,
            "p1",
            5_000_000,
            Some((SIGNED_STABILITY_TLV_TYPE, forged)),
        );
        assert_eq!(rig.sides(), (50.0, 50_000));
        assert_eq!(
            rig.wallet.take_notices(),
            [Notice::PaymentReceived { sats: 5_000 }]
        );
    }

    #[test]
    fn a_sync_moves_the_usd_side_and_stays_out_of_the_history() {
        let mut rig = Rig::with_channel();
        sync(&mut rig, 40.0, 40_000, 5);
        assert_eq!(rig.sides(), (40.0, 40_000));
        assert_eq!(rig.books().sync_version, 5);
        assert!(rig.db.payments(10).unwrap().is_empty());
        assert_eq!(rig.wallet.take_notices(), []);
    }

    #[test]
    fn an_old_or_repeated_sync_changes_nothing() {
        let mut rig = Rig::with_channel();
        sync(&mut rig, 40.0, 40_000, 5);
        rig.set_books(45.0, 45_000);
        sync(&mut rig, 40.0, 40_000, 5);
        sync(&mut rig, 30.0, 30_000, 4);
        let copy = signed_by(&sync_payload(40.0, 40_000, 5).to_string(), LSP);
        receive(&mut rig, "copy", 1, Some((STABLE_CHANNEL_TLV_TYPE, copy)));
        assert_eq!(rig.sides(), (45.0, 45_000));
        assert_eq!(rig.books().sync_version, 5);
        assert_eq!(rig.unhandled(), 0);
    }

    #[test]
    fn a_sync_with_a_wrong_signature_channel_or_amount_is_ignored() {
        let mut rig = Rig::with_channel();
        let good = sync_payload(40.0, 40_000, 5).to_string();
        let mut elsewhere = sync_payload(40.0, 40_000, 5);
        elsewhere["channel_id"] = json!("bb".repeat(32));
        let cases = [
            ("a stranger", 1, signed_by(&good, "03someone")),
            ("another channel", 1, signed_by(&elsewhere.to_string(), LSP)),
            ("2 msat", 2, signed_by(&good, LSP)),
            ("not JSON", 1, b"hello".to_vec()),
        ];
        for (index, (name, amount, record)) in cases.into_iter().enumerate() {
            receive(
                &mut rig,
                &format!("p{index}"),
                amount,
                Some((STABLE_CHANNEL_TLV_TYPE, record)),
            );
            assert_eq!(rig.sides(), (50.0, 50_000), "{name}");
            assert_eq!(rig.unhandled(), 0, "{name}");
        }
        // Money that came with a broken message is still the user's.
        receive(
            &mut rig,
            "p9",
            3_000_000,
            Some((STABLE_CHANNEL_TLV_TYPE, b"hello".to_vec())),
        );
        assert_eq!(rig.db.payments(10).unwrap().len(), 1);
    }

    #[test]
    fn a_sync_without_a_price_waits_and_applies_later() {
        let mut rig = Rig::with_channel();
        rig.price.set(None);
        sync(&mut rig, 40.0, 40_000, 5);
        sync(&mut rig, 45.0, 45_000, 6);
        assert_eq!(rig.sides(), (50.0, 50_000));
        assert_eq!(rig.unhandled(), 0);
        rig.restart();
        rig.price.set(Some(100_000.0));
        rig.wallet.tick();
        assert_eq!(rig.sides(), (45.0, 45_000));
        assert_eq!(rig.books().sync_version, 6);
    }

    #[test]
    fn nothing_waits_behind_a_message_that_cannot_be_applied() {
        let mut rig = Rig::with_channel();
        rig.price.set(None);
        sync(&mut rig, 40.0, 40_000, 5);
        receive(&mut rig, "p1", 10_000_000, None);
        assert_eq!(
            rig.wallet.take_notices(),
            [Notice::PaymentReceived { sats: 10_000 }]
        );
        // A later message that needs no price goes ahead, and the older one is then out of date.
        sync(&mut rig, 0.0, 0, 6);
        assert_eq!(rig.sides(), (0.0, 0));
        rig.price.set(Some(100_000.0));
        rig.wallet.tick();
        assert_eq!(rig.sides(), (0.0, 0));
    }

    #[test]
    fn a_sync_waits_for_an_unanswered_stability_payment() {
        let mut rig = Rig::with_channel();
        rig.price.set(Some(110_000.0));
        rig.wallet.tick();
        let id = payment_id_of(&rig.node.sent()[0].preimage);
        rig.node.set_balance(195_455);
        sync(&mut rig, 50.0, 45_455, 5);
        assert_eq!(rig.sides(), (50.0, 50_000));
        rig.push(NodeEvent::PaymentSucceeded {
            payment_id: id,
            fee_msat: None,
        });
        assert_eq!(rig.sides(), (50.0, 45_455));
        assert_eq!(
            rig.books().sync_version,
            5,
            "applied right after the payment, not at the next check"
        );
    }

    #[test]
    fn a_sync_waits_while_a_send_hides_part_of_the_balance() {
        let mut rig = Rig::with_channel();
        rig.node.set_balance(30_000);
        rig.node.with(|node| node.in_flight = true);
        sync(&mut rig, 50.0, 50_000, 5);
        assert_eq!(
            rig.sides(),
            (50.0, 50_000),
            "the send can still fail and give the sats back"
        );
        rig.node.set_balance(200_000);
        rig.node.with(|node| node.in_flight = false);
        rig.wallet.tick();
        assert_eq!(rig.sides(), (50.0, 50_000));
        assert_eq!(rig.books().sync_version, 5);
    }

    #[test]
    fn a_message_nobody_could_apply_is_dropped_after_two_weeks() {
        let mut rig = Rig::with_channel();
        rig.price.set(None);
        sync(&mut rig, 40.0, 40_000, 5);
        rig.wait(14 * 86_400 + 1);
        rig.wallet.tick();
        rig.price.set(Some(100_000.0));
        rig.wallet.tick();
        assert_eq!(rig.sides(), (50.0, 50_000));
    }

    #[test]
    fn messages_for_a_closed_channel_do_not_pile_up() {
        let mut rig = Rig::with_channel();
        rig.price.set(None);
        stability(&mut rig, "p1", "1", 5_000);
        sync(&mut rig, 40.0, 40_000, 5);
        rig.push(channel_closed("7", true));
        rig.price.set(Some(100_000.0));
        rig.wallet.tick();
        assert_eq!(rig.db.saved_work().unwrap(), 0);
        sync(&mut rig, 40.0, 40_000, 6);
        assert_eq!((rig.unhandled(), rig.db.saved_work().unwrap()), (0, 0));
    }
}
