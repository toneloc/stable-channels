//! Bitcoin outside the channel: its history, its confirmations and what still belongs to the balance.

use super::Wallet;
use crate::explorer::{Answers, Questions, Sight};
use crate::node::{ClosingPart, ClosingState, OnchainTx, OnchainView};
use crate::snapshot::Notice;
use crate::store::payments::{self, Payment};
use crate::store::Result;
use std::collections::HashSet;

/// How long a transaction may be unknown everywhere before its payment counts as failed.
const LOST_TX_SECS: i64 = 24 * 3600;
/// A deposit that is older when it is first seen is only history.
const NEWS_BLOCKS: u32 = 6;
/// Used until an explorer named one, in sat/vB.
const FALLBACK_FEE_RATE: f64 = 2.0;

impl Wallet {
    /// What the wallet wants to know from the block explorers now.
    pub fn chain_questions(&self) -> Result<Questions> {
        let listed = self.listed_txids();
        // The node follows its own transactions; the others are looked up.
        let unlisted = self.db.unconfirmed()?.into_iter();
        let mut questions = Questions {
            txs: unlisted
                .filter_map(|row| row.txid)
                .filter(|txid| !listed.contains(txid))
                .collect(),
            spends: self.close_questions()?.into_iter().collect(),
            send: self.closes_to_send()?,
            ..Default::default()
        };
        self.lost_questions(&mut questions)?;
        Ok(questions)
    }

    pub fn chain_answers(&mut self, answers: Answers) -> Result<()> {
        self.fee_rate = answers.fee_rate.or(self.fee_rate);
        let opening = self.db.open_opening()?.and_then(|opening| opening.funding);
        self.opening_unseen =
            opening.is_some_and(|funding| answers.txs.get(&funding.txid) == Some(&Sight::Missing));
        self.close_answers(&answers)?;
        self.lost_answers(&answers)?;
        let listed = self.listed_txids();
        for row in self.db.unconfirmed()? {
            let Some(txid) = row.txid.as_ref().filter(|txid| !listed.contains(*txid)) else {
                continue;
            };
            match answers.txs.get(txid) {
                Some(Sight::Confirmed { height }) => self.note_height(&row, Some(*height))?,
                Some(Sight::Unconfirmed) => self.note_height(&row, None)?,
                Some(Sight::Missing) if self.is_lost(&row) => {
                    self.payment_failed(&row.payment_id)?
                }
                Some(Sight::Missing) | None => (),
            }
        }
        Ok(())
    }

    fn is_lost(&self, row: &Payment) -> bool {
        row.kind == "onchain" && self.now() - row.created_at >= LOST_TX_SECS
    }

    pub(super) fn lists(&self, txid: &str) -> bool {
        self.node.onchain_txs().iter().any(|tx| tx.txid == txid)
    }

    fn listed_txids(&self) -> HashSet<String> {
        let txs = self.node.onchain_txs().into_iter();
        txs.map(|tx| tx.txid).collect()
    }

    /// Keeps the history in step with what the node knows of the chain.
    pub(super) fn record_onchain(&mut self) -> Result<()> {
        for part in self.node.closing_parts() {
            if let ClosingState::Sweep { txid: Some(txid) } = part.state {
                self.db.write(|tx| payments::hide_tx(tx, &txid))?;
            }
        }
        let mut txs = self.node.onchain_txs();
        txs.sort_by_key(|tx| tx.seen_at);
        for tx in &txs {
            match self.db.read(|conn| payments::by_txid(conn, &tx.txid))? {
                Some(row) => {
                    let sats = (tx.sats * 1000, tx.fee_sats * 1000);
                    if row.kind == "onchain" && (row.amount_msat, row.fee_msat) != sats {
                        self.db.write(|conn| {
                            payments::set_amounts(conn, &row.payment_id, tx.sats, tx.fee_sats)
                        })?;
                    }
                    self.note_height(&row, tx.height)?;
                }
                None => self.new_onchain_row(tx)?,
            }
        }
        // Their block is known from an explorer; only the tip moves.
        let listed = self.listed_txids();
        for row in self.db.unconfirmed()? {
            if row.height.is_some() && row.txid.as_ref().is_some_and(|txid| !listed.contains(txid))
            {
                self.note_height(&row, row.height)?;
            }
        }
        Ok(())
    }

