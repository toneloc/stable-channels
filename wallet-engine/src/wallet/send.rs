//! Paying invoices, offers and addresses, and what a payment does to the USD side.

use super::stability::LOST_AFTER_SECS;
use super::{MoveRefusal, Wallet};
use crate::destination::{is_invoice_of, smallest_output, Destination, SendRefusal};
use crate::money::{overflow, spend_takes_lsp_sats, ChannelNumbers};
use crate::node::{PaymentState, SendFailure};
use crate::snapshot::{numbers, Notice};
use crate::store::payments::{self, Payment};
use crate::store::{settle, Books, Change, Result, StoreError};
use rusqlite::Connection;
use serde_json::{json, Value};
use stable_channels::audit::audit_event;
use stable_channels::constants::SATS_IN_BTC;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaidFrom {
    Lightning,
    /// An address, paid out of the channel.
    Channel,
    /// `everything` empties the on-chain wallet and takes the fee out of the amount.
    Onchain {
        everything: bool,
    },
}

/// What the confirm step shows. `send` pays exactly this.
#[derive(Clone, Debug, PartialEq)]
pub struct SendReview {
    pub to: Destination,
    pub msat: u64,
    pub from: PaidFrom,
    /// The most a Lightning payment may cost on top, or about what an on-chain transaction does.
    pub fee_msat: u64,
    /// About how many dollars come out of the USD side because bitcoin alone does not cover the amount.
    pub from_usd: f64,
}

const MOVE_OUT_VBYTES: u64 = 180;
const SEND_VBYTES: u64 = 140;
const SEND_ALL_VBYTES: u64 = 250;

/// The node's own cap: 1 % plus 50 sats.
fn fee_allowance(msat: u64) -> u64 {
    msat / 100 + 50_000
}

impl Wallet {
    /// Checks a payment and works out what it takes. Nothing is sent.
    pub fn review_send(
        &self,
        to: &Destination,
        sats: Option<u64>,
    ) -> Result<SendReview, SendRefusal> {
        self.review(to, sats, false)
    }

    /// The same for the number that [`max_send_sats`](Self::max_send_sats) gave. Only this may empty the on-chain wallet and take the fee out of the amount.
    pub fn review_most(&self, to: &Destination, sats: u64) -> Result<SendReview, SendRefusal> {
        self.review(to, Some(sats), true)
    }

    fn review(
        &self,
        to: &Destination,
        sats: Option<u64>,
        may_empty: bool,
    ) -> Result<SendReview, SendRefusal> {
        let (asked, expires_at) = match to {
            Destination::Invoice {
                msat, expires_at, ..
            } => (*msat, Some(*expires_at)),
            Destination::Offer {
                msat, expires_at, ..
            } => (*msat, *expires_at),
            Destination::Onchain { sats, .. } => (sats.map(|sats| sats * 1000), None),
        };
        if expires_at.is_some_and(|at| at <= self.now()) {
            return Err(SendRefusal::Expired);
        }
        if let Destination::Invoice {
            text, payment_id, ..
        } = to
        {
            if is_invoice_of(text, &self.node.node_id()) {
                return Err(SendRefusal::OwnInvoice);
            }
            self.not_paid_before(payment_id)?;
        }
        let msat = match (to, asked, sats) {
            // An address can be paid any amount; a request over Lightning only its own.
            (Destination::Onchain { .. }, _, Some(sats)) => sats.saturating_mul(1000),
            (_, Some(asked), Some(sats)) if asked.div_ceil(1000) != sats => {
                return Err(SendRefusal::OtherAmount {
                    sats: asked.div_ceil(1000),
                });
            }
            (_, Some(asked), _) => asked,
            (_, None, sats) => sats.unwrap_or(0).saturating_mul(1000),
        };
        if msat == 0 {
            return Err(SendRefusal::NoAmount);
        }
        if let Destination::Onchain { address, .. } = to {
            let min_sats = smallest_output(address).ok_or(SendRefusal::Unreadable)?;
            return self.review_address(to, msat / 1000, min_sats, may_empty);
        }
        let (books, live) = self.open_channel()?.ok_or(SendRefusal::NoChannel)?;
        if !live.usable {
            return Err(SendRefusal::LspOffline);
        }
        let channel = numbers(&books, &live);
        if !fits(&channel, msat) {
            return Err(SendRefusal::TooMuch {
                max_sats: largest(|sats| fits(&channel, sats * 1000), &channel),
            });
        }
        if self.takes_lsp_sats(&channel, msat) {
            return Err(SendRefusal::Settling);
        }
        Ok(SendReview {
            to: to.clone(),
            msat,
            from: PaidFrom::Lightning,
            fee_msat: fee_allowance(msat),
            from_usd: self.taken_from_usd(&channel, msat.div_ceil(1000)),
        })
    }

    /// An address is paid out of the channel, or from the on-chain wallet while there is no channel to pay from.
    fn review_address(
        &self,
        to: &Destination,
        sats: u64,
        min_sats: u64,
        may_empty: bool,
    ) -> Result<SendReview, SendRefusal> {
        if sats < min_sats {
            return Err(SendRefusal::TooSmall { min_sats });
        }
        if self.pays_from_channel()? {
            let channel = self.channel_for_address()?;
            let fee = self.fee_for(MOVE_OUT_VBYTES);
            // The fee rate can rise until the move is made.
            let spend = sats.saturating_add(fee * 3 / 2);
            if spend > channel.spendable_sats {
                return Err(SendRefusal::TooMuch {
                    max_sats: channel.spendable_sats.saturating_sub(fee * 3 / 2),
                });
            }
            if self.owes_lsp(&channel, spend) {
                return Err(SendRefusal::Settling);
            }
            return Ok(SendReview {
                to: to.clone(),
                msat: sats * 1000,
                from: PaidFrom::Channel,
                fee_msat: fee * 1000,
                from_usd: self.taken_from_usd(&channel, sats + fee),
            });
        }
        if self.db.open_opening()?.is_some() {
            return Err(SendRefusal::Opening);
        }
        if self.is_recording()? {
            return Err(SendRefusal::Recording);
        }
        let max_sats = self.onchain_now()?.spendable_sats;
        let everything = may_empty && sats == max_sats;
        let fee = self.fee_for(if everything {
            SEND_ALL_VBYTES
        } else {
            SEND_VBYTES
        });
        if sats > max_sats || (!everything && sats + fee > max_sats) {
            return Err(SendRefusal::TooMuch {
                max_sats: max_sats.saturating_sub(fee),
            });
        }
        if everything && sats < fee + min_sats {
            return Err(SendRefusal::TooSmall {
                min_sats: fee + min_sats,
            });
        }
        Ok(SendReview {
            to: to.clone(),
            msat: sats * 1000,
            from: PaidFrom::Onchain { everything },
            fee_msat: fee * 1000,
            from_usd: 0.0,
        })
    }

