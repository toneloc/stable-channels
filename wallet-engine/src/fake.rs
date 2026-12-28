//! A Lightning node made of plain values, for tests.

use crate::config::LspPeer;
use crate::explorer::{Answers, Explorer, Questions};
use crate::node::*;
use ldk_node::bitcoin::secp256k1::{Secp256k1, SecretKey};
use ldk_node::bitcoin::Network;
use ldk_node::lightning::offers::offer::OfferBuilder;
use ldk_node::lightning::types::payment::{PaymentHash, PaymentSecret};
use ldk_node::lightning_invoice::{Currency, InvoiceBuilder};
use ring::digest::{digest, SHA256};
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

/// A SegWit address, so the network passes on 294 sats and more.
pub const ADDRESS: &str = "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4";
pub const ME: &str = "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";
pub const LSP: &str = "02c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5";
pub const OTHER_LSP: &str = "02f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9";

#[derive(Default)]
pub struct FakeState {
    pub channels: Vec<ChannelView>,
    pub onchain: OnchainView,
    pub onchain_txs: Vec<OnchainTx>,
    pub closing_parts: Vec<ClosingPart>,
    pub height: u32,
    pub syncs: usize,
    /// How often the wallet asked for a channel, and the answers for the next ones.
    pub opens: usize,
    pub open_answers: VecDeque<Result<String, SendFailure>>,
    /// What the node lists once it was asked for a channel, whatever it answers.
    pub channels_after_open: Vec<ChannelView>,
    pub moves_in: usize,
    /// Address and amount.
    pub moves_out: Vec<(String, u64)>,
    pub move_answers: VecDeque<Result<(), String>>,
    /// Whether each close was forced.
    pub closes: Vec<bool>,
    pub close_answers: VecDeque<Result<(), String>>,
    pub close_txs_answers: VecDeque<Result<CloseTxs, String>>,
    /// Outputs of a close that pay to the wallet's own keys: script and key number.
    pub own_scripts: HashMap<String, u16>,
    /// Key number, output, amount and address of each sweep.
    pub sweeps: Vec<(u16, Outpoint, u64, String)>,
    pub sweep_is_dust: bool,
    pub events: VecDeque<NodeEvent>,
    pub handled: usize,
    /// How many of the next acknowledgements the node loses.
    pub lost_acks: usize,
    pub payments: HashMap<String, PaymentView>,
    pub in_flight: bool,
    pub last_chain_check: Option<u64>,
    pub lsp_connected: bool,
    pub keysends: Vec<Keysend>,
    /// Answers for the next keysends; an empty queue means they leave.
    pub keysend_answers: VecDeque<Result<(), SendFailure>>,
    /// Invoice, amount for invoices without one, and the fee cap.
    pub invoices_paid: Vec<(String, u64, u64)>,
    pub offers_paid: Vec<(String, u64, u64)>,
    /// Address and amount; no amount empties the on-chain wallet.
    pub onchain_sends: Vec<(String, Option<u64>)>,
    /// Answers for the next invoice, offer and on-chain sends.
    pub send_answers: VecDeque<Result<(), SendFailure>>,
    /// Amount and highest opening fee, both in msat.
    pub first_payments: Vec<(u64, u64)>,
    /// How often the wallet connected to the LSP, and whether that wakes its channel.
    pub connects: usize,
    pub connecting_wakes_the_lsp: bool,
    /// No other LSP answers.
    pub unreachable: bool,
    /// A channel that appears while another LSP is asked.
    pub opens_when_asked: Option<ChannelView>,
    pub stops: usize,
    pub broken: Option<Broken>,
    /// The next look at the channels panics, as a node does that broke while it held a lock.
    pub panics: bool,
    /// The next request for an invoice, offer or address fails.
    pub receive_fails: bool,
    /// The balance once the undecided payment fails, which happens right after the next look at the channels.
    pub comes_back: Option<u64>,
}

#[derive(Default)]
pub struct FakeNode {
    pub state: Mutex<FakeState>,
}

/// Good only for tests: anyone can make it, but it still binds the text to the signer.
pub fn fake_signature(message: &[u8], node_id: &str) -> String {
    hex::encode(digest(&SHA256, &[node_id.as_bytes(), b":", message].concat()).as_ref())
}

