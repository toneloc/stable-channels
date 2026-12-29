//! The money of a channel that the node has no data for, after a restore or a damaged folder.
//!
//! The other side closes such a channel, and the wallet's part goes to a key made from the recovery words.
//! What spent the channel's funding is that close; one of its outputs pays to such a key.

use super::Wallet;
use crate::explorer::{Answers, Questions, Sight, Spend};
use crate::node::{ClosingPart, ClosingState, Outpoint};
use crate::snapshot::Notice;
use crate::store::closes::{self, SavedClose};
use crate::store::lost::{self, LostChannel};
use crate::store::payments::{self, Payment};
use crate::store::Result;
use serde_json::json;
use stable_channels::audit::audit_event;

/// When the provider is asked for the wallet's channels next; "done" once it answered.
pub(crate) const ASK_PROVIDER: &str = "ask_provider_at";
const ASK_AGAIN_SECS: i64 = 3_600;
/// How long the node may not list a channel, without saying that it closed, before it counts as lost.
const VANISHED_SECS: i64 = 600;
/// The wait before a sweep that no block has yet is sent again.
const RESEND_SECS: i64 = 600;
const DAY_SECS: i64 = 86_400;

/// Seconds until a funding that nothing has spent is looked up again.
fn search_wait(attempts: u32) -> i64 {
    match attempts {
        // The provider closes as soon as the restored wallet connects.
        0..=2 => 30,
        3 => 60,
        more => (600 << (more - 4).min(8)).min(DAY_SECS),
    }
}

impl LostChannel {
    /// The channel id of its close: the real one, or its funding when only that is known.
    fn close_id(&self) -> String {
        let funding = || format!("{}:{}", self.funding.txid, self.funding.vout);
        self.channel_id.clone().unwrap_or_else(funding)
    }

    fn search_later(&mut self, now: i64) {
        self.attempts += 1;
        self.next_at = now + search_wait(self.attempts);
    }

    /// Forgets the close, because another one took its place.
    fn start_over(&mut self, close_txid: &str, now: i64) {
        *self = Self {
            close_txid: Some(close_txid.to_string()),
            address: self.address.take(),
            created_at: self.created_at,
            ..Self::new(self.funding.clone(), self.channel_id.take(), now)
        };
    }
}

impl Wallet {
    pub(super) fn lost_questions(&self, questions: &mut Questions) -> Result<()> {
        let now = self.now();
        if self.asks_provider()? {
            // The provider checks the signature over exactly these bytes.
            let signed = format!(
                r#"{{"type":"FUNDING_OUTPOINTS_V1","node_id":"{}","lsp_node_id":"{}","ts":{now}}}"#,
                self.node.node_id(),
                self.lsp_node_id
            );
            let body = json!({
                "node_id": self.node.node_id(),
                "timestamp": now,
                "signature": self.node.sign(signed.as_bytes()),
            });
            questions.provider = Some(body.to_string());
        }
        for lost in self.lost_now()? {
            if lost.status == "searching" && now < lost.next_at {
                continue;
            }
            questions.spends.insert(lost.funding.clone());
            match (lost.output(), &lost.close_txid) {
                (Some(output), _) => {
                    questions.spends.insert(output);
                }
                (None, Some(close)) => {
                    questions.outputs.insert(close.clone());
                }
                // A splice that was replaced is known to no explorer.
                (None, None) => {
                    questions.txs.insert(lost.funding.txid.clone());
                }
            }
            if let Some(hex) = lost.sweep_hex.filter(|_| now >= lost.next_at) {
                questions.send.push(hex);
            }
        }
        Ok(())
    }

    /// Whether this LSP is still needed to find an earlier account. It closes one as soon as the wallet connects.
    pub(super) fn searches_an_account(&self) -> Result<bool> {
        if self.db.meta(ASK_PROVIDER)?.as_deref() == Some("0") {
            return Ok(true);
        }
        let recent = |lost: &LostChannel| (self.now() - lost.created_at).abs() < DAY_SECS;
        let lost = self.lost_now()?;
        Ok(lost
            .iter()
            .any(|lost| lost.status == "searching" && recent(lost)))
    }

