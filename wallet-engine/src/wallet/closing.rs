//! Closing the account: with the provider, alone, or by the provider, until the money is back on-chain.

use super::moves::DAY_SECS;
use super::Wallet;
use crate::explorer::{Answers, Spend};
use crate::node::{ChannelView, ClosingPart, ClosingState, OnchainTx, Outpoint};
use crate::snapshot::Notice;
use crate::store::closes::{self, SavedClose};
use crate::store::moves::Move;
use crate::store::openings::SavedOpening;
use crate::store::payments::{self, Payment};
use crate::store::{close_row, Result as Stored, StoreError};
use serde_json::json;
use stable_channels::audit::audit_event;
use stable_channels::constants::SATS_IN_BTC;

/// So many confirmations make a closing transaction final.
const FINAL_CLOSE_DEPTH: u32 = 6;
/// What the opener of a channel sets aside for a close alone: two outputs of 330 sats.
const SET_ASIDE_SATS: u64 = 660;
/// The wait before its own closing transactions are built or sent again.
const RETRY_SECS: i64 = 600;
/// After this long without any closing transaction the wallet sends its own.
const UNSEEN_CLOSE_SECS: i64 = 3_600;
/// After this long in the waiting line the wallet's own close counts as slow.
const SLOW_CLOSE_SECS: i64 = 3_600;

