//! Opening an account with the money that is on-chain.

use super::moves::DAY_SECS;
use super::Wallet;
use crate::config::{LspPeer, LspRefusal};
use crate::node::{ChannelView, OnchainTx, Outpoint};
use crate::snapshot::Notice;
use crate::store::openings::{self, SavedOpening};
use crate::store::payments::{self, Payment};
use crate::store::{Result as Stored, StoreError, WalletDb};
use serde_json::json;
use stable_channels::audit::audit_event;

const SMALLEST_ACCOUNT_SATS: u64 = 10_000;
/// A fee above one part in this many is called high.
const HIGH_FEE_PART: u64 = 50;
const OPENING_VBYTES: u64 = 54;
const INPUT_VBYTES: u64 = 68;
/// The transaction gets this long to show up before the opening can be cancelled.
const CANCEL_WAIT_SECS: i64 = 60;
/// How long the node may not list the channel before the opening counts as failed.
const LOST_OPENING_SECS: i64 = 60;
/// When the newest first invoice runs out.
const FIRST_INVOICE: &str = "first_invoice_until";
const OWN_LSP: &str = "own_lsp";

/// Whether the wallet offers to open an account now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum OpenOffer {
    /// There is an account already, or nothing to open one with.
    #[default]
    None,
    Blocked(OpenBlock),
    Available {
        /// The whole on-chain balance. The fee comes out of it.
        sats: u64,
        fee_sats: u64,
        /// The fee takes more than 2 %.
        high_fee: bool,
    },
}

