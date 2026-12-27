//! Paying the LSP what the USD side gained.

use super::Wallet;
use crate::money::{accepted_backing, stability_action, unset_backing, StabilityAction};
use crate::node::{payment_id_of, Keysend, PaymentState, SendFailure};
use crate::store::payments::{self, Payment};
use crate::store::settle::{self, StabilityOut};
use crate::store::trades;
use crate::store::{Books, Change, Result, StoreError};
use serde_json::json;
use stable_channels::audit::audit_event;
use stable_channels::constants::{
    SIGNED_STABILITY_TLV_TYPE, STABILITY_MAX_LIGHTNING_SYNC_AGE_SECS,
    STABILITY_PAYMENT_AUTH_TTL_SECS, STABILITY_PAYMENT_COOLDOWN_SECS,
};
use stable_channels::stable::{
    build_stability_payment_payload, build_stability_signed_envelope, lightning_sync_is_fresh,
    new_stability_settlement_id, StabilityPaymentDirection,
};

/// How long a payment the node knows nothing about may still turn up.
pub(super) const LOST_AFTER_SECS: i64 = 120;

impl Wallet {
    /// Pays the LSP when the USD side is worth more than its target. Every early return leaves the books alone.
    pub(super) fn check_stability(&self) -> Result<()> {
        if self.db.unanswered_out()?.is_some() {
            return Ok(());
        }
        let undecided = self.undecided()?;
        let Some((books, live)) = self.open_channel()? else {
            return Ok(());
        };
        let Some(price) = self.prices.trusted() else {
            return Ok(());
        };
        // An undecided payment hides sats, and a balance below the backing means a spend is not booked yet.
        if !live.usable || undecided || books.backing_sats > live.receiver_sats {
            return Ok(());
        }
        // The LSP is about to correct the target, and a payment for the old one could not be taken back.
        if self.waits_for_lsp_books(&books)? {
            return Ok(());
        }
        let StabilityAction::Pay { mut sats } =
            stability_action(books.expected_usd, books.backing_sats, price)
        else {
            return Ok(());
        };
        // The LSP may have booked an unanswered trade already and gives nothing back: only what is owed either way is paid.
        if let Some(trade) = self
            .db
            .read(|conn| trades::open_trade(conn, &books.user_channel_id))?
        {
            let traded = accepted_backing(
                trade.new_backing_sats,
                trade.old_backing_sats,
                books.backing_sats,
                trade.old_expected_usd,
                books.expected_usd,
            );
            match stability_action(trade.new_expected_usd, traded, price) {
                StabilityAction::Pay { sats: with_trade } => sats = sats.min(with_trade),
                _ => return Ok(()),
            }
        }
        let now = self.now();
        // A payment dated in the future means the clock was set back, not that one was just made.
        let cooling =
            (0..STABILITY_PAYMENT_COOLDOWN_SECS as i64).contains(&(now - books.last_payment_at));
        let checked = lightning_sync_is_fresh(
            self.node.last_chain_check(),
            now.max(0) as u64,
            STABILITY_MAX_LIGHTNING_SYNC_AGE_SECS,
        );
        if cooling || !checked || sats == 0 || sats > live.spendable_sats {
            return Ok(());
        }
        let preimage = random_bytes()?;
        let out = StabilityOut {
            payment_id: payment_id_of(&preimage),
            settlement_id: new_stability_settlement_id(),
            user_channel_id: books.user_channel_id.clone(),
            sats,
            price,
            status: "planned".to_string(),
            created_at: now,
        };
        let created = now.max(0) as u64;
        let payload = build_stability_payment_payload(
            &out.settlement_id,
            &live.channel_id,
            sats * 1000,
            StabilityPaymentDirection::UserToLsp,
            books.expected_usd,
            created,
            created + STABILITY_PAYMENT_AUTH_TTL_SECS,
        )
        .map_err(invalid)?;
        let signature = self.node.sign(payload.as_bytes());
        let record = build_stability_signed_envelope(payload, signature)
            .map_err(invalid)?
            .into_bytes();
        // Saved with its id first, so whatever happens next the payment can be found again.
        self.db.change_books(
            &books.user_channel_id,
            "STABILITY_PLANNED",
            now,
            |tx, books| {
                settle::plan_out(tx, &out)?;
                books.last_payment_at = now;
                Ok(Change::Write(
                    (),
                    json!({"payment_id": out.payment_id, "sats": sats, "price": price}),
                ))
            },
        )?;
        let payment = Keysend {
            preimage,
            amount_msat: sats * 1000,
            to: books.lsp_node_id,
            record_type: SIGNED_STABILITY_TLV_TYPE,
            record,
        };
        let status = match self.node.keysend(&payment) {
            Ok(()) => "sent",
            Err(SendFailure::Unknown(error)) => {
                audit_event(
                    "STABILITY_SEND_UNKNOWN",
                    json!({"payment_id": out.payment_id, "error": error}),
                );
                "sent"
            }
            Err(SendFailure::NotSent(error)) => {
                audit_event(
                    "STABILITY_NOT_SENT",
                    json!({"payment_id": out.payment_id, "error": error}),
                );
                "failed"
            }
        };
        self.db
            .write(|tx| settle::set_out_status(tx, &out.payment_id, status))
    }