pub fn lsp_channel(receiver_sats: u64, lsp_sats: u64) -> ChannelView {
    ChannelView {
        user_channel_id: "7".to_string(),
        channel_id: "aa".repeat(32),
        counterparty: LSP.to_string(),
        ready: true,
        usable: true,
        receiver_sats,
        spendable_sats: receiver_sats.saturating_sub(1_000),
        lsp_sats,
        value_sats: receiver_sats + lsp_sats,
        funding: Some(outpoint("f0", 0)),
        confirmations: 6,
        confirmations_required: Some(3),
        outbound: false,
        shutting_down: false,
        lock_blocks: Some(144),
    }
}

/// An output of the transaction whose id repeats `byte`.
pub fn outpoint(byte: &str, vout: u32) -> Outpoint {
    Outpoint {
        txid: byte.repeat(32),
        vout,
    }
}

pub fn channel_closed(user_channel_id: &str, agreed: bool) -> NodeEvent {
    NodeEvent::ChannelClosed {
        user_channel_id: user_channel_id.to_string(),
        channel_id: "aa".repeat(32),
        reason: "closed".to_string(),
        agreed,
    }
}

impl FakeNode {
    pub fn with(&self, change: impl FnOnce(&mut FakeState)) {
        change(&mut self.state.lock().unwrap());
    }

    pub fn push(&self, event: NodeEvent) {
        self.with(|state| state.events.push_back(event));
    }

    /// Moves the wallet's side of the channel.
    pub fn set_balance(&self, receiver_sats: u64) {
        self.with(|state| {
            state.channels[0].receiver_sats = receiver_sats;
            state.channels[0].spendable_sats = receiver_sats.saturating_sub(1_000);
        });
    }

    pub fn sent(&self) -> Vec<Keysend> {
        self.state.lock().unwrap().keysends.clone()
    }
}

impl Lightning for FakeNode {
    fn node_id(&self) -> String {
        ME.to_string()
    }

    fn next_event(&self) -> Option<NodeEvent> {
        self.state.lock().unwrap().events.front().cloned()
    }