    fn asks_provider(&self) -> Result<bool> {
        let at = self.db.meta(ASK_PROVIDER)?;
        let at = at.and_then(|at| at.parse::<i64>().ok());
        Ok(at.is_some_and(|at| self.now() >= at))
    }

    /// Without the channels that the node knows or closes itself, so that nobody counts them twice.
    fn lost_now(&self) -> Result<Vec<LostChannel>> {
        let mut all = self.db.lost_channels()?;
        if !all.is_empty() {
            let known = self.known_fundings(&all)?;
            all.retain(|lost| !known.contains(&lost.funding));
        }
        Ok(all)
    }

    fn known_fundings(&self, lost: &[LostChannel]) -> Result<Vec<Outpoint>> {
        let channels = self.node.channels().into_iter();
        let mut known: Vec<Outpoint> = channels.filter_map(|channel| channel.funding).collect();
        for close in self.db.open_closes()? {
            if !lost.iter().any(|lost| lost.close_id() == close.channel_id) {
                known.extend(close.fundings);
            }
        }
        Ok(known)
    }

    /// Whether this close is one that the node has no data for.
    pub(super) fn is_lost_close(&self, close: &SavedClose) -> Result<bool> {
        let id = &close.channel_id;
        self.db.read(|conn| lost::has_channel(conn, id))
    }

    pub(super) fn lost_answers(&mut self, answers: &Answers) -> Result<()> {
        self.provider_answer(answers)?;
        for before in self.lost_now()? {
            let mut lost = before.clone();
            self.follow_lost(&mut lost, answers)?;
            if lost != before {
                self.db.write(|tx| lost::update(tx, &lost))?;
            }
        }
        Ok(())
    }

    fn provider_answer(&mut self, answers: &Answers) -> Result<()> {
        if !self.asks_provider()? {
            return Ok(());
        }
        let now = self.now();
        let Some(channels) = &answers.channels else {
            let next = (now + ASK_AGAIN_SECS).to_string();
            return self.db.set_meta(ASK_PROVIDER, &next);
        };
        let known = self.known_fundings(&self.db.lost_channels()?)?;
        for hint in channels {
            // Without its number the output is one of the first two.
            let vouts = hint.vout.map_or(vec![0, 1], |vout| vec![vout]);
            let is_known = known.iter().any(|funding| {
                funding.txid == hint.txid && hint.vout.is_none_or(|vout| vout == funding.vout)
            });
            for vout in vouts.into_iter().filter(|_| !is_known) {
                let txid = hint.txid.clone();
                let new = LostChannel::new(Outpoint { txid, vout }, None, now);
                self.db.write(|tx| lost::insert(tx, &new))?;
            }
        }
        audit_event("PROVIDER_CHANNELS", json!({"count": channels.len()}));
        self.look_at_the_chain();
        self.db.set_meta(ASK_PROVIDER, "done")
    }