    fn pays_from_channel(&self) -> Result<bool> {
        let open = self.open_channel()?;
        Ok(open.is_some_and(|(_, live)| live.ready && !live.shutting_down))
    }

    fn channel_for_address(&self) -> Result<ChannelNumbers, SendRefusal> {
        let live = self.channel_to_move()?;
        let books = self.db.books()?.ok_or(SendRefusal::NoChannel)?;
        Ok(numbers(&books, &live))
    }

    /// About how many dollars leave the USD side when bitcoin does not cover the spend.
    fn taken_from_usd(&self, channel: &ChannelNumbers, spend_sats: u64) -> f64 {
        let bitcoin_sats = channel.receiver_sats.saturating_sub(channel.backing_sats);
        let from_usd_sats = spend_sats.saturating_sub(bitcoin_sats);
        let price = self.prices.trusted().or(self.prices.last_known());
        (from_usd_sats as f64 / SATS_IN_BTC as f64 * price.unwrap_or(0.0)).min(channel.expected_usd)
    }

    /// The most that can go there now, the fee left aside.
    pub fn max_send_sats(&self, to: &Destination) -> Result<u64> {
        if let Destination::Onchain { .. } = to {
            if !self.pays_from_channel()? {
                return Ok(self.onchain_now()?.spendable_sats);
            }
            let Ok(channel) = self.channel_for_address() else {
                return Ok(0);
            };
            let fee = self.fee_for(MOVE_OUT_VBYTES) * 3 / 2;
            let allowed = |sats: u64| {
                sats + fee <= channel.spendable_sats && !self.owes_lsp(&channel, sats + fee)
            };
            return Ok(largest(allowed, &channel));
        }
        let Some((books, live)) = self.open_channel()? else {
            return Ok(0);
        };
        if !live.usable {
            return Ok(0);
        }
        let channel = numbers(&books, &live);
        let allowed =
            |sats: u64| fits(&channel, sats * 1000) && !self.takes_lsp_sats(&channel, sats * 1000);
        Ok(largest(allowed, &channel))
    }

    /// Pays what was reviewed and returns the payment's id. `Ok` means it is on its way.
    pub fn send(&mut self, review: &SendReview) -> Result<String, SendRefusal> {
        // Minutes may have passed since the review.
        let sats = review.msat.div_ceil(1000);
        let emptied = review.from == PaidFrom::Onchain { everything: true };
        let checked = self.review(&review.to, Some(sats), emptied)?;
        if checked.msat != review.msat {
            return Err(SendRefusal::NoAmount);
        }
        if checked.from != review.from {
            return Err(SendRefusal::Changed);
        }
        match &review.to {
            Destination::Invoice {
                text, payment_id, ..
            } => self.send_invoice(review, text, payment_id),
            Destination::Offer { text, .. } => {
                let sent = self.node.pay_offer(text, review.msat, review.fee_msat);
                // The node picks an offer's id while it sends, so this one can only be saved afterwards.
                self.save_sent("offer", sent, review.msat, None)
            }
            Destination::Onchain { address, .. } if review.from == PaidFrom::Channel => {
                self.move_out(address, sats)
            }
            Destination::Onchain { address, .. } => {
                let sent = self.node.send_onchain(address, (!emptied).then_some(sats));
                self.look_at_the_chain();
                self.save_sent("onchain", sent, review.msat, Some(address))
            }
        }
    }

    fn send_invoice(
        &mut self,
        review: &SendReview,
        invoice: &str,
        payment_id: &str,
    ) -> Result<String, SendRefusal> {
        let row = self.outgoing("lightning", payment_id, review.msat, None);
        if !self.db.write(|tx| payments::save_send(tx, &row))? {
            return Err(SendRefusal::AlreadyPaid);
        }
        match self.node.pay_invoice(invoice, review.msat, review.fee_msat) {
            Ok(()) => (),
            // It may have left: the row stays pending until the node says more.
            Err(SendFailure::Unknown(error)) => {
                audit_event(
                    "SEND_UNKNOWN",
                    json!({"payment_id": payment_id, "error": error}),
                );
            }
            Err(SendFailure::NotSent(error)) => {
                audit_event(
                    "NOT_SENT",
                    json!({"payment_id": payment_id, "error": error}),
                );
                self.db
                    .write(|tx| payments::set_status(tx, payment_id, "failed"))?;
                return Err(SendRefusal::NotSent);
            }
        }
        Ok(payment_id.to_string())
    }

    fn save_sent(
        &self,
        kind: &str,
        sent: Result<String, SendFailure>,
        msat: u64,
        address: Option<&str>,
    ) -> Result<String, SendRefusal> {
        let id = match sent {
            Ok(id) => id,
            Err(SendFailure::NotSent(error)) => {
                audit_event("NOT_SENT", json!({"kind": kind, "error": error}));
                return Err(SendRefusal::NotSent);
            }
            Err(SendFailure::Unknown(error)) => {
                audit_event("SEND_UNKNOWN", json!({"kind": kind, "error": error}));
                return Err(SendRefusal::Unsure);
            }
        };
        let row = self.outgoing(kind, &id, msat, address);
        if let Err(error) = self.db.write(|tx| payments::save_send(tx, &row)) {
            // It is on its way all the same; its result event brings the row back.
            audit_event(
                "SENT_NOT_SAVED",
                json!({"payment_id": id, "error": error.to_string()}),
            );
        }
        Ok(id)
    }

    fn not_paid_before(&self, payment_id: &str) -> Result<(), SendRefusal> {
        let saved = self.db.payment_by_id(payment_id)?.map(|row| row.status);
        let known = self.node.payment(payment_id).map(|payment| payment.state);
        match (saved.as_deref(), known) {
            (Some("completed"), _) | (_, Some(PaymentState::Succeeded)) => {
                Err(SendRefusal::AlreadyPaid)
            }
            (Some("pending"), _) | (_, Some(PaymentState::Pending)) => Err(SendRefusal::InProgress),
            _ => Ok(()),
        }
    }

    /// Without a trusted price nobody can say what is owed, so the send goes ahead.
    fn takes_lsp_sats(&self, channel: &ChannelNumbers, msat: u64) -> bool {
        self.owes_lsp(channel, (msat + fee_allowance(msat)).div_ceil(1000))
    }

    fn owes_lsp(&self, channel: &ChannelNumbers, spend_sats: u64) -> bool {
        self.prices
            .trusted()
            .is_some_and(|price| spend_takes_lsp_sats(channel, price, spend_sats))
    }

    /// Whether sats are missing from the balance that may still come back. Ask this before reading the balance:
    /// the other way round, a payment that fails in between looks like one that went through.
    pub(super) fn undecided(&self) -> Result<bool> {
        Ok(self.node.outbound_in_flight() || !self.db.pending_sends()?.is_empty())
    }