    fn new_onchain_row(&mut self, tx: &OnchainTx) -> Result<()> {
        let of_a_move = || -> Result<bool> {
            let open = self.db.open_moves()?;
            Ok(!tx.incoming
                && open
                    .iter()
                    .any(|open| open.is_mine() && open.funding.is_none()))
        };
        // While a move has no transaction yet, this may be it.
        if self.db.read(|conn| payments::is_hidden(conn, &tx.txid))?
            || of_a_move()?
            || self.may_be_payout(tx)?
        {
            return Ok(());
        }
        let tip = self.node.height();
        let news = tx
            .height
            .is_none_or(|height| tip.saturating_sub(height) < NEWS_BLOCKS);
        let direction = if tx.incoming { "received" } else { "sent" };
        let row = Payment {
            payment_id: tx.txid.clone(),
            kind: "onchain".to_string(),
            direction: direction.to_string(),
            status: payments::status_at(tx.height, tip).to_string(),
            amount_msat: tx.sats * 1000,
            fee_msat: tx.fee_sats * 1000,
            price: self.prices.trusted().filter(|_| news),
            usd_deducted: None,
            destination: None,
            txid: Some(tx.txid.clone()),
            height: tx.height,
            created_at: tx.seen_at,
        };
        if self.db.write(|conn| payments::insert(conn, &row))? && tx.incoming && news {
            self.notices.push(Notice::DepositSeen { sats: tx.sats });
        }
        Ok(())
    }

    fn note_height(&self, row: &Payment, height: Option<u32>) -> Result<()> {
        // Moves and closes are final when the channel says so, however deep their transaction is.
        let status = if row.kind == "onchain" {
            payments::status_at(height, self.node.height())
        } else {
            &row.status
        };
        if (row.height, row.status.as_str()) == (height, status) {
            return Ok(());
        }
        self.db
            .write(|conn| payments::set_height(conn, &row.payment_id, height, status))
    }

    /// Sends that left, but that the node's balance does not show yet.
    fn unlisted_sends(&self) -> Result<Vec<Payment>> {
        let rows: Vec<Payment> = self
            .db
            .unconfirmed()?
            .into_iter()
            .filter(|row| row.kind == "onchain" && row.direction == "sent")
            .collect();
        if rows.is_empty() {
            return Ok(rows);
        }
        let listed = self.listed_txids();
        Ok(rows
            .into_iter()
            .filter(|row| row.txid.as_ref().is_some_and(|txid| !listed.contains(txid)))
            .collect())
    }

    /// Whether the node could still spend the coins of an earlier send or move again.
    pub(super) fn is_recording(&self) -> Result<bool> {
        if self.db.open_opening()?.is_some() {
            return Ok(true);
        }
        let open = self.db.open_moves()?;
        Ok(open.iter().any(|open| open.kind == "in")
            || !self.unlisted_sends()?.is_empty()
            || self.counted_twice()? > 0)
    }

    pub(super) fn fee_rate_now(&self) -> f64 {
        self.fee_rate.unwrap_or(FALLBACK_FEE_RATE)
    }

    /// What a transaction of this size costs now.
    pub(super) fn fee_for(&self, vbytes: u64) -> u64 {
        (vbytes as f64 * self.fee_rate_now()).ceil() as u64
    }

    /// The on-chain wallet without the money that left it, also when the node has not seen that on the chain yet.
    pub(super) fn onchain_now(&self) -> Result<OnchainView> {
        let sends = self.unlisted_sends()?;
        let sent: u64 = sends.iter().map(|row| row.amount_msat / 1000).sum();
        let left = sent + self.counted_twice()?;
        let view = self.node.onchain();
        Ok(OnchainView {
            total_sats: view.total_sats.saturating_sub(left),
            spendable_sats: view.spendable_sats.saturating_sub(left),
        })
    }

    /// Money of closed channels that the on-chain wallet does not have yet.
    pub(super) fn closing_sats(&self) -> Result<u64> {
        Ok(self.waiting_parts()?.iter().map(|part| part.sats).sum())
    }

    pub(super) fn waiting_parts(&self) -> Result<Vec<ClosingPart>> {
        let mut parts = self.node.closing_parts();
        parts.extend(self.lost_parts()?);
        if parts.is_empty() && self.db.open_closes()?.is_empty() {
            return Ok(parts);
        }
        let open = self.node.channels().into_iter();
        let open: HashSet<String> = open.map(|channel| channel.channel_id).collect();
        let txs = self.node.onchain_txs();
        let listed: HashSet<&String> = txs.iter().map(|tx| &tx.txid).collect();
        let mut waiting = self.in_between(&parts, &txs)?;
        for part in parts {
            let arrived = match (&part.state, &part.channel_id) {
                (ClosingState::Sweep { txid: Some(txid) }, _) => listed.contains(txid),
                (ClosingState::NotOnChain | ClosingState::PaidDirectly, Some(id)) => {
                    self.is_paid_out(id, &txs)?
                }
                _ => false,
            };
            let elsewhere = match &part.channel_id {
                Some(id) => open.contains(id) || self.never_left(id)?,
                None => false,
            };
            if !arrived && !elsewhere {
                waiting.push(part);
            }
        }
        Ok(waiting)
    }
}