    /// Takes one lost channel as far as these answers lead.
    fn follow_lost(&mut self, lost: &mut LostChannel, answers: &Answers) -> Result<()> {
        let now = self.now();
        let sweep = lost.sweep_hex.as_ref();
        if sweep.is_some_and(|hex| answers.accepted.contains(hex)) {
            lost.next_at = now + RESEND_SECS;
        }
        let mut close_height = None;
        match answers.spends.get(&lost.funding) {
            Some(Spend::Spent { by, height }) => {
                if lost.close_txid.as_ref() != Some(by) {
                    lost.start_over(by, now);
                    self.look_at_the_chain();
                }
                close_height = *height;
                self.note_lost_close(lost, *height)?;
            }
            Some(Spend::Unspent) if lost.status == "searching" => {
                (lost.close_txid, lost.vout) = (None, None);
                lost.search_later(now);
                return Ok(());
            }
            Some(Spend::Unspent) => (),
            None if answers.txs.get(&lost.funding.txid) == Some(&Sight::Missing) => {
                if lost.close_txid.is_none() {
                    lost.search_later(now);
                }
                return Ok(());
            }
            None => (),
        }
        let Some(close_txid) = lost.close_txid.clone() else {
            return Ok(());
        };
        if lost.vout.is_none() {
            let Some(outputs) = answers.outputs.get(&close_txid) else {
                return Ok(());
            };
            let mine = outputs.iter().zip(0u32..).find_map(|(output, vout)| {
                let key = self.node.recovery_key(&output.script)?;
                Some((vout, output.sats, key))
            });
            let Some((vout, sats, key)) = mine else {
                // Until it has a block, another close can take its place.
                match close_height {
                    Some(_) => lost.status = "done".to_string(),
                    None => lost.search_later(now),
                }
                return Ok(());
            };
            (lost.vout, lost.sats, lost.key_index) = (Some(vout), sats, Some(key));
            self.look_at_the_chain();
        }
        let output = lost.output();
        let Some(spend) = output
            .as_ref()
            .and_then(|output| answers.spends.get(output))
        else {
            return Ok(());
        };
        match spend {
            Spend::Unspent if lost.status == "searching" => {
                self.found(lost, close_height)?;
                self.sweep(lost, close_height)
            }
            Spend::Unspent => self.sweep(lost, close_height),
            Spend::Spent { by, height } if lost.sweep_txid.as_ref() == Some(by) => {
                if now >= lost.next_at {
                    lost.next_at = now + RESEND_SECS;
                }
                // Until the on-chain wallet lists it, the money is counted here.
                if height.is_some() && self.lists(by) {
                    lost.status = "done".to_string();
                }
                Ok(())
            }
            // Only the wallet's own words can spend it, so it was brought home before.
            Spend::Spent { .. } => {
                lost.status = "done".to_string();
                Ok(())
            }
        }
    }

    fn close_of_lost(&self, lost: &LostChannel) -> Result<Option<SavedClose>> {
        let id = lost.close_id();
        let mut closes = self.db.open_closes()?.into_iter();
        Ok(closes.find(|close| close.channel_id == id))
    }

    /// Tells the close which transaction it became.
    fn note_lost_close(&mut self, lost: &LostChannel, height: Option<u32>) -> Result<()> {
        let Some(mut close) = self.close_of_lost(lost)? else {
            return Ok(());
        };
        let before = close.clone();
        close.spent = Some(lost.funding.clone());
        close.txid = lost.close_txid.clone();
        close.height = height;
        // A splice of this channel is not its end.
        let is_splice = close
            .fundings
            .iter()
            .any(|funding| Some(&funding.txid) == close.txid.as_ref());
        if close != before && !is_splice {
            self.save_close(&close)?;
        }
        Ok(())
    }

    /// The wallet's money is in this close and nobody has moved it.
    fn found(&mut self, lost: &mut LostChannel, height: Option<u32>) -> Result<()> {
        let now = self.now();
        lost.status = "found".to_string();
        let saved = self.close_of_lost(lost)?;
        let fee_sats = match (&saved, &lost.channel_id) {
            (Some(close), Some(_)) => close.sats.saturating_sub(lost.sats),
            _ => 0,
        };
        let close = SavedClose {
            channel_id: lost.close_id(),
            fundings: vec![lost.funding.clone()],
            sats: lost.sats,
            spent: Some(lost.funding.clone()),
            txid: lost.close_txid.clone(),
            height,
            closed_at: Some(now),
            ..saved.unwrap_or_else(|| SavedClose {
                user_channel_id: lost.close_id(),
                ..Default::default()
            })
        };
        let row = Payment {
            payment_id: close.payment_id(),
            kind: "close".to_string(),
            direction: "moved".to_string(),
            status: "pending".to_string(),
            amount_msat: lost.sats * 1000,
            fee_msat: 0,
            price: self.prices.trusted(),
            usd_deducted: None,
            destination: None,
            txid: close.txid.clone(),
            height,
            created_at: now,
        };
        let new = self.db.write(|tx| {
            closes::save(tx, &close)?;
            lost::update(tx, lost)?;
            let new = payments::insert(tx, &row)?;
            payments::set_amounts(tx, &row.payment_id, lost.sats, fee_sats)?;
            Ok(new)
        })?;
        audit_event(
            "LOST_MONEY_FOUND",
            json!({"funding": lost.funding, "close": lost.close_txid, "sats": lost.sats}),
        );
        if new {
            self.notices.push(Notice::MoneyFound { sats: lost.sats });
        }
        Ok(())
    }

