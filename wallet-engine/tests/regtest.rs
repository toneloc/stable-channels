//! The wallet engine against a real chain, a real Lightning node and an LSP that follows a script.
//!
//! Run with `cargo test -p wallet-engine --test regtest --locked -- --ignored --test-threads=8`.

#[path = "../../tests/common/mod.rs"]
#[allow(clippy::all, unused_imports, unused_macros)]
mod common;

use common::*;
use ldk_node::bitcoin::hashes::{sha256, Hash};
use ldk_node::bitcoin::secp256k1::PublicKey;
use ldk_node::bitcoin::{Amount, Network};
use ldk_node::lightning_invoice::{Bolt11Invoice, Bolt11InvoiceDescription, Description};
use ldk_node::lightning_types::payment::{PaymentHash, PaymentPreimage};
use ldk_node::payment::PaymentStatus;
use ldk_node::{CustomTlvRecord, Event, Node};
use serde_json::{json, Value};
use stable_channels::constants::{
    SIGNED_STABILITY_TLV_TYPE, STABILITY_PAYMENT_AUTH_TTL_SECS, STABLE_CHANNEL_TLV_TYPE,
    SYNC_MESSAGE_TYPE, TRADE_MESSAGE_TYPE, TRADE_REJECTED_MESSAGE_TYPE,
};
use stable_channels::stable::{
    build_stability_payment_payload, new_stability_settlement_id, parse_stability_payment_payload,
    StabilityPaymentDirection, StabilityPaymentPayload,
};
use stable_channels::trade::{request_hash, TradeRejectedV1, TradeRejectionReason};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use wallet_engine::config::{EngineConfig, LspPeer, LspRefusal};
use wallet_engine::destination::SendRefusal;
use wallet_engine::engine::{Engine, OpenMode, Phase, WalletHandle};
use wallet_engine::money::Side;
use wallet_engine::node::Broken;
use wallet_engine::price::ManualPrice;
use wallet_engine::receive::{Asked, ReceiveOptions};
use wallet_engine::restore::{look, Found};
use wallet_engine::seed::MemoryKeyStore;
use wallet_engine::snapshot::{ChannelSnapshot, Notice, WalletSnapshot};
use wallet_engine::store::payments::Payment;
use wallet_engine::wallet::{
    CloseRefusal, CloseReview, ClosingStep, MoveRefusal, OpenOffer, PaidFrom,
};

const FIRST_SATS: u64 = 100_000;
/// What a sale of 50 dollars leaves in USD after the 1% fee, and its sats at 100,000 dollars.
const DOLLARS: f64 = 49.5;
const BACKING: u64 = 49_500;

#[derive(Clone, Copy, Default)]
enum Answer {
    #[default]
    Accept,
    Reject(TradeRejectionReason),
    /// Says nothing until the test does.
    Hold,
}

#[derive(Clone)]
struct Request {
    payload: String,
    payment_id: String,
    fee_msat: u64,
}

#[derive(Default)]
struct Script {
    answer: Answer,
    requests: Vec<Request>,
    settlements: Vec<StabilityPaymentPayload>,
    version: u64,
    /// Anything a real LSP would refuse.
    problems: Vec<String>,
}

/// The LSP's node with the smallest part of the daemon's behaviour.
struct Lsp {
    node: Node,
    payer: PublicKey,
    script: Mutex<Script>,
    stop: Arc<AtomicBool>,
}

impl Lsp {
    fn with<T>(&self, f: impl FnOnce(&mut Script) -> T) -> T {
        f(&mut self.script.lock().unwrap())
    }

    /// The wallet's channel: its id and the wallet's node.
    fn channel(&self) -> (String, PublicKey) {
        let channels = self.node.list_channels();
        let channel = channels
            .iter()
            .find(|channel| channel.counterparty_node_id != self.payer)
            .expect("the wallet has a channel");
        (channel.channel_id.to_string(), channel.counterparty_node_id)
    }

    fn listen(&self) {
        while !self.stop.load(Ordering::Relaxed) {
            let Some(event) = self.node.next_event() else {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            };
            if let Event::PaymentReceived {
                payment_id,
                amount_msat,
                custom_records,
                ..
            } = &event
            {
                let id = payment_id.map(|id| hex::encode(id.0)).unwrap_or_default();
                for record in custom_records {
                    if let Err(problem) = self.hear(record, &id, *amount_msat) {
                        self.with(|script| script.problems.push(problem));
                    }
                }
            }
            self.node.event_handled().unwrap();
        }
    }

    fn hear(
        &self,
        record: &CustomTlvRecord,
        payment_id: &str,
        amount_msat: u64,
    ) -> Result<(), String> {
        let (channel_id, wallet) = self.channel();
        let envelope: Value =
            serde_json::from_slice(&record.value).map_err(|error| error.to_string())?;
        let part = |key: &str| envelope[key].as_str().unwrap_or_default().to_string();
        let (payload, signature) = (part("payload"), part("signature"));
        if !self
            .node
            .verify_signature(payload.as_bytes(), &signature, &wallet)
        {
            return Err(format!("not signed by the wallet: {payload}"));
        }
        if record.type_num == SIGNED_STABILITY_TLV_TYPE {
            let settlement = parse_stability_payment_payload(&payload).ok_or("bad settlement")?;
            if settlement.amount_msat != amount_msat || settlement.channel_id != channel_id {
                return Err(format!("the settlement does not match: {payload}"));
            }
            self.with(|script| script.settlements.push(settlement));
            return Ok(());
        }
        let fields: Value = serde_json::from_str(&payload).map_err(|error| error.to_string())?;
        if fields["type"] != TRADE_MESSAGE_TYPE || fields["channel_id"] != channel_id.as_str() {
            return Err(format!("not a trade for this channel: {payload}"));
        }
        let request = Request {
            payload,
            payment_id: payment_id.to_string(),
            fee_msat: amount_msat,
        };
        let answer = self.with(|script| {
            script.requests.push(request.clone());
            script.answer
        });
        match answer {
            Answer::Accept => self.accept(&request),
            Answer::Reject(reason) => self.reject(&request, reason),
            Answer::Hold => (),
        }
        Ok(())
    }

    fn accept(&self, request: &Request) {
        let fields: Value = serde_json::from_str(&request.payload).unwrap();
        self.sync(
            fields["expected_usd"].as_f64().unwrap(),
            fields["quote_price"].as_f64().unwrap(),
            Some(request),
        );
    }

    fn sync(&self, expected_usd: f64, price: f64, request: Option<&Request>) {
        let version = self.with(|script| {
            script.version += 1;
            script.version
        });
        let mut payload = json!({
            "type": SYNC_MESSAGE_TYPE,
            "channel_id": self.channel().0,
            "user_channel_id": "7",
            "expected_usd": expected_usd,
            "backing_sats": sats(expected_usd, price),
            "sync_version": version,
        });
        if let Some(request) = request {
            let fields: Value = serde_json::from_str(&request.payload).unwrap();
            payload["trade_id"] = fields["trade_id"].clone();
            payload["trade_payment_id"] = json!(request.payment_id);
            payload["request_hash"] = json!(request_hash(request.payload.as_bytes()));
        }
        self.say(payload.to_string(), 1, STABLE_CHANNEL_TLV_TYPE);
    }