    /// Asks the node about a payment whose event never came.
    pub(super) fn resolve_stability(&self) -> Result<()> {
        let Some(out) = self.db.unanswered_out()? else {
            return Ok(());
        };
        match self
            .node
            .payment(&out.payment_id)
            .map(|payment| payment.state)
        {
            Some(PaymentState::Succeeded) => self.stability_landed(&out.payment_id).map(|_| ()),
            Some(PaymentState::Failed) => self.stability_failed(&out.payment_id).map(|_| ()),
            Some(PaymentState::Pending) => Ok(()),
            None if (self.now() - out.created_at).abs() < LOST_AFTER_SECS => Ok(()),
            None => {
                audit_event(
                    "STABILITY_NEVER_LEFT",
                    json!({"payment_id": out.payment_id}),
                );
                self.db
                    .write(|tx| settle::set_out_status(tx, &out.payment_id, "never_left"))
            }
        }
    }

    /// Books a stability payment that arrived. False when the payment is something else.
    pub(super) fn stability_landed(&self, payment_id: &str) -> Result<bool> {
        let Some(out) = self.db.read(|conn| settle::out_by_id(conn, payment_id))? else {
            return Ok(false);
        };
        if out.status == "succeeded" {
            return Ok(true);
        }
        let now = self.now();
        let row = Payment {
            payment_id: out.payment_id.clone(),
            kind: "stability".to_string(),
            direction: "sent".to_string(),
            status: "completed".to_string(),
            amount_msat: out.sats * 1000,
            fee_msat: 0,
            price: Some(out.price),
            usd_deducted: None,
            destination: None,
            txid: None,
            height: None,
            created_at: out.created_at,
        };
        let booked =
            self.db
                .change_books(&out.user_channel_id, "STABILITY_PAID", now, |tx, books| {
                    settle::set_out_status(tx, payment_id, "succeeded")?;
                    payments::insert(tx, &row)?;
                    books.backing_sats = books.backing_sats.saturating_sub(out.sats);
                    Ok(Change::Write(
                        (),
                        json!({"payment_id": payment_id, "sats": out.sats}),
                    ))
                });
        match booked {
            // The channel closed meanwhile: there are no books left to change.
            Err(StoreError::NoChannel) => self.db.write(|tx| {
                settle::set_out_status(tx, payment_id, "succeeded")?;
                payments::insert(tx, &row).map(|_| ())
            })?,
            other => other?,
        }
        Ok(true)
    }

    /// The books never moved for this payment, so only its state changes. False when the payment is something else.
    pub(super) fn stability_failed(&self, payment_id: &str) -> Result<bool> {
        let Some(out) = self.db.read(|conn| settle::out_by_id(conn, payment_id))? else {
            return Ok(false);
        };
        if out.status != "succeeded" {
            self.db
                .write(|tx| settle::set_out_status(tx, payment_id, "failed"))?;
        }
        Ok(true)
    }