/// The text is shown as it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum OpenBlock {
    #[error("Your last bitcoin payment is still being recorded. Try again in a minute.")]
    Busy,
    #[error("Your account is still being closed. Try again when that is confirmed.")]
    Closing,
    #[error("Your deposit needs 3 Bitcoin confirmations before you can open a Lightning account.")]
    Confirming,
    #[error("You need at least 10,000 sats after the network fee to open a Lightning account.")]
    TooSmall { min_sats: u64 },
    #[error("Wait for your current Lightning invoice to expire (about {minutes} min) before opening an account with on-chain bitcoin.")]
    InvoiceOpen { minutes: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum OpenRefusal {
    #[error("Opening an account is not available right now.")]
    NotAvailable,
    #[error("An account is already being opened.")]
    AlreadyOpening,
    #[error("Your on-chain balance changed. Check the amount and try again.")]
    BalanceChanged,
    #[error("The network fee could not be estimated. Try again later.")]
    NoFee,
    #[error("Couldn't reach the provider. Nothing was moved.")]
    Unreachable,
    #[error("The account was not opened. Your bitcoin is still on-chain.")]
    NotStarted,
    #[error("The request could not be saved, so nothing was moved.")]
    NotSaved,
    #[error("Opening can't be cancelled right now. Check Home for the latest status.")]
    TooLate,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Opening {
    /// The whole on-chain balance it uses, the network fee included.
    pub sats: u64,
    pub txid: Option<String>,
    pub confirmations: u32,
    pub confirmations_needed: Option<u32>,
    /// Its transaction is nowhere to be found, so the money can stay on-chain.
    pub can_cancel: bool,
    /// The transaction has blocks, but the provider has not finished in a day: only a close brings the money back.
    pub can_close: bool,
}

impl From<StoreError> for OpenRefusal {
    fn from(error: StoreError) -> Self {
        audit_event("OPENING_NOT_SAVED", json!({"error": error.to_string()}));
        OpenRefusal::NotSaved
    }
}

impl From<StoreError> for LspRefusal {
    fn from(error: StoreError) -> Self {
        audit_event("LSP_NOT_SAVED", json!({"error": error.to_string()}));
        LspRefusal::NotSaved
    }
}

/// The LSP the user chose for this wallet, if it is not the standard one.
pub fn own_lsp(db: &WalletDb) -> Stored<Option<LspPeer>> {
    match db.meta(OWN_LSP)?.filter(|text| !text.is_empty()) {
        Some(text) => LspPeer::parse(&text, "")
            .map(Some)
            .map_err(|_| StoreError::BadLsp),
        None => Ok(None),
    }
}

impl Wallet {
    pub(super) fn open_offer(&self) -> Stored<OpenOffer> {
        let money = self.onchain_now()?;
        if !self.node.channels().is_empty()
            || self.db.books()?.is_some()
            || self.db.open_opening()?.is_some()
            || money.total_sats == 0
        {
            return Ok(OpenOffer::None);
        }
        let txs = self.node.onchain_txs();
        let fee_sats = self.fee_for(opening_vbytes(&txs, money.spendable_sats));
        let min_sats = SMALLEST_ACCOUNT_SATS + fee_sats;
        let mut closes = self.db.open_closes()?.into_iter();
        let block = if closes.any(|close| close.height.is_none()) {
            OpenBlock::Closing
        } else if self.is_recording()? {
            OpenBlock::Busy
        } else if let Some(minutes) = self.first_invoice_minutes()? {
            OpenBlock::InvoiceOpen { minutes }
        } else if txs.iter().any(|tx| self.is_fresh(tx)) {
            OpenBlock::Confirming
        } else if money.spendable_sats < min_sats {
            OpenBlock::TooSmall { min_sats }
        } else {
            return Ok(OpenOffer::Available {
                sats: money.spendable_sats,
                fee_sats,
                high_fee: fee_sats * HIGH_FEE_PART > money.spendable_sats,
            });
        };
        Ok(OpenOffer::Blocked(block))
    }

    fn is_fresh(&self, tx: &OnchainTx) -> bool {
        payments::status_at(tx.height, self.node.height()) != "completed"
    }

    /// Opens an account with everything that is on-chain. `reviewed_sats` is the balance the user agreed to.
    pub fn open_account(&mut self, reviewed_sats: u64) -> Result<(), OpenRefusal> {
        if self.db.open_opening()?.is_some() {
            return Err(OpenRefusal::AlreadyOpening);
        }
        let OpenOffer::Available { sats, .. } = self.open_offer()? else {
            return Err(OpenRefusal::NotAvailable);
        };
        if sats != reviewed_sats {
            return Err(OpenRefusal::BalanceChanged);
        }
        if self.fee_rate.is_none() {
            return Err(OpenRefusal::NoFee);
        }
        if !self.node.lsp_connected() {
            return Err(OpenRefusal::Unreachable);
        }
        self.db.write(|tx| openings::insert(tx, sats, self.now()))?;
        let Some(mut opening) = self.db.open_opening()? else {
            return Err(OpenRefusal::NotSaved);
        };
        self.opening_unseen = false;
        let asked = self.node.open_channel();
        // After an error the channel can exist all the same; the node's list decides.
        let listed = self.channel_of(&opening).map(|live| live.user_channel_id);
        match (asked, listed) {
            (Ok(channel), _) | (Err(_), Some(channel)) => {
                opening.user_channel_id = Some(channel);
                if let Err(error) = self.db.write(|tx| openings::update(tx, &opening)) {
                    // The next check finds the channel by its other marks.
                    audit_event("OPENING_NOT_SAVED", json!({"error": error.to_string()}));
                }
                self.look_at_the_chain();
                Ok(())
            }
            (Err(error), None) => {
                audit_event(
                    "OPENING_NOT_STARTED",
                    json!({"error": format!("{error:?}")}),
                );
                opening.status = "failed".to_string();
                self.db.write(|tx| openings::update(tx, &opening))?;
                Err(OpenRefusal::NotStarted)
            }
        }
    }

    /// Gives an opening up whose transaction nobody has, so its money stays on-chain.
    pub fn cancel_opening(&mut self) -> Result<(), OpenRefusal> {
        let Some(mut opening) = self.db.open_opening()? else {
            return Err(OpenRefusal::TooLate);
        };
        let channel = opening.user_channel_id.clone();
        let Some(channel) = channel.filter(|_| self.can_cancel(&opening)) else {
            return Err(OpenRefusal::TooLate);
        };
        // Saved first: the close is reported by an event that must find the reason.
        opening.cancel_asked = true;
        self.db.write(|tx| openings::update(tx, &opening))?;
        if let Err(error) = self.node.close(&channel, true) {
            audit_event("CANCEL_REFUSED", json!({"error": error}));
            opening.cancel_asked = false;
            self.db.write(|tx| openings::update(tx, &opening))?;
            return Err(OpenRefusal::TooLate);
        }
        Ok(())
    }

    fn can_cancel(&self, opening: &SavedOpening) -> bool {
        let old_enough = opening
            .funded_at
            .is_some_and(|at| self.now() - at >= CANCEL_WAIT_SECS);
        let confirmed = self
            .channel_of(opening)
            .is_some_and(|live| live.confirmations > 0);
        old_enough && self.opening_unseen && !confirmed && !self.is_listed(opening)
    }

    fn is_listed(&self, opening: &SavedOpening) -> bool {
        let txs = self.node.onchain_txs();
        txs.iter().any(|tx| opening.txid() == Some(&tx.txid))
    }

    /// A paid first invoice opens an account too, so both ways must not run at once.
    pub fn note_first_invoice(&self, expires_at: i64) -> Stored<()> {
        if self
            .first_invoice_until()?
            .is_some_and(|until| until >= expires_at)
        {
            return Ok(());
        }
        self.db.set_meta(FIRST_INVOICE, &expires_at.to_string())
    }

    /// Nothing may still depend on the LSP that would be left.
    pub fn may_change_lsp(&self) -> Result<(), LspRefusal> {
        if !self.node.channels().is_empty() || self.db.books()?.is_some() {
            return Err(LspRefusal::AccountOpen);
        }
        if self.db.open_opening()?.is_some() {
            return Err(LspRefusal::Opening);
        }
        if self.searches_an_account()? {
            return Err(LspRefusal::Searching);
        }
        match self.first_invoice_minutes()? {
            Some(minutes) => Err(LspRefusal::InvoiceOpen { minutes }),
            None => Ok(()),
        }
    }

    /// Saves the LSP for the next start and ends this one, so nothing new begins with the old LSP. None is the standard one.
    pub fn change_lsp(&mut self, lsp: Option<&LspPeer>) -> Result<(), LspRefusal> {
        self.may_change_lsp()?;
        let text = lsp.map(LspPeer::to_string).unwrap_or_default();
        self.db.set_meta(OWN_LSP, &text)?;
        audit_event("LSP_CHANGED", json!({"lsp": text}));
        self.ended = true;
        Ok(())
    }

    fn first_invoice_until(&self) -> Stored<Option<i64>> {
        let saved = self.db.meta(FIRST_INVOICE)?;
        Ok(saved.and_then(|text| text.parse().ok()))
    }

    fn first_invoice_minutes(&self) -> Stored<Option<u64>> {
        let left = self
            .first_invoice_until()?
            .map_or(0, |until| until - self.now());
        Ok((left > 0).then(|| (left as u64).div_ceil(60)))
    }

    pub(super) fn opening(&self) -> Stored<Option<Opening>> {
        let Some(opening) = self.db.open_opening()? else {
            return Ok(None);
        };
        let live = self.channel_of(&opening);
        Ok(Some(Opening {
            sats: opening.sats,
            confirmations: live.as_ref().map_or(0, |live| live.confirmations),
            confirmations_needed: live.and_then(|live| live.confirmations_required),
            can_cancel: self.can_cancel(&opening),
            can_close: self.stuck_opening()?.is_some(),
            txid: opening.funding.map(|funding| funding.txid),
        }))
    }

    /// The channel of an opening that has blocks, but that the provider has not finished in a day.
    pub(super) fn stuck_opening(&self) -> Stored<Option<ChannelView>> {
        let Some(opening) = self.db.open_opening()? else {
            return Ok(None);
        };
        let old_enough = opening
            .funded_at
            .is_some_and(|at| (self.now() - at).abs() >= DAY_SECS);
        let live = self.channel_of(&opening).filter(|_| old_enough);
        Ok(live.filter(|live| live.confirmations > 0 && !live.ready))
    }

    /// Money that left the on-chain wallet for an account that is not open yet.
    pub(super) fn opening_sats(&self) -> Stored<u64> {
        let Some(opening) = self.db.open_opening()? else {
            return Ok(0);
        };
        let Some(live) = self
            .channel_of(&opening)
            .filter(|_| self.is_listed(&opening))
        else {
            return Ok(0);
        };
        let books = self.db.books()?;
        let counted = books.is_some_and(|books| books.user_channel_id == live.user_channel_id);
        Ok(if counted { 0 } else { live.receiver_sats })
    }

    /// Whether this is the closed channel of an ended opening, whose money has not left the on-chain wallet.
    pub(super) fn never_left(&self, channel_id: &str) -> Stored<bool> {
        let ended = self.db.ended_openings()?;
        Ok(ended.iter().any(|opening| {
            opening.channel_id.as_deref() == Some(channel_id) && !self.is_listed(opening)
        }))
    }

    /// The node's channel for this opening, also when the app stopped before its id was saved.
    fn channel_of(&self, opening: &SavedOpening) -> Option<ChannelView> {
        let channels = self.node.channels().into_iter();
        channels
            .filter(|channel| channel.outbound && channel.counterparty == self.lsp_node_id)
            .find(|channel| {
                let known = opening.user_channel_id.as_ref();
                known.is_none_or(|id| *id == channel.user_channel_id)
            })
    }

    pub(super) fn channel_pending(&mut self, channel: &str, funding: &Outpoint) -> Stored<()> {
        let Some(mut opening) = self.db.open_opening()? else {
            return Ok(());
        };
        let Some(live) = self.channel_of(&opening) else {
            // Closed again already; its event is next.
            if opening.user_channel_id.as_deref() == Some(channel) {
                opening.funding = Some(funding.clone());
                self.db.write(|tx| openings::update(tx, &opening))?;
            }
            return Ok(());
        };
        if live.user_channel_id == channel && opening.status == "asked" {
            self.opening_funded(&mut opening, &live, funding)?;
        }
        Ok(())
    }

    fn opening_funded(
        &self,
        opening: &mut SavedOpening,
        live: &ChannelView,
        funding: &Outpoint,
    ) -> Stored<()> {
        opening.status = "funded".to_string();
        opening.user_channel_id = Some(live.user_channel_id.clone());
        opening.channel_id = Some(live.channel_id.clone());
        opening.funding = Some(funding.clone());
        opening.funded_at = Some(self.now());
        let row = Payment {
            payment_id: opening.payment_id(),
            kind: "move_in".to_string(),
            direction: "moved".to_string(),
            status: "pending".to_string(),
            amount_msat: live.value_sats * 1000,
            fee_msat: opening.sats.saturating_sub(live.value_sats) * 1000,
            price: self.prices.trusted(),
            usd_deducted: None,
            destination: None,
            txid: Some(funding.txid.clone()),
            height: None,
            created_at: self.now(),
        };
        self.db.write(|tx| {
            openings::update(tx, opening)?;
            payments::hide_tx(tx, &funding.txid)?;
            payments::insert(tx, &row).map(|_| ())
        })
    }

    /// True when the closed channel was an account that had not opened yet.
    pub(super) fn opening_closed(
        &mut self,
        channel: &str,
        channel_id: &str,
        agreed: bool,
        reason: &str,
    ) -> Stored<bool> {
        let opening = self.db.open_opening()?;
        let Some(mut opening) =
            opening.filter(|opening| opening.user_channel_id.as_deref() == Some(channel))
        else {
            return Ok(false);
        };
        // Not known yet when the channel ended before the wallet could look at it.
        opening
            .channel_id
            .get_or_insert_with(|| channel_id.to_string());
        self.opening_ended(opening, agreed, reason)?;
        Ok(true)
    }

    fn opening_ended(
        &mut self,
        mut opening: SavedOpening,
        agreed: bool,
        reason: &str,
    ) -> Stored<()> {
        audit_event(
            "OPENING_ENDED",
            json!({"id": opening.id, "reason": reason, "cancelled": opening.cancel_asked}),
        );
        let on_chain = self.is_listed(&opening);
        let cancelled = opening.cancel_asked;
        opening.status = if cancelled { "cancelled" } else { "failed" }.to_string();
        let row = if on_chain { "completed" } else { "failed" };
        self.db.write(|tx| {
            openings::update(tx, &opening)?;
            payments::set_status(tx, &opening.payment_id(), row)
        })?;
        if on_chain {
            self.close_opening(&opening, agreed, reason)?;
        }
        self.notices.push(if on_chain {
            Notice::ChannelClosed
        } else {
            Notice::OpeningFailed {
                message: why_not_opened(cancelled, reason).to_string(),
            }
        });
        Ok(())
    }

    /// Moves an opening on by what the node shows, so a lost event changes nothing.
    pub(super) fn settle_opening(&mut self) -> Stored<()> {
        for opening in self.db.ended_openings()? {
            if self.is_listed(&opening) && self.close_opening(&opening, false, &opening.status)? {
                let row = opening.payment_id();
                self.db
                    .write(|tx| payments::set_status(tx, &row, "completed"))?;
                self.notices.push(Notice::ChannelClosed);
            }
        }
        let Some(mut opening) = self.db.open_opening()? else {
            return Ok(());
        };
        let Some(live) = self.channel_of(&opening) else {
            let since = opening.funded_at.unwrap_or(opening.created_at);
            if (self.now() - since).abs() >= LOST_OPENING_SECS {
                self.opening_ended(opening, false, "not listed")?;
            }
            return Ok(());
        };
        if let Some(funding) = live.funding.as_ref().filter(|_| opening.status == "asked") {
            self.opening_funded(&mut opening, &live, funding)?;
        }
        if live.ready {
            opening.status = "done".to_string();
            self.db.write(|tx| {
                openings::update(tx, &opening)?;
                payments::set_status(tx, &opening.payment_id(), "completed")
            })?;
        }
        Ok(())
    }
}

/// The size of the opening transaction: the newest deposits are counted until they cover the balance.
fn opening_vbytes(txs: &[OnchainTx], sats: u64) -> u64 {
    let mut deposits: Vec<&OnchainTx> = txs.iter().filter(|tx| tx.incoming).collect();
    deposits.sort_by_key(|tx| std::cmp::Reverse(tx.height.unwrap_or(u32::MAX)));
    let (mut inputs, mut covered) = (0, 0);
    for deposit in deposits {
        if covered >= sats {
            break;
        }
        inputs += 1;
        covered += deposit.sats;
    }
    OPENING_VBYTES + INPUT_VBYTES * inputs.max(1)
}

fn why_not_opened(cancelled: bool, reason: &str) -> &'static str {
    if cancelled {
        "Opening the account was cancelled. Your bitcoin is still on-chain."
    } else if reason.contains("counterparty") || reason.contains("the peer requested") {
        "The provider can't open a new account right now. Your bitcoin is still on-chain."
    } else if reason.contains("disconnected") {
        "Couldn't reach the provider. Nothing was moved."
    } else {
        "The account was not opened. Your bitcoin is still on-chain."
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::destination::{Destination, SendRefusal};
    use crate::explorer::{Answers, Sight};
    use crate::fake::{channel_closed, lsp_channel, outpoint, ADDRESS};
    use crate::node::*;
    use crate::receive::ReceiveOptions;
    use crate::wallet::closing::CloseRefusal;
    use crate::wallet::tests::Rig;
    use std::sync::atomic::Ordering;

    const FEE: u64 = 244;

    fn tx(byte: &str, incoming: bool, sats: u64, height: Option<u32>) -> OnchainTx {
        OnchainTx {
            txid: byte.repeat(32),
            incoming,
            sats,
            fee_sats: 0,
            height,
            seen_at: 1,
        }
    }

    /// One settled deposit of 100,000 sats, no account, and a known fee rate of 2 sat/vB.
    fn rig() -> Rig {
        let mut rig = Rig::empty();
        rig.node.with(|state| {
            state.lsp_connected = true;
            state.height = 900;
            state.onchain = OnchainView {
                total_sats: 100_000,
                spendable_sats: 100_000,
            };
            state.onchain_txs = vec![tx("d1", true, 100_000, Some(800))];
        });
        let answers = Answers {
            fee_rate: Some(2.0),
            ..Default::default()
        };
        rig.wallet.chain_answers(answers).unwrap();
        rig.wallet.tick();
        rig.wallet.take_notices();
        rig
    }

    /// The channel as the node lists it right after the request.
    fn listed(rig: &Rig) {
        rig.node.with(|state| {
            let mut channel = lsp_channel(100_000 - FEE, 0);
            channel.ready = false;
            channel.usable = false;
            channel.funding = None;
            channel.confirmations = 0;
            channel.outbound = true;
            state.channels = vec![channel];
        });
    }

    fn opened(rig: &mut Rig) {
        rig.wallet.open_account(100_000).unwrap();
        listed(rig);
    }

    fn funded(rig: &mut Rig) {
        opened(rig);
        rig.node
            .with(|state| state.channels[0].funding = Some(outpoint("f0", 0)));
        rig.push(NodeEvent::ChannelPending {
            user_channel_id: "7".to_string(),
            funding: outpoint("f0", 0),
        });
    }

    fn unknown_everywhere(rig: &mut Rig) {
        let answers = Answers {
            txs: [("f0".repeat(32), Sight::Missing)].into(),
            ..Default::default()
        };
        rig.wallet.chain_answers(answers).unwrap();
    }

    fn offer(rig: &Rig) -> OpenOffer {
        rig.wallet.snapshot().unwrap().open_offer
    }

    fn opening(rig: &Rig) -> Option<Opening> {
        rig.wallet.snapshot().unwrap().opening
    }

    /// Kind and status of the newest rows in the history.
    fn newest(rig: &Rig, count: usize) -> Vec<(String, String)> {
        let rows = rig.db.payments(count).unwrap().into_iter();
        rows.map(|row| (row.kind, row.status)).collect()
    }

    fn own(row: (&str, &str)) -> (String, String) {
        (row.0.to_string(), row.1.to_string())
    }

    fn failure(message: &str) -> Notice {
        Notice::OpeningFailed {
            message: message.to_string(),
        }
    }

    fn closed(reason: &str) -> NodeEvent {
        NodeEvent::ChannelClosed {
            user_channel_id: "7".to_string(),
            channel_id: "aa".repeat(32),
            agreed: false,
            reason: reason.to_string(),
        }
    }

    #[test]
    fn an_account_that_works_before_the_node_read_the_chain_counts_once() {
        let mut rig = rig();
        funded(&mut rig);
        rig.node.with(|state| state.channels[0].ready = true);
        rig.wallet.tick();
        assert_eq!(opening(&rig), None);
        let snapshot = rig.wallet.snapshot().unwrap();
        let channel = snapshot.channel.unwrap();
        assert_eq!(snapshot.total_sats, channel.usd_sats + channel.btc_sats);
        assert!(rig.wallet.is_recording().unwrap());
    }

    #[test]
    fn the_offer_names_the_balance_and_the_fee() {
        let mut rig = rig();
        let available = OpenOffer::Available {
            sats: 100_000,
            fee_sats: FEE,
            high_fee: false,
        };
        assert_eq!(offer(&rig), available);
        let dear = Answers {
            fee_rate: Some(20.0),
            ..Default::default()
        };
        rig.wallet.chain_answers(dear).unwrap();
        assert!(matches!(
            offer(&rig),
            OpenOffer::Available {
                fee_sats: 2_440,
                high_fee: true,
                ..
            }
        ));
    }

    #[test]
    fn the_fee_grows_with_the_number_of_deposits() {
        let rig = rig();
        rig.node.with(|state| {
            state.onchain_txs = vec![
                tx("d0", true, 500_000, Some(100)),
                tx("d1", true, 60_000, Some(700)),
                tx("d2", true, 40_000, Some(800)),
            ]
        });
        assert!(matches!(
            offer(&rig),
            OpenOffer::Available { fee_sats: 380, .. }
        ));
    }

    #[test]
    fn nothing_is_offered_with_an_account_or_without_money() {
        let rig = rig();
        rig.node
            .with(|state| state.onchain = OnchainView::default());
        assert_eq!(offer(&rig), OpenOffer::None);
        assert_eq!(offer(&Rig::with_channel()), OpenOffer::None);
    }

    #[test]
    fn a_fresh_deposit_blocks_the_offer() {
        let rig = rig();
        for (height, blocked) in [(None, true), (Some(899), true), (Some(898), false)] {
            rig.node
                .with(|state| state.onchain_txs = vec![tx("d1", true, 100_000, height)]);
            let confirming = offer(&rig) == OpenOffer::Blocked(OpenBlock::Confirming);
            assert_eq!(confirming, blocked, "{height:?}");
        }
    }

    #[test]
    fn too_little_money_blocks_the_offer() {
        let rig = rig();
        let with = |sats| {
            rig.node.with(|state| {
                state.onchain = OnchainView {
                    total_sats: sats,
                    spendable_sats: sats,
                };
            });
            offer(&rig)
        };
        let min_sats = 10_000 + FEE;
        let too_small = OpenOffer::Blocked(OpenBlock::TooSmall { min_sats });
        assert_eq!(with(min_sats - 1), too_small);
        assert!(matches!(with(min_sats), OpenOffer::Available { .. }));
    }

    #[test]
    fn a_send_the_node_does_not_list_yet_blocks_the_offer() {
        let mut rig = rig();
        let to = Destination::Onchain {
            address: ADDRESS.to_string(),
            sats: None,
        };
        let review = rig.wallet.review_send(&to, Some(30_000)).unwrap();
        rig.wallet.send(&review).unwrap();
        assert_eq!(offer(&rig), OpenOffer::Blocked(OpenBlock::Busy));
        assert_eq!(
            rig.wallet.open_account(70_000),
            Err(OpenRefusal::NotAvailable)
        );
        assert_eq!(rig.node.state.lock().unwrap().opens, 0);
    }

    #[test]
    fn an_unpaid_first_invoice_blocks_the_opening() {
        let rig = rig();
        rig.wallet.note_first_invoice(rig.time() + 3_600).unwrap();
        let open = |minutes| OpenOffer::Blocked(OpenBlock::InvoiceOpen { minutes });
        assert_eq!(offer(&rig), open(60));
        rig.now.fetch_add(3_590, Ordering::SeqCst);
        assert_eq!(offer(&rig), open(1));
        // An older invoice does not shorten the wait.
        rig.wallet.note_first_invoice(rig.time() - 1).unwrap();
        assert_eq!(offer(&rig), open(1));
        rig.now.fetch_add(10, Ordering::SeqCst);
        assert!(matches!(offer(&rig), OpenOffer::Available { .. }));
    }

    #[test]
    fn an_account_opens_with_everything_and_shows_progress() {
        let mut rig = rig();
        opened(&mut rig);
        assert_eq!(rig.node.state.lock().unwrap().opens, 1);
        let shown = opening(&rig).unwrap();
        assert_eq!(
            (shown.sats, shown.txid, shown.can_cancel),
            (100_000, None, false)
        );
        assert_eq!(offer(&rig), OpenOffer::None);
        assert_eq!(rig.db.payments(1).unwrap()[0].txid, Some("d1".repeat(32)));
        rig.node
            .with(|state| state.channels[0].funding = Some(outpoint("f0", 0)));
        rig.push(NodeEvent::ChannelPending {
            user_channel_id: "7".to_string(),
            funding: outpoint("f0", 0),
        });
        // Not on the chain yet as far as the on-chain wallet knows, and then taken out of it.
        assert_eq!(rig.wallet.snapshot().unwrap().total_sats, 100_000);
        rig.node.with(|state| {
            state.onchain = OnchainView::default();
            state
                .onchain_txs
                .push(tx("f0", false, 100_000 - FEE, Some(901)));
            state.height = 901;
            state.channels[0].confirmations = 1;
        });
        rig.wallet.tick();
        assert_eq!(rig.wallet.snapshot().unwrap().total_sats, 100_000 - FEE);
        let shown = opening(&rig).unwrap();
        assert_eq!(shown.txid, Some("f0".repeat(32)));
        assert_eq!(
            (shown.confirmations, shown.confirmations_needed),
            (1, Some(3))
        );
        let row = &rig.db.payments(1).unwrap()[0];
        assert_eq!(
            (
                row.kind.as_str(),
                row.direction.as_str(),
                row.status.as_str()
            ),
            ("move_in", "moved", "pending")
        );
        assert_eq!((row.amount_msat, row.fee_msat), (99_756_000, 244_000));
        rig.node.with(|state| {
            state.channels[0].ready = true;
            state.channels[0].usable = true;
        });
        // Ready, and its event is still on the way.
        assert_eq!(rig.wallet.snapshot().unwrap().total_sats, 100_000 - FEE);
        rig.push(NodeEvent::ChannelReady {
            user_channel_id: "7".to_string(),
        });
        assert_eq!(opening(&rig), None);
        assert_eq!(rig.wallet.take_notices(), [Notice::ChannelOpened]);
        assert_eq!(rig.db.payments(1).unwrap()[0].status, "completed");
        assert_eq!(rig.wallet.snapshot().unwrap().total_sats, 100_000 - FEE);
        assert_eq!(rig.db.payments(10).unwrap().len(), 2);
    }

    #[test]
    fn a_changed_balance_is_refused() {
        let mut rig = rig();
        assert_eq!(
            rig.wallet.open_account(99_999),
            Err(OpenRefusal::BalanceChanged)
        );
        assert_eq!(rig.node.state.lock().unwrap().opens, 0);
    }

    #[test]
    fn an_opening_needs_a_fee_rate_and_the_provider() {
        let mut rig = rig();
        rig.node.with(|state| state.lsp_connected = false);
        assert_eq!(
            rig.wallet.open_account(100_000),
            Err(OpenRefusal::Unreachable)
        );
        rig.node.with(|state| state.lsp_connected = true);
        // The rate is not kept over a restart.
        rig.restart();
        assert_eq!(rig.wallet.open_account(100_000), Err(OpenRefusal::NoFee));
        assert_eq!(rig.node.state.lock().unwrap().opens, 0);
    }

    #[test]
    fn only_one_opening_at_a_time_and_no_send_beside_it() {
        let mut rig = rig();
        rig.wallet.open_account(100_000).unwrap();
        // The node may not list the channel yet, and a first payment would open another one.
        assert_eq!(rig.wallet.receive_options(), ReceiveOptions::NotReady);
        listed(&rig);
        assert_eq!(
            rig.wallet.open_account(100_000),
            Err(OpenRefusal::AlreadyOpening)
        );
        let to = Destination::Onchain {
            address: ADDRESS.to_string(),
            sats: None,
        };
        assert_eq!(
            rig.wallet.review_send(&to, Some(1_000)),
            Err(SendRefusal::Opening)
        );
    }

    #[test]
    fn a_request_the_node_refuses_leaves_nothing_behind() {
        let mut rig = rig();
        rig.node.with(|state| {
            state
                .open_answers
                .push_back(Err(SendFailure::NotSent("no".to_string())))
        });
        assert_eq!(
            rig.wallet.open_account(100_000),
            Err(OpenRefusal::NotStarted)
        );
        assert_eq!(opening(&rig), None);
        assert!(matches!(offer(&rig), OpenOffer::Available { .. }));
        assert_eq!(rig.wallet.take_notices(), []);
    }

    #[test]
    fn an_error_after_the_channel_exists_keeps_the_opening() {
        let mut rig = rig();
        listed(&rig);
        // The offer needs a wallet without channels, so the channel appears with the answer.
        rig.node.with(|state| {
            state.channels_after_open = std::mem::take(&mut state.channels);
            state
                .open_answers
                .push_back(Err(SendFailure::Unknown("disk".to_string())));
        });
        assert_eq!(rig.wallet.open_account(100_000), Ok(()));
        assert!(opening(&rig).is_some());
        rig.push(NodeEvent::ChannelPending {
            user_channel_id: "7".to_string(),
            funding: outpoint("f0", 0),
        });
        assert_eq!(opening(&rig).unwrap().txid, Some("f0".repeat(32)));
    }

    #[test]
    fn the_provider_refusing_says_so_and_the_money_stays() {
        for (reason, message) in [
            (
                "Channel closed because counterparty force-closed with message: no",
                "The provider can't open a new account right now. Your bitcoin is still on-chain.",
            ),
            (
                "Channel closed because the peer disconnected prior to the channel being funded",
                "Couldn't reach the provider. Nothing was moved.",
            ),
            (
                "Channel closed because of an exception: x",
                "The account was not opened. Your bitcoin is still on-chain.",
            ),
        ] {
            let mut rig = rig();
            opened(&mut rig);
            rig.node.with(|state| state.channels.clear());
            rig.push(closed(reason));
            assert_eq!(rig.wallet.take_notices(), [failure(message)]);
            let snapshot = rig.wallet.snapshot().unwrap();
            assert_eq!((snapshot.opening, snapshot.total_sats), (None, 100_000));
            assert!(matches!(offer(&rig), OpenOffer::Available { .. }));
        }
    }

    #[test]
    fn an_opening_can_be_cancelled_only_when_nobody_knows_its_transaction() {
        let mut rig = rig();
        funded(&mut rig);
        let can_cancel = |rig: &Rig| opening(rig).unwrap().can_cancel;
        rig.now.fetch_add(60, Ordering::SeqCst);
        assert!(!can_cancel(&rig), "no explorer was asked yet");
        assert_eq!(rig.wallet.cancel_opening(), Err(OpenRefusal::TooLate));
        let asked = rig.wallet.chain_questions().unwrap().txs;
        assert!(asked.contains(&"f0".repeat(32)));
        unknown_everywhere(&mut rig);
        assert!(can_cancel(&rig));
        rig.now.fetch_sub(1, Ordering::SeqCst);
        assert!(!can_cancel(&rig), "too early");
        rig.now.fetch_add(1, Ordering::SeqCst);
        // An explorer that does not answer takes the offer back.
        rig.wallet.chain_answers(Answers::default()).unwrap();
        assert!(!can_cancel(&rig));
        unknown_everywhere(&mut rig);
        rig.node
            .with(|state| state.onchain_txs.push(tx("f0", false, 100_000 - FEE, None)));
        assert!(!can_cancel(&rig), "the node lists it");
        rig.node.with(|state| {
            state.onchain_txs.pop();
        });
        assert_eq!(rig.wallet.cancel_opening(), Ok(()));
        assert_eq!(rig.node.state.lock().unwrap().closes, [true]);
        let left = ClosingPart {
            channel_id: Some("aa".repeat(32)),
            sats: 99_756,
            state: ClosingState::NotOnChain,
        };
        rig.node.with(|state| {
            state.channels.clear();
            state.closing_parts = vec![left];
        });
        rig.push(closed(
            "Channel closed because user force-closed the channel",
        ));
        let message = "Opening the account was cancelled. Your bitcoin is still on-chain.";
        assert_eq!(rig.wallet.take_notices(), [failure(message)]);
        let snapshot = rig.wallet.snapshot().unwrap();
        assert_eq!((snapshot.opening, snapshot.total_sats), (None, 100_000));
        assert_eq!(rig.db.payments(1).unwrap()[0].status, "failed");
        // It reached the chain after all, so its money comes back through the close.
        rig.node.with(|state| {
            state.onchain = OnchainView::default();
            state
                .onchain_txs
                .push(tx("f0", false, 100_000 - FEE, Some(905)));
        });
        assert_eq!(rig.wallet.snapshot().unwrap().total_sats, 99_756);
    }

    #[test]
    fn an_account_that_closes_while_its_money_is_on_the_chain_is_a_close() {
        let mut rig = rig();
        funded(&mut rig);
        rig.node.with(|state| {
            state.onchain = OnchainView::default();
            state
                .onchain_txs
                .push(tx("f0", false, 100_000 - FEE, Some(901)));
            state.channels.clear();
            state.closing_parts = vec![ClosingPart {
                channel_id: Some("aa".repeat(32)),
                sats: 99_000,
                state: ClosingState::PaidDirectly,
            }];
        });
        rig.push(closed("Channel closed because of an exception: x"));
        assert_eq!(rig.wallet.take_notices(), [Notice::ChannelClosed]);
        assert_eq!(
            newest(&rig, 2),
            [("close", "pending"), ("move_in", "completed")].map(own)
        );
        assert_eq!(rig.wallet.snapshot().unwrap().total_sats, 99_000);
    }

    #[test]
    fn a_cancel_the_node_refuses_changes_nothing() {
        let mut rig = rig();
        funded(&mut rig);
        rig.now.fetch_add(60, Ordering::SeqCst);
        unknown_everywhere(&mut rig);
        rig.node
            .with(|state| state.close_answers.push_back(Err("no".to_string())));
        assert_eq!(rig.wallet.cancel_opening(), Err(OpenRefusal::TooLate));
        assert!(opening(&rig).is_some());
        rig.node.with(|state| state.channels.clear());
        rig.push(closed("Channel closed because of an exception: x"));
        let message = "The account was not opened. Your bitcoin is still on-chain.";
        assert_eq!(rig.wallet.take_notices(), [failure(message)]);
    }

    #[test]
    fn after_a_restart_the_opening_goes_on() {
        // The app stopped after the node made the channel and before its id was saved.
        let mut rig = rig();
        opened(&mut rig);
        rig.db
            .write(|tx| Ok(tx.execute("UPDATE openings SET user_channel_id = NULL", [])?))
            .unwrap();
        rig.restart();
        rig.wallet.tick();
        rig.push(NodeEvent::ChannelPending {
            user_channel_id: "7".to_string(),
            funding: outpoint("f0", 0),
        });
        assert_eq!(opening(&rig).unwrap().txid, Some("f0".repeat(32)));
    }

    #[test]
    fn a_request_that_never_reached_the_node_ends_after_a_minute() {
        let mut rig = rig();
        rig.wallet.open_account(100_000).unwrap();
        rig.restart();
        rig.wallet.tick();
        assert!(opening(&rig).is_some());
        rig.now.fetch_add(60, Ordering::SeqCst);
        rig.wallet.tick();
        assert_eq!(opening(&rig), None);
        let message = "The account was not opened. Your bitcoin is still on-chain.";
        assert_eq!(rig.wallet.take_notices(), [failure(message)]);
    }

    #[test]
    fn a_close_of_another_channel_does_not_end_the_opening() {
        let mut rig = rig();
        opened(&mut rig);
        rig.push(channel_closed("8", true));
        assert!(opening(&rig).is_some());
    }

    /// The opening has blocks, but the provider went away before the account worked.
    fn left_alone(rig: &mut Rig) {
        funded(rig);
        rig.node.with(|state| {
            state.lsp_connected = false;
            state.channels[0].confirmations = 1_000;
            state.height = 1_900;
            state.onchain = OnchainView::default();
            state.onchain_txs = vec![
                tx("d1", true, 100_000, Some(800)),
                tx("f0", false, 100_000 - FEE, Some(900)),
            ];
        });
    }

    fn dies(rig: &mut Rig) {
        rig.node.with(|state| {
            state.channels.clear();
            state.closing_parts = vec![ClosingPart {
                channel_id: Some("aa".repeat(32)),
                sats: 99_000,
                state: ClosingState::NotOnChain,
            }];
        });
        rig.push(closed("the counterparty closed it: unknown channel"));
    }

    #[test]
    fn an_opening_the_provider_never_finishes_is_closed_alone() {
        let mut rig = rig();
        left_alone(&mut rig);
        rig.wallet.tick();
        assert!(!opening(&rig).unwrap().can_close, "it may still work");
        assert_eq!(rig.wallet.review_close(), Err(CloseRefusal::NoChannel));
        rig.wait(25 * 3_600);
        rig.wallet.tick();
        assert!(opening(&rig).unwrap().can_close);
        let review = rig.wallet.review_close().unwrap();
        assert!(review.alone && review.sats > 99_000);
        rig.wallet.close_account(true).unwrap();
        assert_eq!(rig.node.state.lock().unwrap().closes, [true]);

        rig.wallet.take_notices();
        dies(&mut rig);
        assert_eq!(rig.wallet.take_notices(), [Notice::ChannelClosed]);
        let close = rig.db.open_closes().unwrap().remove(0);
        assert_eq!(
            (close.fundings, close.alone),
            (vec![outpoint("f0", 0)], true)
        );
        assert_eq!(opening(&rig), None);
        assert_eq!(
            rig.wallet.chain_questions().unwrap().send,
            ["close", "bump"]
        );
        let snapshot = rig.wallet.snapshot().unwrap();
        assert_eq!(snapshot.closing.unwrap().sats, 99_000);
        assert_eq!(snapshot.total_sats, 99_000);
    }

    #[test]
    fn a_channel_that_dies_while_it_opens_is_closed_by_the_wallet() {
        let mut rig = rig();
        left_alone(&mut rig);
        dies(&mut rig);
        assert!(
            rig.wallet.chain_questions().unwrap().send.is_empty(),
            "the provider may close it"
        );
        rig.wait(3_601);
        rig.wallet.tick();
        assert_eq!(
            rig.wallet.chain_questions().unwrap().send,
            ["close", "bump"]
        );
        assert_eq!(
            newest(&rig, 2),
            [("close", "pending"), ("move_in", "completed")].map(own)
        );
    }

    #[test]
    fn a_cancelled_opening_that_gets_a_block_after_all_is_closed_too() {
        let mut rig = rig();
        funded(&mut rig);
        unknown_everywhere(&mut rig);
        rig.wait(3 * 86_400);
        rig.wallet.cancel_opening().unwrap();
        dies(&mut rig);
        assert!(
            rig.db.open_closes().unwrap().is_empty(),
            "nothing left the wallet"
        );
        rig.node.with(|state| {
            state.onchain = OnchainView::default();
            state.onchain_txs = vec![tx("f0", false, 100_000 - FEE, Some(900))];
        });
        rig.wallet.tick();
        rig.wait(3_601);
        rig.wallet.tick();
        assert_eq!(
            rig.wallet.chain_questions().unwrap().send,
            ["close", "bump"]
        );
    }

    /// The provider signs and closes at once, before the on-chain wallet has read its own transaction.
    #[test]
    fn an_opening_that_ends_before_its_transaction_is_listed_is_closed_too() {
        for seen_in_time in [true, false] {
            let mut rig = rig();
            if seen_in_time {
                funded(&mut rig);
            } else {
                opened(&mut rig);
                rig.node.with(|state| state.channels.clear());
                rig.push(NodeEvent::ChannelPending {
                    user_channel_id: "7".to_string(),
                    funding: outpoint("f0", 0),
                });
            }
            rig.wallet.take_notices();
            dies(&mut rig);
            assert_eq!(
                rig.wallet.take_notices(),
                [failure(
                    "The provider can't open a new account right now. Your bitcoin is still on-chain."
                )]
            );
            assert_eq!(rig.wallet.snapshot().unwrap().total_sats, 100_000);

            rig.node.with(|state| {
                state.onchain = OnchainView::default();
                state.onchain_txs = vec![tx("f0", false, 100_000 - FEE, None)];
            });
            rig.wallet.tick();
            assert_eq!(rig.wallet.take_notices(), [Notice::ChannelClosed]);
            let snapshot = rig.wallet.snapshot().unwrap();
            assert_eq!(snapshot.total_sats, 99_000, "{seen_in_time}");
            assert_eq!(snapshot.closing.unwrap().sats, 99_000);
            rig.wait(3_601);
            rig.wallet.tick();
            assert_eq!(
                rig.wallet.chain_questions().unwrap().send,
                ["close", "bump"]
            );
            assert!(rig.wallet.take_notices().is_empty(), "said once");
            let rows = newest(&rig, 9);
            assert!(!rows.contains(&own(("move_in", "failed"))), "{rows:?}");
        }
    }

    #[test]
    fn the_lsp_stays_while_an_earlier_account_is_searched() {
        let mut rig = Rig::empty();
        let restored = |rig: &Rig| rig.db.set_meta(crate::wallet::ASK_PROVIDER, "0").unwrap();
        restored(&rig);
        assert_eq!(rig.wallet.may_change_lsp(), Err(LspRefusal::Searching));
        let hint = crate::explorer::ChannelHint {
            txid: "f0".repeat(32),
            vout: Some(0),
        };
        rig.wallet.learn_from_the_chain(Answers {
            channels: Some(vec![hint]),
            ..Default::default()
        });
        assert_eq!(rig.wallet.may_change_lsp(), Err(LspRefusal::Searching));
        // A provider that never closes the old account does not keep the user for good.
        rig.wait(25 * 3_600);
        assert_eq!(rig.wallet.may_change_lsp(), Ok(()));

        let mut rig = Rig::empty();
        restored(&rig);
        rig.wallet.learn_from_the_chain(Answers::default());
        assert_eq!(rig.wallet.may_change_lsp(), Ok(()), "it does not answer");
        restored(&rig);
        rig.wallet.learn_from_the_chain(Answers {
            channels: Some(Vec::new()),
            ..Default::default()
        });
        assert_eq!(
            rig.wallet.may_change_lsp(),
            Ok(()),
            "there is no old account"
        );
    }
}