    /// Completes a payment that arrived and takes from the USD side what bitcoin did not cover.
    pub(super) fn payment_sent(&mut self, payment_id: &str, fee_msat: Option<u64>) -> Result<()> {
        let saved = self.db.payment_by_id(payment_id)?;
        if saved.as_ref().is_some_and(|row| row.status == "completed") {
            return Ok(());
        }
        let known = self.node.payment(payment_id);
        let mut row = saved.unwrap_or_else(|| {
            let msat = known.as_ref().and_then(|payment| payment.amount_msat);
            self.outgoing("lightning", payment_id, msat.unwrap_or(0), None)
        });
        row.status = "completed".to_string();
        row.fee_msat = fee_msat
            .or(known.and_then(|payment| payment.fee_msat))
            .unwrap_or(0);

        let others = self
            .db
            .pending_sends()?
            .iter()
            .any(|other| other.payment_id != payment_id);
        let open = others || self.node.outbound_in_flight() || self.db.unanswered_out()?.is_some();
        let splice = self.splice_pending()?;
        let price = self.prices.trusted();
        let now = self.now();
        match self.open_channel()? {
            None => self.db.write(|tx| payments::complete(tx, &row))?,
            Some((books, live)) => {
                self.db.change_books(
                    &books.user_channel_id,
                    "SPENT_FROM_USD",
                    now,
                    |tx, books| {
                        payments::complete(tx, &row)?;
                        if !live.ready || splice || books.backing_sats <= live.receiver_sats {
                            return Ok(Change::Leave(()));
                        }
                        match price {
                            // The LSP books it at its own price now; until it confirms, its books are unknown here.
                            None => settle::start_waiting(tx, payment_id, books, now)?,
                            Some(price) if !open => {
                                if let Some(detail) =
                                    book_overflow(tx, books, live.receiver_sats, price, payment_id)?
                                {
                                    return Ok(Change::Write((), detail));
                                }
                            }
                            // The next check books it once the other payment is decided.
                            Some(_) => (),
                        }
                        Ok(Change::Leave(()))
                    },
                )?
            }
        }
        self.notices.push(Notice::PaymentSent {
            sats: row.amount_msat.div_ceil(1000),
        });
        Ok(())
    }

    /// Nothing was booked for this payment, so only its row changes.
    pub(super) fn payment_failed(&mut self, payment_id: &str) -> Result<()> {
        let Some(row) = self.db.payment_by_id(payment_id)? else {
            return Ok(());
        };
        if row.status == "pending" {
            self.db
                .write(|tx| payments::set_status(tx, payment_id, "failed"))?;
            self.notices.push(Notice::PaymentNotSent {
                sats: row.amount_msat.div_ceil(1000),
            });
        }
        Ok(())
    }

    /// Asks the node about sends whose event never came.
    pub(super) fn resolve_sends(&mut self) -> Result<()> {
        for row in self.db.pending_sends()? {
            if (self.now() - row.created_at).abs() < LOST_AFTER_SECS {
                continue;
            }
            match self.node.payment(&row.payment_id) {
                Some(payment) if payment.state == PaymentState::Pending => (),
                Some(payment) if payment.state == PaymentState::Succeeded => {
                    self.payment_sent(&row.payment_id, payment.fee_msat)?;
                }
                // Failed, or the app stopped before it left.
                _ => self.payment_failed(&row.payment_id)?,
            }
        }
        Ok(())
    }

    /// Lowers the USD side when the channel holds fewer sats than its backing and nothing is left that could return.
    pub(super) fn repair_overflow(&self) -> Result<()> {
        if self.undecided()? || self.splice_pending()? || self.db.unanswered_out()?.is_some() {
            return Ok(());
        }
        let Some((books, live)) = self.open_channel()? else {
            return Ok(());
        };
        let Some(price) = self.prices.trusted() else {
            return Ok(());
        };
        if !live.ready || books.backing_sats <= live.receiver_sats {
            return Ok(());
        }
        let last = self.db.last_sent()?.unwrap_or_default();
        self.db.change_books(
            &books.user_channel_id,
            "SPENT_FROM_USD",
            self.now(),
            |tx, books| {
                Ok(
                    match book_overflow(tx, books, live.receiver_sats, price, &last)? {
                        Some(detail) => Change::Write((), detail),
                        None => Change::Leave(()),
                    },
                )
            },
        )
    }

    fn outgoing(&self, kind: &str, payment_id: &str, msat: u64, address: Option<&str>) -> Payment {
        Payment {
            payment_id: payment_id.to_string(),
            kind: kind.to_string(),
            direction: "sent".to_string(),
            status: "pending".to_string(),
            amount_msat: msat,
            fee_msat: 0,
            price: self.prices.trusted(),
            usd_deducted: None,
            destination: address.map(str::to_string),
            txid: address.map(|_| payment_id.to_string()),
            height: None,
            created_at: self.now(),
        }
    }
}

/// Takes the missing sats out of the USD side and notes them on the payment that spent them.
fn book_overflow(
    tx: &Connection,
    books: &mut Books,
    live_sats: u64,
    price: f64,
    payment_id: &str,
) -> Result<Option<Value>> {
    let Some(spent) = overflow(books.expected_usd, books.backing_sats, live_sats, price) else {
        return Ok(None);
    };
    books.expected_usd = spent.expected_usd;
    books.backing_sats = spent.backing_sats;
    payments::add_usd_deducted(tx, payment_id, spent.usd_deducted)?;
    Ok(Some(
        json!({"payment_id": payment_id, "usd": spent.usd_deducted, "price": price}),
    ))
}

/// Whether the amount and the most its fee can be both fit in what the channel can send.
fn fits(channel: &ChannelNumbers, msat: u64) -> bool {
    msat.saturating_add(fee_allowance(msat)) <= channel.spendable_sats.saturating_mul(1000)
}