    /// Signs the way home once the close has a block; the money waits one block after that.
    fn sweep(&mut self, lost: &mut LostChannel, close_height: Option<u32>) -> Result<()> {
        let (Some(_), None, Some(key), Some(from)) =
            (close_height, &lost.sweep_hex, lost.key_index, lost.output())
        else {
            return Ok(());
        };
        let address = match &lost.address {
            Some(address) => address.clone(),
            None => match self.node.new_address() {
                Ok(address) => address,
                Err(error) => {
                    audit_event("LOST_MONEY_NO_ADDRESS", json!({"error": error}));
                    return Ok(());
                }
            },
        };
        lost.address = Some(address.clone());
        // Saved before it is used, so a retry never takes a second address.
        self.db.write(|tx| lost::update(tx, lost))?;
        let rate = self.fee_rate_now();
        let Some(sweep) = self.node.sweep_lost(key, &from, lost.sats, &address, rate) else {
            audit_event(
                "LOST_MONEY_TOO_SMALL",
                json!({"output": from, "sats": lost.sats}),
            );
            lost.status = "done".to_string();
            return Ok(());
        };
        self.db.write(|tx| payments::hide_tx(tx, &sweep.txid))?;
        lost.status = "swept".to_string();
        lost.sats = sweep.sats;
        lost.sweep_txid = Some(sweep.txid);
        lost.sweep_hex = Some(sweep.hex);
        lost.next_at = self.now();
        self.look_at_the_chain();
        Ok(())
    }

    /// Notices that the node has no data for the channel in the books.
    pub(super) fn settle_lost(&mut self) -> Result<()> {
        let gone = match self.db.books()? {
            Some(books) if self.open_channel()?.is_none() => books,
            _ => {
                self.missing_since = None;
                return Ok(());
            }
        };
        let now = self.now();
        let since = *self.missing_since.get_or_insert(now);
        if now - since < VANISHED_SECS {
            return Ok(());
        }
        let parts = self.node.closing_parts();
        let node_closes = parts
            .iter()
            .any(|part| part.channel_id.as_ref() == Some(&gone.channel_id));
        if !node_closes {
            for funding in self.fundings_of(&gone.user_channel_id)? {
                let new = LostChannel::new(funding, Some(gone.channel_id.clone()), now);
                self.db.write(|tx| lost::insert(tx, &new))?;
            }
            // The provider may know a newer funding.
            self.db.set_meta(ASK_PROVIDER, &now.to_string())?;
        }
        self.missing_since = None;
        self.channel_closed(
            &gone.user_channel_id,
            false,
            "the node has no data for this channel",
        )
    }