#[cfg(test)]
mod tests {
    use crate::destination::{Destination, SendRefusal};
    use crate::explorer::{Answers, Sight};
    use crate::fake::ADDRESS;
    use crate::node::*;
    use crate::snapshot::Notice;
    use crate::wallet::tests::Rig;
    use std::sync::atomic::Ordering;

    const DAY: i64 = 86_400;

    fn deposit(byte: &str, sats: u64, height: Option<u32>) -> OnchainTx {
        OnchainTx {
            txid: byte.repeat(32),
            incoming: true,
            sats,
            fee_sats: 0,
            height,
            seen_at: 1_700_000_000,
        }
    }

    fn sees(txid: &str, sight: Sight) -> Answers {
        Answers {
            txs: [(txid.to_string(), sight)].into(),
            ..Default::default()
        }
    }

    /// 100,000 sats on-chain at block 900 and no channel.
    fn rig() -> Rig {
        let rig = Rig::empty();
        rig.node.with(|state| {
            state.height = 900;
            state.onchain = OnchainView {
                total_sats: 100_000,
                spendable_sats: 100_000,
            };
        });
        rig
    }

    fn pay(rig: &mut Rig, sats: u64) -> Result<String, SendRefusal> {
        let to = Destination::Onchain {
            address: ADDRESS.to_string(),
            sats: None,
        };
        let review = rig.wallet.review_send(&to, Some(sats))?;
        rig.wallet.send(&review)
    }

    fn history(rig: &Rig) -> Vec<(String, String, u64)> {
        let rows = rig.db.payments(10).unwrap().into_iter();
        rows.map(|row| (row.direction, row.status, row.amount_msat / 1000))
            .collect()
    }

    fn row(direction: &str, status: &str, sats: u64) -> (String, String, u64) {
        (direction.to_string(), status.to_string(), sats)
    }

    #[test]
    fn a_deposit_gets_one_row_and_is_done_after_three_confirmations() {
        let mut rig = rig();
        rig.node
            .with(|state| state.onchain_txs = vec![deposit("d1", 40_000, None)]);
        rig.wallet.tick();
        rig.wallet.tick();
        assert_eq!(history(&rig), [row("received", "pending", 40_000)]);
        let seen = Notice::DepositSeen { sats: 40_000 };
        assert_eq!(rig.wallet.take_notices(), [seen]);
        for (tip, status) in [(901, "pending"), (902, "pending"), (903, "completed")] {
            rig.node.with(|state| {
                state.height = tip;
                state.onchain_txs = vec![deposit("d1", 40_000, Some(901))];
            });
            rig.wallet.tick();
            assert_eq!(history(&rig), [row("received", status, 40_000)], "at {tip}");
        }
        let saved = &rig.db.payments(1).unwrap()[0];
        assert_eq!((saved.height, saved.price), (Some(901), Some(100_000.0)));
        assert_eq!(rig.wallet.snapshot().unwrap().height, 903);
    }

    #[test]
    fn a_reorged_deposit_is_pending_again() {
        let mut rig = rig();
        rig.node
            .with(|state| state.onchain_txs = vec![deposit("d1", 40_000, Some(890))]);
        rig.wallet.tick();
        assert_eq!(history(&rig), [row("received", "completed", 40_000)]);
        rig.node
            .with(|state| state.onchain_txs = vec![deposit("d1", 40_000, None)]);
        rig.wallet.tick();
        assert_eq!(history(&rig), [row("received", "pending", 40_000)]);
    }

    #[test]
    fn old_deposits_of_a_restored_wallet_are_history_and_not_news() {
        let mut rig = rig();
        let sent = OnchainTx {
            incoming: false,
            fee_sats: 300,
            ..deposit("d2", 9_000, Some(600))
        };
        rig.node
            .with(|state| state.onchain_txs = vec![deposit("d1", 40_000, Some(500)), sent]);
        rig.wallet.tick();
        let expected = [
            row("sent", "completed", 9_000),
            row("received", "completed", 40_000),
        ];
        assert_eq!(history(&rig), expected);
        assert_eq!(rig.db.payments(1).unwrap()[0].fee_msat, 300_000);
        assert_eq!(rig.wallet.take_notices(), []);
    }