/// The largest amount that is allowed, given that every smaller one is too.
fn largest(allowed: impl Fn(u64) -> bool, channel: &ChannelNumbers) -> u64 {
    let (mut low, mut high) = (0, channel.spendable_sats);
    while low < high {
        let middle = high - (high - low) / 2;
        if allowed(middle) {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    low
}

impl From<MoveRefusal> for SendRefusal {
    fn from(refusal: MoveRefusal) -> Self {
        match refusal {
            MoveRefusal::NoChannel | MoveRefusal::Closing => SendRefusal::NoChannel,
            MoveRefusal::LspOffline => SendRefusal::LspOffline,
            MoveRefusal::NotConfirmed => SendRefusal::NotConfirmed,
            MoveRefusal::Busy => SendRefusal::Moving,
            MoveRefusal::NothingToMove | MoveRefusal::NotStarted => SendRefusal::NotSent,
            MoveRefusal::NotSaved => SendRefusal::NotSaved,
        }
    }
}

impl From<StoreError> for SendRefusal {
    fn from(error: StoreError) -> Self {
        audit_event("SEND_NOT_SAVED", json!({"error": error.to_string()}));
        SendRefusal::NotSaved
    }
}

#[cfg(test)]
mod tests {
    use crate::destination::{parse_destination, Destination, SendRefusal};
    use crate::fake::{fake_signature, own_invoice, ADDRESS, LSP};
    use crate::money::{Side, TradeRefusal};
    use crate::node::*;
    use crate::snapshot::Notice;
    use crate::store::payments::Payment;
    use crate::wallet::tests::{Rig, START};
    use crate::wallet::{MoveKind, PaidFrom};
    use ldk_node::bitcoin::Network;
    use serde_json::json;
    use stable_channels::constants::STABLE_CHANNEL_TLV_TYPE;

    fn id(index: u8) -> String {
        hex::encode([index; 32])
    }

    fn invoice(index: u8) -> Destination {
        Destination::Invoice {
            text: format!("invoice {index}"),
            payment_id: id(index),
            msat: None,
            expires_at: START + 86_400,
        }
    }

    fn offer() -> Destination {
        Destination::Offer {
            text: "offer".to_string(),
            msat: None,
            expires_at: None,
        }
    }

    fn address() -> Destination {
        Destination::Onchain {
            address: ADDRESS.to_string(),
            sats: None,
        }
    }

    fn send(rig: &mut Rig, to: &Destination, sats: u64) -> Result<String, SendRefusal> {
        let review = rig.wallet.review_send(to, Some(sats))?;
        rig.wallet.send(&review)
    }

    /// Pays an invoice; its sats leave the balance while it is on its way.
    fn pay(rig: &mut Rig, index: u8, sats: u64, balance: u64) {
        send(rig, &invoice(index), sats).unwrap();
        rig.node.set_balance(balance);
        rig.node.with(|node| node.in_flight = true);
    }

    fn succeed(rig: &mut Rig, payment_id: &str) {
        rig.node.with(|node| node.in_flight = false);
        rig.push(NodeEvent::PaymentSucceeded {
            payment_id: payment_id.to_string(),
            fee_msat: Some(100_000),
        });
    }

    fn sync(rig: &mut Rig, expected_usd: f64, backing_sats: u64, version: u64) {
        let payload = json!({"type": "SYNC_V1", "channel_id": "aa".repeat(32), "user_channel_id": "99", "expected_usd": expected_usd, "backing_sats": backing_sats, "sync_version": version}).to_string();
        let record =
            json!({"payload": payload, "signature": fake_signature(payload.as_bytes(), LSP)})
                .to_string();
        rig.push(NodeEvent::PaymentReceived {
            payment_id: format!("sync-{version}"),
            amount_msat: 1,
            records: vec![(STABLE_CHANNEL_TLV_TYPE, record.into_bytes())],
        });
    }

    fn history(rig: &Rig) -> Payment {
        rig.db.payments(1).unwrap().remove(0)
    }

    fn knows(rig: &Rig, payment_id: &str, state: PaymentState) {
        let view = PaymentView {
            state,
            amount_msat: Some(7_000_000),
            fee_msat: Some(1_000),
        };
        rig.node.with(|node| {
            node.payments.insert(payment_id.to_string(), view);
        });
    }

    #[test]
    fn a_send_within_bitcoin_leaves_the_target() {
        let mut rig = Rig::with_channel();
        pay(&mut rig, 1, 100_000, 99_900);
        assert_eq!(
            rig.node.state.lock().unwrap().invoices_paid,
            [("invoice 1".to_string(), 100_000_000, 1_050_000)]
        );
        assert_eq!(
            (history(&rig).status.as_str(), history(&rig).amount_msat),
            ("pending", 100_000_000)
        );
        succeed(&mut rig, &id(1));
        assert_eq!(rig.sides(), (50.0, 50_000));
        let row = history(&rig);
        assert_eq!(
            (
                row.kind.as_str(),
                row.direction.as_str(),
                row.status.as_str()
            ),
            ("lightning", "sent", "completed")
        );
        assert_eq!(
            (row.fee_msat, row.usd_deducted, row.price),
            (100_000, None, Some(100_000.0))
        );
        assert_eq!(
            rig.wallet.take_notices(),
            [Notice::PaymentSent { sats: 100_000 }]
        );
    }

    #[test]
    fn a_send_beyond_bitcoin_lowers_the_target_once() {
        let mut rig = Rig::with_channel();
        pay(&mut rig, 1, 160_000, 39_900);
        rig.wallet.tick();
        assert_eq!(rig.sides(), (50.0, 50_000), "not while it can still fail");
        succeed(&mut rig, &id(1));
        succeed(&mut rig, &id(1));
        rig.restart();
        succeed(&mut rig, &id(1));
        rig.wallet.tick();
        assert_eq!(rig.sides().1, 39_900);
        assert!((rig.sides().0 - 39.9).abs() < 1e-9);
        assert!((history(&rig).usd_deducted.unwrap() - 10.1).abs() < 1e-9);
        assert_eq!(rig.wallet.take_notices(), []);
    }

    #[test]
    fn a_send_without_a_price_waits_and_blocks_paying_the_lsp() {
        let mut rig = Rig::with_channel();
        pay(&mut rig, 1, 160_000, 39_900);
        rig.price.set(None);
        succeed(&mut rig, &id(1));
        assert_eq!((rig.sides(), rig.unhandled()), ((50.0, 50_000), 0));
        assert_eq!(history(&rig).status, "completed");
        // Booked at a later price than the LSP used, so the two books differ until it confirms its own.
        rig.restart();
        rig.price.set(Some(110_000.0));
        rig.wait(60);
        rig.wallet.tick();
        assert!((rig.sides().0 - 38.89).abs() < 1e-9);
        assert_eq!(rig.sides().1, 39_900);
        assert!((history(&rig).usd_deducted.unwrap() - 11.11).abs() < 1e-9);
        assert!(rig.node.sent().is_empty());
        rig.wait(3_539);
        rig.wallet.tick();
        assert!(rig.node.sent().is_empty());
        rig.wait(1);
        rig.wallet.tick();
        assert_eq!(rig.node.sent().len(), 1, "an hour is enough");
    }

    #[test]
    fn the_lsps_answer_ends_the_wait() {
        let mut rig = Rig::with_channel();
        pay(&mut rig, 1, 160_000, 39_900);
        rig.price.set(None);
        succeed(&mut rig, &id(1));
        sync(&mut rig, 39.0, 39_900, 5);
        assert_eq!(rig.sides(), (39.0, 39_900));
        rig.price.set(Some(110_000.0));
        rig.wallet.tick();
        assert_eq!(rig.node.sent().len(), 1);
    }

    #[test]
    fn another_payment_in_flight_is_not_an_overflow() {
        let mut rig = Rig::with_channel();
        pay(&mut rig, 1, 100_000, 99_900);
        send(&mut rig, &invoice(2), 60_000).unwrap();
        rig.node.set_balance(39_800);
        rig.push(NodeEvent::PaymentSucceeded {
            payment_id: id(1),
            fee_msat: None,
        });
        rig.wallet.tick();
        assert_eq!(rig.sides(), (50.0, 50_000));
        rig.node.set_balance(99_900);
        rig.node.with(|node| node.in_flight = false);
        rig.push(NodeEvent::PaymentFailed {
            payment_id: id(2),
            reason: None,
        });
        rig.wallet.tick();
        assert_eq!(rig.sides(), (50.0, 50_000));
    }

    #[test]
    fn sats_that_are_just_coming_back_are_not_spent() {
        let looks: [(&str, fn(&mut Rig)); 3] = [
            ("overflow", |rig| rig.wallet.repair_overflow().unwrap()),
            ("sync", |rig| sync(rig, 50.0, 50_000, 5)),
            ("rebuild", |rig| {
                rig.set_books(50.0, 0);
                rig.wallet.rebuild_backing().unwrap();
                assert_eq!(rig.sides().1, 0);
                rig.set_books(50.0, 50_000);
            }),
        ];
        for (name, look) in looks {
            let mut rig = Rig::with_channel();
            rig.node.set_balance(20_000);
            rig.node.with(|node| {
                node.in_flight = true;
                node.comes_back = Some(200_000);
            });
            look(&mut rig);
            rig.wallet.tick();
            assert_eq!(rig.sides(), (50.0, 50_000), "{name}");
        }
    }

    #[test]
    fn a_failed_send_changes_nothing_after_a_restart() {
        let mut rig = Rig::with_channel();
        pay(&mut rig, 1, 160_000, 39_900);
        rig.restart();
        rig.wallet.tick();
        rig.node.set_balance(200_000);
        rig.node.with(|node| node.in_flight = false);
        rig.push(NodeEvent::PaymentFailed {
            payment_id: id(1),
            reason: Some("no route".to_string()),
        });
        rig.wallet.tick();
        assert_eq!(rig.sides(), (50.0, 50_000));
        assert_eq!(
            (history(&rig).status.as_str(), history(&rig).usd_deducted),
            ("failed", None)
        );
        assert_eq!(
            rig.wallet.take_notices(),
            [Notice::PaymentNotSent { sats: 160_000 }]
        );
        // The same invoice can be tried again, and stays one row.
        pay(&mut rig, 1, 10_000, 190_000);
        assert_eq!(
            (history(&rig).status.as_str(), history(&rig).amount_msat),
            ("pending", 10_000_000)
        );
        assert_eq!(rig.db.payments(10).unwrap().len(), 1);
    }

    #[test]
    fn a_send_whose_event_was_lost_is_finished_after_a_restart() {
        for (state, status, target) in [
            (PaymentState::Succeeded, "completed", 39.9),
            (PaymentState::Failed, "failed", 50.0),
        ] {
            let mut rig = Rig::with_channel();
            pay(&mut rig, 1, 160_000, 39_900);
            rig.node.with(|node| node.in_flight = false);
            if state == PaymentState::Failed {
                rig.node.set_balance(200_000);
            }
            knows(&rig, &id(1), state);
            rig.restart();
            rig.wait(120);
            rig.wallet.tick();
            assert_eq!(history(&rig).status, status);
            assert!((rig.sides().0 - target).abs() < 1e-9, "{status}");
        }
    }

    #[test]
    fn an_unknown_send_stays_pending_until_the_node_answers() {
        let mut rig = Rig::with_channel();
        rig.node.with(|node| {
            node.send_answers
                .push_back(Err(SendFailure::Unknown("not saved".to_string())))
        });
        send(&mut rig, &invoice(1), 160_000).unwrap();
        rig.node.set_balance(39_900);
        rig.wait(119);
        rig.wallet.tick();
        assert_eq!(
            rig.sides(),
            (50.0, 50_000),
            "the node does not list it, but its sats are gone"
        );
        assert_eq!(
            send(&mut rig, &invoice(1), 1_000),
            Err(SendRefusal::InProgress)
        );
        succeed(&mut rig, &id(1));
        assert_eq!(rig.sides().1, 39_900);
    }

    #[test]
    fn a_send_that_never_left_is_closed_and_a_late_success_still_counts() {
        let mut rig = Rig::with_channel();
        rig.node.with(|node| {
            node.send_answers
                .push_back(Err(SendFailure::Unknown("crash".to_string())))
        });
        send(&mut rig, &invoice(1), 100_000).unwrap();
        rig.wait(120);
        rig.wallet.tick();
        assert_eq!(history(&rig).status, "failed");
        succeed(&mut rig, &id(1));
        assert_eq!(history(&rig).status, "completed");
    }

    #[test]
    fn a_refused_send_can_be_tried_again() {
        let mut rig = Rig::with_channel();
        rig.node.with(|node| {
            node.send_answers
                .push_back(Err(SendFailure::NotSent("no route".to_string())))
        });
        assert_eq!(
            send(&mut rig, &invoice(1), 1_000),
            Err(SendRefusal::NotSent)
        );
        assert_eq!(history(&rig).status, "failed");
        assert_eq!(send(&mut rig, &invoice(1), 1_000), Ok(id(1)));
    }

    #[test]
    fn an_own_invoice_is_not_paid() {
        let rig = Rig::with_channel();
        let text = own_invoice(START);
        // The node lists it as a payment that is on its way.
        knows(&rig, &id(9), PaymentState::Pending);
        let to = parse_destination(&text, Network::Bitcoin, true).unwrap();
        assert_eq!(
            rig.wallet.review_send(&to, Some(1_000)),
            Err(SendRefusal::OwnInvoice)
        );
    }

    #[test]
    fn an_invoice_is_paid_once() {
        let mut rig = Rig::with_channel();
        pay(&mut rig, 1, 1_000, 198_900);
        assert_eq!(
            send(&mut rig, &invoice(1), 1_000),
            Err(SendRefusal::InProgress)
        );
        succeed(&mut rig, &id(1));
        assert_eq!(
            send(&mut rig, &invoice(1), 1_000),
            Err(SendRefusal::AlreadyPaid)
        );
        // Also when only the node remembers it, for example after the words were restored.
        knows(&rig, &id(2), PaymentState::Succeeded);
        assert_eq!(
            send(&mut rig, &invoice(2), 1_000),
            Err(SendRefusal::AlreadyPaid)
        );
        assert_eq!(rig.node.state.lock().unwrap().invoices_paid.len(), 1);
    }

    #[test]
    fn an_expired_invoice_is_refused() {
        let mut rig = Rig::with_channel();
        let review = rig.wallet.review_send(&invoice(1), Some(1_000)).unwrap();
        rig.wait(86_400);
        assert_eq!(
            rig.wallet.send(&review),
            Err(SendRefusal::Expired),
            "also when it expired during the review"
        );
        assert_eq!(
            rig.wallet.review_send(&invoice(1), Some(1_000)),
            Err(SendRefusal::Expired)
        );
        assert!(rig.node.state.lock().unwrap().invoices_paid.is_empty());
        assert!(rig.db.payments(10).unwrap().is_empty());
    }

    #[test]
    fn the_fee_allowance_is_part_of_the_check() {
        let rig = Rig::with_channel();
        // 199,000 sats can leave the channel: 196,980 plus 1 % plus 50.
        assert_eq!(rig.wallet.max_send_sats(&invoice(1)).unwrap(), 196_980);
        let review = rig.wallet.review_send(&invoice(1), Some(196_980)).unwrap();
        assert_eq!((review.msat, review.fee_msat), (196_980_000, 2_019_800));
        let refused = rig.wallet.review_send(&invoice(1), Some(196_981));
        assert_eq!(refused, Err(SendRefusal::TooMuch { max_sats: 196_980 }));
        rig.node.set_balance(1_040);
        assert_eq!(rig.wallet.max_send_sats(&invoice(1)).unwrap(), 0);
    }

    #[test]
    fn no_trade_starts_while_the_lsps_books_are_unknown() {
        let mut rig = Rig::with_channel();
        pay(&mut rig, 1, 160_000, 39_900);
        rig.price.set(None);
        succeed(&mut rig, &id(1));
        rig.price.set(Some(100_000.0));
        rig.wallet.tick();
        let buy = |rig: &mut Rig| rig.wallet.place_trade(Side::Buy, 1_000, 100_000.0);
        assert_eq!(buy(&mut rig), Err(TradeRefusal::Settling));
        rig.wait(3_600);
        assert!(buy(&mut rig).is_ok());
    }

    #[test]
    fn a_spend_of_sats_owed_to_the_lsp_is_refused() {
        let rig = Rig::with_channel();
        rig.price.set(Some(110_000.0));
        let max = rig.wallet.max_send_sats(&invoice(1)).unwrap();
        assert_eq!(max, 193_469);
        assert!(rig.wallet.review_send(&invoice(1), Some(max)).is_ok());
        assert_eq!(
            rig.wallet.review_send(&invoice(1), Some(max + 1)),
            Err(SendRefusal::Settling)
        );
    }

    #[test]
    fn the_review_says_how_many_dollars_a_send_takes() {
        let rig = Rig::with_channel();
        assert_eq!(
            rig.wallet
                .review_send(&invoice(1), Some(150_000))
                .unwrap()
                .from_usd,
            0.0
        );
        let review = rig.wallet.review_send(&invoice(1), Some(160_000)).unwrap();
        assert!((review.from_usd - 10.0).abs() < 1e-9);
        rig.price.set(None);
        let review = rig.wallet.review_send(&invoice(1), Some(160_000)).unwrap();
        assert!(
            (review.from_usd - 10.0).abs() < 1e-9,
            "the last price is good enough to show"
        );
    }

    #[test]
    fn a_fixed_amount_is_paid_as_asked() {
        let mut rig = Rig::with_channel();
        let fixed = Destination::Invoice {
            text: "fixed".to_string(),
            payment_id: id(9),
            msat: Some(1_500),
            expires_at: START + 60,
        };
        let review = rig.wallet.review_send(&fixed, None).unwrap();
        assert_eq!(review.msat, 1_500);
        assert_eq!(
            rig.wallet.review_send(&fixed, Some(5)),
            Err(SendRefusal::OtherAmount { sats: 2 })
        );
        assert!(
            rig.wallet.review_send(&fixed, Some(2)).is_ok(),
            "2 sats is what the screen shows for 1,500 msat"
        );
        assert_eq!(
            rig.wallet.review_send(&invoice(1), None),
            Err(SendRefusal::NoAmount)
        );
        assert_eq!(
            rig.wallet.review_send(&invoice(1), Some(0)),
            Err(SendRefusal::NoAmount)
        );
        rig.wallet.send(&review).unwrap();
        assert_eq!(rig.node.state.lock().unwrap().invoices_paid[0].1, 1_500);
    }

    #[test]
    fn an_invoice_without_an_amount_is_paid_with_the_amount_of_its_link() {
        let mut rig = Rig::with_channel();
        let open = crate::fake::invoice(Network::Bitcoin, None, 9, START, 600);
        let link = format!("bitcoin:?amount=0.00001234&lightning={open}");
        let to = parse_destination(&link, Network::Bitcoin, true).unwrap();
        let review = rig.wallet.review_send(&to, None).unwrap();
        assert_eq!(review.msat, 1_234_000);
        rig.wallet.send(&review).unwrap();
        let paid = rig.node.state.lock().unwrap().invoices_paid[0].clone();
        assert_eq!((paid.0, paid.1), (open, 1_234_000));
    }

    #[test]
    fn an_offer_is_saved_with_the_id_the_node_gave_it() {
        let mut rig = Rig::with_channel();
        assert_eq!(send(&mut rig, &offer(), 1_000), Ok("offer-1".to_string()));
        assert_eq!(
            rig.node.state.lock().unwrap().offers_paid,
            [("offer".to_string(), 1_000_000, 60_000)]
        );
        assert_eq!(
            (history(&rig).kind.as_str(), history(&rig).status.as_str()),
            ("offer", "pending")
        );
        succeed(&mut rig, "offer-1");
        assert_eq!(history(&rig).status, "completed");
        let old = Destination::Offer {
            text: "old".to_string(),
            msat: None,
            expires_at: Some(START),
        };
        assert_eq!(
            rig.wallet.review_send(&old, Some(1_000)),
            Err(SendRefusal::Expired)
        );
    }

    #[test]
    fn a_payment_the_wallet_forgot_is_booked_from_its_event() {
        let mut rig = Rig::with_channel();
        knows(&rig, "offer-7", PaymentState::Succeeded);
        rig.node.set_balance(39_900);
        succeed(&mut rig, "offer-7");
        assert_eq!(rig.sides().1, 39_900);
        assert_eq!(
            (history(&rig).amount_msat, history(&rig).status.as_str()),
            (7_000_000, "completed")
        );
    }

    #[test]
    fn a_lightning_payment_needs_a_working_channel() {
        let rig = Rig::with_channel();
        rig.node.with(|node| node.channels[0].usable = false);
        assert_eq!(
            rig.wallet.review_send(&invoice(1), Some(1_000)),
            Err(SendRefusal::LspOffline)
        );
        rig.node.with(|node| node.channels.clear());
        assert_eq!(
            rig.wallet.review_send(&invoice(1), Some(1_000)),
            Err(SendRefusal::NoChannel)
        );
        assert_eq!(rig.wallet.max_send_sats(&invoice(1)).unwrap(), 0);
    }

    #[test]
    fn a_splice_never_makes_a_payment_look_larger_than_it_was() {
        let mut rig = Rig::with_channel();
        rig.set_books(199.0, 199_000);
        assert_eq!(send(&mut rig, &invoice(1), 1_000), Ok(id(1)));
        rig.splice("1f");
        rig.node.set_balance(190_000);
        succeed(&mut rig, &id(1));
        sync(&mut rig, 198.0, 198_000, 5);
        rig.wallet.tick();
        assert_eq!(
            rig.sides(),
            (198.0, 198_000),
            "not cut to a balance that the splice shows too low"
        );
        rig.splice_final("1f", 198_500);
        assert_eq!(rig.sides(), (198.0, 198_000));
    }

    /// Moves out of the channel as the node was asked for them.
    fn moves_out(rig: &Rig) -> Vec<(String, u64)> {
        rig.node.state.lock().unwrap().moves_out.clone()
    }

    #[test]
    fn an_address_is_paid_from_the_channel() {
        let mut rig = Rig::with_channel();
        rig.node.with(|node| {
            node.onchain = OnchainView {
                total_sats: 90_000,
                spendable_sats: 90_000,
            }
        });
        assert_eq!(send(&mut rig, &address(), 30_000), Ok("move-1".to_string()));
        assert_eq!(moves_out(&rig), [(ADDRESS.to_string(), 30_000)]);
        assert_eq!(rig.node.state.lock().unwrap().onchain_sends, []);
        let row = history(&rig);
        assert_eq!(
            (
                row.kind.as_str(),
                row.direction.as_str(),
                row.status.as_str()
            ),
            ("move_out", "sent", "pending")
        );
        assert_eq!(row.destination.as_deref(), Some(ADDRESS));
        assert_eq!(send(&mut rig, &address(), 1_000), Err(SendRefusal::Moving));
        // The node shows the lower of the two possible balances from here on.
        rig.node.set_balance(169_600);
        rig.splice("0f");
        rig.node.with(|node| node.channels[0].value_sats = 669_600);
        rig.splice_final("0f", 169_600);
        let row = history(&rig);
        assert_eq!(
            (
                row.status.as_str(),
                row.txid,
                row.fee_msat,
                row.usd_deducted
            ),
            ("completed", Some("0f".repeat(32)), 400_000, None)
        );
        assert_eq!(rig.sides(), (50.0, 50_000));
        let done = Notice::MoveDone {
            kind: MoveKind::Out,
            sats: 30_000,
        };
        assert_eq!(rig.wallet.take_notices(), [done]);
    }

    #[test]
    fn a_payment_out_of_the_channel_that_cannot_start_leaves_nothing_behind() {
        let mut rig = Rig::with_channel();
        rig.node
            .with(|node| node.move_answers.push_back(Err("no".to_string())));
        assert_eq!(
            send(&mut rig, &address(), 30_000),
            Err(SendRefusal::NotSent)
        );
        assert_eq!(rig.db.payments(10).unwrap(), []);
        assert!(send(&mut rig, &address(), 30_000).is_ok());
    }

    #[test]
    fn a_very_small_payment_the_node_refuses_leaves_nothing_behind() {
        let mut rig = Rig::with_channel();
        rig.node
            .with(|node| node.move_answers.push_back(Err("no".to_string())));
        assert_eq!(send(&mut rig, &address(), 294), Err(SendRefusal::NotSent));
        assert_eq!(rig.db.payments(10).unwrap(), []);
        assert_eq!(rig.db.open_moves().unwrap(), []);
        assert!(send(&mut rig, &address(), 294).is_ok());
        assert_eq!(moves_out(&rig).last().unwrap().1, 294);
    }

    #[test]
    fn every_kind_of_address_has_its_own_smallest_amount() {
        let onchain_only = Rig::empty();
        onchain_only.node.with(|node| {
            node.onchain = OnchainView {
                total_sats: 40_000,
                spendable_sats: 40_000,
            }
        });
        for rig in [Rig::with_channel(), onchain_only] {
            for (address, min_sats) in [
                ("1BvBMSEYstWetqTFn5Au4m4GFg7xJaNVN2", 546),
                ("3J98t1WpEZ73CNmQviecrnyiWrnqRhWNLy", 540),
                (ADDRESS, 294),
                (
                    "bc1qrp33g0q5c5txsp9arysrx4k6zdkfs4nce4xj0gdcccefvpysxf3qccfmv3",
                    330,
                ),
                (
                    "bc1p5cyxnuxmeuwuvkwfem96lqzszd02n6xdcjrs20cac6yqjjwudpxqkedrcr",
                    330,
                ),
            ] {
                let to = Destination::Onchain {
                    address: address.to_string(),
                    sats: None,
                };
                let review = |sats| rig.wallet.review_send(&to, Some(sats));
                assert_eq!(
                    review(min_sats - 1),
                    Err(SendRefusal::TooSmall { min_sats }),
                    "{address}"
                );
                assert_eq!(review(min_sats).unwrap().msat, min_sats * 1000);
            }
        }
    }

    #[test]
    fn everything_can_go_as_long_as_the_address_gets_enough() {
        let rig = Rig::empty();
        let most = |sats| {
            rig.node.with(|node| {
                node.onchain = OnchainView {
                    total_sats: sats,
                    spendable_sats: sats,
                }
            });
            rig.wallet.review_most(&address(), sats)
        };
        // The fee of 500 comes out of the amount.
        assert_eq!(most(793), Err(SendRefusal::TooSmall { min_sats: 794 }));
        assert!(most(794).is_ok());
    }

    #[test]
    fn the_review_shows_fee_and_dollars_taken() {
        let rig = Rig::with_channel();
        let review = |sats| rig.wallet.review_send(&address(), Some(sats)).unwrap();
        let small = review(100_000);
        assert_eq!(small.from, PaidFrom::Channel);
        assert_eq!((small.fee_msat, small.from_usd), (360_000, 0.0));
        // 150,000 sats are bitcoin; 9,640 and the fee of 360 come out of the dollars.
        assert!((review(159_640).from_usd - 10.0).abs() < 1e-9);
    }

    #[test]
    fn the_most_that_can_go_out_leaves_room_for_the_fee() {
        let mut rig = Rig::with_channel();
        let spendable = rig.node.channels()[0].spendable_sats;
        let max_sats = spendable - 540;
        assert_eq!(rig.wallet.max_send_sats(&address()).unwrap(), max_sats);
        assert_eq!(
            send(&mut rig, &address(), max_sats + 1),
            Err(SendRefusal::TooMuch { max_sats })
        );
        assert_eq!(
            send(&mut rig, &address(), 293),
            Err(SendRefusal::TooSmall { min_sats: 294 })
        );
        assert!(send(&mut rig, &address(), max_sats).is_ok());
    }

    #[test]
    fn an_address_needs_a_channel_that_can_change_its_size() {
        let refusal = |change: fn(&mut ChannelView)| {
            let mut rig = Rig::with_channel();
            rig.node.with(|node| change(&mut node.channels[0]));
            assert_eq!(rig.wallet.max_send_sats(&address()).unwrap(), 0);
            send(&mut rig, &address(), 1_000).unwrap_err()
        };
        assert_eq!(
            refusal(|channel| channel.usable = false),
            SendRefusal::LspOffline
        );
        assert_eq!(
            refusal(|channel| channel.confirmations = 0),
            SendRefusal::NotConfirmed
        );
    }

    #[test]
    fn the_usd_side_falls_when_the_move_locked_and_not_before() {
        let mut rig = Rig::with_channel();
        send(&mut rig, &address(), 159_640).unwrap();
        rig.node.set_balance(40_000);
        rig.splice("0f");
        rig.wallet.tick();
        assert_eq!(rig.sides(), (50.0, 50_000));
        rig.splice_final("0f", 40_000);
        assert_eq!(rig.sides(), (40.0, 40_000));
        assert_eq!(history(&rig).usd_deducted, Some(10.0));
    }

    #[test]
    fn without_a_trusted_price_the_usd_side_waits() {
        let mut rig = Rig::with_channel();
        send(&mut rig, &address(), 159_640).unwrap();
        rig.price.set(None);
        rig.node.set_balance(40_000);
        rig.splice("0f");
        rig.splice_final("0f", 40_000);
        assert_eq!(rig.sides(), (50.0, 50_000));
        rig.price.set(Some(100_000.0));
        rig.wallet.tick();
        assert_eq!(rig.sides(), (40.0, 40_000));
    }

    #[test]
    fn sats_owed_to_the_lsp_cannot_leave() {
        let mut rig = Rig::with_channel();
        // At twice the price half of the backing belongs to the LSP.
        rig.price.set(Some(200_000.0));
        let max_sats = rig.wallet.max_send_sats(&address()).unwrap();
        assert!((174_000..=175_000).contains(&max_sats), "{max_sats}");
        assert_eq!(
            send(&mut rig, &address(), 180_000),
            Err(SendRefusal::Settling)
        );
        assert!(send(&mut rig, &address(), max_sats).is_ok());
    }

    #[test]
    fn the_lsps_splice_never_marks_my_payment_as_sent() {
        let mut rig = Rig::with_channel();
        send(&mut rig, &address(), 30_000).unwrap();
        rig.splice("1f");
        assert_eq!(history(&rig).txid, None);
        rig.splice_final("1f", 200_000);
        assert_eq!(history(&rig).status, "pending");
        rig.node.set_balance(169_600);
        rig.splice("0f");
        rig.splice_final("0f", 169_600);
        let row = history(&rig);
        assert_eq!(
            (row.status.as_str(), row.txid),
            ("completed", Some("0f".repeat(32)))
        );
    }

    #[test]
    fn without_a_channel_the_onchain_wallet_pays() {
        let mut rig = Rig::empty();
        rig.node.with(|node| {
            node.onchain = OnchainView {
                total_sats: 50_000,
                spendable_sats: 40_000,
            }
        });
        assert_eq!(rig.wallet.max_send_sats(&address()).unwrap(), 40_000);
        let review = rig.wallet.review_send(&address(), Some(30_000)).unwrap();
        assert_eq!(review.from, PaidFrom::Onchain { everything: false });
        assert_eq!(review.fee_msat, 280_000);
        assert_eq!(rig.wallet.send(&review), Ok("tx-1".to_string()));
        rig.node.with(|node| {
            node.onchain_txs = vec![OnchainTx {
                txid: "tx-1".to_string(),
                incoming: false,
                sats: 30_000,
                fee_sats: 200,
                height: None,
                seen_at: START,
            }]
        });
        // The fee does not fit, unless it comes out of the amount.
        assert_eq!(
            send(&mut rig, &address(), 39_721),
            Err(SendRefusal::TooMuch { max_sats: 39_720 })
        );
        let review = rig.wallet.review_most(&address(), 40_000).unwrap();
        assert_eq!(review.from, PaidFrom::Onchain { everything: true });
        assert_eq!(review.fee_msat, 500_000);
        assert_eq!(rig.wallet.send(&review), Ok("tx-2".to_string()));
        let sends = rig.node.state.lock().unwrap().onchain_sends.clone();
        assert_eq!(
            sends,
            [
                (ADDRESS.to_string(), Some(30_000)),
                (ADDRESS.to_string(), None)
            ]
        );
        let row = history(&rig);
        assert_eq!(
            (
                row.kind.as_str(),
                row.txid.as_deref(),
                row.destination.as_deref()
            ),
            ("onchain", Some("tx-2"), Some(ADDRESS))
        );
        assert_eq!(
            send(&mut Rig::empty(), &address(), 1_000),
            Err(SendRefusal::TooMuch { max_sats: 0 })
        );
    }

    #[test]
    fn a_payment_that_cannot_be_saved_is_not_made() {
        let mut rig = Rig::with_channel();
        let review = rig.wallet.review_send(&invoice(1), Some(10_000)).unwrap();
        rig.db
            .read(|conn| Ok(conn.execute_batch("PRAGMA query_only = ON")?))
            .unwrap();
        assert_eq!(rig.wallet.send(&review), Err(SendRefusal::NotSaved));
        assert_eq!(rig.node.state.lock().unwrap().invoices_paid, []);
    }

    #[test]
    fn whoever_asks_for_an_amount_gets_all_of_it() {
        let mut rig = Rig::empty();
        rig.node.with(|node| {
            node.onchain = OnchainView {
                total_sats: 40_000,
                spendable_sats: 40_000,
            }
        });
        let link = Destination::Onchain {
            address: ADDRESS.to_string(),
            sats: Some(40_000),
        };
        // The same number as the balance is still an amount, and the fee has to fit beside it.
        for (to, sats) in [(link, None), (address(), Some(40_000))] {
            assert_eq!(
                rig.wallet.review_send(&to, sats),
                Err(SendRefusal::TooMuch { max_sats: 39_720 })
            );
        }
        assert_eq!(rig.node.state.lock().unwrap().onchain_sends, []);
        // Less than everything is paid in full, also after [Send max].
        let review = rig.wallet.review_most(&address(), 39_720).unwrap();
        assert_eq!(review.from, PaidFrom::Onchain { everything: false });
        rig.wallet.send(&review).unwrap();
        let sends = rig.node.state.lock().unwrap().onchain_sends.clone();
        assert_eq!(sends, [(ADDRESS.to_string(), Some(39_720))]);
    }

    #[test]
    fn a_payment_never_leaves_from_another_place_than_reviewed() {
        let mut rig = Rig::with_channel();
        rig.node.with(|node| {
            node.onchain = OnchainView {
                total_sats: 50_000,
                spendable_sats: 40_000,
            }
        });
        let review = rig.wallet.review_send(&address(), Some(30_000)).unwrap();
        rig.node.with(|node| node.channels.clear());
        assert_eq!(rig.wallet.send(&review), Err(SendRefusal::Changed));
        assert_eq!(rig.node.state.lock().unwrap().onchain_sends, []);
    }
}