    fn reject(&self, request: &Request, reason_code: TradeRejectionReason) {
        let fields: Value = serde_json::from_str(&request.payload).unwrap();
        let rejection = TradeRejectedV1 {
            kind: TRADE_REJECTED_MESSAGE_TYPE.to_string(),
            channel_id: self.channel().0,
            trade_id: fields["trade_id"].as_str().unwrap().to_string(),
            trade_payment_id: request.payment_id.clone(),
            request_hash: request_hash(request.payload.as_bytes()),
            reason_code,
            decided_at: now(),
        };
        self.say(
            serde_json::to_string(&rejection).unwrap(),
            1,
            STABLE_CHANNEL_TLV_TYPE,
        );
    }

    fn settle(&self, settlement_id: &str, sats: u64, expected_usd: f64) {
        let payload = build_stability_payment_payload(
            settlement_id,
            &self.channel().0,
            sats * 1000,
            StabilityPaymentDirection::LspToUser,
            expected_usd,
            now(),
            now() + STABILITY_PAYMENT_AUTH_TTL_SECS,
        );
        self.say(payload.unwrap(), sats * 1000, SIGNED_STABILITY_TLV_TYPE);
    }

    fn say(&self, payload: String, amount_msat: u64, type_num: u64) {
        let signature = self.node.sign_message(payload.as_bytes());
        let value = json!({"payload": payload, "signature": signature})
            .to_string()
            .into_bytes();
        let record = CustomTlvRecord { type_num, value };
        self.node
            .spontaneous_payment()
            .send_with_custom_tlvs(amount_msat, self.channel().1, None, vec![record])
            .unwrap();
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn sats(usd: f64, price: f64) -> u64 {
    (usd / price * 100_000_000.0) as u64
}

/// A chain, an LSP, somebody who pays, and one wallet.
struct Town {
    lsp: Arc<Lsp>,
    payer: Node,
    price: Arc<ManualPrice>,
    keys: Arc<MemoryKeyStore>,
    config: EngineConfig,
    _folder: tempfile::TempDir,
    chain: (electrsd::corepc_node::Node, Arc<electrsd::ElectrsD>),
    /// Makes the explorer look for new blocks at once instead of every five seconds.
    nudge: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Town {
    fn drop(&mut self) {
        self.lsp.stop.store(true, Ordering::Relaxed);
        // It has to let go of the explorer, or that keeps running.
        if let Some(nudge) = self.nudge.take() {
            let _ = nudge.join();
        }
        for node in [&self.payer, &self.lsp.node] {
            let _ = node.stop();
            let _ = std::fs::remove_dir_all(node.config().storage_dir_path);
        }
    }
}

impl Town {
    async fn new() -> Self {
        let (bitcoind, electrsd) = setup_bitcoind_and_electrsd();
        let electrsd = Arc::new(electrsd);
        let stop = Arc::new(AtomicBool::new(false));
        let nudge = {
            let (electrsd, stop) = (electrsd.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let _ = electrsd.trigger();
                    std::thread::sleep(Duration::from_millis(200));
                }
            })
        };
        let (lsp, payer) = (
            setup_lsp_node(&electrsd),
            setup_node(&electrsd, "payer", true),
        );
        let addresses = [&lsp, &payer].map(|node| node.onchain_payment().new_address().unwrap());
        premine_and_distribute_funds(
            &bitcoind.client,
            &electrsd.client,
            addresses.to_vec(),
            Amount::from_sat(2_125_000),
        )
        .await;
        lsp.sync_wallets().unwrap();
        payer.sync_wallets().unwrap();
        open_channel_and_confirm(
            &payer,
            &lsp,
            2_000_000,
            Some(1_000_000_000),
            &bitcoind.client,
            &electrsd,
        )
        .await;

        let folder = tempfile::tempdir().unwrap();
        let config = EngineConfig {
            data_dir: folder.path().join("wallet"),
            network: Network::Regtest,
            chain_urls: vec![format!("http://{}", electrsd.esplora_url.as_ref().unwrap())],
            gossip_url: None,
            lsp_url: None,
            lsp: LspPeer {
                node_id: lsp.node_id(),
                address: lsp.listening_addresses().unwrap()[0].clone(),
            },
        };
        let lsp = Arc::new(Lsp {
            node: lsp,
            payer: payer.node_id(),
            script: Mutex::default(),
            stop,
        });
        let script = lsp.clone();
        std::thread::spawn(move || script.listen());
        Self {
            lsp,
            payer,
            price: Arc::new(ManualPrice::new(100_000.0)),
            keys: Arc::default(),
            config,
            _folder: folder,
            chain: (bitcoind, electrsd),
            nudge: Some(nudge),
        }
    }

    async fn open(&self, mode: OpenMode) -> WalletHandle {
        self.open_at(self.config.clone(), mode, self.keys.clone())
            .await
    }

    async fn open_at(
        &self,
        config: EngineConfig,
        mode: OpenMode,
        keys: Arc<MemoryKeyStore>,
    ) -> WalletHandle {
        let wallet = Engine::open(config, mode, keys, self.price.clone()).unwrap();
        self.until("the wallet runs", || {
            *wallet.phase().borrow() == Phase::Running
        })
        .await;
        wallet
    }

    /// A wallet whose channel was opened by a first payment.
    async fn with_channel(&self) -> WalletHandle {
        let wallet = self.open(OpenMode::Create).await;
        self.pay(&wallet, FIRST_SATS, true).await;
        self.until("the channel works", || {
            shown(&wallet).is_some_and(|channel| channel.usable)
        })
        .await;
        wallet
    }

    /// A wallet that sold bitcoin for 50 dollars.
    async fn with_dollars(&self) -> WalletHandle {
        let wallet = self.with_channel().await;
        wallet
            .place_trade(Side::Sell, 5_000, 100_000.0)
            .await
            .unwrap();
        self.until("the trade is accepted", || {
            shown(&wallet).is_some_and(|channel| channel.usd == DOLLARS)
        })
        .await;
        wallet
    }

    async fn pay(&self, wallet: &WalletHandle, sats: u64, first: bool) {
        let invoice = wallet.invoice(Asked::Sats(sats)).await.unwrap();
        assert_eq!(invoice.first_payment, first);
        self.pay_invoice(&invoice.text);
        self.until("the payment is there", || {
            received(wallet)
                .iter()
                .any(|payment| payment.amount_msat == sats * 1000)
        })
        .await;
    }

    fn pay_invoice(&self, invoice: &str) {
        let invoice: Bolt11Invoice = invoice.parse().unwrap();
        self.payer.bolt11_payment().send(&invoice, None).unwrap();
    }

    /// Somebody sends bitcoin to the wallet's address, and it gets a block.
    async fn deposit(&self, wallet: &WalletHandle, sats: u64) {
        let address = wallet.address().await.unwrap();
        let before = wallet.snapshot().borrow().onchain.spendable_sats;
        self.payout(&address, sats).await;
        self.mine(wallet, 1).await;
        self.until("the deposit is there", || {
            wallet.snapshot().borrow().onchain.spendable_sats == before + sats
        })
        .await;
    }

    async fn payout(&self, address: &str, sats: u64) {
        let (bitcoind, electrsd) = &self.chain;
        let amount = Amount::from_sat(sats).to_btc();
        let txid: Value = bitcoind
            .client
            .call("sendtoaddress", &[json!(address), json!(amount)])
            .unwrap();
        wait_for_tx(&electrsd.client, txid.as_str().unwrap().parse().unwrap()).await;
    }

    /// An address of somebody else, and what it has received with at least one confirmation.
    fn stranger(&self) -> String {
        self.chain.0.client.new_address().unwrap().to_string()
    }

    fn received_by(&self, address: &str) -> u64 {
        let client = &self.chain.0.client;
        let btc: Value = client
            .call("getreceivedbyaddress", &[json!(address)])
            .unwrap();
        Amount::from_btc(btc.as_f64().unwrap()).unwrap().to_sat()
    }

    /// Blocks that everybody has seen.
    async fn mine(&self, wallet: &WalletHandle, blocks: usize) {
        self.mine_without_wallet(blocks).await;
        wallet.look_at_the_chain().await;
    }

    async fn mine_without_wallet(&self, blocks: usize) {
        let (bitcoind, electrsd) = &self.chain;
        // What was just sent is in the block.
        tokio::time::sleep(Duration::from_millis(500)).await;
        generate_blocks_and_wait(&bitcoind.client, &electrsd.client, blocks).await;
        let lsp = self.lsp.clone();
        if lsp.node.status().is_running {
            tokio::task::spawn_blocking(move || lsp.node.sync_wallets().unwrap())
                .await
                .unwrap();
        }
    }

    /// Mines until the account can be closed, which needs a block for its opening.
    async fn close_review(&self, wallet: &WalletHandle) -> CloseReview {
        for _ in 0..20 {
            self.mine(wallet, 1).await;
            tokio::time::sleep(Duration::from_millis(500)).await;
            match wallet.review_close().await {
                Ok(review) => return review,
                Err(refusal) => assert_eq!(refusal, CloseRefusal::NotConfirmed),
            }
        }
        panic!("the opening of the account never got a block");
    }

    /// Mines until it is done. All the time the wallet must show no more and hardly less than it owns.
    async fn mine_until(
        &self,
        what: &str,
        wallet: &WalletHandle,
        step: usize,
        owns: std::ops::RangeInclusive<u64>,
        done: impl Fn(&WalletSnapshot) -> bool,
    ) {
        for _ in 0..40 {
            self.mine(wallet, step).await;
            let height = self.chain.0.client.get_blockchain_info().unwrap().blocks as u32;
            let start = Instant::now();
            // Once the wallet has seen the block, a moment is enough for everything that follows from it.
            let mut seen = None::<Instant>;
            while start.elapsed() < Duration::from_secs(10)
                && seen.is_none_or(|seen| seen.elapsed() < Duration::from_millis(800))
            {
                let now = wallet.snapshot().borrow().clone();
                let total = now.total_sats;
                assert!(owns.contains(&total), "{what}: {total} in {now:#?}");
                if done(&now) {
                    return;
                }
                if now.height >= height {
                    seen.get_or_insert_with(Instant::now);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        let now = wallet.snapshot().borrow().clone();
        let log = std::fs::read_to_string(self.config.data_dir.join("audit_log.txt"));
        panic!(
            "it never happened: {what}\n{now:#?}\n{}",
            log.unwrap_or_default()
        );
    }

    async fn until(&self, what: &str, done: impl Fn() -> bool) {
        let start = Instant::now();
        while !done() {
            let problems = self.lsp.with(|script| script.problems.clone());
            assert!(problems.is_empty(), "the LSP refused: {problems:?}");
            if start.elapsed() > Duration::from_secs(45) {
                // Only complete when the test runs alone: the log has one place per process.
                let log = std::fs::read_to_string(self.config.data_dir.join("audit_log.txt"));
                panic!("it never happened: {what}\n{}", log.unwrap_or_default());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

fn shown(wallet: &WalletHandle) -> Option<ChannelSnapshot> {
    wallet.snapshot().borrow().channel.clone()
}

fn total(wallet: &WalletHandle) -> u64 {
    wallet.snapshot().borrow().total_sats
}

fn received(wallet: &WalletHandle) -> Vec<Payment> {
    let mut payments = wallet.payments(100).unwrap();
    payments.retain(|payment| payment.direction == "received");
    payments
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires bitcoind + electrs (run with --ignored)"]
async fn a_first_payment_opens_the_channel() {
    let town = Town::new().await;
    let wallet = town.open(OpenMode::Create).await;
    let mut notices = wallet.notices();
    town.until("a first payment is possible", || {
        wallet.snapshot().borrow().receive
            == ReceiveOptions::FirstPayment {
                max_sats: Some(100_000),
            }
    })
    .await;
    town.pay(&wallet, FIRST_SATS, true).await;
    town.until("the balance shows", || {
        total(&wallet) == FIRST_SATS && shown(&wallet).is_some_and(|channel| channel.usable)
    })
    .await;
    // From now on an ordinary invoice.
    town.pay(&wallet, 5_000, false).await;
    town.until("the balance grows", || total(&wallet) == FIRST_SATS + 5_000)
        .await;
    let channel = shown(&wallet).unwrap();
    assert_eq!((channel.usd, channel.usd_sats), (0.0, 0));
    let told: Vec<_> = std::iter::from_fn(|| notices.try_recv().ok()).collect();
    let paid = [FIRST_SATS, 5_000].map(|sats| Notice::PaymentReceived { sats });
    assert_eq!(
        told,
        [Notice::ChannelOpened, paid[0].clone(), paid[1].clone()]
    );
    assert!(wallet.quit());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires bitcoind + electrs (run with --ignored)"]
async fn a_sale_counts_once_the_lsp_accepts_it() {
    let town = Town::new().await;
    let wallet = town.with_dollars().await;
    town.until("the fee left", || total(&wallet) == FIRST_SATS - 500)
        .await;
    let channel = shown(&wallet).unwrap();
    assert_eq!((channel.usd, channel.usd_sats), (DOLLARS, BACKING));
    assert_eq!(wallet.snapshot().borrow().open_trade, None);
    assert_eq!(wallet.trades(10).unwrap()[0].status, "accepted");
    let requests = town.lsp.with(|script| script.requests.clone());
    assert_eq!((requests.len(), requests[0].fee_msat), (1, 500_000));

    wallet
        .place_trade(Side::Buy, 2_000, 100_000.0)
        .await
        .unwrap();
    town.until("20 dollars are bitcoin again", || {
        shown(&wallet).is_some_and(|channel| {
            channel.usd == DOLLARS - 20.0 && channel.usd_sats == BACKING - 20_000
        })
    })
    .await;
    assert!(wallet.quit());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires bitcoind + electrs (run with --ignored)"]
async fn a_rejected_sale_changes_nothing() {
    let town = Town::new().await;
    let wallet = town.with_channel().await;
    let mut notices = wallet.notices();
    let reason = TradeRejectionReason::InsufficientCapacity;
    town.lsp
        .with(|script| script.answer = Answer::Reject(reason));
    wallet
        .place_trade(Side::Sell, 5_000, 100_000.0)
        .await
        .unwrap();
    town.until("the answer is there", || {
        wallet.trades(1).unwrap()[0].status == "rejected"
    })
    .await;
    // The notice of the first payment can still be on its way.
    let rejected = |notice| matches!(notice, Notice::TradeRejected { .. });
    let told = async { while !rejected(notices.recv().await.unwrap()) {} };
    tokio::time::timeout(Duration::from_secs(10), told)
        .await
        .unwrap();
    let channel = shown(&wallet).unwrap();
    assert_eq!((channel.usd, channel.usd_sats), (0.0, 0));
    assert!(wallet.quit());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires bitcoind + electrs (run with --ignored)"]
async fn the_wallet_pays_the_lsp_when_bitcoin_rises() {
    let town = Town::new().await;
    let wallet = town.with_dollars().await;
    let before = total(&wallet);
    town.price.set(Some(110_000.0));
    town.until("the LSP was paid", || {
        town.lsp.with(|script| !script.settlements.is_empty())
    })
    .await;
    let paid = BACKING - sats(DOLLARS, 110_000.0);
    town.until("the books match", || {
        total(&wallet) == before - paid
            && shown(&wallet).is_some_and(|channel| channel.usd_sats == BACKING - paid)
    })
    .await;
    assert_eq!(shown(&wallet).unwrap().usd, DOLLARS);
    let settlement = town.lsp.with(|script| script.settlements[0].clone());
    assert_eq!(
        (settlement.amount_msat, settlement.expected_usd),
        (paid * 1000, DOLLARS)
    );
    assert_eq!(settlement.direction, StabilityPaymentDirection::UserToLsp);
    assert!(wallet.quit());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires bitcoind + electrs (run with --ignored)"]
async fn a_payment_from_the_lsp_counts_once() {
    let town = Town::new().await;
    let wallet = town.with_dollars().await;
    let before = total(&wallet);
    town.price.set(Some(90_000.0));
    let owed = sats(DOLLARS, 90_000.0) - BACKING;
    let settlement = new_stability_settlement_id();
    town.lsp.settle(&settlement, owed, DOLLARS);
    town.until("the dollars are whole again", || {
        shown(&wallet).is_some_and(|channel| channel.usd_sats == BACKING + owed)
    })
    .await;
    // The same settlement with a second payment is only bitcoin.
    town.lsp.settle(&settlement, owed, DOLLARS);
    town.until("both payments are there", || {
        total(&wallet) == before + 2 * owed
    })
    .await;
    let channel = shown(&wallet).unwrap();
    assert_eq!((channel.usd, channel.usd_sats), (DOLLARS, BACKING + owed));
    let mut kinds: Vec<_> = received(&wallet)
        .iter()
        .filter(|payment| payment.amount_msat == owed * 1000)
        .map(|payment| payment.kind.clone())
        .collect();
    kinds.sort();
    assert_eq!(kinds, ["lightning", "stability"]);
    assert!(wallet.quit());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires bitcoind + electrs (run with --ignored)"]
async fn spending_more_than_the_bitcoin_takes_dollars() {
    let town = Town::new().await;
    let wallet = town.with_dollars().await;
    let text = Bolt11InvoiceDescription::Direct(Description::new("shop".to_string()).unwrap());
    let invoice = town
        .payer
        .bolt11_payment()
        .receive_variable_amount(&text, 3600)
        .unwrap();
    // Only the link says how much.
    let link = format!("bitcoin:?amount=0.0006&lightning={invoice}");
    let to = wallet.destination(&link).unwrap();
    let review = wallet.review_send(to, None).await.unwrap();
    assert!((review.from_usd - 10.0).abs() < 0.001, "{review:?}");
    let payment_id = wallet.send(review).await.unwrap();
    let sent = || {
        let payments = wallet.payments(100).unwrap();
        payments
            .into_iter()
            .find(|payment| payment.payment_id == payment_id)
            .unwrap()
    };
    town.until("the payment arrived", || sent().status == "completed")
        .await;
    town.until("the dollars went down", || {
        shown(&wallet).is_some_and(|channel| channel.usd < 40.0)
    })
    .await;
    let left = total(&wallet);
    assert_eq!(left * 1000, 99_500_000 - 60_000_000 - sent().fee_msat);
    let channel = shown(&wallet).unwrap();
    assert_eq!((channel.usd_sats, channel.btc_sats), (left, 0));
    assert!(
        (channel.usd - left as f64 / 1000.0).abs() < 0.02,
        "{channel:?}"
    );
    // The LSP counts for itself, and its number is the one both keep.
    town.lsp.sync(39.3, 100_000.0, None);
    town.until("the LSP's number is taken over", || {
        shown(&wallet).is_some_and(|channel| channel.usd == 39.3)
    })
    .await;
    assert!(wallet.quit());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires bitcoind + electrs (run with --ignored)"]
async fn a_restart_does_not_lose_an_open_trade() {
    let town = Town::new().await;
    let wallet = town.with_channel().await;
    town.lsp.with(|script| script.answer = Answer::Hold);
    wallet
        .place_trade(Side::Sell, 5_000, 100_000.0)
        .await
        .unwrap();
    town.until("the request arrived", || {
        town.lsp.with(|script| script.requests.len()) == 1
    })
    .await;
    assert!(wallet.quit());
    drop(wallet);

    let wallet = town.open(OpenMode::Existing).await;
    town.until("the channel works again", || {
        shown(&wallet).is_some_and(|channel| channel.usable)
    })
    .await;
    assert!(wallet.snapshot().borrow().open_trade.is_some());
    let request = town.lsp.with(|script| script.requests[0].clone());
    town.lsp.accept(&request);
    town.until("the trade is accepted", || {
        shown(&wallet).is_some_and(|channel| channel.usd == DOLLARS && channel.usd_sats == BACKING)
    })
    .await;
    assert_eq!(wallet.trades(10).unwrap().len(), 1);
    assert_eq!(town.lsp.with(|script| script.requests.len()), 1);
    assert!(wallet.quit());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires bitcoind + electrs (run with --ignored)"]
async fn a_payment_that_could_not_be_saved_is_there_after_a_restart() {
    let town = Town::new().await;
    let wallet = town.with_channel().await;
    let invoice = wallet.invoice(Asked::Sats(5_000)).await.unwrap();
    // Somebody else holds the database, so the wallet cannot write.
    let path: PathBuf = town.config.data_dir.join("wallet.db");
    let other = rusqlite::Connection::open(path).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    town.pay_invoice(&invoice.text);
    town.until("the payer is done", || {
        let done = town.payer.list_payments_with_filter(|payment| {
            payment.amount_msat == Some(5_000_000) && payment.status == PaymentStatus::Succeeded
        });
        !done.is_empty()
    })
    .await;
    assert!(wallet.quit());
    assert_eq!(received(&wallet).len(), 1, "only the first payment");
    drop(wallet);
    other.execute_batch("ROLLBACK").unwrap();

    let wallet = town.open(OpenMode::Existing).await;
    town.until("the payment is saved", || received(&wallet).len() == 2)
        .await;
    town.until("the balance is right", || {
        total(&wallet) == FIRST_SATS + 5_000
    })
    .await;
    assert_eq!(received(&wallet)[0].amount_msat, 5_000_000);
    assert!(wallet.quit());
}

fn history(wallet: &WalletHandle, kind: &str) -> Vec<Payment> {
    let mut payments = wallet.payments(100).unwrap();
    payments.retain(|payment| payment.kind == kind);
    payments
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires bitcoind + electrs (run with --ignored)"]
async fn money_moves_into_the_channel_and_out_again() {
    let town = Town::new().await;
    let wallet = town.with_dollars().await;
    let start = total(&wallet);
    town.deposit(&wallet, 200_000).await;
    let all = start + 200_000;
    assert_eq!(total(&wallet), all);

    wallet.move_in().await.unwrap();
    town.mine_until("the money is in", &wallet, 1, all - 1_000..=all, |now| {
        now.moving.is_none() && now.channel.as_ref().is_some_and(|channel| channel.usable)
    })
    .await;
    let inside = shown(&wallet).unwrap();
    assert_eq!((inside.usd, inside.usd_sats), (DOLLARS, BACKING));
    let now = total(&wallet);
    assert_eq!(
        inside.usd_sats + inside.btc_sats,
        now,
        "nothing is left outside"
    );
    assert!(now < all, "the network took something");
    let moved = &history(&wallet, "move_in")[0];
    assert_eq!(
        (moved.status.as_str(), moved.fee_msat / 1000),
        ("completed", all - now)
    );

    let stranger = town.stranger();
    let to = wallet.destination(&stranger).unwrap();
    // For a moment the node still thinks that it has the coins that moved, and their transaction can still need a block.
    let mut review = wallet.review_send(to.clone(), Some(100_000)).await;
    for _ in 0..50 {
        match review {
            Err(SendRefusal::Moving) => tokio::time::sleep(Duration::from_millis(100)).await,
            Err(SendRefusal::NotConfirmed) => town.mine(&wallet, 1).await,
            _ => break,
        }
        review = wallet.review_send(to.clone(), Some(100_000)).await;
    }
    let review = review.unwrap();
    let fee_sats = review.fee_msat / 1000;
    wallet.send(review).await.unwrap();
    let left = now - 100_000;
    let range = left - fee_sats - 1_000..=now;
    town.mine_until("the money is out", &wallet, 1, range, |now| {
        now.moving.is_none() && now.total_sats <= left
    })
    .await;
    // Both sides can go on before the transaction has a block.
    if town.received_by(&stranger) == 0 {
        town.mine(&wallet, 1).await;
    }
    assert_eq!(town.received_by(&stranger), 100_000);
    let after = shown(&wallet).unwrap();
    assert_eq!((after.usd, after.usd_sats), (DOLLARS, BACKING));
    let sent = &history(&wallet, "move_out")[0];
    assert_eq!(sent.amount_msat, 100_000_000);
    assert_eq!(total(&wallet), left - sent.fee_msat / 1000);
    assert!(wallet.quit());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires bitcoind + electrs (run with --ignored)"]
async fn the_smallest_amount_reaches_an_address() {
    const SMALLEST: u64 = 294;
    let town = Town::new().await;
    let wallet = town.open(OpenMode::Create).await;
    town.deposit(&wallet, 50_000).await;
    for from in [PaidFrom::Onchain { everything: false }, PaidFrom::Channel] {
        if from == PaidFrom::Channel {
            town.pay(&wallet, FIRST_SATS, true).await;
            let range = FIRST_SATS + 49_000..=FIRST_SATS + 50_000;
            town.mine_until("the channel works", &wallet, 1, range, |now| {
                now.channel.as_ref().is_some_and(|channel| channel.usable)
            })
            .await;
        }
        let stranger = town.stranger();
        let to = wallet.destination(&stranger).unwrap();
        assert_eq!(
            wallet.review_send(to.clone(), Some(SMALLEST - 1)).await,
            Err(SendRefusal::TooSmall { min_sats: SMALLEST })
        );
        let mut review = wallet.review_send(to.clone(), Some(SMALLEST)).await;
        for _ in 0..50 {
            match review {
                Err(SendRefusal::NotConfirmed) => town.mine(&wallet, 1).await,
                _ => break,
            }
            review = wallet.review_send(to.clone(), Some(SMALLEST)).await;
        }
        let review = review.unwrap();
        assert_eq!(review.from, from);
        let before = total(&wallet);
        wallet.send(review).await.unwrap();
        let range = before - SMALLEST - 1_000..=before;
        town.mine_until("the payment is out", &wallet, 1, range, |now| {
            now.moving.is_none() && now.total_sats <= before - SMALLEST
        })
        .await;
        if town.received_by(&stranger) == 0 {
            town.mine(&wallet, 1).await;
        }
        assert_eq!(town.received_by(&stranger), SMALLEST);
    }
    let sent = &history(&wallet, "move_out")[0];
    assert_eq!(
        (sent.status.as_str(), sent.amount_msat),
        ("completed", SMALLEST * 1000)
    );
    assert!(wallet.quit());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires bitcoind + electrs (run with --ignored)"]
async fn an_account_opens_from_on_chain_money() {
    let town = Town::new().await;
    let wallet = town.open(OpenMode::Create).await;
    town.deposit(&wallet, 300_000).await;
    town.mine_until("the offer is there", &wallet, 1, 300_000..=300_000, |now| {
        matches!(now.open_offer, OpenOffer::Available { sats: 300_000, .. })
    })
    .await;
    wallet.open_account(300_000).await.unwrap();
    let range = 298_000..=300_000;
    town.mine_until("the account works", &wallet, 1, range, |now| {
        now.opening.is_none() && now.channel.as_ref().is_some_and(|channel| channel.usable)
    })
    .await;
    let channel = shown(&wallet).unwrap();
    assert_eq!(channel.btc_sats, total(&wallet));
    assert_eq!(wallet.snapshot().borrow().onchain.total_sats, 0);
    let opened = &history(&wallet, "move_in")[0];
    assert_eq!(opened.status, "completed");
    // Whoever opens a channel sets 660 sats aside for a close alone.
    let fee_sats = opened.fee_msat / 1000;
    assert_eq!(total(&wallet), 300_000 - fee_sats - 660);

    let review = wallet.review_close().await.unwrap();
    assert!(!review.alone);
    wallet.close_account(false).await.unwrap();
    let range = 298_000..=300_000;
    town.mine_until("the account is closed", &wallet, 1, range, |now| {
        now.channel.is_none() && now.closing.is_none()
    })
    .await;
    let closed = &history(&wallet, "close")[0];
    assert_eq!(closed.amount_msat / 1000, total(&wallet));
    assert_eq!(history(&wallet, "onchain").len(), 1, "only the deposit");
    assert!(wallet.quit());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires bitcoind + electrs (run with --ignored)"]
async fn an_agreed_close_brings_everything_back() {
    let town = Town::new().await;
    let wallet = town.with_channel().await;
    let review = town.close_review(&wallet).await;
    assert_eq!((review.sats, review.alone), (FIRST_SATS, false));
    wallet.close_account(false).await.unwrap();
    let range = FIRST_SATS - 1_000..=FIRST_SATS;
    town.mine_until("the close is final", &wallet, 1, range, |now| {
        now.channel.is_none() && now.closing.is_none()
    })
    .await;
    let snapshot = wallet.snapshot().borrow().clone();
    assert_eq!(snapshot.onchain.spendable_sats, snapshot.total_sats);
    let payments = wallet.payments(10).unwrap();
    let kinds: Vec<_> = payments.iter().map(|row| row.kind.as_str()).collect();
    assert_eq!(
        kinds,
        ["close", "lightning"],
        "the payout is part of the close"
    );
    assert_eq!(payments[0].status, "completed");
    assert_eq!(payments[0].amount_msat / 1000, snapshot.total_sats);
    assert!(wallet.quit());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires bitcoind + electrs (run with --ignored)"]
async fn the_wallet_closes_alone_and_gets_its_money_after_the_lock() {
    let town = Town::new().await;
    let wallet = town.with_channel().await;
    let review = town.close_review(&wallet).await;
    let blocks = u32::from(review.lock_blocks.unwrap());
    wallet.close_account(true).await.unwrap();
    let range = FIRST_SATS - 3_000..=FIRST_SATS;
    town.mine_until("the money is locked", &wallet, 1, range.clone(), |now| {
        let closing = now.closing.as_ref();
        closing.is_some_and(|closing| matches!(closing.step, ClosingStep::Locked { .. }))
    })
    .await;
    // Its closing transaction came from the wallet, because the node sends none.
    assert!(town.lsp.node.list_channels().len() <= 2);
    town.mine_until(
        "the money is back",
        &wallet,
        blocks as usize,
        range,
        |now| now.closing.is_none() && now.onchain.spendable_sats == now.total_sats,
    )
    .await;
    assert!(total(&wallet) > 0);
    assert_eq!(history(&wallet, "close")[0].status, "completed");
    assert_eq!(history(&wallet, "onchain"), []);
    assert!(wallet.quit());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires bitcoind + electrs (run with --ignored)"]
async fn an_opening_that_the_provider_leaves_comes_back() {
    let town = Town::new().await;
    let wallet = town.open(OpenMode::Create).await;
    town.deposit(&wallet, 300_000).await;
    town.mine_until("the offer is there", &wallet, 1, 300_000..=300_000, |now| {
        matches!(now.open_offer, OpenOffer::Available { .. })
    })
    .await;
    wallet.open_account(300_000).await.unwrap();
    let opening = || wallet.snapshot().borrow().opening.clone();
    town.until("its transaction exists", || {
        opening().is_some_and(|opening| opening.txid.is_some())
    })
    .await;
    town.lsp.node.stop().unwrap();
    let range = 297_000..=300_000;
    town.mine_until("it has blocks", &wallet, 1, range.clone(), |now| {
        let opening = now.opening.as_ref();
        opening.is_some_and(|opening| opening.confirmations >= 6)
    })
    .await;
    assert!(!opening().unwrap().can_close);
    // A day later.
    let db = rusqlite::Connection::open(town.config.data_dir.join("wallet.db")).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let aged = db.execute("UPDATE openings SET funded_at = funded_at - 90000", []);
    assert_eq!(aged.unwrap(), 1);
    town.until("it can be closed", || {
        opening().is_some_and(|opening| opening.can_close)
    })
    .await;
    let review = wallet.review_close().await.unwrap();
    assert!(review.alone);
    let blocks = usize::from(review.lock_blocks.unwrap());
    wallet.close_account(true).await.unwrap();
    town.mine_until("the money is locked", &wallet, 1, range.clone(), |now| {
        let closing = now.closing.as_ref();
        closing.is_some_and(|closing| matches!(closing.step, ClosingStep::Locked { .. }))
    })
    .await;
    town.mine_until("the money is back", &wallet, blocks, range, |now| {
        now.closing.is_none() && now.onchain.spendable_sats == now.total_sats
    })
    .await;
    assert!(total(&wallet) > 0 && opening().is_none());
    assert_eq!(history(&wallet, "close")[0].status, "completed");
    assert!(wallet.quit());
}

/// The provider signs the opening and ends it before the wallet has read its own transaction.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires bitcoind + electrs (run with --ignored)"]
async fn an_opening_that_the_provider_ends_at_once_comes_back() {
    let town = Town::new().await;
    let wallet = town.open(OpenMode::Create).await;
    town.deposit(&wallet, 300_000).await;
    town.mine_until("the offer is there", &wallet, 1, 300_000..=300_000, |now| {
        matches!(now.open_offer, OpenOffer::Available { .. })
    })
    .await;
    wallet.open_account(300_000).await.unwrap();
    let opening = || wallet.snapshot().borrow().opening.clone();
    town.until("its transaction exists", || {
        opening().is_some_and(|opening| opening.txid.is_some())
    })
    .await;
    let me = town.lsp.channel().1;
    let channels = town.lsp.node.list_channels();
    let mine = channels.iter().find(|it| it.counterparty_node_id == me);
    let id = mine.unwrap().user_channel_id;
    let why = Some("no".to_string());
    town.lsp.node.force_close_channel(&id, me, why).unwrap();
    town.until("the wallet knows", || opening().is_none()).await;
    let range = 297_000..=300_000;
    // With one block for everything the close itself is hardly ever seen under way.
    let returned = || {
        let closes = history(&wallet, "close");
        closes.first().is_some_and(|row| row.status == "completed")
    };
    town.mine_until("the money is back", &wallet, 1, range, |now| {
        returned() && now.onchain.spendable_sats == now.total_sats
    })
    .await;
    assert_eq!(history(&wallet, "move_in")[0].status, "completed");
    assert!(wallet.quit());
}

fn copy_folder(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_folder(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// The computer was restored from a backup, and since then the account has moved on.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires bitcoind + electrs (run with --ignored)"]
async fn an_old_copy_of_the_data_can_be_repaired() {
    let town = Town::new().await;
    let wallet = town.with_dollars().await;
    town.close_review(&wallet).await;
    assert!(wallet.quit());
    drop(wallet);
    let folder = &town.config.data_dir;
    let backup = folder.with_file_name("backup");
    copy_folder(folder, &backup);
    let wallet = town.open(OpenMode::Existing).await;
    for sats in [5_000, 6_000, 7_000] {
        town.pay(&wallet, sats, false).await;
    }
    let newest = FIRST_SATS - 500 + 18_000;
    town.until("all of it counts", || total(&wallet) == newest)
        .await;
    assert!(wallet.quit());
    drop(wallet);
    std::fs::remove_dir_all(folder).unwrap();
    copy_folder(&backup, folder);

    let start = |mode| {
        let config = EngineConfig {
            lsp_url: Some(channel_list(town.lsp.clone())),
            ..town.config.clone()
        };
        Engine::open(config, mode, town.keys.clone(), town.price.clone()).unwrap()
    };
    let wallet = start(OpenMode::Existing);
    town.until("the wallet asks for a repair", || {
        *wallet.phase().borrow() == Phase::Damaged
    })
    .await;
    assert!(wallet.quit());
    drop(wallet);
    let wallet = start(OpenMode::Repair);
    town.until("the wallet runs", || {
        *wallet.phase().borrow() == Phase::Running
    })
    .await;
    town.mine_until("the money is found", &wallet, 1, 0..=newest, |now| {
        now.total_sats > 0
    })
    .await;
    let range = newest - 3_000..=newest;
    town.mine_until("the money is home", &wallet, 1, range, |now| {
        now.closing.is_none() && now.onchain.spendable_sats == now.total_sats
    })
    .await;
    assert_eq!(*wallet.phase().borrow(), Phase::Running);
    assert!(wallet.quit());
}

/// The payee holds the payment, and somebody who knows its secret sends a payment with the same hash back.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires bitcoind + electrs (run with --ignored)"]
async fn a_payment_back_with_the_same_hash_ends_nothing() {
    let town = Town::new().await;
    let wallet = town.with_dollars().await;
    let mut notices = wallet.notices();
    let preimage = PaymentPreimage([7; 32]);
    let hash = PaymentHash(sha256::Hash::hash(&preimage.0).to_byte_array());
    let text = Bolt11InvoiceDescription::Direct(Description::new("shop".to_string()).unwrap());
    let payee = town.payer.bolt11_payment();
    let invoice = payee.receive_for_hash(60_000_000, &text, 3_600, hash);
    let to = wallet.destination(&invoice.unwrap().to_string()).unwrap();
    let review = wallet.review_send(to, None).await.unwrap();
    let id = wallet.send(review).await.unwrap();
    let row = || wallet.payment(&id).unwrap().unwrap();
    town.until("the payee holds it", || {
        let event = town.payer.next_event();
        if event.is_some() {
            town.payer.event_handled().unwrap();
        }
        matches!(event, Some(Event::PaymentClaimable { .. }))
    })
    .await;
    let to = town.lsp.channel().1;
    let back = town.lsp.node.spontaneous_payment();
    back.send_with_preimage(1_000, to, preimage, None).unwrap();
    // Longer than the wallet waits before it asks the node about a payment.
    tokio::time::sleep(Duration::from_secs(155)).await;
    assert_eq!(row().status, "pending");
    assert_eq!(shown(&wallet).unwrap().usd, DOLLARS);
    town.payer.bolt11_payment().fail_for_hash(hash).unwrap();
    town.until("the payee gave it back", || row().status == "failed")
        .await;
    let failed = Notice::PaymentNotSent { sats: 60_000 };
    // It is told a moment after the row.
    let told = async { while notices.recv().await.unwrap() != failed {} };
    let told = tokio::time::timeout(Duration::from_secs(45), told).await;
    told.expect("the user is told");
    // What is shown follows a moment after the row. A cut in the books would stay.
    town.until("the dollars are whole again", || {
        shown(&wallet).is_some_and(|now| (now.usd, now.usd_sats) == (DOLLARS, BACKING))
    })
    .await;
    assert!(wallet.quit());
    let more = std::iter::from_fn(|| notices.try_recv().ok());
    assert_eq!(more.filter(|notice| *notice == failed).count(), 0);
}

/// The node can't save anything for a moment while it pays, as on a full disk. It must not look alive afterwards.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires bitcoind + electrs (run with --ignored)"]
async fn a_disk_that_is_full_for_a_moment_stops_nothing_for_good() {
    use std::os::unix::fs::PermissionsExt;
    let town = Town::new().await;
    let wallet = town.with_dollars().await;
    let mut notices = wallet.notices();
    let early = wallet.invoice(Asked::Sats(5_000)).await.unwrap();
    let text = Bolt11InvoiceDescription::Direct(Description::new("shop".to_string()).unwrap());
    let shop = |sats: u64| {
        let made = town.payer.bolt11_payment();
        let invoice = made.receive(sats * 1_000, &text, 3_600).unwrap();
        wallet.destination(&invoice.to_string()).unwrap()
    };
    let writable = |yes: bool| {
        let mode = std::fs::Permissions::from_mode(if yes { 0o700 } else { 0o500 });
        std::fs::set_permissions(town.config.node_dir(), mode).unwrap();
    };
    let review = wallet.review_send(shop(2_000), None).await.unwrap();
    writable(false);
    let id = wallet.send(review).await.unwrap();
    let broke = Notice::NodeBroke {
        why: Broken::NotSaved,
    };
    let told = async { while notices.recv().await != Ok(broke.clone()) {} };
    let noticed = tokio::time::timeout(Duration::from_secs(45), told).await;
    noticed.expect("the wallet notices");
    writable(true);
    town.until("the wallet runs again", || {
        *wallet.phase().borrow() == Phase::Running
            && shown(&wallet).is_some_and(|channel| channel.usable)
    })
    .await;

    // Everything works with the new node, long before the first payment is decided.
    town.pay_invoice(&early.text);
    let got = || {
        received(&wallet)
            .iter()
            .any(|row| row.amount_msat == 5_000_000)
    };
    town.until("a payment arrives", got).await;
    let row = |id: &str| wallet.payment(id).unwrap().unwrap();
    // One that never left is only given up after two minutes.
    for _ in 0..155 {
        if row(&id).status == "pending" {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
    assert_ne!(row(&id).status, "pending");
    let arrived = |sats: u64| {
        let amount = Some(sats * 1_000);
        let rows = town.payer.list_payments_with_filter(|row| {
            row.amount_msat == amount && row.status == PaymentStatus::Succeeded
        });
        rows.len() == 1
    };
    assert_eq!(row(&id).status == "completed", arrived(2_000));
    let review = wallet.review_send(shop(3_000), None).await.unwrap();
    let second = wallet.send(review).await.unwrap();
    town.until("the second payment is done", || {
        row(&second).status == "completed" && arrived(3_000)
    })
    .await;
    wallet
        .place_trade(Side::Sell, 1_000, 100_000.0)
        .await
        .unwrap();
    town.until("a trade is accepted", || {
        shown(&wallet).is_some_and(|channel| channel.usd > DOLLARS)
    })
    .await;
    assert!(wallet.quit());
}

/// The provider's answer about this wallet's channels, for whoever asks with the wallet's signature.
fn channel_list(lsp: Arc<Lsp>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let wallet = lsp.channel().1;
    let channels = lsp.node.list_channels();
    let funding = channels
        .iter()
        .find(|channel| channel.counterparty_node_id == wallet)
        .and_then(|channel| channel.funding_txo)
        .unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let (mut length, mut line) = (0, String::new());
            while reader.read_line(&mut line).unwrap() > 2 {
                if let Some(value) = line.to_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                line.clear();
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let body: Value = serde_json::from_slice(&body).unwrap();
            // Without a signature it is the question whether the wallet has a channel at all.
            if body["signature"].is_null() {
                let answer = json!({"exists": body["node_id"] == wallet.to_string()}).to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                );
                continue;
            }
            let signed = format!(
                r#"{{"type":"FUNDING_OUTPOINTS_V1","node_id":"{wallet}","lsp_node_id":"{}","ts":{}}}"#,
                lsp.node.node_id(),
                body["timestamp"]
            );
            let signature = body["signature"].as_str().unwrap();
            let known = lsp
                .node
                .verify_signature(signed.as_bytes(), signature, &wallet);
            let answer = if known {
                json!({"funding_outpoints": [{"channel": 0, "funding_txid": funding.txid.to_string(), "funding_vout": funding.vout, "state": "open"}]})
            } else {
                json!({"error": "not signed by the wallet"})
            }
            .to_string();
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                answer.len()
            );
        }
    });
    url
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires bitcoind + electrs (run with --ignored)"]
async fn the_wallet_moves_to_another_lsp() {
    let town = Town::new().await;
    let other = setup_lsp_node(&town.chain.1);
    let address = other.listening_addresses().unwrap()[0].clone();
    let peer = LspPeer {
        node_id: other.node_id(),
        address: address.clone(),
    };
    let wallet = town.open(OpenMode::Create).await;
    let me: PublicKey = wallet.node_id().unwrap().parse().unwrap();
    let knows = |lsp: &Node| {
        let peers = lsp.list_peers();
        peers
            .iter()
            .any(|peer| peer.node_id == me && peer.is_connected)
    };
    town.until("the first LSP is there", || knows(&town.lsp.node))
        .await;
    // Somebody else answers at this address.
    let wrong = LspPeer {
        address: town.config.lsp.address.clone(),
        ..peer.clone()
    };
    assert_eq!(
        wallet.change_lsp(Some(wrong)).await,
        Err(LspRefusal::NoAnswer)
    );
    assert_eq!(*wallet.phase().borrow(), Phase::Running);
    assert_eq!(wallet.change_lsp(Some(peer.clone())).await, Ok(()));
    assert!(wallet.quit());

    let wallet = town.open(OpenMode::Existing).await;
    assert_eq!(wallet.lsp(), &peer);
    town.until("the new LSP is there", || {
        wallet.snapshot().borrow().lsp_connected && knows(&other)
    })
    .await;
    // The old one is not called any more.
    town.until("the first LSP is gone", || !knows(&town.lsp.node))
        .await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(!knows(&town.lsp.node));
    let invoice = wallet.invoice(Asked::Sats(20_000)).await.unwrap();
    assert!(invoice.first_payment, "the new LSP offers a channel");
    assert!(matches!(
        wallet.change_lsp(None).await,
        Err(LspRefusal::InvoiceOpen { .. })
    ));
    assert!(wallet.quit());
    let _ = other.stop();
    let _ = std::fs::remove_dir_all(other.config().storage_dir_path);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires bitcoind + electrs (run with --ignored)"]
async fn a_restored_wallet_gets_the_money_of_its_old_channel() {
    let town = Town::new().await;
    let wallet = town.with_channel().await;
    let words = wallet.words().unwrap();
    assert!(wallet.quit());
    drop(wallet);

    let config = EngineConfig {
        data_dir: town.config.data_dir.with_file_name("another-computer"),
        lsp_url: Some(channel_list(town.lsp.clone())),
        ..town.config.clone()
    };
    assert_eq!(look(&config, &words).unwrap(), Found::AccountOpen);
    let other = "legal winner thank year wave sausage worth useful legal winner thank yellow";
    assert_eq!(look(&config, other).unwrap(), Found::NoAccount);
    assert!(!config.data_dir.exists(), "looking changes nothing");
    let wallet = town
        .open_at(config, OpenMode::Restore(words), Arc::default())
        .await;
    let mut notices = wallet.notices();
    town.mine_until("the money is found", &wallet, 1, 0..=FIRST_SATS, |now| {
        now.total_sats > 0
    })
    .await;
    let range = FIRST_SATS - 3_000..=FIRST_SATS;
    town.mine_until("the money is home", &wallet, 1, range, |now| {
        now.closing.is_none() && now.onchain.spendable_sats == now.total_sats
    })
    .await;
    assert!(matches!(notices.try_recv(), Ok(Notice::MoneyFound { .. })));
    let payments = wallet.payments(10).unwrap();
    let rows: Vec<_> = payments
        .iter()
        .map(|row| (row.kind.as_str(), row.status.as_str()))
        .collect();
    assert_eq!(rows, [("close", "completed")]);
    assert!(wallet.quit());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires bitcoind + electrs (run with --ignored)"]
async fn a_move_survives_a_restart() {
    let town = Town::new().await;
    let wallet = town.with_dollars().await;
    let start = total(&wallet);
    town.deposit(&wallet, 200_000).await;
    let all = start + 200_000;
    wallet.move_in().await.unwrap();
    assert!(wallet.quit());
    drop(wallet);

    let wallet = town.open(OpenMode::Existing).await;
    town.mine_until("the move is over", &wallet, 1, all - 1_000..=all, |now| {
        now.moving.is_none() && now.channel.as_ref().is_some_and(|channel| channel.usable)
    })
    .await;
    let channel = shown(&wallet).unwrap();
    assert_eq!((channel.usd, channel.usd_sats), (DOLLARS, BACKING));
    let moves = history(&wallet, "move_in");
    assert_eq!(moves.len(), 1);
    // Stopped before both sides had signed, it leaves the money where it was.
    let inside = channel.usd_sats + channel.btc_sats;
    match moves[0].status.as_str() {
        "completed" => assert_eq!(inside, total(&wallet)),
        "failed" => assert_eq!((inside, total(&wallet)), (start, all)),
        other => panic!("{other}"),
    }
    assert!(wallet.quit());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires bitcoind + electrs (run with --ignored)"]
async fn a_move_beside_a_splice_of_the_lsp_books_only_its_own_coins() {
    const DEPOSIT: u64 = 100_000;
    let town = Town::new().await;
    let wallet = town.with_dollars().await;
    // The LSP's splice is agreed before the wallet's own starts, with it, or after it, depending on the pause.
    for pause in [0, 35, 45, 60] {
        town.deposit(&wallet, DEPOSIT).await;
        let all = total(&wallet);
        let (_, peer) = town.lsp.channel();
        let channels = town.lsp.node.list_channels();
        let channel = channels
            .iter()
            .find(|channel| channel.counterparty_node_id == peer)
            .unwrap();
        let splice = town
            .lsp
            .node
            .splice_in(&channel.user_channel_id, peer, 20_000);
        splice.unwrap();
        tokio::time::sleep(Duration::from_millis(pause)).await;
        let asked = wallet.move_in().await;
        let what = format!("everything is final after a pause of {pause} ms, {asked:?}");
        // The reserve grows with the account, and only a part of that shows at once.
        town.mine_until(&what, &wallet, 1, all - 2_000..=all, |now| {
            let usable = now.channel.as_ref().is_some_and(|channel| channel.usable);
            let waits = asked.is_ok() && now.onchain.total_sats > 0;
            now.moving.is_none() && usable && !waits
        })
        .await;
        if asked.is_err() {
            let mut moved = wallet.move_in().await;
            while matches!(moved, Err(MoveRefusal::Busy | MoveRefusal::NotConfirmed)) {
                town.mine(&wallet, 1).await;
                moved = wallet.move_in().await;
            }
            moved.unwrap();
            town.mine_until("the money is in", &wallet, 1, all - 2_000..=all, |now| {
                now.moving.is_none() && now.onchain.total_sats == 0
            })
            .await;
        }
        let moved = &history(&wallet, "move_in")[0];
        let (arrived, fee) = (moved.amount_msat / 1000, moved.fee_msat / 1000);
        println!(
            "pause {pause}: {asked:?}, arrived {arrived}, fee {fee}, {}",
            moved.status
        );
        assert_eq!(moved.status, "completed", "{what}");
        assert!(
            arrived >= DEPOSIT - 2_000 && fee <= 2_000,
            "{what}: {arrived} and {fee}"
        );
        town.until("the coins are known to be gone", || {
            wallet.snapshot().borrow().onchain.total_sats == 0
        })
        .await;
    }
    assert!(wallet.quit());
}