    fn event_handled(&self) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        if state.lost_acks > 0 {
            state.lost_acks -= 1;
            return Err("disk full".to_string());
        }
        state.events.pop_front();
        state.handled += 1;
        Ok(())
    }

    fn channels(&self) -> Vec<ChannelView> {
        let panics = self.state.lock().unwrap().panics;
        assert!(!panics, "the node broke");
        let mut state = self.state.lock().unwrap();
        let seen = state.channels.clone();
        if let Some(balance) = state.comes_back.take() {
            state.in_flight = false;
            state.channels[0].receiver_sats = balance;
        }
        seen
    }

    fn onchain(&self) -> OnchainView {
        self.state.lock().unwrap().onchain
    }

    fn onchain_txs(&self) -> Vec<OnchainTx> {
        self.state.lock().unwrap().onchain_txs.clone()
    }

    fn closing_parts(&self) -> Vec<ClosingPart> {
        self.state.lock().unwrap().closing_parts.clone()
    }

    fn height(&self) -> u32 {
        self.state.lock().unwrap().height
    }

    fn sync(&self) -> Result<(), String> {
        self.with(|state| state.syncs += 1);
        Ok(())
    }

    fn open_channel(&self) -> Result<String, SendFailure> {
        let mut state = self.state.lock().unwrap();
        state.opens += 1;
        let answer = state.open_answers.pop_front();
        if !state.channels_after_open.is_empty() {
            state.channels = std::mem::take(&mut state.channels_after_open);
        }
        answer.unwrap_or(Ok("7".to_string()))
    }

    fn move_in(&self, _user_channel_id: &str) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        state.moves_in += 1;
        state.move_answers.pop_front().unwrap_or(Ok(()))
    }

    fn move_out(&self, _user_channel_id: &str, address: &str, sats: u64) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        state.moves_out.push((address.to_string(), sats));
        state.move_answers.pop_front().unwrap_or(Ok(()))
    }

    fn close(&self, _user_channel_id: &str, force: bool) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        state.closes.push(force);
        state.close_answers.pop_front().unwrap_or(Ok(()))
    }

    fn close_txs(&self, channel_id: &str) -> Result<CloseTxs, String> {
        let mut state = self.state.lock().unwrap();
        if state
            .channels
            .iter()
            .any(|channel| channel.channel_id == channel_id)
        {
            return Err("the channel is still open".to_string());
        }
        let answer = state.close_txs_answers.pop_front();
        answer.unwrap_or(Ok(CloseTxs {
            txid: "c0".repeat(32),
            funding: outpoint("f0", 0),
            hex: "close".to_string(),
            bump_hex: "bump".to_string(),
        }))
    }

    fn payment(&self, payment_id: &str) -> Option<PaymentView> {
        self.state.lock().unwrap().payments.get(payment_id).cloned()
    }

    fn outbound_in_flight(&self) -> bool {
        self.state.lock().unwrap().in_flight
    }

    fn last_chain_check(&self) -> Option<u64> {
        self.state.lock().unwrap().last_chain_check
    }

    fn lsp_connected(&self) -> bool {
        self.state.lock().unwrap().lsp_connected
    }

    fn recovery_key(&self, script_hex: &str) -> Option<u16> {
        let state = self.state.lock().unwrap();
        state.own_scripts.get(script_hex).copied()
    }

    fn sweep_lost(
        &self,
        key_index: u16,
        from: &Outpoint,
        sats: u64,
        address: &str,
        _rate: f64,
    ) -> Option<SweepTx> {
        let mut state = self.state.lock().unwrap();
        let sweep = (key_index, from.clone(), sats, address.to_string());
        state.sweeps.push(sweep);
        (!state.sweep_is_dust).then(|| SweepTx {
            txid: "5e".repeat(32),
            hex: "5e00".to_string(),
            sats: sats - 200,
        })
    }

    fn sign(&self, message: &[u8]) -> String {
        fake_signature(message, ME)
    }

    fn verify(&self, message: &[u8], signature: &str, node_id: &str) -> bool {
        fake_signature(message, node_id) == signature
    }

    fn keysend(&self, payment: &Keysend) -> Result<(), SendFailure> {
        let mut state = self.state.lock().unwrap();
        let answer = state.keysend_answers.pop_front().unwrap_or(Ok(()));
        state.keysends.push(payment.clone());
        answer
    }

    fn pay_invoice(
        &self,
        invoice: &str,
        amount_msat: u64,
        max_fee_msat: u64,
    ) -> Result<(), SendFailure> {
        let mut state = self.state.lock().unwrap();
        state
            .invoices_paid
            .push((invoice.to_string(), amount_msat, max_fee_msat));
        state.send_answers.pop_front().unwrap_or(Ok(()))
    }

    fn pay_offer(
        &self,
        offer: &str,
        amount_msat: u64,
        max_fee_msat: u64,
    ) -> Result<String, SendFailure> {
        let mut state = self.state.lock().unwrap();
        state
            .offers_paid
            .push((offer.to_string(), amount_msat, max_fee_msat));
        let id = format!("offer-{}", state.offers_paid.len());
        state
            .send_answers
            .pop_front()
            .unwrap_or(Ok(()))
            .map(|()| id)
    }

    fn send_onchain(&self, address: &str, sats: Option<u64>) -> Result<String, SendFailure> {
        let mut state = self.state.lock().unwrap();
        state.onchain_sends.push((address.to_string(), sats));
        let txid = format!("tx-{}", state.onchain_sends.len());
        state
            .send_answers
            .pop_front()
            .unwrap_or(Ok(()))
            .map(|()| txid)
    }

    fn forget_earlier_lsps(&self) -> bool {
        false
    }

    fn reaches(&self, _: &LspPeer) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        let opened = state.opens_when_asked.take();
        state.channels.extend(opened);
        match state.unreachable {
            true => Err("no answer".to_string()),
            false => Ok(()),
        }
    }

    fn connect_lsp(&self) -> Result<(), String> {
        self.with(|state| {
            state.connects += 1;
            if state.connecting_wakes_the_lsp {
                state.lsp_connected = true;
                state
                    .channels
                    .iter_mut()
                    .for_each(|channel| channel.usable = true);
            }
        });
        Ok(())
    }

    fn broken(&self) -> Option<Broken> {
        self.state.lock().unwrap().broken
    }

    fn stop(&self) {
        self.with(|state| state.stops += 1);
    }

    fn invoice(&self, amount_msat: Option<u64>) -> Result<String, String> {
        self.receive(match amount_msat {
            Some(msat) => format!("invoice for {msat}"),
            None => "invoice for anything".to_string(),
        })
    }

    fn first_payment_invoice(&self, amount_msat: u64, max_fee_msat: u64) -> Result<String, String> {
        self.with(|state| state.first_payments.push((amount_msat, max_fee_msat)));
        self.receive(format!("first payment of {amount_msat}"))
    }

    fn offer(&self) -> Result<String, String> {
        self.receive("offer".to_string())
    }

    fn new_address(&self) -> Result<String, String> {
        self.receive("bc1qnew".to_string())
    }
}

