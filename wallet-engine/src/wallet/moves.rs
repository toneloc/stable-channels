//! Moving money between the on-chain wallet and the channel. A move is final when the channel has a new funding.

use super::Wallet;
use crate::destination::SendRefusal;
use crate::node::{ChannelView, Outpoint};
use crate::snapshot::Notice;
use crate::store::moves::{self, Move};
use crate::store::payments::{self, Payment};
use crate::store::{Result as Stored, StoreError};
use serde_json::json;
use stable_channels::audit::audit_event;

pub(super) const DAY_SECS: i64 = 24 * 3600;
/// How long the provider may take to answer before a move no longer blocks the next one.
const ANSWER_WAIT_SECS: i64 = 600;
/// The same after a restart, with the LSP connected.
const RESTART_WAIT_SECS: i64 = 30;
const SMALLEST_MOVE_SATS: u64 = 1_000;
const MOVE_IN_VBYTES: u64 = 250;
/// After so many confirmations the on-chain wallet lists every transaction that took its coins.
const SURELY_READ_DEPTH: u32 = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoveKind {
    In,
    Out,
    /// The provider changes the size of the channel; the user's money stays where it is.
    Provider,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Moving {
    pub kind: MoveKind,
    /// 0 when it is not known.
    pub sats: u64,
    pub txid: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum MoveRefusal {
    #[error("There is no Lightning account to move your bitcoin into.")]
    NoChannel,
    #[error("Stable Channels is offline right now. Try again when the connection is back.")]
    LspOffline,
    #[error("Your account is still being confirmed. Try again in a few minutes.")]
    NotConfirmed,
    #[error("Your account is being closed.")]
    Closing,
    #[error("Another payment or move is still being confirmed. Try again when it is done.")]
    Busy,
    #[error("There is too little bitcoin to move. The network fee would take most of it.")]
    NothingToMove,
    #[error("The move could not start. Your bitcoin is still on-chain.")]
    NotStarted,
    #[error("The move could not be saved, so nothing was moved.")]
    NotSaved,
}

impl Move {
    fn shown_kind(&self) -> MoveKind {
        match self.kind.as_str() {
            "in" => MoveKind::In,
            "out" => MoveKind::Out,
            _ => MoveKind::Provider,
        }
    }

    /// Whether the channel's balance looks as this move leaves it. Half the amount allows for payments meanwhile.
    fn explains(&self, live: &ChannelView) -> bool {
        self.kind != "out" || live.receiver_sats + self.sats / 2 <= self.receiver_before
    }

    /// What arrived and what the network took, read from how much the channel grew or shrank.
    fn amounts(&self, value_sats: u64) -> Option<(u64, u64)> {
        if self.kind == "out" {
            let left = self.value_before.checked_sub(value_sats)?;
            return Some((self.sats, left.checked_sub(self.sats)?));
        }
        let arrived = value_sats.checked_sub(self.value_before)?;
        let fee = self.sats.checked_sub(arrived)?;
        (arrived > 0).then_some((arrived, fee))
    }
}

impl From<StoreError> for MoveRefusal {
    fn from(error: StoreError) -> Self {
        audit_event("MOVE_NOT_SAVED", json!({"error": error.to_string()}));
        MoveRefusal::NotSaved
    }
}

impl Wallet {
    /// Moves everything that is on-chain into the channel. Returns the id of the row in the history.
    pub fn move_in(&mut self) -> Result<String, MoveRefusal> {
        let live = self.channel_to_move()?;
        let sats = self.onchain_now()?.spendable_sats;
        if sats < SMALLEST_MOVE_SATS.max(2 * self.fee_for(MOVE_IN_VBYTES)) {
            return Err(MoveRefusal::NothingToMove);
        }
        let (id, payment_id) = self.save_move("in", sats, None, &live)?;
        if let Err(error) = self.node.move_in(&live.user_channel_id) {
            self.forget_move(id, &payment_id, &error)?;
            return Err(MoveRefusal::NotStarted);
        }
        self.look_at_the_chain();
        Ok(payment_id)
    }

    /// Pays an address out of the channel. The amount was checked before.
    pub(super) fn move_out(&mut self, address: &str, sats: u64) -> Result<String, SendRefusal> {
        let live = self.channel_to_move()?;
        let (id, payment_id) = self.save_move("out", sats, Some(address), &live)?;
        if let Err(error) = self.node.move_out(&live.user_channel_id, address, sats) {
            self.forget_move(id, &payment_id, &error)?;
            return Err(SendRefusal::NotSent);
        }
        Ok(payment_id)
    }

    /// The channel, when nothing stands in the way of a move.
    pub(super) fn channel_to_move(&self) -> Result<ChannelView, MoveRefusal> {
        let Some((_, live)) = self.open_channel()? else {
            return Err(MoveRefusal::NoChannel);
        };
        if live.shutting_down || self.is_closing(&live.user_channel_id)? {
            Err(MoveRefusal::Closing)
        } else if !live.ready || live.confirmations == 0 || live.funding.is_none() {
            Err(MoveRefusal::NotConfirmed)
        } else if self.is_recording()? || self.splice_pending()? {
            Err(MoveRefusal::Busy)
        } else if !live.usable {
            Err(MoveRefusal::LspOffline)
        } else {
            Ok(live)
        }
    }

    /// Saved before the node is asked, so a crash in between leaves a trace and not a surprise.
    fn save_move(
        &mut self,
        kind: &str,
        sats: u64,
        address: Option<&str>,
        live: &ChannelView,
    ) -> Stored<(i64, String)> {
        let mut new = Move {
            id: 0,
            user_channel_id: live.user_channel_id.clone(),
            kind: kind.to_string(),
            sats,
            status: "asked".to_string(),
            funding_before: funding_text(live),
            receiver_before: live.receiver_sats,
            value_before: live.value_sats,
            funding: None,
            created_at: self.now(),
        };
        let price = self.prices.trusted();
        let saved = self.db.write(|tx| {
            new.id = moves::insert(tx, &new)?;
            let row = Payment {
                payment_id: new.payment_id(),
                kind: format!("move_{kind}"),
                direction: if kind == "out" { "sent" } else { "moved" }.to_string(),
                status: "pending".to_string(),
                amount_msat: sats * 1000,
                fee_msat: 0,
                price,
                usd_deducted: None,
                destination: address.map(str::to_string),
                txid: None,
                height: None,
                created_at: new.created_at,
            };
            payments::insert(tx, &row)?;
            Ok((new.id, row.payment_id))
        })?;
        self.asked_move = Some(saved.0);
        Ok(saved)
    }

    fn forget_move(&self, id: i64, payment_id: &str, error: &str) -> Stored<()> {
        audit_event("MOVE_REFUSED", json!({"id": id, "error": error}));
        self.db.write(|tx| {
            moves::remove(tx, id)?;
            payments::remove(tx, payment_id)
        })
    }

    pub(super) fn splice_negotiated(&mut self, channel: &str, funding: &Outpoint) -> Stored<()> {
        let moves = self.db.moves(Some(channel))?;
        let live = self.live_channel(channel);
        let known = moves
            .iter()
            .any(|old| old.funding.as_ref() == Some(funding));
        // Already final: what the channel shows says the rest.
        let is_final = live
            .as_ref()
            .is_some_and(|live| live.funding.as_ref() == Some(funding));
        if known || is_final {
            return Ok(());
        }
        let now = self.now();
        let mine = |status: &str| {
            moves
                .iter()
                .find(|old| old.is_mine() && old.status == status)
        };
        let late = mine("timed_out").filter(|old| (now - old.created_at).abs() < DAY_SECS);
        // The balance drops with a move of mine out of the channel, and hardly with the LSP's splice.
        let fits = |own: &&Move| live.as_ref().is_none_or(|live| own.explains(live));
        let own = mine("asked").or(late).filter(fits).or(mine("pending"));
        if let Some(own) = own {
            return self.db.write(|tx| {
                moves::set_funding(tx, own.id, funding, "pending")?;
                payments::hide_tx(tx, &funding.txid)?;
                payments::set_tx(tx, &own.payment_id(), Some(&funding.txid), "pending")
            });
        }
        let theirs = moves
            .iter()
            .find(|old| !old.is_mine() && old.status == "pending");
        let new = Move {
            id: 0,
            user_channel_id: channel.to_string(),
            kind: "lsp".to_string(),
            sats: 0,
            status: "pending".to_string(),
            funding_before: live.as_ref().map(funding_text).unwrap_or_default(),
            receiver_before: live.as_ref().map_or(0, |live| live.receiver_sats),
            value_before: live.as_ref().map_or(0, |live| live.value_sats),
            funding: Some(funding.clone()),
            created_at: now,
        };
        self.db.write(|tx| match theirs {
            Some(old) => moves::set_funding(tx, old.id, funding, "pending"),
            None => moves::insert(tx, &new).map(|_| ()),
        })
    }

    pub(super) fn splice_failed(&mut self, channel: &str) -> Stored<()> {
        let asked = self.db.open_moves()?.into_iter().find(|open| {
            open.user_channel_id == channel && open.is_mine() && open.status == "asked"
        });
        asked.map_or(Ok(()), |asked| self.move_failed(&asked, "failed"))
    }

    /// Finishes moves by what the node shows, so a lost event changes nothing.
    pub(super) fn settle_moves(&mut self) -> Stored<()> {
        for open in self.db.open_moves()? {
            if let Some(live) = self.live_channel(&open.user_channel_id) {
                match live.funding.as_ref() {
                    Some(funding) if funding.to_string() != open.funding_before => {
                        self.funding_changed(&open, funding, &live)?;
                    }
                    _ if open.status == "asked" && self.gets_no_answer(&open, &live) => {
                        self.move_failed(&open, "timed_out")?;
                    }
                    _ => (),
                }
            } else if self.is_closed(&open.user_channel_id)? {
                self.channel_closed_during(&open)?;
            }
        }
        Ok(())
    }

    fn gets_no_answer(&self, open: &Move, live: &ChannelView) -> bool {
        let now = self.now();
        // The node forgets a splice that both sides had not signed when it stopped.
        let forgotten = self.asked_move != Some(open.id)
            && live.usable
            && now - self.started_at >= RESTART_WAIT_SECS;
        forgotten || (now - open.created_at).abs() >= ANSWER_WAIT_SECS
    }

    fn funding_changed(
        &mut self,
        open: &Move,
        funding: &Outpoint,
        live: &ChannelView,
    ) -> Stored<()> {
        // Another splice can become final first; this one goes on from there.
        let of_another = self
            .db
            .moves(Some(&open.user_channel_id))?
            .iter()
            .any(|other| other.id != open.id && other.funding.as_ref() == Some(funding));
        let not_mine = match open.kind.as_str() {
            "in" => !self.took_my_coins(open, funding, live),
            _ => open.status == "asked" && !open.explains(live),
        };
        if of_another || not_mine {
            let (receiver, value) = (live.receiver_sats, live.value_sats);
            let taken_for_mine = open.is_mine() && open.funding.as_ref() == Some(funding);
            let now = self.now();
            return self.db.write(|tx| {
                moves::start_from(tx, open.id, funding, receiver, value)?;
                if taken_for_mine {
                    moves::ask_again(tx, open.id, now)?;
                    payments::clear_tx(tx, &open.payment_id())?;
                }
                Ok(())
            });
        }
        self.move_done(open, Some((funding, live.value_sats)))
    }

    /// Whether this funding holds the coins of my move in, and is not a splice of the LSP alone.
    fn took_my_coins(&self, open: &Move, funding: &Outpoint, live: &ChannelView) -> bool {
        let grown = live.value_sats.saturating_sub(open.value_before);
        // Half allows for payments meanwhile. After more of them the on-chain wallet has long listed it.
        let mine = live.receiver_sats >= open.receiver_before + grown.min(open.sats) / 2;
        (grown > 0 && mine) || self.lists(&funding.txid)
    }

    /// A closed channel ends every move: it either became final before the close or never will.
    fn channel_closed_during(&mut self, open: &Move) -> Stored<()> {
        if !open.is_mine() {
            return self.db.write(|tx| moves::set_status(tx, open.id, "failed"));
        }
        if open.status == "asked" {
            return self.move_failed(open, "failed");
        }
        let close = self.db.close_of(&open.user_channel_id)?;
        let spent = close.as_ref().and_then(|close| close.spent.as_ref());
        let row = self.db.payment_by_id(&open.payment_id())?;
        if row.is_some_and(|row| row.height.is_some())
            || (spent.is_some() && spent == open.funding.as_ref())
        {
            return self.move_done(open, None);
        }
        // The close took the old funding, and one output is spent only once.
        if close.is_some_and(|close| close.height.is_some()) {
            return self.move_failed(open, "failed");
        }
        Ok(())
    }

    /// `at` is the channel's new funding and size, when there still is a channel.
    fn move_done(&mut self, open: &Move, at: Option<(&Outpoint, u64)>) -> Stored<()> {
        let funding = at.map(|at| at.0).or(open.funding.as_ref());
        let amounts = at.and_then(|at| open.amounts(at.1));
        self.db.write(|tx| {
            if let Some(funding) = funding {
                moves::set_funding(tx, open.id, funding, "done")?;
            }
            if open.is_mine() {
                let txid = funding.map(|funding| funding.txid.as_str());
                if let Some(txid) = txid {
                    payments::hide_tx(tx, txid)?;
                }
                payments::set_tx(tx, &open.payment_id(), txid, "completed")?;
                if let Some((sats, fee_sats)) = amounts {
                    payments::set_amounts(tx, &open.payment_id(), sats, fee_sats)?;
                }
            }
            Ok(())
        })?;
        audit_event("MOVE_DONE", json!({"id": open.id, "kind": open.kind}));
        self.look_at_the_chain();
        if open.is_mine() {
            self.notices.push(Notice::MoveDone {
                kind: open.shown_kind(),
                sats: open.sats,
            });
        }
        Ok(())
    }

    fn move_failed(&mut self, open: &Move, status: &str) -> Stored<()> {
        self.db.write(|tx| {
            moves::set_status(tx, open.id, status)?;
            payments::set_status(tx, &open.payment_id(), "failed")
        })?;
        audit_event("MOVE_FAILED", json!({"id": open.id, "status": status}));
        self.notices.push(Notice::MoveFailed {
            kind: open.shown_kind(),
            sats: open.sats,
        });
        Ok(())
    }

    /// While the channel has two possible states the node shows the lower balance, which must not change the books.
    pub(super) fn splice_pending(&self) -> Stored<bool> {
        Ok(self.moving()?.is_some())
    }

    pub(super) fn moving(&self) -> Stored<Option<Moving>> {
        let open: Vec<Move> = self
            .db
            .open_moves()?
            .into_iter()
            // The LSP's splice may never confirm, and nothing here can end it.
            .filter(|open| open.is_mine() || (self.now() - open.created_at).abs() < DAY_SECS)
            .collect();
        let shown = open.iter().find(|open| open.is_mine()).or(open.first());
        Ok(shown.map(|open| Moving {
            kind: open.shown_kind(),
            sats: open.sats,
            txid: open.funding.as_ref().map(|funding| funding.txid.clone()),
        }))
    }

    /// Whether the channel already has its new size.
    fn has_arrived(&self, open: &Move) -> bool {
        self.live_channel(&open.user_channel_id)
            .is_some_and(|live| funding_text(&live) != open.funding_before)
    }

    /// Coins in the channel that the on-chain wallet still shows, because the node did not read the chain since.
    pub(super) fn counted_twice(&self) -> Stored<u64> {
        let Some(row) = self.db.last_moved_in()? else {
            return Ok(0);
        };
        let open = self.db.open_moves()?;
        let mine = open.iter().find(|open| open.payment_id() == row.payment_id);
        let in_channel =
            row.status == "completed" || mine.is_some_and(|open| self.has_arrived(open));
        // One that is this deep and still not listed was the LSP's: these coins never left.
        let not_mine = payments::depth(row.height, self.node.height()) >= SURELY_READ_DEPTH;
        if !in_channel || not_mine || row.txid.is_some_and(|txid| self.lists(&txid)) {
            return Ok(0);
        }
        Ok((row.amount_msat + row.fee_msat) / 1000)
    }

    /// Money that left the on-chain wallet and that the channel does not show yet.
    pub(super) fn moving_in_sats(&self) -> Stored<u64> {
        let open = self.db.open_moves()?.into_iter();
        let Some(open) = open
            .filter(|open| open.kind == "in")
            .find(|open| open.funding.is_some())
        else {
            return Ok(0);
        };
        if self.has_arrived(&open) {
            return Ok(0);
        }
        let txs = self.node.onchain_txs();
        let left = txs
            .iter()
            .find(|tx| open.funding.as_ref().is_some_and(|at| at.txid == tx.txid));
        Ok(left.map_or(0, |tx| tx.sats))
    }

    fn live_channel(&self, user_channel_id: &str) -> Option<ChannelView> {
        let channels = self.node.channels().into_iter();
        channels
            .into_iter()
            .find(|channel| channel.user_channel_id == user_channel_id)
    }

    fn is_closed(&self, user_channel_id: &str) -> Stored<bool> {
        let books = self.db.books()?;
        Ok(books.is_none_or(|books| books.user_channel_id != user_channel_id))
    }
}

fn funding_text(live: &ChannelView) -> String {
    let funding = live.funding.as_ref();
    funding.map(Outpoint::to_string).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::explorer::{Answers, Sight};
    use crate::fake::{channel_closed, outpoint};
    use crate::node::*;
    use crate::wallet::tests::Rig;
    use std::sync::atomic::Ordering;

    /// The usual channel with 200,000 sats, and 80,000 more on-chain.
    fn rig() -> Rig {
        let rig = Rig::with_channel();
        rig.node.with(|state| {
            state.height = 900;
            state.onchain = OnchainView {
                total_sats: 80_000,
                spendable_sats: 80_000,
            };
        });
        rig
    }

    fn negotiated(rig: &mut Rig, byte: &str) {
        rig.push(NodeEvent::SpliceNegotiated {
            user_channel_id: "7".to_string(),
            funding: outpoint(byte, 1),
        });
    }

    fn failed(rig: &mut Rig) {
        rig.push(NodeEvent::SpliceFailed {
            user_channel_id: "7".to_string(),
        });
    }

    /// The channel's new funding is final.
    fn locked(rig: &Rig, byte: &str, receiver_sats: u64) {
        resized(rig, byte, receiver_sats, 500_000);
    }

    fn resized(rig: &Rig, byte: &str, receiver_sats: u64, lsp_sats: u64) {
        rig.node.set_balance(receiver_sats);
        rig.node.with(|state| {
            state.channels[0].funding = Some(outpoint(byte, 1));
            state.channels[0].value_sats = receiver_sats + lsp_sats;
        });
    }

    /// The on-chain wallet knows that its coins went into the channel.
    fn listed(rig: &Rig, byte: &str) {
        rig.node.with(|state| {
            state.onchain = OnchainView::default();
            state.onchain_txs = vec![OnchainTx {
                txid: byte.repeat(32),
                incoming: false,
                sats: 79_700,
                fee_sats: 300,
                height: None,
                seen_at: 1,
            }];
        });
    }

    /// Kind, status and txid of the newest row in the history.
    fn newest(rig: &Rig) -> (String, String, Option<String>) {
        let row = rig.db.payments(1).unwrap().remove(0);
        (row.kind, row.status, row.txid)
    }

    fn row(status: &str, byte: Option<&str>) -> (String, String, Option<String>) {
        let txid = byte.map(|byte| byte.repeat(32));
        ("move_in".to_string(), status.to_string(), txid)
    }

    fn done() -> Notice {
        Notice::MoveDone {
            kind: MoveKind::In,
            sats: 80_000,
        }
    }

    fn not_done() -> Notice {
        Notice::MoveFailed {
            kind: MoveKind::In,
            sats: 80_000,
        }
    }

    #[test]
    fn moving_in_ends_when_the_channel_has_its_new_funding() {
        let mut rig = rig();
        let id = rig.wallet.move_in().unwrap();
        assert_eq!(rig.node.state.lock().unwrap().moves_in, 1);
        assert_eq!(rig.db.payments(1).unwrap()[0].payment_id, id);
        assert_eq!(newest(&rig), row("pending", None));
        assert_eq!(rig.wallet.snapshot().unwrap().total_sats, 280_000);
        negotiated(&mut rig, "e1");
        assert_eq!(newest(&rig), row("pending", Some("e1")));
        // The on-chain wallet has let go of the money, and the channel does not show it yet.
        rig.node.with(|state| {
            state.onchain = OnchainView::default();
            state.onchain_txs = vec![OnchainTx {
                txid: "e1".repeat(32),
                incoming: false,
                sats: 79_700,
                fee_sats: 300,
                height: None,
                seen_at: 1,
            }];
        });
        rig.wallet.tick();
        let snapshot = rig.wallet.snapshot().unwrap();
        assert_eq!(snapshot.total_sats, 279_700);
        let moving = snapshot.moving.unwrap();
        assert_eq!((moving.kind, moving.sats), (MoveKind::In, 80_000));
        locked(&rig, "e1", 279_700);
        assert_eq!(rig.wallet.snapshot().unwrap().total_sats, 279_700);
        rig.push(NodeEvent::ChannelReady {
            user_channel_id: "7".to_string(),
        });
        assert_eq!(newest(&rig), row("completed", Some("e1")));
        let snapshot = rig.wallet.snapshot().unwrap();
        assert_eq!((snapshot.moving, snapshot.total_sats), (None, 279_700));
        assert_eq!(rig.wallet.take_notices(), [done()]);
        assert_eq!(rig.sides(), (50.0, 50_000));
        assert_eq!(rig.db.payments(10).unwrap().len(), 1);
    }

    #[test]
    fn a_move_that_is_final_before_the_node_read_the_chain_counts_once() {
        let mut rig = rig();
        rig.wallet.move_in().unwrap();
        negotiated(&mut rig, "e1");
        assert_eq!(rig.wallet.snapshot().unwrap().total_sats, 280_000);
        // The on-chain wallet still shows the coins that the channel already has.
        locked(&rig, "e1", 279_700);
        assert_eq!(rig.wallet.snapshot().unwrap().total_sats, 279_700);
        rig.push(NodeEvent::ChannelReady {
            user_channel_id: "7".to_string(),
        });
        assert_eq!(newest(&rig), row("completed", Some("e1")));
        let snapshot = rig.wallet.snapshot().unwrap();
        assert_eq!(
            (snapshot.total_sats, snapshot.onchain.total_sats),
            (279_700, 0)
        );
        // The node would spend them a second time.
        assert!(rig.wallet.is_recording().unwrap());
        rig.node.with(|state| {
            state.onchain = OnchainView::default();
            state.onchain_txs = vec![OnchainTx {
                txid: "e1".repeat(32),
                incoming: false,
                sats: 79_700,
                fee_sats: 300,
                height: None,
                seen_at: 1,
            }];
        });
        assert_eq!(rig.wallet.snapshot().unwrap().total_sats, 279_700);
        assert!(!rig.wallet.is_recording().unwrap());
    }

    #[test]
    fn a_finished_move_shows_what_arrived_and_the_fee() {
        let mut rig = rig();
        rig.wallet.move_in().unwrap();
        negotiated(&mut rig, "e1");
        locked(&rig, "e1", 279_700);
        rig.wallet.tick();
        let row = rig.db.payments(1).unwrap().remove(0);
        assert_eq!((row.amount_msat, row.fee_msat), (79_700_000, 300_000));
    }

    #[test]
    fn a_move_the_node_refuses_leaves_nothing_behind() {
        let mut rig = rig();
        rig.node
            .with(|state| state.move_answers.push_back(Err("no".to_string())));
        assert_eq!(rig.wallet.move_in(), Err(MoveRefusal::NotStarted));
        assert_eq!(rig.db.payments(10).unwrap(), []);
        assert_eq!(rig.wallet.snapshot().unwrap().moving, None);
        assert!(rig.wallet.move_in().is_ok());
    }

    #[test]
    fn a_move_that_cannot_be_saved_does_not_start() {
        let mut rig = rig();
        rig.db
            .read(|conn| Ok(conn.execute_batch("PRAGMA query_only = ON")?))
            .unwrap();
        assert_eq!(rig.wallet.move_in(), Err(MoveRefusal::NotSaved));
        assert_eq!(rig.node.state.lock().unwrap().moves_in, 0);
    }

    #[test]
    fn a_move_that_a_restart_interrupted_ends_soon() {
        let mut rig = rig();
        rig.wallet.move_in().unwrap();
        // Within the same second.
        rig.restart();
        rig.node.with(|state| state.channels[0].usable = false);
        rig.wait(60);
        rig.wallet.tick();
        assert_eq!(rig.wallet.take_notices(), [], "the LSP is not there yet");
        rig.node.with(|state| state.channels[0].usable = true);
        rig.wallet.tick();
        assert_eq!(rig.wallet.take_notices(), [not_done()]);
        // It went through after all.
        negotiated(&mut rig, "e1");
        assert_eq!(newest(&rig), row("pending", Some("e1")));
    }

    #[test]
    fn only_one_move_at_a_time() {
        let mut rig = rig();
        rig.wallet.move_in().unwrap();
        assert_eq!(rig.wallet.move_in(), Err(MoveRefusal::Busy));
        negotiated(&mut rig, "e1");
        assert_eq!(rig.wallet.move_in(), Err(MoveRefusal::Busy));
        rig.wallet.take_look_now();
        locked(&rig, "e1", 279_700);
        rig.wallet.tick();
        // Until the on-chain wallet knows that its coins are gone, which it is asked to find out.
        assert!(rig.wallet.take_look_now());
        assert_eq!(rig.wallet.move_in(), Err(MoveRefusal::Busy));
        rig.node.with(|state| {
            state.onchain_txs = vec![OnchainTx {
                txid: "e1".repeat(32),
                incoming: false,
                sats: 79_700,
                fee_sats: 300,
                height: Some(901),
                seen_at: 1,
            }]
        });
        assert!(rig.wallet.move_in().is_ok());
    }

    #[test]
    fn a_move_needs_a_working_confirmed_channel_and_money() {
        let mut rig = rig();
        let refusal = |rig: &mut Rig, change: fn(&mut crate::fake::FakeState)| {
            rig.node.with(|state| {
                state.channels[0] = crate::fake::lsp_channel(200_000, 500_000);
                change(state);
            });
            rig.wallet.move_in().unwrap_err()
        };
        assert_eq!(
            refusal(&mut rig, |state| state.channels[0].confirmations = 0),
            MoveRefusal::NotConfirmed
        );
        assert_eq!(
            refusal(&mut rig, |state| state.channels[0].usable = false),
            MoveRefusal::LspOffline
        );
        let closing = |state: &mut crate::fake::FakeState| {
            state.channels[0].shutting_down = true;
            state.channels[0].usable = false;
        };
        assert_eq!(refusal(&mut rig, closing), MoveRefusal::Closing);
        assert_eq!(
            refusal(&mut rig, |state| state.onchain.spendable_sats = 900),
            MoveRefusal::NothingToMove
        );
        assert_eq!(
            refusal(&mut rig, |state| state.channels.clear()),
            MoveRefusal::NoChannel
        );
    }

    #[test]
    fn a_move_is_done_when_the_funding_changed_also_without_an_event() {
        let mut rig = rig();
        rig.wallet.move_in().unwrap();
        locked(&rig, "e1", 279_700);
        rig.wallet.tick();
        assert_eq!(newest(&rig), row("completed", Some("e1")));
        assert_eq!(rig.wallet.take_notices(), [done()]);
    }

    #[test]
    fn a_failed_negotiation_fails_the_move_and_says_so() {
        let mut rig = rig();
        rig.wallet.move_in().unwrap();
        failed(&mut rig);
        assert_eq!(newest(&rig), row("failed", None));
        assert_eq!(rig.wallet.take_notices(), [not_done()]);
        // A move that both sides signed is on its way; no later failure takes it back.
        rig.wallet.move_in().unwrap();
        negotiated(&mut rig, "e1");
        failed(&mut rig);
        assert_eq!(newest(&rig), row("pending", Some("e1")));
        assert_eq!(rig.wallet.take_notices(), []);
    }

    #[test]
    fn a_move_without_an_answer_is_released_after_ten_minutes_and_can_still_turn_up() {
        let mut rig = rig();
        rig.wallet.move_in().unwrap();
        rig.now.fetch_add(599, Ordering::SeqCst);
        rig.wallet.tick();
        assert_eq!(newest(&rig), row("pending", None));
        rig.now.fetch_add(1, Ordering::SeqCst);
        rig.wallet.tick();
        assert_eq!(newest(&rig), row("failed", None));
        assert_eq!(rig.wallet.take_notices(), [not_done()]);
        negotiated(&mut rig, "e1");
        assert_eq!(newest(&rig), row("pending", Some("e1")));
        locked(&rig, "e1", 279_700);
        rig.wallet.tick();
        assert_eq!(newest(&rig), row("completed", Some("e1")));
    }

    #[test]
    fn the_lsps_own_splice_is_not_shown_as_a_move_of_mine() {
        let mut rig = rig();
        negotiated(&mut rig, "1f");
        let moving = rig.wallet.snapshot().unwrap().moving.unwrap();
        assert_eq!((moving.kind, moving.sats), (MoveKind::Provider, 0));
        assert_eq!(rig.db.payments(10).unwrap(), []);
        assert_eq!(rig.wallet.move_in(), Err(MoveRefusal::Busy));
        locked(&rig, "1f", 200_000);
        rig.wallet.tick();
        assert_eq!(rig.wallet.snapshot().unwrap().moving, None);
        assert_eq!(rig.wallet.take_notices(), []);
        // Its funding does not finish a move that started before it was final.
        rig.wallet.move_in().unwrap();
        rig.wallet.tick();
        assert_eq!(newest(&rig), row("pending", None));
    }

    #[test]
    fn the_same_event_twice_changes_nothing() {
        let mut rig = rig();
        rig.wallet.move_in().unwrap();
        negotiated(&mut rig, "e1");
        negotiated(&mut rig, "e1");
        locked(&rig, "e1", 279_700);
        rig.wallet.tick();
        negotiated(&mut rig, "e1");
        assert_eq!(rig.wallet.snapshot().unwrap().moving, None);
        assert_eq!(rig.db.moves(None).unwrap().len(), 1);
    }

    #[test]
    fn a_fee_bump_keeps_the_move() {
        let mut rig = rig();
        rig.wallet.move_in().unwrap();
        negotiated(&mut rig, "e1");
        negotiated(&mut rig, "e2");
        assert_eq!(newest(&rig), row("pending", Some("e2")));
        locked(&rig, "e2", 279_700);
        rig.wallet.tick();
        assert_eq!(newest(&rig), row("completed", Some("e2")));
        assert_eq!(rig.db.moves(None).unwrap().len(), 1);
    }

    #[test]
    fn the_transactions_of_a_move_get_no_rows_of_their_own() {
        let mut rig = rig();
        let listed = |byte: &str| OnchainTx {
            txid: byte.repeat(32),
            incoming: false,
            sats: 80_000,
            fee_sats: 0,
            height: None,
            seen_at: 1,
        };
        rig.wallet.move_in().unwrap();
        // The node lists it before its event is handled.
        rig.node
            .with(|state| state.onchain_txs = vec![listed("e1")]);
        rig.wallet.tick();
        assert_eq!(newest(&rig), row("pending", None));
        negotiated(&mut rig, "e1");
        negotiated(&mut rig, "e2");
        rig.node
            .with(|state| state.onchain_txs = vec![listed("e1"), listed("e2")]);
        rig.wallet.tick();
        locked(&rig, "e1", 279_700);
        rig.wallet.tick();
        rig.wallet.tick();
        assert_eq!(newest(&rig), row("completed", Some("e1")));
        assert_eq!(rig.db.payments(10).unwrap().len(), 1);
    }

    #[test]
    fn another_splice_that_ends_first_does_not_finish_the_move() {
        let mut rig = rig();
        negotiated(&mut rig, "1f");
        rig.now.fetch_add(86_400, Ordering::SeqCst);
        rig.wallet.move_in().unwrap();
        locked(&rig, "1f", 200_000);
        rig.wallet.tick();
        assert_eq!(newest(&rig), row("pending", None));
        negotiated(&mut rig, "e1");
        locked(&rig, "e1", 279_700);
        rig.wallet.tick();
        assert_eq!(newest(&rig), row("completed", Some("e1")));
    }

    #[test]
    fn a_splice_of_the_lsp_that_comes_first_does_not_finish_my_move() {
        for told in [true, false] {
            let mut rig = rig();
            rig.wallet.move_in().unwrap();
            if told {
                negotiated(&mut rig, "1f");
            }
            resized(&rig, "1f", 200_000, 520_000);
            rig.wallet.tick();
            assert_eq!(newest(&rig), row("pending", None), "told: {told}");
            assert_eq!(rig.wallet.take_notices(), []);
            assert_eq!(rig.wallet.snapshot().unwrap().total_sats, 280_000);
            negotiated(&mut rig, "e1");
            resized(&rig, "e1", 279_700, 520_000);
            rig.wallet.tick();
            assert_eq!(newest(&rig), row("completed", Some("e1")));
            let moved = rig.db.payments(1).unwrap().remove(0);
            assert_eq!((moved.amount_msat, moved.fee_msat), (79_700_000, 300_000));
            listed(&rig, "e1");
            assert_eq!(rig.wallet.snapshot().unwrap().total_sats, 279_700);
            assert!(!rig.wallet.is_recording().unwrap());
        }
    }

    #[test]
    fn a_move_that_never_starts_after_the_lsps_splice_leaves_the_money_free() {
        // The LSP's splice comes while the wallet still waits, or after it gave up.
        for waited in [0, 600] {
            let mut rig = rig();
            rig.wallet.move_in().unwrap();
            rig.wait(waited);
            rig.wallet.tick();
            negotiated(&mut rig, "1f");
            rig.wait(3_600);
            resized(&rig, "1f", 200_000, 520_000);
            rig.wallet.tick();
            rig.wallet.take_notices();
            // The node starts the move only now, so it gets its ten minutes.
            rig.wait(599);
            rig.wallet.tick();
            assert_eq!(newest(&rig), row("pending", None), "waited: {waited}");
            rig.wait(1);
            rig.wallet.tick();
            assert_eq!(newest(&rig), row("failed", None));
            assert_eq!(rig.wallet.take_notices(), [not_done()]);
            assert_eq!(rig.wallet.snapshot().unwrap().total_sats, 280_000);
            assert!(!rig.wallet.is_recording().unwrap());
            assert!(rig.wallet.move_in().is_ok());
        }
    }

    #[test]
    fn a_splice_of_the_lsp_keeps_what_is_known_of_my_later_one() {
        let mut rig = rig();
        rig.wallet.move_in().unwrap();
        negotiated(&mut rig, "1f");
        negotiated(&mut rig, "e1");
        resized(&rig, "1f", 200_000, 520_000);
        rig.wallet.tick();
        assert_eq!(newest(&rig), row("pending", Some("e1")));
        resized(&rig, "e1", 279_700, 520_000);
        rig.wallet.tick();
        assert_eq!(newest(&rig), row("completed", Some("e1")));
    }

    #[test]
    fn a_move_that_the_fee_or_a_payment_ate_is_still_mine() {
        // The network took more than half of it.
        let mut rig = rig();
        rig.wallet.move_in().unwrap();
        negotiated(&mut rig, "e1");
        locked(&rig, "e1", 230_000);
        rig.wallet.tick();
        assert_eq!(newest(&rig), row("completed", Some("e1")));
        let moved = rig.db.payments(1).unwrap().remove(0);
        assert_eq!(
            (moved.amount_msat, moved.fee_msat),
            (30_000_000, 50_000_000)
        );
        // Most of it was spent over Lightning before the funding was final.
        let mut rig = super::tests::rig();
        rig.wallet.move_in().unwrap();
        negotiated(&mut rig, "e1");
        listed(&rig, "e1");
        resized(&rig, "e1", 205_000, 574_700);
        rig.wallet.tick();
        assert_eq!(newest(&rig), row("completed", Some("e1")));
    }

    #[test]
    fn coins_that_never_left_come_back_once_the_transaction_is_deep() {
        let mut rig = rig();
        rig.wallet.move_in().unwrap();
        negotiated(&mut rig, "1f");
        // A payment that arrives during the LSP's splice makes it look like the move.
        resized(&rig, "1f", 260_000, 460_000 + 20_000);
        rig.wallet.tick();
        assert_eq!(newest(&rig), row("completed", Some("1f")));
        let onchain = |rig: &Rig| rig.wallet.snapshot().unwrap().onchain.total_sats;
        let asks = |rig: &Rig| {
            let questions = rig.wallet.chain_questions().unwrap();
            questions.txs.contains(&"1f".repeat(32))
        };
        assert_eq!(onchain(&rig), 0);
        assert!(asks(&rig));
        rig.wallet.learn_from_the_chain(Answers {
            txs: [("1f".repeat(32), Sight::Confirmed { height: 901 })].into(),
            ..Default::default()
        });
        assert!(!asks(&rig));
        rig.node.with(|state| state.height = 905);
        assert_eq!(onchain(&rig), 0, "the node may not have read its block yet");
        assert_eq!(rig.wallet.move_in(), Err(MoveRefusal::Busy));
        rig.node.with(|state| state.height = 906);
        assert_eq!(onchain(&rig), 80_000);
        assert!(rig.wallet.move_in().is_ok());
    }

    #[test]
    fn a_move_forgets_the_block_of_the_lsps_transaction() {
        let mut rig = rig();
        rig.wallet.move_in().unwrap();
        negotiated(&mut rig, "1f");
        rig.wallet.learn_from_the_chain(Answers {
            txs: [("1f".repeat(32), Sight::Confirmed { height: 901 })].into(),
            ..Default::default()
        });
        assert_eq!(rig.db.payments(1).unwrap()[0].height, Some(901));
        resized(&rig, "1f", 200_000, 520_000);
        rig.wallet.tick();
        let moved = rig.db.payments(1).unwrap().remove(0);
        assert_eq!((moved.txid, moved.height), (None, None));
    }

    #[test]
    fn books_are_not_repaired_while_a_splice_is_pending() {
        let mut rig = rig();
        rig.set_books(199.0, 199_000);
        negotiated(&mut rig, "1f");
        // The larger reserve of the new funding makes the balance look smaller than it is.
        rig.node.set_balance(197_000);
        rig.wallet.tick();
        assert_eq!(rig.sides(), (199.0, 199_000));
        // The LSP's splice that never gets final stops counting after a day.
        rig.now.fetch_add(86_400, Ordering::SeqCst);
        rig.wallet.tick();
        assert_eq!(rig.sides(), (197.0, 197_000));
    }

    #[test]
    fn a_close_ends_a_move_that_never_started() {
        let mut rig = rig();
        rig.wallet.move_in().unwrap();
        rig.node.with(|state| state.channels.clear());
        rig.push(channel_closed("7", true));
        rig.wallet.tick();
        let moved = rig.db.payment_by_id("move-1").unwrap().unwrap();
        assert_eq!(moved.status, "failed");
        assert_eq!(rig.wallet.snapshot().unwrap().moving, None);
    }
}