    pub(super) fn waits_for_lsp_books(&self, books: &Books) -> Result<bool> {
        self.db
            .read(|conn| settle::is_waiting(conn, &books.user_channel_id, self.now()))
    }

    /// Gives a USD side without recorded backing its sats back.
    pub(super) fn rebuild_backing(&self) -> Result<()> {
        let undecided = self.undecided()? || self.splice_pending()?;
        let Some((books, live)) = self.open_channel()? else {
            return Ok(());
        };
        let Some(price) = self.prices.trusted() else {
            return Ok(());
        };
        if undecided
            || unset_backing(
                books.expected_usd,
                books.backing_sats,
                live.receiver_sats,
                price,
            )
            .is_none()
        {
            return Ok(());
        }
        self.db.change_books(
            &books.user_channel_id,
            "BACKING_REBUILT",
            self.now(),
            |_, books| {
                Ok(
                    match unset_backing(
                        books.expected_usd,
                        books.backing_sats,
                        live.receiver_sats,
                        price,
                    ) {
                        Some(sats) => {
                            books.backing_sats = sats;
                            Change::Write((), json!({"price": price}))
                        }
                        None => Change::Leave(()),
                    },
                )
            },
        )
    }
}

fn invalid(error: serde_json::Error) -> StoreError {
    StoreError::Invalid(error.to_string())
}