    #[test]
    fn a_send_is_taken_off_the_total_until_the_node_lists_it() {
        let mut rig = rig();
        assert_eq!(pay(&mut rig, 30_000), Ok("tx-1".to_string()));
        let snapshot = rig.wallet.snapshot().unwrap();
        assert_eq!(
            (snapshot.total_sats, snapshot.onchain.spendable_sats),
            (70_000, 70_000)
        );
        rig.node.with(|state| {
            state.onchain.total_sats = 69_800;
            state.onchain_txs = vec![OnchainTx {
                txid: "tx-1".to_string(),
                incoming: false,
                fee_sats: 200,
                ..deposit("00", 30_000, None)
            }];
        });
        rig.wallet.tick();
        assert_eq!(rig.wallet.snapshot().unwrap().total_sats, 69_800);
        assert_eq!(history(&rig), [row("sent", "pending", 30_000)]);
        assert_eq!(rig.db.payments(1).unwrap()[0].fee_msat, 200_000);
    }

    #[test]
    fn a_second_send_waits_until_the_first_is_listed() {
        let mut rig = rig();
        pay(&mut rig, 30_000).unwrap();
        // The node would pick the same coins again and replace the first payment.
        assert_eq!(pay(&mut rig, 10_000), Err(SendRefusal::Recording));
        rig.node.with(|state| {
            state.onchain_txs = vec![OnchainTx {
                txid: "tx-1".to_string(),
                incoming: false,
                ..deposit("00", 30_000, None)
            }]
        });
        assert_eq!(pay(&mut rig, 10_000), Ok("tx-2".to_string()));
    }

    #[test]
    fn a_send_nobody_knows_for_a_day_failed() {
        let mut rig = rig();
        pay(&mut rig, 30_000).unwrap();
        let asked = rig.wallet.chain_questions().unwrap().txs;
        assert_eq!(asked, ["tx-1".to_string()].into());
        let missing = || sees("tx-1", Sight::Missing);
        rig.wallet.chain_answers(missing()).unwrap();
        assert_eq!(history(&rig), [row("sent", "pending", 30_000)]);
        rig.now.fetch_add(DAY, Ordering::SeqCst);
        rig.wallet.chain_answers(missing()).unwrap();
        assert_eq!(history(&rig), [row("sent", "failed", 30_000)]);
        assert_eq!(
            rig.wallet.take_notices(),
            [Notice::PaymentNotSent { sats: 30_000 }]
        );
        assert_eq!(rig.wallet.snapshot().unwrap().total_sats, 100_000);
        // It turns up after all.
        rig.node.with(|state| {
            state.onchain_txs = vec![OnchainTx {
                txid: "tx-1".to_string(),
                incoming: false,
                ..deposit("00", 30_000, Some(900))
            }]
        });
        rig.wallet.tick();
        assert_eq!(history(&rig), [row("sent", "pending", 30_000)]);
    }

    #[test]
    fn one_silent_explorer_never_fails_a_send() {
        let mut rig = rig();
        pay(&mut rig, 30_000).unwrap();
        rig.now.fetch_add(30 * DAY, Ordering::SeqCst);
        rig.wallet.chain_answers(Answers::default()).unwrap();
        rig.wallet
            .chain_answers(sees("tx-1", Sight::Unconfirmed))
            .unwrap();
        assert_eq!(history(&rig), [row("sent", "pending", 30_000)]);
        rig.wallet
            .chain_answers(sees("tx-1", Sight::Confirmed { height: 898 }))
            .unwrap();
        assert_eq!(history(&rig), [row("sent", "completed", 30_000)]);
    }

    #[test]
    fn a_sweep_is_counted_once_and_gets_no_row() {
        let mut rig = rig();
        let sweep = |txid| ClosingPart {
            channel_id: Some("aa".repeat(32)),
            sats: 50_000,
            state: ClosingState::Sweep { txid },
        };
        rig.node
            .with(|state| state.closing_parts = vec![sweep(None)]);
        assert_eq!(rig.wallet.snapshot().unwrap().total_sats, 150_000);
        let txid = "5e".repeat(32);
        rig.node
            .with(|state| state.closing_parts = vec![sweep(Some(txid.clone()))]);
        rig.wallet.tick();
        assert_eq!(rig.wallet.snapshot().unwrap().total_sats, 150_000);
        rig.node.with(|state| {
            state.onchain.total_sats = 149_500;
            state.onchain_txs = vec![deposit("5e", 49_500, None)];
        });
        rig.wallet.tick();
        let snapshot = rig.wallet.snapshot().unwrap();
        assert_eq!((snapshot.closing_sats, snapshot.total_sats), (0, 149_500));
        rig.node.with(|state| {
            state.closing_parts.clear();
            state.onchain_txs = vec![deposit("5e", 49_500, Some(900))];
        });
        rig.wallet.tick();
        assert_eq!(history(&rig), []);
    }
}