impl FakeNode {
    fn receive(&self, answer: String) -> Result<String, String> {
        if self.state.lock().unwrap().receive_fails {
            return Err("offline".to_string());
        }
        Ok(answer)
    }
}

/// A real invoice, signed with a throwaway key; `index` makes its payment hash its own.
pub fn invoice(
    network: Network,
    msat: Option<u64>,
    index: u8,
    made_at: i64,
    valid_secs: u64,
) -> String {
    signed_invoice([42; 32], network, msat, index, made_at, valid_secs)
}

/// An invoice of the wallet itself, for any amount.
pub fn own_invoice(made_at: i64) -> String {
    let mut key = [0; 32];
    key[31] = 1;
    signed_invoice(key, Network::Bitcoin, None, 9, made_at, 3_600)
}

fn signed_invoice(
    key: [u8; 32],
    network: Network,
    msat: Option<u64>,
    index: u8,
    made_at: i64,
    valid_secs: u64,
) -> String {
    let currency = match network {
        Network::Bitcoin => Currency::Bitcoin,
        _ => Currency::Signet,
    };
    let mut builder = InvoiceBuilder::new(currency)
        .description("test".to_string())
        .payment_hash(PaymentHash([index; 32]))
        .payment_secret(PaymentSecret([3; 32]))
        .duration_since_epoch(Duration::from_secs(made_at as u64))
        .expiry_time(Duration::from_secs(valid_secs))
        .min_final_cltv_expiry_delta(144);
    if let Some(msat) = msat {
        builder = builder.amount_milli_satoshis(msat);
    }
    let key = SecretKey::from_slice(&key).unwrap();
    let signed = builder.build_signed(|hash| Secp256k1::new().sign_ecdsa_recoverable(hash, &key));
    signed.unwrap().to_string()
}

pub fn offer(network: Network, msat: Option<u64>) -> String {
    let key = SecretKey::from_slice(&[42; 32])
        .unwrap()
        .public_key(&Secp256k1::new());
    let mut builder = OfferBuilder::new(key)
        .description("test".to_string())
        .chain(network);
    if let Some(msat) = msat {
        builder = builder.amount_msats(msat);
    }
    builder.build().unwrap().to_string()
}

/// Explorers that answer the same until told otherwise, and only what they are asked.
#[derive(Default)]
pub struct FakeExplorer {
    pub asked: Mutex<Vec<Questions>>,
    pub answers: Mutex<Answers>,
    /// Held by a test, it makes every question wait.
    pub gate: Mutex<()>,
}

impl Explorer for FakeExplorer {
    fn ask(&self, questions: &Questions) -> Answers {
        self.asked.lock().unwrap().push(questions.clone());
        let _open = self.gate.lock().unwrap();
        let mut answers = self.answers.lock().unwrap().clone();
        answers.txs.retain(|txid, _| questions.txs.contains(txid));
        answers.channels = answers.channels.filter(|_| questions.provider.is_some());
        answers
            .spends
            .retain(|outpoint, _| questions.spends.contains(outpoint));
        answers
            .outputs
            .retain(|txid, _| questions.outputs.contains(txid));
        answers
    }
}