/// A fresh secret; a payment made with a guessable one could be claimed by anybody on its way.
pub(super) fn random_bytes() -> Result<[u8; 32]> {
    use ring::rand::SecureRandom;
    let mut bytes = [0u8; 32];
    ring::rand::SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| StoreError::Invalid("no secure randomness available".to_string()))?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use crate::fake::{channel_closed, fake_signature, LSP, ME};
    use crate::node::*;
    use crate::wallet::tests::Rig;
    use stable_channels::constants::SIGNED_STABILITY_TLV_TYPE;
    use stable_channels::stable::{
        parse_stability_payment_payload, parse_stability_signed_envelope, StabilityPaymentDirection,
    };

    /// $50.00 held by 50,000 sats, now worth $55.00: 4,545 sats belong to the LSP.
    fn above_par() -> Rig {
        let rig = Rig::with_channel();
        rig.price.set(Some(110_000.0));
        rig
    }

    fn succeed(rig: &mut Rig, payment_id: &str) {
        rig.push(NodeEvent::PaymentSucceeded {
            payment_id: payment_id.to_string(),
            fee_msat: Some(0),
        });
    }

    fn fail(rig: &mut Rig, payment_id: &str) {
        rig.push(NodeEvent::PaymentFailed {
            payment_id: payment_id.to_string(),
            reason: None,
        });
    }

    fn sent_id(rig: &Rig, index: usize) -> String {
        payment_id_of(&rig.node.sent()[index].preimage)
    }

    fn known(rig: &Rig, payment_id: &str, state: PaymentState) {
        let view = PaymentView {
            state,
            amount_msat: Some(4_545_000),
            fee_msat: Some(0),
        };
        rig.node.with(|node| {
            node.payments.insert(payment_id.to_string(), view);
        });
    }

    #[test]
    fn the_payment_is_signed_for_this_channel_and_amount() {
        let mut rig = above_par();
        rig.wallet.tick();
        let sent = rig.node.sent();
        assert_eq!(sent.len(), 1);
        assert_eq!((sent[0].amount_msat, sent[0].to.as_str()), (4_545_000, LSP));
        assert_eq!(sent[0].record_type, SIGNED_STABILITY_TLV_TYPE);
        let envelope =
            parse_stability_signed_envelope(std::str::from_utf8(&sent[0].record).unwrap()).unwrap();
        assert_eq!(
            envelope.signature,
            fake_signature(envelope.payload.as_bytes(), ME)
        );
        let payload = parse_stability_payment_payload(&envelope.payload).unwrap();
        assert_eq!(
            (payload.amount_msat, payload.expected_usd),
            (4_545_000, 50.0)
        );
        assert_eq!(payload.direction, StabilityPaymentDirection::UserToLsp);
        assert_eq!(payload.channel_id, "aa".repeat(32));
        assert_eq!(
            (payload.created_at, payload.expires_at),
            (rig.time() as u64, rig.time() as u64 + 14 * 86_400)
        );
    }

    #[test]
    fn the_books_change_only_when_the_payment_lands() {
        let mut rig = above_par();
        rig.wallet.tick();
        assert_eq!(rig.sides(), (50.0, 50_000));
        rig.node.set_balance(195_455);
        let id = sent_id(&rig, 0);
        succeed(&mut rig, &id);
        assert_eq!(rig.sides(), (50.0, 45_455));
        // The same event again, also after a restart, changes nothing.
        succeed(&mut rig, &id);
        rig.restart();
        succeed(&mut rig, &id);
        assert_eq!(rig.sides(), (50.0, 45_455));
        let history = rig.db.payments(10).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(
            (
                history[0].kind.as_str(),
                history[0].direction.as_str(),
                history[0].amount_msat
            ),
            ("stability", "sent", 4_545_000)
        );
    }

    #[test]
    fn a_failed_payment_changes_nothing() {
        let mut rig = above_par();
        rig.wallet.tick();
        let id = sent_id(&rig, 0);
        fail(&mut rig, &id);
        assert_eq!(rig.sides(), (50.0, 50_000));
        assert!(rig.db.payments(10).unwrap().is_empty());
        rig.wait(119);
        rig.wallet.tick();
        assert_eq!(rig.node.sent().len(), 1);
        rig.wait(1);
        rig.wallet.tick();
        assert_eq!(rig.node.sent().len(), 2, "tried again after the cooldown");
        assert_ne!(sent_id(&rig, 0), sent_id(&rig, 1));
    }

    #[test]
    fn a_refused_send_is_tried_again_after_the_cooldown() {
        let mut rig = above_par();
        rig.node.with(|node| {
            node.keysend_answers
                .push_back(Err(SendFailure::NotSent("no route".to_string())))
        });
        rig.wallet.tick();
        rig.wait(30);
        rig.wallet.tick();
        assert_eq!(rig.node.sent().len(), 1);
        rig.wait(90);
        rig.wallet.tick();
        assert_eq!(rig.node.sent().len(), 2);
    }

    #[test]
    fn an_unknown_send_blocks_the_next_payment_until_it_is_resolved() {
        let mut rig = above_par();
        rig.node.with(|node| {
            node.keysend_answers
                .push_back(Err(SendFailure::Unknown("not saved".to_string())))
        });
        rig.wallet.tick();
        let id = sent_id(&rig, 0);
        known(&rig, &id, PaymentState::Pending);
        rig.wait(4_000);
        rig.wallet.tick();
        assert_eq!(rig.node.sent().len(), 1, "still in the node's hands");
        known(&rig, &id, PaymentState::Succeeded);
        rig.wallet.tick();
        assert_eq!(rig.sides(), (50.0, 45_455));
        assert_eq!(rig.node.sent().len(), 1);
    }

    #[test]
    fn a_crash_around_the_send_is_sorted_out_after_the_restart() {
        let mut rig = above_par();
        rig.node.with(|node| {
            node.keysend_answers
                .push_back(Err(SendFailure::Unknown("crash".to_string())))
        });
        rig.wallet.tick();
        let id = sent_id(&rig, 0);
        rig.restart();
        rig.wait(119);
        rig.wallet.tick();
        assert_eq!(rig.node.sent().len(), 1, "the node may still report it");
        // The node never heard of it: it did not leave, and the next check pays.
        rig.wait(1);
        rig.wallet.tick();
        rig.wallet.tick();
        assert_eq!(rig.node.sent().len(), 2);
        // It left after all: both payments are real, so both are booked.
        succeed(&mut rig, &id);
        assert_eq!(rig.sides(), (50.0, 45_455));
        let second = sent_id(&rig, 1);
        succeed(&mut rig, &second);
        assert_eq!(rig.sides(), (50.0, 40_910));
    }

    #[test]
    fn a_payment_the_node_reports_as_failed_is_dropped_without_its_event() {
        let mut rig = above_par();
        rig.wallet.tick();
        known(&rig, &sent_id(&rig, 0), PaymentState::Failed);
        rig.wait(120);
        rig.wallet.tick();
        rig.wallet.tick();
        assert_eq!(rig.sides(), (50.0, 50_000));
        assert_eq!(rig.node.sent().len(), 2);
    }

    #[test]
    fn nothing_is_paid_while_a_fact_is_missing() {
        let blockers: [(&str, fn(&Rig)); 7] = [
            ("no trusted price", |rig| rig.price.set(None)),
            ("the chain check is 121 s old", |rig| {
                rig.node
                    .with(|node| node.last_chain_check = Some(rig.time() as u64 - 121))
            }),
            ("the chain was never checked", |rig| {
                rig.node.with(|node| node.last_chain_check = None)
            }),
            ("another payment is undecided", |rig| {
                rig.node.with(|node| node.in_flight = true)
            }),
            ("the LSP is offline", |rig| {
                rig.node.with(|node| node.channels[0].usable = false)
            }),
            ("the balance is below the backing", |rig| {
                rig.node.set_balance(49_999)
            }),
            ("the reserve is in the way", |rig| {
                rig.node
                    .with(|node| node.channels[0].spendable_sats = 4_544)
            }),
        ];
        for (name, block) in blockers {
            let rig = above_par();
            block(&rig);
            rig.wallet.check_stability().unwrap();
            assert!(rig.node.sent().is_empty(), "paid although {name}");
        }
        let rig = above_par();
        rig.node
            .with(|node| node.last_chain_check = Some(rig.time() as u64 - 120));
        rig.wallet.check_stability().unwrap();
        assert_eq!(rig.node.sent().len(), 1, "exactly 120 s is still fresh");
    }

    #[test]
    fn the_cooldown_survives_a_restart() {
        let mut rig = above_par();
        rig.wallet.tick();
        let id = sent_id(&rig, 0);
        succeed(&mut rig, &id);
        rig.price.set(Some(120_000.0));
        rig.restart();
        rig.wait(119);
        rig.wallet.tick();
        assert_eq!(rig.node.sent().len(), 1);
        rig.wait(1);
        rig.wallet.tick();
        assert_eq!(rig.node.sent().len(), 2);
    }

    #[test]
    fn a_clock_set_back_does_not_stop_payments_for_long() {
        let mut rig = above_par();
        rig.wallet.tick();
        let id = sent_id(&rig, 0);
        succeed(&mut rig, &id);
        rig.price.set(Some(120_000.0));
        rig.wait(-86_400);
        rig.wallet.tick();
        assert_eq!(rig.node.sent().len(), 2);
    }

    #[test]
    fn a_payment_that_lands_after_the_channel_closed_is_only_history() {
        let mut rig = above_par();
        rig.wallet.tick();
        rig.push(channel_closed("7", true));
        let id = sent_id(&rig, 0);
        succeed(&mut rig, &id);
        assert_eq!(rig.unhandled(), 0);
        let rows = rig.db.payments(10).unwrap().into_iter();
        let kinds: Vec<String> = rows.map(|row| row.kind).collect();
        assert_eq!(kinds, ["stability", "close"]);
    }

    #[test]
    fn a_missing_backing_is_rebuilt_before_anything_is_paid() {
        let mut rig = Rig::with_channel();
        rig.set_books(50.0, 0);
        rig.wallet.tick();
        assert_eq!(rig.sides(), (50.0, 50_000));
        assert!(rig.node.sent().is_empty());
    }
}