    pub(super) fn lost_parts(&self) -> Result<Vec<ClosingPart>> {
        let lost = self.lost_now()?.into_iter();
        let counted = lost.filter(|lost| lost.status != "searching");
        Ok(counted
            .map(|lost| ClosingPart {
                channel_id: Some(lost.close_id()),
                sats: lost.sats,
                state: ClosingState::Sweep {
                    txid: lost.sweep_txid,
                },
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::explorer::{ChannelHint, Output};
    use crate::fake::{fake_signature, outpoint, LSP, ME};
    use crate::node::*;
    use crate::snapshot::Notice;
    use crate::wallet::tests::Rig;
    use crate::wallet::ClosingStep;
    use serde_json::{json, Value};

    const HOUR: i64 = 3_600;

    /// A wallet made from its words, which asks the provider for its channels.
    fn restored() -> Rig {
        let rig = Rig::empty();
        rig.db.set_meta(ASK_PROVIDER, "0").unwrap();
        rig.node.with(|state| {
            state.height = 900;
            state.own_scripts.insert("0020aa".to_string(), 7);
        });
        rig
    }

    fn hint(byte: &str, vout: Option<u32>) -> ChannelHint {
        ChannelHint {
            txid: byte.repeat(32),
            vout,
        }
    }

    fn provider_says(rig: &mut Rig, channels: Vec<ChannelHint>) {
        rig.wallet.learn_from_the_chain(Answers {
            channels: Some(channels),
            ..Default::default()
        });
    }

    fn by(byte: &str, height: Option<u32>) -> Spend {
        Spend::Spent {
            by: byte.repeat(32),
            height,
        }
    }

    fn spends(rig: &mut Rig, spends: Vec<(Outpoint, Spend)>) {
        rig.wallet.learn_from_the_chain(Answers {
            spends: spends.into_iter().collect(),
            ..Default::default()
        });
    }

    fn output(script: &str, sats: u64) -> Output {
        Output {
            script: script.to_string(),
            sats,
        }
    }

    /// The explorers show the close of f0:0, whose second output is the wallet's.
    fn close_shows(rig: &mut Rig, height: Option<u32>, script: &str) {
        spends(rig, vec![(outpoint("f0", 0), by("c1", height))]);
        let outputs = vec![output("0020ff", 500_000), output(script, 199_000)];
        rig.wallet.learn_from_the_chain(Answers {
            spends: [(outpoint("f0", 0), by("c1", height))].into(),
            outputs: [("c1".repeat(32), outputs)].into(),
            ..Default::default()
        });
        let mine = (outpoint("c1", 1), Spend::Unspent);
        spends(rig, vec![(outpoint("f0", 0), by("c1", height)), mine]);
    }

    fn questions(rig: &Rig) -> Questions {
        rig.wallet.chain_questions().unwrap()
    }

    fn total(rig: &Rig) -> u64 {
        rig.wallet.snapshot().unwrap().total_sats
    }

    fn history(rig: &Rig) -> Vec<(String, String, u64)> {
        let rows = rig.db.payments(10).unwrap().into_iter();
        rows.map(|row| (row.kind, row.status, row.amount_msat / 1000))
            .collect()
    }

    #[test]
    fn a_restored_wallet_asks_the_provider_until_it_answers_once() {
        let mut rig = restored();
        let body: Value = serde_json::from_str(&questions(&rig).provider.unwrap()).unwrap();
        let signed = format!(
            r#"{{"type":"FUNDING_OUTPOINTS_V1","node_id":"{ME}","lsp_node_id":"{LSP}","ts":{}}}"#,
            rig.time()
        );
        let expected = json!({"node_id": ME, "timestamp": rig.time(), "signature": fake_signature(signed.as_bytes(), ME)});
        assert_eq!(body, expected);
        rig.wallet.learn_from_the_chain(Answers::default());
        assert_eq!(questions(&rig).provider, None);
        rig.wait(HOUR);
        assert!(questions(&rig).provider.is_some());
        provider_says(&mut rig, vec![]);
        rig.wait(30 * HOUR);
        assert_eq!(questions(&rig).provider, None);
        assert_eq!(questions(&Rig::empty()).provider, None, "a new wallet");
    }

    #[test]
    fn a_restored_wallet_finds_its_money_and_brings_it_home() {
        let mut rig = restored();
        provider_says(&mut rig, vec![hint("f0", Some(0))]);
        assert_eq!(questions(&rig).spends, [outpoint("f0", 0)].into());
        spends(&mut rig, vec![(outpoint("f0", 0), by("c1", None))]);
        assert_eq!(questions(&rig).outputs, ["c1".repeat(32)].into());
        close_shows(&mut rig, None, "0020aa");
        assert_eq!(total(&rig), 199_000);
        assert_eq!(
            rig.wallet.take_notices(),
            [Notice::MoneyFound { sats: 199_000 }]
        );
        let closing = rig.wallet.snapshot().unwrap().closing.unwrap();
        assert_eq!(
            (closing.sats, closing.step),
            (199_000, ClosingStep::OnItsWay)
        );
        assert_eq!(
            history(&rig),
            [("close".to_string(), "pending".to_string(), 199_000)]
        );
        // The close has no block yet, so its output cannot be spent.
        let unspent = (outpoint("c1", 1), Spend::Unspent);
        spends(
            &mut rig,
            vec![(outpoint("f0", 0), by("c1", None)), unspent.clone()],
        );
        assert!(questions(&rig).send.is_empty());
        spends(
            &mut rig,
            vec![(outpoint("f0", 0), by("c1", Some(900))), unspent],
        );
        assert_eq!(questions(&rig).send, ["5e00"]);
        let sweeps = rig.node.state.lock().unwrap().sweeps.clone();
        assert_eq!(
            sweeps,
            [(7, outpoint("c1", 1), 199_000, "bc1qnew".to_string())]
        );
        assert_eq!(total(&rig), 198_800);
        // The on-chain wallet sees the sweep, and the money is counted there.
        rig.node.with(|state| {
            state.height = 906;
            state.onchain.total_sats = 198_800;
            state.onchain_txs = vec![OnchainTx {
                txid: "5e".repeat(32),
                incoming: true,
                sats: 198_800,
                fee_sats: 0,
                height: Some(906),
                seen_at: 1,
            }];
        });
        assert_eq!(total(&rig), 198_800);
        rig.wallet.tick();
        assert_eq!(
            history(&rig),
            [("close".to_string(), "completed".to_string(), 199_000)]
        );
        spends(&mut rig, vec![(outpoint("c1", 1), by("5e", Some(906)))]);
        assert_eq!(questions(&rig), Questions::default());
        assert_eq!(total(&rig), 198_800);
        assert_eq!(rig.wallet.take_notices(), []);
    }

    #[test]
    fn the_search_waits_longer_each_time() {
        let mut rig = restored();
        provider_says(&mut rig, vec![hint("f0", Some(0))]);
        let unspent = || vec![(outpoint("f0", 0), Spend::Unspent)];
        for wait in [30, 30, 60, 600, 1_200, 2_400] {
            spends(&mut rig, unspent());
            rig.wait(wait - 1);
            assert!(questions(&rig).spends.is_empty(), "{wait}");
            rig.wait(1);
            assert_eq!(questions(&rig).spends.len(), 1, "{wait}");
        }
        for _ in 0..10 {
            spends(&mut rig, unspent());
            rig.wait(86_400);
        }
        spends(&mut rig, unspent());
        rig.wait(86_400);
        assert_eq!(questions(&rig).spends.len(), 1, "never longer than a day");
        // No answer is not an answer.
        spends(&mut rig, vec![]);
        assert_eq!(questions(&rig).spends.len(), 1);
    }

    #[test]
    fn a_funding_that_no_explorer_knows_waits_longer_too() {
        let mut rig = restored();
        provider_says(&mut rig, vec![hint("f0", Some(0))]);
        assert_eq!(questions(&rig).txs, ["f0".repeat(32)].into());
        rig.wallet.learn_from_the_chain(Answers {
            txs: [("f0".repeat(32), Sight::Missing)].into(),
            ..Default::default()
        });
        assert!(questions(&rig).spends.is_empty());
        rig.wait(30);
        assert_eq!(questions(&rig).spends.len(), 1);
    }

    #[test]
    fn an_unknown_output_number_stands_for_the_first_two() {
        let mut rig = restored();
        provider_says(&mut rig, vec![hint("f0", None)]);
        let both = [outpoint("f0", 0), outpoint("f0", 1)];
        assert_eq!(questions(&rig).spends, both.into());
    }

    #[test]
    fn a_splice_leads_on_to_the_next_funding() {
        let mut rig = restored();
        provider_says(&mut rig, vec![hint("f1", Some(1)), hint("f0", Some(0))]);
        let splice = (outpoint("f0", 0), by("f1", Some(800)));
        spends(&mut rig, vec![splice.clone()]);
        rig.wallet.learn_from_the_chain(Answers {
            spends: [splice].into(),
            outputs: [("f1".repeat(32), vec![output("0020ff", 900_000)])].into(),
            ..Default::default()
        });
        assert_eq!(questions(&rig).spends, [outpoint("f1", 1)].into());
    }

    #[test]
    fn a_close_that_paid_the_wallet_directly_needs_nothing() {
        let mut rig = restored();
        provider_says(&mut rig, vec![hint("f0", Some(0))]);
        close_shows(&mut rig, Some(800), "0014bb");
        assert_eq!(questions(&rig), Questions::default());
        assert_eq!((total(&rig), history(&rig).len()), (0, 0));
    }

    #[test]
    fn money_that_was_brought_home_before_is_not_counted_again() {
        let mut rig = restored();
        provider_says(&mut rig, vec![hint("f0", Some(0))]);
        let close = (outpoint("f0", 0), by("c1", Some(700)));
        spends(&mut rig, vec![close.clone()]);
        let outputs = vec![output("0020ff", 330), output("0020aa", 199_000)];
        rig.wallet.learn_from_the_chain(Answers {
            spends: [close.clone()].into(),
            outputs: [("c1".repeat(32), outputs)].into(),
            ..Default::default()
        });
        assert_eq!(total(&rig), 0, "not counted before it is known to be there");
        let both = [outpoint("f0", 0), outpoint("c1", 1)];
        assert_eq!(questions(&rig).spends, both.into());
        spends(
            &mut rig,
            vec![close, (outpoint("c1", 1), by("99", Some(710)))],
        );
        assert_eq!((total(&rig), history(&rig).len()), (0, 0));
        assert_eq!(rig.wallet.take_notices(), []);
        assert_eq!(questions(&rig), Questions::default());
    }

    #[test]
    fn a_channel_the_node_knows_is_left_alone() {
        let mut rig = Rig::with_channel();
        rig.db.set_meta(ASK_PROVIDER, "0").unwrap();
        provider_says(&mut rig, vec![hint("f0", Some(0)), hint("f0", None)]);
        assert!(questions(&rig).spends.is_empty());
        // The node itself follows the close of its channel.
        rig.node.with(|state| {
            state.channels.clear();
            state.closing_parts = vec![ClosingPart {
                channel_id: Some("aa".repeat(32)),
                sats: 200_000,
                state: ClosingState::NotOnChain,
            }];
        });
        rig.push(crate::fake::channel_closed("7", false));
        rig.db.set_meta(ASK_PROVIDER, "0").unwrap();
        provider_says(&mut rig, vec![hint("f0", Some(0))]);
        assert_eq!(rig.db.lost_channels().unwrap(), []);
    }

    #[test]
    fn a_channel_that_vanished_from_the_node_is_closed_and_searched_for() {
        let mut rig = Rig::with_channel();
        rig.wallet.tick();
        rig.wallet.take_notices();
        rig.node.with(|state| {
            state.height = 900;
            state.channels.clear();
            state.own_scripts.insert("0020aa".to_string(), 7);
        });
        rig.wallet.tick();
        rig.wait(599);
        rig.wallet.tick();
        assert!(rig.db.books().unwrap().is_some());
        rig.wait(1);
        rig.wallet.tick();
        assert_eq!(rig.db.books().unwrap(), None);
        assert_eq!(rig.wallet.take_notices(), [Notice::ChannelClosed]);
        close_shows(&mut rig, Some(900), "0020aa");
        assert_eq!(total(&rig), 198_800);
        assert_eq!(rig.wallet.take_notices(), [], "the close was told already");
        assert_eq!(history(&rig).len(), 1);
        assert_eq!(rig.db.open_closes().unwrap().len(), 1);
    }

    #[test]
    fn a_channel_that_comes_back_in_time_is_not_lost() {
        let mut rig = Rig::with_channel();
        let channels = rig.node.channels();
        rig.node.with(|state| state.channels.clear());
        rig.wallet.tick();
        rig.wait(400);
        rig.node.with(|state| state.channels = channels.clone());
        rig.wallet.tick();
        rig.node.with(|state| state.channels.clear());
        rig.wallet.tick();
        rig.wait(400);
        rig.wallet.tick();
        assert!(rig.db.books().unwrap().is_some());
    }

    /// Swept, and an explorer took the sweep.
    fn swept(rig: &mut Rig) {
        provider_says(rig, vec![hint("f0", Some(0))]);
        close_shows(rig, Some(900), "0020aa");
        let found = vec![
            (outpoint("f0", 0), by("c1", Some(900))),
            (outpoint("c1", 1), Spend::Unspent),
        ];
        spends(rig, found);
        rig.wallet.learn_from_the_chain(Answers {
            accepted: ["5e00".to_string()].into(),
            ..Default::default()
        });
        assert!(questions(rig).send.is_empty());
    }

    #[test]
    fn a_sweep_that_vanished_is_sent_again() {
        let mut rig = restored();
        swept(&mut rig);
        rig.wait(600);
        assert_eq!(questions(&rig).send, ["5e00"]);
        spends(&mut rig, vec![(outpoint("c1", 1), by("5e", None))]);
        assert!(questions(&rig).send.is_empty(), "an explorer has it");
        rig.wait(600);
        assert_eq!(questions(&rig).send, ["5e00"]);
        assert_eq!(rig.node.state.lock().unwrap().sweeps.len(), 1);
    }

    #[test]
    fn another_close_of_the_same_funding_starts_the_search_again() {
        let mut rig = restored();
        swept(&mut rig);
        let other = vec![(outpoint("f0", 0), by("c2", Some(901)))];
        spends(&mut rig, other);
        assert_eq!(total(&rig), 0);
        assert_eq!(questions(&rig).outputs, ["c2".repeat(32)].into());
        assert!(questions(&rig).send.is_empty());
        rig.wallet.learn_from_the_chain(Answers {
            spends: [(outpoint("f0", 0), by("c2", Some(901)))].into(),
            outputs: [("c2".repeat(32), vec![output("0020aa", 150_000)])].into(),
            ..Default::default()
        });
        let other = (outpoint("f0", 0), by("c2", Some(901)));
        spends(&mut rig, vec![other, (outpoint("c2", 0), Spend::Unspent)]);
        assert_eq!(total(&rig), 149_800);
        assert_eq!(history(&rig).len(), 1);
    }

    #[test]
    fn money_below_its_fee_is_given_up() {
        let mut rig = restored();
        provider_says(&mut rig, vec![hint("f0", Some(0))]);
        rig.node.with(|state| state.sweep_is_dust = true);
        close_shows(&mut rig, Some(900), "0020aa");
        let found = vec![
            (outpoint("f0", 0), by("c1", Some(900))),
            (outpoint("c1", 1), Spend::Unspent),
        ];
        spends(&mut rig, found);
        assert_eq!(total(&rig), 0);
        assert!(rig.db.lost_channels().unwrap().is_empty());
    }
}