/// What the confirm step shows.
#[derive(Clone, Debug, PartialEq)]
pub struct CloseReview {
    pub sats: u64,
    pub usd: f64,
    /// The provider can't help, so only a close without it is left.
    pub alone: bool,
    /// How many blocks the money stays locked after a close alone.
    pub lock_blocks: Option<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CloseRefusal {
    #[error("There is no Lightning account to close.")]
    NoChannel,
    #[error("Your account is still being confirmed. Try again in a few minutes.")]
    NotConfirmed,
    #[error("Your last move is still being confirmed. Try again when it is done.")]
    Moving,
    #[error("The provider can't close the account with you right now. You can try again or close it without the provider.")]
    NotAgreed,
    #[error("The account could not be closed. Try again in a few minutes.")]
    NotStarted,
    #[error("The request could not be saved, so the account stays open.")]
    NotSaved,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Closing {
    pub sats: u64,
    pub step: ClosingStep,
    pub txid: Option<String>,
    /// The wallet's own closing transaction waits for its first confirmation longer than it should.
    pub slow: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClosingStep {
    /// Both sides are still working it out.
    Asked,
    Confirming {
        confirmations: u32,
    },
    /// After a close alone the money waits this many blocks.
    Locked {
        blocks: u32,
    },
    OnItsWay,
}

impl SavedClose {
    /// Whether this deposit is the close itself or brings its money home.
    fn is_paid_by(&self, tx: &OnchainTx) -> bool {
        tx.incoming && (self.txid.as_ref() == Some(&tx.txid) || self.sweeps.contains(&tx.txid))
    }
}

fn history_row(close: &SavedClose, price: Option<f64>, now: i64) -> Payment {
    Payment {
        payment_id: close.payment_id(),
        kind: "close".to_string(),
        direction: "moved".to_string(),
        status: "pending".to_string(),
        amount_msat: close.sats * 1000,
        fee_msat: 0,
        price,
        usd_deducted: None,
        destination: None,
        txid: None,
        height: None,
        created_at: now,
    }
}

impl From<StoreError> for CloseRefusal {
    fn from(error: StoreError) -> Self {
        audit_event("CLOSE_NOT_SAVED", json!({"error": error.to_string()}));
        CloseRefusal::NotSaved
    }
}

impl Wallet {
    pub fn review_close(&self) -> Result<CloseReview, CloseRefusal> {
        let live = self.channel_to_close()?;
        let price = self.prices.trusted().or(self.prices.last_known());
        let asked = self.db.close_of(&live.user_channel_id)?.is_some();
        Ok(CloseReview {
            sats: live.receiver_sats,
            usd: live.receiver_sats as f64 / SATS_IN_BTC as f64 * price.unwrap_or(0.0),
            alone: asked || !live.usable || live.shutting_down,
            lock_blocks: live.lock_blocks,
        })
    }

    fn channel_to_close(&self) -> Result<ChannelView, CloseRefusal> {
        let live = match self.open_channel()? {
            Some((_, live)) => live,
            None => self.stuck_opening()?.ok_or(CloseRefusal::NoChannel)?,
        };
        // A move that never gets final must not lock the money in for good.
        let recent = |open: &Move| (self.now() - open.created_at).abs() < DAY_SECS;
        if self.db.open_moves()?.iter().any(recent) {
            return Err(CloseRefusal::Moving);
        }
        // Until the opening has a block there may be nothing on the chain to close.
        if live.confirmations == 0 {
            return Err(CloseRefusal::NotConfirmed);
        }
        Ok(live)
    }

    /// Closes with the provider, or `alone` without it.
    pub fn close_account(&mut self, alone: bool) -> Result<(), CloseRefusal> {
        let live = self.channel_to_close()?;
        let before = self.db.close_of(&live.user_channel_id)?;
        let close = SavedClose {
            user_channel_id: live.user_channel_id.clone(),
            channel_id: live.channel_id.clone(),
            fundings: live.funding.clone().into_iter().collect(),
            sats: live.receiver_sats,
            alone,
            asked_at: Some(self.now()),
            ..Default::default()
        };
        // Saved first: the close is reported by an event that must find what the user wanted.
        self.db.write(|tx| closes::save(tx, &close))?;
        if let Err(error) = self.node.close(&live.user_channel_id, alone) {
            audit_event("CLOSE_REFUSED", json!({"alone": alone, "error": error}));
            self.db.write(|tx| match &before {
                Some(before) => closes::save(tx, before),
                None => closes::remove(tx, &live.user_channel_id),
            })?;
            return Err(if alone {
                CloseRefusal::NotStarted
            } else {
                CloseRefusal::NotAgreed
            });
        }
        self.look_at_the_chain();
        Ok(())
    }

    /// Every output that a close of this channel can spend.
    pub(super) fn fundings_of(&self, channel: &str) -> Stored<Vec<Outpoint>> {
        let mut fundings: Vec<Outpoint> = self.db.last_funding(channel)?.into_iter().collect();
        // A splice that was not final can still become the output that the close spends.
        let splices = self.db.moves(Some(channel))?.into_iter();
        for funding in splices
            .filter(|splice| splice.is_open())
            .filter_map(|splice| splice.funding)
        {
            if !fundings.contains(&funding) {
                fundings.push(funding);
            }
        }
        Ok(fundings)
    }

    /// The node dropped the channel, whoever wanted it.
    pub(super) fn channel_closed(
        &mut self,
        channel: &str,
        agreed: bool,
        reason: &str,
    ) -> Stored<()> {
        let now = self.now();
        let fundings = self.fundings_of(channel)?;
        let asked = self.db.close_of(channel)?.unwrap_or_default();
        let price = self.prices.trusted();
        let closed = self.db.write(|tx| {
            let Some(books) = close_row(tx, channel, now)? else {
                return Ok(false);
            };
            let close = SavedClose {
                user_channel_id: books.user_channel_id,
                channel_id: books.channel_id,
                fundings,
                sats: books.receiver_sats,
                agreed,
                closed_at: Some(now),
                reason: Some(reason.to_string()),
                ..asked
            };
            closes::save(tx, &close)?;
            let price = price.or(Some(books.last_price).filter(|price| *price > 0.0));
            payments::insert(tx, &history_row(&close, price, now))
        })?;
        if closed {
            audit_event(
                "CHANNEL_CLOSED",
                json!({"user_channel_id": channel, "agreed": agreed, "reason": reason}),
            );
            self.notices.push(Notice::ChannelClosed);
            self.look_at_the_chain();
            self.run("settle_closes", Self::settle_closes);
        }
        Ok(())
    }

    /// The same for a channel that never got as far as having books. True the first time.
    pub(super) fn close_opening(
        &mut self,
        opening: &SavedOpening,
        agreed: bool,
        reason: &str,
    ) -> Stored<bool> {
        let (Some(channel), Some(channel_id), Some(funding)) = (
            &opening.user_channel_id,
            &opening.channel_id,
            &opening.funding,
        ) else {
            return Ok(false);
        };
        let asked = self.db.close_of(channel)?.unwrap_or_default();
        if asked.closed_at.is_some() {
            return Ok(false);
        }
        let (now, price) = (self.now(), self.prices.trusted());
        let close = SavedClose {
            user_channel_id: channel.clone(),
            channel_id: channel_id.clone(),
            fundings: vec![funding.clone()],
            // The node's own list has the exact amount.
            sats: if asked.sats > 0 {
                asked.sats
            } else {
                opening.sats
            },
            agreed,
            closed_at: Some(now),
            reason: Some(reason.to_string()),
            ..asked
        };
        self.db.write(|tx| {
            closes::save(tx, &close)?;
            payments::insert(tx, &history_row(&close, price, now))
        })?;
        self.look_at_the_chain();
        self.run("settle_closes", Self::settle_closes);
        Ok(true)
    }

    /// The node never sends its own close of a channel with the LSP, so the wallet does.
    fn build_own_close(&mut self, close: &mut SavedClose) -> Stored<()> {
        let now = self.now();
        let nobody_closes = close.txid.is_none()
            && close
                .closed_at
                .is_some_and(|at| now - at >= UNSEEN_CLOSE_SECS);
        let waits = close
            .tried_at
            .is_some_and(|at| (now - at).abs() < RETRY_SECS);
        let wanted = !close.agreed && (close.alone || nobody_closes);
        if !wanted || waits || close.own_hex.is_some() || close.height.is_some() {
            return Ok(());
        }
        // The node has nothing to build it from.
        if self.is_lost_close(close)? {
            return Ok(());
        }
        close.tried_at = Some(now);
        match self.node.close_txs(&close.channel_id) {
            Ok(txs) => {
                close.own_txid = Some(txs.txid);
                close.own_funding = Some(txs.funding);
                close.own_hex = Some(txs.hex);
                close.bump_hex = Some(txs.bump_hex);
                self.look_at_the_chain();
            }
            Err(error) => audit_event("CLOSE_NOT_BUILT", json!({"error": error})),
        }
        Ok(())
    }

    /// The wallet's own closing transactions that should go out now.
    pub(super) fn closes_to_send(&self) -> Stored<Vec<String>> {
        let closes = self.db.open_closes()?.into_iter();
        Ok(closes
            .filter(|close| self.is_due(close))
            .flat_map(|close| [close.own_hex, close.bump_hex])
            .flatten()
            .collect())
    }

    fn is_due(&self, close: &SavedClose) -> bool {
        let waits = close
            .sent_at
            .is_some_and(|at| (self.now() - at).abs() < RETRY_SECS);
        close.own_hex.is_some() && close.height.is_none() && !waits
    }

    /// Outputs whose spender tells what became of the closes.
    pub(super) fn close_questions(&self) -> Stored<Vec<Outpoint>> {
        let mut fundings = Vec::new();
        for close in self.db.open_closes()? {
            // The search for a lost channel asks by itself, less often.
            if close.closed_at.is_some() && !self.is_lost_close(&close)? {
                fundings.extend(close.fundings);
            }
        }
        Ok(fundings)
    }

    pub(super) fn close_answers(&mut self, answers: &Answers) -> Stored<()> {
        for mut close in self.db.open_closes()? {
            let before = close.clone();
            let spends: Vec<(&Outpoint, &Spend)> = close
                .fundings
                .iter()
                .filter_map(|funding| answers.spends.get(funding).map(|spend| (funding, spend)))
                .collect();
            let is_splice = |txid: &str| close.fundings.iter().any(|funding| funding.txid == txid);
            let found = spends.iter().find_map(|(funding, spend)| match spend {
                Spend::Spent { by, height } if !is_splice(by) => {
                    Some(((*funding).clone(), by.clone(), *height))
                }
                _ => None,
            });
            let all_unspent = !spends.is_empty()
                && spends.len() == close.fundings.len()
                && spends.iter().all(|(_, spend)| **spend == Spend::Unspent);
            let overtaken = spends.iter().any(|(funding, spend)| {
                let in_a_block = |by: &str, height: &Option<u32>| is_splice(by) && height.is_some();
                close.own_funding.as_ref() == Some(*funding)
                    && matches!(spend, Spend::Spent { by, height } if in_a_block(by, height))
            });
            if let Some((funding, txid, height)) = found {
                (close.spent, close.txid, close.height) = (Some(funding), Some(txid), height);
            } else if all_unspent {
                close.height = None;
                // It has left the waiting line, so nobody may be closing any more.
                if close.txid != close.own_txid {
                    (close.spent, close.txid) = (None, None);
                }
                let late = |at: i64| self.now() - at >= DAY_SECS;
                close.agreed &= !close.closed_at.is_some_and(late);
            }
            if overtaken {
                if close.txid == close.own_txid {
                    (close.spent, close.txid) = (None, None);
                }
                (close.own_txid, close.own_funding, close.own_seen_at) = (None, None, None);
                (close.own_hex, close.bump_hex, close.sent_at) = (None, None, None);
            }
            let ours = close.txid.is_some() && close.txid == close.own_txid;
            let taken = close
                .own_hex
                .as_ref()
                .is_some_and(|hex| answers.accepted.contains(hex));
            // An explorer that has it already refuses it.
            if taken || (ours && self.is_due(&close)) {
                close.sent_at = Some(self.now());
            }
            if ours && close.own_seen_at.is_none() {
                close.own_seen_at = Some(self.now());
            }
            if close != before {
                self.save_close(&close)?;
            }
        }
        Ok(())
    }

    /// Keeps the close and its row in the history in step.
    pub(super) fn save_close(&self, close: &SavedClose) -> Stored<()> {
        let status = if close.done { "completed" } else { "pending" };
        self.db.write(|tx| {
            closes::save(tx, close)?;
            if let Some(txid) = &close.txid {
                payments::hide_tx(tx, txid)?;
            }
            payments::set_tx(tx, &close.payment_id(), close.txid.as_deref(), status)?;
            payments::set_height(tx, &close.payment_id(), close.height, status)
        })
    }

    /// Follows the closing transactions until their money is back.
    pub(super) fn settle_closes(&mut self) -> Stored<()> {
        for mut close in self.db.open_closes()? {
            if close.closed_at.is_none() {
                continue;
            }
            let before = close.clone();
            self.build_own_close(&mut close)?;
            self.note_parts(&mut close);
            if close.sats != before.sats {
                self.db
                    .write(|tx| payments::set_amounts(tx, &close.payment_id(), close.sats, 0))?;
            }
            let txs = self.node.onchain_txs();
            let payout = txs
                .iter()
                .find(|tx| close.txid.as_deref() == Some(&tx.txid));
            if let Some(payout) = payout {
                close.height = payout.height;
            }
            let final_now = payments::depth(close.height, self.node.height()) >= FINAL_CLOSE_DEPTH;
            if final_now && self.parts_left(&close)?.is_empty() {
                close.done = true;
                let arrived: u64 = txs
                    .iter()
                    .filter(|tx| close.is_paid_by(tx))
                    .map(|tx| tx.sats)
                    .sum();
                if arrived > 0 {
                    let fee_sats = close.sats.saturating_sub(arrived);
                    self.db.write(|tx| {
                        payments::set_amounts(tx, &close.payment_id(), arrived, fee_sats)
                    })?;
                }
            }
            if close != before {
                self.save_close(&close)?;
            }
        }
        Ok(())
    }

    /// Takes over what the node lists of this close: the amount is exact, and the sweeps bring it home.
    fn note_parts(&self, close: &mut SavedClose) {
        let mut parts = self.node.closing_parts();
        parts.retain(|part| part.channel_id.as_ref() == Some(&close.channel_id));
        if parts.is_empty() {
            return;
        }
        close.sats = parts.iter().map(|part| part.sats).sum();
        let now = self.now();
        if close
            .seen_at
            .is_none_or(|at| (now - at).abs() >= RETRY_SECS)
        {
            close.seen_at = Some(now);
        }
        for part in parts {
            if let ClosingState::Sweep { txid: Some(txid) } = part.state {
                if !close.sweeps.contains(&txid) {
                    close.sweeps.push(txid);
                }
            }
        }
    }

    /// Money that no list of the node has right now: it only counts as arrived once the on-chain wallet shows it.
    pub(super) fn in_between(
        &self,
        listed: &[ClosingPart],
        txs: &[OnchainTx],
    ) -> Stored<Vec<ClosingPart>> {
        let mut missing = Vec::new();
        for close in self.db.open_closes()? {
            let is_listed = listed
                .iter()
                .any(|part| part.channel_id.as_ref() == Some(&close.channel_id));
            // After a day the node has finished with it, and only the last step was not seen.
            let recent = |at: i64| (self.now() - at).abs() < DAY_SECS;
            if is_listed || close.sats == 0 || !close.seen_at.is_some_and(recent) {
                continue;
            }
            if !self.has_paid(&close, txs)? {
                missing.push(ClosingPart {
                    channel_id: Some(close.channel_id),
                    sats: close.sats,
                    state: ClosingState::Sweep { txid: None },
                });
            }
        }
        Ok(missing)
    }

    fn has_paid(&self, close: &SavedClose, txs: &[OnchainTx]) -> Stored<bool> {
        for tx in txs {
            if close.is_paid_by(tx) || self.looks_like_payout(close, tx)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn parts_left(&self, close: &SavedClose) -> Stored<Vec<ClosingPart>> {
        let parts = self.waiting_parts()?.into_iter();
        Ok(parts
            .filter(|part| part.channel_id.as_ref() == Some(&close.channel_id))
            .collect())
    }

    /// Whether the on-chain wallet already has what this close pays out.
    pub(super) fn is_paid_out(&self, channel_id: &str, txs: &[OnchainTx]) -> Stored<bool> {
        for close in self.db.open_closes()? {
            if close.channel_id == channel_id && self.has_paid(&close, txs)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether this unknown deposit is most likely the payout of a close that no explorer has named yet.
    pub(super) fn may_be_payout(&self, tx: &OnchainTx) -> Stored<bool> {
        for close in self.db.open_closes()? {
            if self.looks_like_payout(&close, tx)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn looks_like_payout(&self, close: &SavedClose, tx: &OnchainTx) -> Stored<bool> {
        // The network fee may have come out of the wallet's side.
        let fitting = close.sats * 9 / 10..=close.sats + SET_ASIDE_SATS;
        let amount_fits = fitting.contains(&tx.sats);
        let nameless = close.agreed && close.closed_at.is_some() && close.txid.is_none();
        if !tx.incoming || !nameless || !amount_fits {
            return Ok(false);
        }
        let known = self.db.read(|conn| payments::by_txid(conn, &tx.txid))?;
        Ok(known.is_none())
    }

    /// Whether the user or the node ended this channel, although it may still be listed.
    pub(super) fn is_closing(&self, channel: &str) -> Stored<bool> {
        Ok(self.db.close_of(channel)?.is_some())
    }

    pub(super) fn closing(&self) -> Stored<Option<Closing>> {
        let Some(close) = self.db.open_closes()?.into_iter().next() else {
            return Ok(None);
        };
        let tip = self.node.height();
        let parts = self.parts_left(&close)?;
        let locked = parts.iter().filter_map(|part| match part.state {
            ClosingState::Locked { until } if until > tip => Some(until - tip),
            _ => None,
        });
        let sweeping = |part: &ClosingPart| {
            matches!(
                part.state,
                ClosingState::Sweep { .. } | ClosingState::Locked { .. }
            )
        };
        let step = if close.closed_at.is_none() {
            ClosingStep::Asked
        } else if let Some(blocks) = locked.max() {
            ClosingStep::Locked { blocks }
        } else if parts.iter().any(sweeping) {
            ClosingStep::OnItsWay
        } else {
            ClosingStep::Confirming {
                confirmations: payments::depth(close.height, tip),
            }
        };
        let left: u64 = parts.iter().map(|part| part.sats).sum();
        let slow = close.height.is_none()
            && close.txid.is_some()
            && close.txid == close.own_txid
            && close
                .own_seen_at
                .is_some_and(|at| self.now() - at >= SLOW_CLOSE_SECS);
        Ok(Some(Closing {
            sats: if left > 0 { left } else { close.sats },
            step,
            txid: close.txid,
            slow,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{channel_closed, lsp_channel, outpoint};
    use crate::node::*;
    use crate::wallet::tests::Rig;
    use crate::wallet::{MoveKind, MoveRefusal, OpenBlock, OpenOffer};

    /// The usual channel with 200,000 sats at block 900.
    fn rig() -> Rig {
        let mut rig = Rig::with_channel();
        rig.node.with(|state| {
            state.height = 900;
            state.lsp_connected = true;
        });
        rig.wallet.tick();
        rig.wallet.take_notices();
        rig
    }

    fn part(sats: u64, state: ClosingState) -> ClosingPart {
        ClosingPart {
            channel_id: Some("aa".repeat(32)),
            sats,
            state,
        }
    }

    /// The node dropped the channel; its money is in `state`.
    fn dropped(rig: &mut Rig, agreed: bool, state: ClosingState) {
        rig.node.with(|node| {
            node.channels.clear();
            node.closing_parts = vec![part(200_000, state)];
        });
        rig.push(channel_closed("7", agreed));
    }

    fn payout(sats: u64, height: Option<u32>) -> OnchainTx {
        OnchainTx {
            txid: "c1".repeat(32),
            incoming: true,
            sats,
            fee_sats: 0,
            height,
            seen_at: 1,
        }
    }

    fn arrives(rig: &Rig, sats: u64, height: Option<u32>) {
        rig.node.with(|state| {
            state.onchain.total_sats = sats;
            state.onchain_txs = vec![payout(sats, height)];
        });
    }

    fn spent(rig: &mut Rig, funding: Outpoint, by: &str, height: Option<u32>) {
        let spend = Spend::Spent {
            by: by.repeat(32),
            height,
        };
        let answers = Answers {
            spends: [(funding, spend)].into(),
            ..Default::default()
        };
        rig.wallet.learn_from_the_chain(answers);
    }

    fn total(rig: &Rig) -> u64 {
        rig.wallet.snapshot().unwrap().total_sats
    }

    fn step(rig: &Rig) -> Option<ClosingStep> {
        let closing = rig.wallet.snapshot().unwrap().closing;
        closing.map(|closing| closing.step)
    }

    /// Kind, status and txid of every row in the history, the newest first.
    fn history(rig: &Rig) -> Vec<(String, String, Option<String>)> {
        let rows = rig.db.payments(10).unwrap().into_iter();
        rows.map(|row| (row.kind, row.status, row.txid)).collect()
    }

    fn close_row(status: &str, byte: Option<&str>) -> (String, String, Option<String>) {
        let txid = byte.map(|byte| byte.repeat(32));
        ("close".to_string(), status.to_string(), txid)
    }

    #[test]
    fn the_review_shows_the_balance_and_whether_the_provider_can_help() {
        let rig = rig();
        let review = rig.wallet.review_close().unwrap();
        let expected = CloseReview {
            sats: 200_000,
            usd: 200.0,
            alone: false,
            lock_blocks: Some(144),
        };
        assert_eq!(review, expected);
        rig.node.with(|state| state.channels[0].usable = false);
        assert!(rig.wallet.review_close().unwrap().alone);
        rig.node.with(|state| {
            state.channels[0] = lsp_channel(200_000, 500_000);
            state.channels[0].shutting_down = true;
        });
        assert!(rig.wallet.review_close().unwrap().alone);
        let none = Rig::empty().wallet.review_close();
        assert_eq!(none, Err(CloseRefusal::NoChannel));
    }

    #[test]
    fn a_payout_with_the_money_set_aside_for_the_close_is_known_too() {
        let mut rig = rig();
        rig.wallet.close_account(false).unwrap();
        dropped(&mut rig, true, ClosingState::NotOnChain);
        rig.wallet.take_notices();
        // Whoever opened the channel gets that back.
        arrives(&rig, 200_536, Some(900));
        rig.wallet.tick();
        assert_eq!(total(&rig), 200_536);
        assert_eq!(rig.wallet.take_notices(), []);
        assert_eq!(history(&rig).len(), 1);
    }

    #[test]
    fn an_account_whose_opening_has_no_block_is_not_closed() {
        let mut rig = rig();
        rig.node.with(|state| state.channels[0].confirmations = 0);
        assert_eq!(rig.wallet.review_close(), Err(CloseRefusal::NotConfirmed));
        for alone in [false, true] {
            assert_eq!(
                rig.wallet.close_account(alone),
                Err(CloseRefusal::NotConfirmed)
            );
        }
        assert!(rig.node.state.lock().unwrap().closes.is_empty());
    }

    #[test]
    fn closing_is_saved_and_survives_a_restart() {
        let mut rig = rig();
        assert_eq!(rig.wallet.close_account(false), Ok(()));
        assert_eq!(rig.node.state.lock().unwrap().closes, [false]);
        assert_eq!(step(&rig), Some(ClosingStep::Asked));
        assert_eq!(total(&rig), 200_000);
        rig.restart();
        assert_eq!(step(&rig), Some(ClosingStep::Asked));
        assert!(rig.wallet.review_close().unwrap().alone);
        dropped(&mut rig, true, ClosingState::NotOnChain);
        assert_eq!(rig.wallet.take_notices(), [Notice::ChannelClosed]);
        assert_eq!(
            step(&rig),
            Some(ClosingStep::Confirming { confirmations: 0 })
        );
        assert_eq!(history(&rig), [close_row("pending", None)]);
        // The same event again changes nothing.
        rig.push(channel_closed("7", true));
        assert_eq!(rig.wallet.take_notices(), []);
        assert_eq!(history(&rig).len(), 1);
    }

    #[test]
    fn a_refused_close_can_be_done_alone() {
        let mut rig = rig();
        rig.node
            .with(|state| state.close_answers.push_back(Err("no".to_string())));
        assert_eq!(
            rig.wallet.close_account(false),
            Err(CloseRefusal::NotAgreed)
        );
        assert_eq!(step(&rig), None);
        rig.node
            .with(|state| state.close_answers.push_back(Err("no".to_string())));
        assert_eq!(
            rig.wallet.close_account(true),
            Err(CloseRefusal::NotStarted)
        );
        assert_eq!(rig.wallet.close_account(true), Ok(()));
        assert_eq!(rig.node.state.lock().unwrap().closes, [false, true, true]);
    }

    #[test]
    fn a_close_that_cannot_be_saved_does_not_start() {
        let mut rig = rig();
        rig.db
            .read(|conn| Ok(conn.execute_batch("PRAGMA query_only = ON")?))
            .unwrap();
        assert_eq!(rig.wallet.close_account(false), Err(CloseRefusal::NotSaved));
        assert!(rig.node.state.lock().unwrap().closes.is_empty());
    }

    #[test]
    fn the_close_transaction_is_found_and_the_deposit_is_not_shown_twice() {
        let mut rig = rig();
        rig.wallet.close_account(false).unwrap();
        dropped(&mut rig, true, ClosingState::NotOnChain);
        let asked = rig.wallet.chain_questions().unwrap().spends;
        assert_eq!(asked, [outpoint("f0", 0)].into());
        // The on-chain wallet sees the payout before an explorer says what it is.
        arrives(&rig, 199_800, None);
        rig.wallet.tick();
        assert_eq!(history(&rig), [close_row("pending", None)]);
        assert_eq!(rig.wallet.take_notices(), [Notice::ChannelClosed]);
        spent(&mut rig, outpoint("f0", 0), "c1", None);
        assert_eq!(history(&rig), [close_row("pending", Some("c1"))]);
        assert_eq!(total(&rig), 199_800);
        for (tip, confirmations) in [(901, 1), (905, 5)] {
            rig.node.with(|state| state.height = tip);
            arrives(&rig, 199_800, Some(901));
            rig.wallet.tick();
            assert_eq!(step(&rig), Some(ClosingStep::Confirming { confirmations }));
        }
        rig.node.with(|state| {
            state.height = 906;
            state.closing_parts.clear();
        });
        rig.wallet.tick();
        assert_eq!(step(&rig), None);
        assert_eq!(history(&rig), [close_row("completed", Some("c1"))]);
        let row = rig.db.payments(1).unwrap().remove(0);
        assert_eq!((row.amount_msat, row.fee_msat), (199_800_000, 200_000));
        assert!(rig.wallet.chain_questions().unwrap().spends.is_empty());
    }

    #[test]
    fn the_total_stays_the_same_through_an_agreed_close() {
        let mut rig = rig();
        rig.wallet.close_account(false).unwrap();
        rig.node.with(|state| {
            state.channels.clear();
            state.closing_parts = vec![part(200_000, ClosingState::NotOnChain)];
        });
        // The event is not handled yet.
        assert_eq!(total(&rig), 200_000);
        rig.push(channel_closed("7", true));
        assert_eq!(total(&rig), 200_000);
        arrives(&rig, 200_000, None);
        assert_eq!(total(&rig), 200_000);
        rig.wallet.tick();
        assert_eq!(total(&rig), 200_000);
        rig.node.with(|state| {
            state.closing_parts = vec![part(200_000, ClosingState::PaidDirectly)];
        });
        arrives(&rig, 200_000, Some(901));
        assert_eq!(total(&rig), 200_000);
        spent(&mut rig, outpoint("f0", 0), "c1", Some(901));
        assert_eq!(total(&rig), 200_000);
        rig.node.with(|state| state.closing_parts.clear());
        assert_eq!(total(&rig), 200_000);
    }

    #[test]
    fn a_close_by_the_lsp_gets_a_row_too() {
        let mut rig = rig();
        dropped(&mut rig, false, ClosingState::Disputed);
        let row = rig.db.payments(1).unwrap().remove(0);
        assert_eq!(
            (row.kind.as_str(), row.direction.as_str()),
            ("close", "moved")
        );
        assert_eq!((row.amount_msat, row.price), (200_000_000, Some(100_000.0)));
        spent(&mut rig, outpoint("f0", 0), "c1", Some(901));
        rig.node.with(|state| {
            state.height = 910;
            state.closing_parts = vec![part(199_000, ClosingState::Locked { until: 950 })];
        });
        rig.wallet.tick();
        assert_eq!(step(&rig), Some(ClosingStep::Locked { blocks: 40 }));
        rig.node.with(|state| {
            state.closing_parts = vec![part(199_000, ClosingState::Sweep { txid: None })]
        });
        rig.wallet.tick();
        assert_eq!(step(&rig), Some(ClosingStep::OnItsWay));
        assert_eq!(history(&rig), [close_row("pending", Some("c1"))]);
    }

    fn sweep(byte: &str) -> ClosingState {
        let txid = Some(byte.repeat(32));
        ClosingState::Sweep { txid }
    }

    fn swept(rig: &Rig, sats: u64) {
        rig.node.with(|state| {
            state.onchain.total_sats = sats;
            state.onchain_txs = vec![OnchainTx {
                txid: "5e".repeat(32),
                ..payout(sats, Some(951))
            }];
        });
    }

    #[test]
    fn money_that_the_node_hands_from_list_to_list_stays_counted() {
        let mut rig = rig();
        dropped(&mut rig, false, ClosingState::Locked { until: 950 });
        spent(&mut rig, outpoint("f0", 0), "c1", Some(901));
        rig.wallet.tick();
        // The lock is over, and the node has not taken the money up again yet.
        rig.node.with(|state| {
            state.height = 950;
            state.closing_parts.clear();
        });
        assert_eq!(total(&rig), 200_000);
        rig.wallet.tick();
        assert_eq!(step(&rig), Some(ClosingStep::OnItsWay));
        assert_eq!(history(&rig), [close_row("pending", Some("c1"))]);
        rig.node
            .with(|state| state.closing_parts = vec![part(200_000, sweep("5e"))]);
        rig.wallet.tick();
        assert_eq!(total(&rig), 200_000);
        // Gone from the node's lists before the on-chain wallet read the chain.
        rig.node.with(|state| state.closing_parts.clear());
        rig.wallet.tick();
        assert_eq!(total(&rig), 200_000);
        assert_eq!(history(&rig), [close_row("pending", Some("c1"))]);
        swept(&rig, 199_700);
        assert_eq!(total(&rig), 199_700);
        rig.wallet.tick();
        assert_eq!(step(&rig), None);
        assert_eq!(history(&rig), [close_row("completed", Some("c1"))]);
        let row = rig.db.payments(1).unwrap().remove(0);
        assert_eq!((row.amount_msat, row.fee_msat), (199_700_000, 300_000));
        assert_eq!(rig.wallet.take_notices(), [Notice::ChannelClosed]);
    }

    #[test]
    fn money_that_nobody_lists_for_a_day_has_arrived() {
        let mut rig = rig();
        dropped(&mut rig, false, ClosingState::Locked { until: 950 });
        spent(&mut rig, outpoint("f0", 0), "c1", Some(901));
        rig.node.with(|state| {
            state.height = 950;
            state.closing_parts.clear();
        });
        rig.wait(86_400 + 600);
        rig.wallet.tick();
        assert_eq!((total(&rig), step(&rig)), (0, None));
    }

    #[test]
    fn the_amount_of_a_close_is_what_the_node_lists() {
        let mut rig = rig();
        rig.node.with(|state| {
            state.channels.clear();
            state.closing_parts = vec![part(150_000, ClosingState::NotOnChain)];
        });
        rig.push(channel_closed("7", false));
        assert_eq!(rig.db.payments(1).unwrap()[0].amount_msat, 150_000_000);
        assert_eq!(rig.db.open_closes().unwrap()[0].sats, 150_000);
    }

    #[test]
    fn a_close_without_money_is_done_when_it_is_final() {
        let mut rig = rig();
        rig.node.with(|state| {
            state.channels.clear();
            state.closing_parts = vec![part(0, ClosingState::NotOnChain)];
        });
        rig.push(channel_closed("7", false));
        spent(&mut rig, outpoint("f0", 0), "c1", Some(901));
        rig.node.with(|state| {
            state.height = 910;
            state.closing_parts.clear();
        });
        rig.wallet.tick();
        assert_eq!((total(&rig), step(&rig)), (0, None));
    }

    #[test]
    fn a_splice_is_not_taken_for_the_close() {
        let mut rig = rig();
        rig.node.with(|state| {
            state.onchain = OnchainView {
                total_sats: 80_000,
                spendable_sats: 80_000,
            }
        });
        rig.wallet.move_in().unwrap();
        rig.splice("e1");
        rig.wallet.take_notices();
        dropped(&mut rig, false, ClosingState::NotOnChain);
        let asked = rig.wallet.chain_questions().unwrap().spends;
        assert_eq!(asked, [outpoint("f0", 0), outpoint("e1", 1)].into());
        spent(&mut rig, outpoint("f0", 0), "e1", Some(901));
        assert_eq!(rig.wallet.snapshot().unwrap().closing.unwrap().txid, None);
        spent(&mut rig, outpoint("e1", 1), "c1", Some(902));
        rig.wallet.tick();
        let done = Notice::MoveDone {
            kind: MoveKind::In,
            sats: 80_000,
        };
        assert_eq!(rig.wallet.take_notices(), [Notice::ChannelClosed, done]);
        assert_eq!(
            history(&rig)[0],
            close_row("pending", Some("c1")),
            "the close, and not the splice"
        );
    }

    #[test]
    fn a_close_right_after_a_splice_became_final_is_not_mixed_up_with_it() {
        for mine in [true, false] {
            let mut rig = rig();
            if mine {
                rig.node.with(|state| {
                    state.onchain = OnchainView {
                        total_sats: 80_000,
                        spendable_sats: 80_000,
                    }
                });
                rig.wallet.move_in().unwrap();
            }
            rig.splice("e1");
            rig.node.set_balance(279_700);
            rig.node.with(|state| {
                state.channels[0].funding = Some(outpoint("e1", 1));
                state.channels[0].value_sats += 79_700;
                state.onchain = OnchainView::default();
            });
            // No periodic check runs between the news and the close.
            rig.push(NodeEvent::ChannelReady {
                user_channel_id: "7".to_string(),
            });
            rig.wallet.close_account(true).unwrap();
            builds(&rig);
            dropped(&mut rig, false, ClosingState::NotOnChain);
            let answers = Answers {
                spends: [
                    (
                        outpoint("f0", 0),
                        Spend::Spent {
                            by: "e1".repeat(32),
                            height: Some(901),
                        },
                    ),
                    (outpoint("e1", 1), Spend::Unspent),
                ]
                .into(),
                ..Default::default()
            };
            rig.wallet.learn_from_the_chain(answers);
            assert_eq!(history(&rig)[0], close_row("pending", None), "mine: {mine}");
            assert_eq!(to_send(&rig), ["0200", "0201"], "it still has to go out");
        }
    }

    #[test]
    fn a_close_of_the_old_funding_ends_a_move_as_failed() {
        let mut rig = rig();
        rig.node.with(|state| {
            state.onchain = OnchainView {
                total_sats: 80_000,
                spendable_sats: 80_000,
            }
        });
        rig.wallet.move_in().unwrap();
        rig.splice("e1");
        dropped(&mut rig, false, ClosingState::NotOnChain);
        spent(&mut rig, outpoint("f0", 0), "c1", None);
        rig.wallet.tick();
        assert_eq!(rig.wallet.take_notices(), [Notice::ChannelClosed]);
        spent(&mut rig, outpoint("f0", 0), "c1", Some(902));
        rig.wallet.tick();
        let failed = Notice::MoveFailed {
            kind: MoveKind::In,
            sats: 80_000,
        };
        assert_eq!(rig.wallet.take_notices(), [failed]);
    }

    #[test]
    fn no_close_while_money_moves() {
        let mut rig = rig();
        rig.splice("1f");
        assert_eq!(rig.wallet.review_close(), Err(CloseRefusal::Moving));
        assert_eq!(rig.wallet.close_account(false), Err(CloseRefusal::Moving));
        assert_eq!(rig.wallet.close_account(true), Err(CloseRefusal::Moving));
        // A splice that never gets final must not lock the money in for good.
        rig.wait(86_400);
        assert_eq!(rig.wallet.close_account(true), Ok(()));
    }

    #[test]
    fn nothing_new_starts_until_the_close_is_confirmed() {
        let mut rig = rig();
        rig.node.with(|state| {
            state.onchain = OnchainView {
                total_sats: 80_000,
                spendable_sats: 80_000,
            }
        });
        rig.wallet.close_account(false).unwrap();
        assert_eq!(rig.wallet.move_in(), Err(MoveRefusal::Closing));
        dropped(&mut rig, true, ClosingState::NotOnChain);
        let offer = |rig: &Rig| rig.wallet.snapshot().unwrap().open_offer;
        assert_eq!(offer(&rig), OpenOffer::Blocked(OpenBlock::Closing));
        spent(&mut rig, outpoint("f0", 0), "c1", Some(898));
        assert!(matches!(offer(&rig), OpenOffer::Available { .. }));
    }

    const HOUR: i64 = 3_600;

    /// A close alone, dropped by the node, whose transactions can be built.
    fn alone() -> Rig {
        let mut rig = rig();
        rig.wallet.close_account(true).unwrap();
        builds(&rig);
        dropped(&mut rig, false, ClosingState::NotOnChain);
        rig
    }

    fn builds(rig: &Rig) {
        let txs = CloseTxs {
            txid: "0c".repeat(32),
            funding: outpoint("f0", 0),
            hex: "0200".to_string(),
            bump_hex: "0201".to_string(),
        };
        rig.node
            .with(|state| state.close_txs_answers.push_back(Ok(txs)));
    }

    fn to_send(rig: &Rig) -> Vec<String> {
        rig.wallet.chain_questions().unwrap().send
    }

    fn accepted(rig: &mut Rig) {
        let answers = Answers {
            accepted: ["0200".to_string(), "0201".to_string()].into(),
            ..Default::default()
        };
        rig.wallet.learn_from_the_chain(answers);
    }

    #[test]
    fn our_close_is_built_only_after_the_channel_is_gone() {
        let mut rig = rig();
        builds(&rig);
        rig.wallet.close_account(true).unwrap();
        rig.wallet.tick();
        assert_eq!(rig.node.state.lock().unwrap().close_txs_answers.len(), 1);
        assert!(to_send(&rig).is_empty());
        dropped(&mut rig, false, ClosingState::NotOnChain);
        assert_eq!(to_send(&rig), ["0200", "0201"]);
        assert!(rig.wallet.take_look_now(), "it leaves at once");
        // The built transactions outlive the app.
        rig.restart();
        assert_eq!(to_send(&rig), ["0200", "0201"]);
    }

    #[test]
    fn our_close_is_sent_every_ten_minutes_until_it_confirms() {
        let mut rig = alone();
        // No explorer took it, so it goes out with the next question.
        rig.wallet.learn_from_the_chain(Answers::default());
        assert_eq!(to_send(&rig), ["0200", "0201"]);
        accepted(&mut rig);
        assert!(to_send(&rig).is_empty());
        rig.wait(599);
        assert!(to_send(&rig).is_empty());
        rig.wait(1);
        assert_eq!(to_send(&rig), ["0200", "0201"]);
        // Refused because the explorers have it already.
        spent(&mut rig, outpoint("f0", 0), "0c", None);
        assert!(to_send(&rig).is_empty());
        rig.wait(600);
        assert_eq!(to_send(&rig), ["0200", "0201"]);
        spent(&mut rig, outpoint("f0", 0), "0c", Some(901));
        assert!(to_send(&rig).is_empty());
        rig.wait(600);
        assert!(to_send(&rig).is_empty());
    }

    #[test]
    fn a_failed_build_is_tried_again() {
        let mut rig = rig();
        rig.wallet.close_account(true).unwrap();
        rig.node
            .with(|state| state.close_txs_answers.push_back(Err("busy".to_string())));
        dropped(&mut rig, false, ClosingState::NotOnChain);
        builds(&rig);
        rig.wait(599);
        rig.wallet.tick();
        assert!(to_send(&rig).is_empty());
        rig.wait(1);
        rig.wallet.tick();
        assert_eq!(to_send(&rig), ["0200", "0201"]);
    }

    #[test]
    fn the_lsps_close_ends_ours() {
        let mut rig = alone();
        spent(&mut rig, outpoint("f0", 0), "c1", None);
        assert_eq!(to_send(&rig), ["0200", "0201"], "ours may still win");
        spent(&mut rig, outpoint("f0", 0), "c1", Some(901));
        assert!(to_send(&rig).is_empty());
        assert_eq!(history(&rig), [close_row("pending", Some("c1"))]);
        // The block is undone, and then the race is open again.
        let unspent = Answers {
            spends: [(outpoint("f0", 0), Spend::Unspent)].into(),
            ..Default::default()
        };
        rig.wallet.learn_from_the_chain(unspent);
        assert_eq!(to_send(&rig), ["0200", "0201"]);
    }

    #[test]
    fn a_close_that_waits_an_hour_is_slow() {
        let mut rig = alone();
        let slow = |rig: &Rig| rig.wallet.snapshot().unwrap().closing.unwrap().slow;
        rig.wait(HOUR);
        assert!(!slow(&rig), "nobody has seen it yet");
        spent(&mut rig, outpoint("f0", 0), "0c", None);
        rig.wait(HOUR - 1);
        spent(&mut rig, outpoint("f0", 0), "0c", None);
        assert!(!slow(&rig));
        rig.wait(1);
        assert!(slow(&rig));
        spent(&mut rig, outpoint("f0", 0), "0c", Some(901));
        assert!(!slow(&rig));
    }

    #[test]
    fn a_close_nobody_sends_is_sent_by_the_wallet() {
        let mut rig = rig();
        builds(&rig);
        dropped(&mut rig, false, ClosingState::NotOnChain);
        rig.wallet.tick();
        assert!(to_send(&rig).is_empty(), "the provider sends its own");
        rig.wait(HOUR);
        rig.wallet.tick();
        assert_eq!(to_send(&rig), ["0200", "0201"]);
    }

    #[test]
    fn a_close_that_is_on_its_way_is_not_doubled() {
        for agreed in [true, false] {
            let mut rig = rig();
            builds(&rig);
            dropped(&mut rig, agreed, ClosingState::NotOnChain);
            if !agreed {
                spent(&mut rig, outpoint("f0", 0), "c1", None);
            }
            rig.wait(2 * HOUR);
            rig.wallet.tick();
            assert!(to_send(&rig).is_empty(), "agreed: {agreed}");
        }
    }

    fn unspent(rig: &mut Rig) {
        let answers = Answers {
            spends: [(outpoint("f0", 0), Spend::Unspent)].into(),
            ..Default::default()
        };
        rig.wallet.learn_from_the_chain(answers);
    }

    #[test]
    fn our_close_is_built_again_when_a_late_splice_took_its_place() {
        let mut rig = rig();
        rig.splice("f9");
        rig.wait(25 * HOUR);
        rig.wallet.close_account(true).unwrap();
        builds(&rig);
        dropped(&mut rig, false, ClosingState::NotOnChain);
        assert_eq!(to_send(&rig), ["0200", "0201"]);
        let of_the_splice = CloseTxs {
            txid: "0d".repeat(32),
            funding: outpoint("f9", 1),
            hex: "0300".to_string(),
            bump_hex: "0301".to_string(),
        };
        rig.node
            .with(|state| state.close_txs_answers.push_back(Ok(of_the_splice)));
        // A splice without a block can still be dropped.
        spent(&mut rig, outpoint("f0", 0), "f9", None);
        assert_eq!(to_send(&rig), ["0200", "0201"]);
        spent(&mut rig, outpoint("f0", 0), "f9", Some(910));
        assert!(
            to_send(&rig).is_empty(),
            "nobody can send the old one any more"
        );
        rig.wait(601);
        rig.wallet.tick();
        assert_eq!(to_send(&rig), ["0300", "0301"]);
    }

    #[test]
    fn a_close_that_nobody_knows_any_more_is_replaced_by_our_own() {
        for (agreed, patience) in [(true, 24 * HOUR), (false, HOUR)] {
            let mut rig = rig();
            rig.wallet.close_account(false).unwrap();
            dropped(&mut rig, agreed, ClosingState::PaidDirectly);
            spent(&mut rig, outpoint("f0", 0), "c1", None);
            rig.wait(patience + 1);
            rig.wallet.tick();
            assert!(to_send(&rig).is_empty(), "it waits for its block");
            builds(&rig);
            unspent(&mut rig);
            rig.wallet.tick();
            assert_eq!(to_send(&rig), ["0200", "0201"], "agreed: {agreed}");
            assert_eq!(total(&rig), 200_000);
        }
    }

    #[test]
    fn an_agreed_close_gets_a_day_to_show_up() {
        let mut rig = rig();
        rig.wallet.close_account(false).unwrap();
        dropped(&mut rig, true, ClosingState::PaidDirectly);
        rig.wait(23 * HOUR);
        unspent(&mut rig);
        rig.wallet.tick();
        assert!(to_send(&rig).is_empty());
        // Without an answer nothing is known, however long it takes.
        rig.wait(48 * HOUR);
        rig.wallet.tick();
        assert!(to_send(&rig).is_empty());
    }
}
