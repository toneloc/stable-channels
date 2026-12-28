//! Runs the wallet on its own thread, so nothing depends on a window being open.

use crate::config::{EngineConfig, LspPeer, LspRefusal};
use crate::destination::{parse_destination, Destination, SendRefusal};
use crate::explorer::{Answers, Explorer, Questions, WebExplorer};
use crate::ldk::LdkNode;
use crate::lock::{LockError, WalletLock};
use crate::money::{Side, TradeRefusal};
use crate::node::{Broken, Cause, Lightning, StartError};
use crate::price::PriceSource;
use crate::receive::{
    self, Asked, Invoice, ReceiveOptions, ReceiveRefusal, FIRST_INVOICE_EXPIRY_SECS,
};
use crate::restore::{earlier_folder, set_aside_name};
use crate::seed::{parse_words, KeyStore, SeedError, SeedVault};
use crate::snapshot::{Notice, ShownPrice, WalletSnapshot, BACKED_UP};
use crate::store::payments::Payment;
use crate::store::trades::Trade;
use crate::store::{is_damaged, StoreError, WalletDb};
use crate::wallet::{
    own_lsp, unix_now, CloseRefusal, CloseReview, MoveRefusal, OpenRefusal, SendReview,
    TradePlaced, Wallet, ASK_PROVIDER,
};
use ldk_node::bip39::Mnemonic;
use ldk_node::bitcoin::Network;
use serde_json::json;
use stable_channels::audit::{audit_event, set_audit_log_path};
use std::fs;
use std::io;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, oneshot, watch};

/// Set until a restored wallet has started once: its old on-chain money is found by reading the whole chain.
const SCAN_CHAIN: &str = "scan_chain";

pub enum OpenMode {
    /// The wallet that is on this computer.
    Existing,
    /// New words; refused when there is a wallet already.
    Create,
    /// These words. A different wallet that is there is kept in a folder beside the new one.
    Restore(String),
    /// The wallet that is on this computer. Data that can't be read is set aside and made anew.
    Repair,
}

#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error(transparent)]
    Lock(#[from] LockError),
    #[error(transparent)]
    Seed(#[from] SeedError),
    #[error("The wallet's records can't be opened: {0}")]
    Store(#[from] StoreError),
    #[error("The wallet folder can't be used: {0}")]
    Folder(#[from] io::Error),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Phase {
    Starting,
    /// The node could not start; the next try comes after this many seconds.
    Retrying {
        reason: String,
        /// The cause is this computer, not the network.
        local: bool,
        seconds: u64,
    },
    Running,
    /// The node broke while it ran; a new one starts after this many seconds.
    Broken {
        why: Broken,
        seconds: u64,
    },
    /// Trying again would not help.
    Failed {
        reason: String,
    },
    /// The node's own data can't be read, so only a repair helps.
    Damaged,
    Stopped,
}

/// Starts a node on one of the block explorers; the last argument asks for a scan of the whole chain.
type NodeFactory = Box<
    dyn Fn(&EngineConfig, &str, &Mnemonic, bool) -> Result<Arc<dyn Lightning>, StartError> + Send,
>;

type ExplorerFactory = Box<dyn Fn(&EngineConfig) -> Arc<dyn Explorer> + Send>;

type RunningNode = Arc<Mutex<Option<Arc<dyn Lightning>>>>;

enum Command {
    Run(Box<dyn FnOnce(&mut Wallet) + Send>),
    Quit,
}

struct Timing {
    /// The first wait after a failed start; later ones double.
    retry_unit: Duration,
    tick: Duration,
    /// How long the loop sleeps when nothing happens.
    idle: Duration,
    snapshot: Duration,
    /// How often the block explorers are asked.
    chain: Duration,
    quit: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            retry_unit: Duration::from_secs(1),
            tick: Duration::from_secs(30),
            idle: Duration::from_millis(100),
            snapshot: Duration::from_secs(1),
            chain: Duration::from_secs(30),
            quit: Duration::from_secs(20),
        }
    }
}

/// What a test replaces.
struct Parts {
    factory: NodeFactory,
    explorer: ExplorerFactory,
    timing: Timing,
}

pub struct Engine;

impl Engine {
    /// Opens the wallet and returns at once; the node starts in the background.
    pub fn open(
        config: EngineConfig,
        mode: OpenMode,
        keys: Arc<dyn KeyStore>,
        prices: Arc<dyn PriceSource>,
    ) -> Result<WalletHandle, OpenError> {
        let factory: NodeFactory = Box::new(|config, chain_url, words, scan| {
            let node = LdkNode::build(config, chain_url, words, scan)?;
            node.start()?;
            Ok(Arc::new(node))
        });
        let parts = Parts {
            factory,
            explorer: Box::new(|config| {
                Arc::new(WebExplorer::new(
                    config.chain_urls.clone(),
                    config.lsp_url.clone(),
                    config.network,
                ))
            }),
            timing: Timing::default(),
        };
        Self::open_with(config, mode, keys, prices, parts)
    }

    fn open_with(
        config: EngineConfig,
        mode: OpenMode,
        keys: Arc<dyn KeyStore>,
        prices: Arc<dyn PriceSource>,
        parts: Parts,
    ) -> Result<WalletHandle, OpenError> {
        let lock = WalletLock::acquire(&config.data_dir)?;
        let vault = SeedVault::new(config.data_dir.clone(), keys);
        let (words, db) = open_folder(&config, &vault, mode)?;
        set_audit_log_path(&config.data_dir.join("audit_log.txt").to_string_lossy());

        let standard_lsp = config.lsp.clone();
        let config = match own_lsp(&db)? {
            Some(lsp) => config.with_lsp(lsp),
            None => config,
        };
        let db = Arc::new(db);
        let price = prices.last_known().map(|usd| ShownPrice {
            usd,
            trusted: prices.trusted().is_some(),
        });
        let (snapshots, snapshot) = watch::channel(WalletSnapshot::before_start(&db, price)?);
        let (phases, phase) = watch::channel(Phase::Starting);
        let (notices, _) = broadcast::channel(1024);
        let (commands, inbox) = mpsc::channel();
        let (alive, done) = mpsc::channel();
        let node = RunningNode::default();
        let quit_wait = parts.timing.quit;
        let runner = Runner {
            config: config.clone(),
            words,
            db: db.clone(),
            prices,
            parts,
            inbox,
            phases,
            snapshots,
            notices: notices.clone(),
            node: node.clone(),
        };
        thread::Builder::new()
            .name("wallet".to_string())
            .spawn(move || {
                runner.run();
                // In this order: whoever sees the wallet as closed can open it again.
                drop(lock);
                drop(alive);
            })?;
        Ok(WalletHandle {
            config,
            standard_lsp,
            vault,
            db,
            commands,
            snapshot,
            phase,
            notices,
            node,
            done: Mutex::new(done),
            quit_wait,
        })
    }
}

/// The app's side of the wallet. Dropping it stops the node.
pub struct WalletHandle {
    config: EngineConfig,
    standard_lsp: LspPeer,
    vault: SeedVault,
    db: Arc<WalletDb>,
    commands: mpsc::Sender<Command>,
    snapshot: watch::Receiver<WalletSnapshot>,
    phase: watch::Receiver<Phase>,
    notices: broadcast::Sender<Notice>,
    node: RunningNode,
    done: Mutex<mpsc::Receiver<()>>,
    quit_wait: Duration,
}

impl WalletHandle {
    pub fn snapshot(&self) -> watch::Receiver<WalletSnapshot> {
        self.snapshot.clone()
    }

    pub fn phase(&self) -> watch::Receiver<Phase> {
        self.phase.clone()
    }

    /// Everything that happens from now on.
    pub fn notices(&self) -> broadcast::Receiver<Notice> {
        self.notices.subscribe()
    }

    /// `Ok` means the request is on its way, not that the trade was accepted.
    pub async fn place_trade(
        &self,
        side: Side,
        cents: u64,
        reviewed_price: f64,
    ) -> Result<TradePlaced, TradeRefusal> {
        self.wake_lsp().await;
        let placed = self
            .ask(move |wallet| wallet.place_trade(side, cents, reviewed_price))
            .await;
        placed.unwrap_or(Err(TradeRefusal::LspOffline))
    }

    /// Reads what somebody pasted or scanned.
    pub fn destination(&self, text: &str) -> Result<Destination, SendRefusal> {
        let lightning = self
            .snapshot
            .borrow()
            .channel
            .as_ref()
            .is_some_and(|channel| channel.ready);
        parse_destination(text, self.config.network, lightning)
    }

    pub async fn max_send_sats(&self, to: Destination) -> u64 {
        let max = self.ask(move |wallet| wallet.max_send_sats(&to)).await;
        max.and_then(|max| max.ok()).unwrap_or(0)
    }

    pub async fn review_send(
        &self,
        to: Destination,
        sats: Option<u64>,
    ) -> Result<SendReview, SendRefusal> {
        self.wake_lsp().await;
        let review = self.ask(move |wallet| wallet.review_send(&to, sats)).await;
        review.unwrap_or(Err(SendRefusal::LspOffline))
    }

    /// The same for the most that can go there. It may take the network fee out of the amount.
    pub async fn review_most(&self, to: Destination, sats: u64) -> Result<SendReview, SendRefusal> {
        self.wake_lsp().await;
        let review = self.ask(move |wallet| wallet.review_most(&to, sats)).await;
        review.unwrap_or(Err(SendRefusal::LspOffline))
    }

    /// Pays what was reviewed. `Ok` means it is on its way.
    pub async fn send(&self, review: SendReview) -> Result<String, SendRefusal> {
        if *self.phase.borrow() != Phase::Running {
            return Err(SendRefusal::LspOffline);
        }
        self.wake_lsp().await;
        let sent = self.ask(move |wallet| wallet.send(&review)).await;
        // The wallet may have stopped halfway, so this does not claim that nothing was sent.
        sent.unwrap_or(Err(SendRefusal::Unsure))
    }

    pub async fn invoice(&self, amount: Asked) -> Result<Invoice, ReceiveRefusal> {
        let facts = self
            .ask(|wallet| (wallet.receive_options(), wallet.trusted_price()))
            .await;
        let (options, price) = facts.ok_or(ReceiveRefusal::NotMade)?;
        if matches!(options, ReceiveOptions::FirstPayment { .. }) {
            // Until the LSP answered; an account must not be opened another way meanwhile.
            self.first_invoice_for(60).await?;
        }
        let made = self
            .receive(move |node| receive::invoice(node, options, amount, price))
            .await?;
        if made.first_payment {
            self.first_invoice_for(i64::from(FIRST_INVOICE_EXPIRY_SECS))
                .await?;
        }
        Ok(made)
    }

    async fn first_invoice_for(&self, secs: i64) -> Result<(), ReceiveRefusal> {
        let noted = self
            .ask(move |wallet| wallet.note_first_invoice(unix_now() + secs))
            .await;
        match noted {
            Some(Ok(())) => Ok(()),
            _ => Err(ReceiveRefusal::NotMade),
        }
    }

    pub async fn reusable_offer(&self) -> Result<String, ReceiveRefusal> {
        let options = self
            .ask(|wallet| wallet.receive_options())
            .await
            .ok_or(ReceiveRefusal::NotMade)?;
        self.receive(move |node| receive::reusable_offer(node, options))
            .await
    }

    pub async fn address(&self) -> Result<String, ReceiveRefusal> {
        self.receive(receive::new_address).await
    }

    /// Moves all on-chain bitcoin into the account.
    pub async fn move_in(&self) -> Result<String, MoveRefusal> {
        self.wake_lsp().await;
        let moved = self.ask(|wallet| wallet.move_in()).await;
        moved.unwrap_or(Err(MoveRefusal::LspOffline))
    }

    /// Opens an account with all on-chain bitcoin, which is what the user saw as `reviewed_sats`.
    pub async fn open_account(&self, reviewed_sats: u64) -> Result<(), OpenRefusal> {
        if let Some(node) = self.running_node() {
            aside(move || node.lsp_connected() || node.connect_lsp().is_ok()).await;
        }
        let opened = self
            .ask(move |wallet| wallet.open_account(reviewed_sats))
            .await;
        opened.unwrap_or(Err(OpenRefusal::NotAvailable))
    }

    pub async fn cancel_opening(&self) -> Result<(), OpenRefusal> {
        let cancelled = self.ask(|wallet| wallet.cancel_opening()).await;
        cancelled.unwrap_or(Err(OpenRefusal::TooLate))
    }

    pub async fn review_close(&self) -> Result<CloseReview, CloseRefusal> {
        self.wake_lsp().await;
        let review = self.ask(|wallet| wallet.review_close()).await;
        review.unwrap_or(Err(CloseRefusal::NotStarted))
    }

    /// Closes the account with the provider, or `alone` without it.
    pub async fn close_account(&self, alone: bool) -> Result<(), CloseRefusal> {
        if !alone {
            self.wake_lsp().await;
        }
        let closed = self.ask(move |wallet| wallet.close_account(alone)).await;
        closed.unwrap_or(Err(CloseRefusal::NotStarted))
    }

    /// Reads the chain now, for a screen that waits for bitcoin.
    pub async fn look_at_the_chain(&self) {
        self.ask(|wallet| wallet.look_at_the_chain()).await;
    }

    /// The newest payments first.
    pub fn payments(&self, limit: usize) -> Result<Vec<Payment>, StoreError> {
        self.db.payments(limit)
    }

    /// The newest trades first.
    pub fn trades(&self, limit: usize) -> Result<Vec<Trade>, StoreError> {
        self.db.trades(limit)
    }

    pub fn payment(&self, payment_id: &str) -> Result<Option<Payment>, StoreError> {
        self.db.payment_by_id(payment_id)
    }

    pub fn trade(&self, trade_id: &str) -> Result<Option<Trade>, StoreError> {
        self.db.trade_by_id(trade_id)
    }

    /// None while the node does not run.
    pub fn node_id(&self) -> Option<String> {
        self.running_node().map(|node| node.node_id())
    }

    pub fn network(&self) -> Network {
        self.config.network
    }

    /// The provider this wallet has its account with.
    pub fn lsp(&self) -> &LspPeer {
        &self.config.lsp
    }

    /// Another provider than Stable Channels.
    pub fn own_lsp(&self) -> bool {
        self.config.lsp != self.standard_lsp
    }

    /// Changes the provider and ends this wallet, because only a new start uses the new one. None goes back to Stable Channels.
    pub async fn change_lsp(&self, lsp: Option<LspPeer>) -> Result<(), LspRefusal> {
        let own = lsp.filter(|lsp| *lsp != self.standard_lsp);
        let peer = own.clone().unwrap_or_else(|| self.standard_lsp.clone());
        self.ask(|wallet| wallet.may_change_lsp())
            .await
            .unwrap_or(Err(LspRefusal::NotRunning))?;
        let node = self.running_node().ok_or(LspRefusal::NotRunning)?;
        if node.node_id() == peer.node_id.to_string() {
            return Err(LspRefusal::OwnKey);
        }
        let answer = aside(move || node.reaches(&peer)).await;
        if let Err(error) = answer.unwrap_or(Err("stopped".to_string())) {
            audit_event("LSP_NOT_REACHED", json!({"error": error}));
            return Err(LspRefusal::NoAnswer);
        }
        self.ask(move |wallet| wallet.change_lsp(own.as_ref()))
            .await
            .unwrap_or(Err(LspRefusal::NotRunning))
    }

    /// The logs that are there, for someone who helps.
    pub fn log_files(&self) -> Vec<PathBuf> {
        let mut files = vec![
            self.config.data_dir.join("audit_log.txt"),
            self.config.node_dir().join("ldk_node.log"),
        ];
        files.retain(|file| fs::metadata(file).is_ok_and(|about| about.len() > 0));
        files
    }

    /// The user has written the recovery words down.
    pub fn words_backed_up(&self) -> Result<(), StoreError> {
        self.db.set_meta(BACKED_UP, "1")
    }

    /// The recovery words, for the backup screen.
    pub fn words(&self) -> Result<String, SeedError> {
        Ok(self.vault.load()?.to_string())
    }

    /// Stops the node and waits until everything is saved. False when it takes too long. Blocks.
    pub fn quit(&self) -> bool {
        let _ = self.commands.send(Command::Quit);
        let done = self.done.lock().unwrap_or_else(|error| error.into_inner());
        done.recv_timeout(self.quit_wait) == Err(RecvTimeoutError::Disconnected)
    }

    /// Runs `question` on the wallet's thread. None when the wallet is not running.
    async fn ask<T: Send + 'static>(
        &self,
        question: impl FnOnce(&mut Wallet) -> T + Send + 'static,
    ) -> Option<T> {
        if *self.phase.borrow() != Phase::Running {
            return None;
        }
        let (reply, answer) = oneshot::channel();
        let run = move |wallet: &mut Wallet| drop(reply.send(question(wallet)));
        self.commands.send(Command::Run(Box::new(run))).ok()?;
        answer.await.ok()
    }

    /// Asks the node for something to be paid with, away from the wallet's thread because the LSP may take seconds.
    async fn receive<T: Send + 'static>(
        &self,
        request: impl FnOnce(&dyn Lightning) -> Result<T, ReceiveRefusal> + Send + 'static,
    ) -> Result<T, ReceiveRefusal> {
        let node = self.running_node().ok_or(ReceiveRefusal::NotMade)?;
        aside(move || request(&*node))
            .await
            .unwrap_or(Err(ReceiveRefusal::NotMade))
    }

    /// Reconnects when the channel sleeps, so a trade or a payment does not fail for that alone.
    async fn wake_lsp(&self) {
        if let Some(node) = self.running_node() {
            aside(move || wake(&*node)).await;
        }
    }

    fn running_node(&self) -> Option<Arc<dyn Lightning>> {
        self.node
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

/// Runs something slow on a thread of its own.
async fn aside<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (reply, answer) = oneshot::channel();
    thread::Builder::new()
        .name("wallet-request".to_string())
        .spawn(move || drop(reply.send(work())))
        .ok()?;
    answer.await.ok()
}

fn wake(node: &dyn Lightning) {
    let asleep = || {
        let channels = node.channels();
        !channels.is_empty() && !channels.iter().any(|channel| channel.usable)
    };
    if !asleep() {
        return;
    }
    if !node.lsp_connected() && node.connect_lsp().is_err() {
        return;
    }
    // After the connection the two sides still compare their channel states.
    for _ in 0..50 {
        if !asleep() {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// "1" once the node's data turned out to be useless, so a repair sets it aside.
const NODE_USELESS: &str = "node_useless";

/// What records start with when the wallet itself is older: its money and its account have to be found again.
const FIND_AGAIN: [(&str, &str); 2] = [(SCAN_CHAIN, "1"), (ASK_PROVIDER, "0")];

fn open_folder(
    config: &EngineConfig,
    vault: &SeedVault,
    mode: OpenMode,
) -> Result<(Mnemonic, WalletDb), OpenError> {
    let data_dir = &config.data_dir;
    match mode {
        OpenMode::Existing => {
            let words = vault.load()?;
            let db = WalletDb::open_or_make(data_dir, &FIND_AGAIN)?;
            // Another try, which can end differently.
            if says_yes(&db, NODE_USELESS) {
                db.set_meta(NODE_USELESS, "0")?;
            }
            Ok((words, db))
        }
        OpenMode::Repair => Ok((vault.load()?, repaired(config)?)),
        OpenMode::Create if vault.exists() => Err(SeedError::AlreadyExists.into()),
        OpenMode::Create => replace_folder(data_dir, || {
            Ok((vault.create()?, WalletDb::open(data_dir)?))
        }),
        OpenMode::Restore(words) => {
            let words = parse_words(&words)?;
            // The same wallet: its folder has the channel, which the words alone cannot bring back.
            if vault.holds(&words) {
                return open_known(config, vault, words);
            }
            if let Some(earlier) = earlier_folder(data_dir, &words) {
                return bring_back(data_dir, &earlier, || open_known(config, vault, words));
            }
            replace_folder(data_dir, || {
                let words = vault.import(&words.to_string())?;
                let db = WalletDb::open_or_make(data_dir, &FIND_AGAIN)?;
                db.set_meta(BACKED_UP, "1")?;
                Ok((words, db))
            })
        }
    }
}

/// Opens the wallet of these words, also when the keychain lost its key.
fn open_known(
    config: &EngineConfig,
    vault: &SeedVault,
    words: Mnemonic,
) -> Result<(Mnemonic, WalletDb), OpenError> {
    if vault.load().is_err() {
        vault.seal_again(&words)?;
    }
    Ok((words, repaired(config)?))
}

/// Opens the records after everything that can't be read was set aside, never deleting it.
fn repaired(config: &EngineConfig) -> Result<WalletDb, OpenError> {
    let at = unix_now();
    WalletDb::set_damaged_aside(&config.data_dir, at)?;
    let db = WalletDb::open_or_make(&config.data_dir, &FIND_AGAIN)?;
    let useless = says_yes(&db, NODE_USELESS) && config.node_dir().exists();
    if useless || is_damaged(&config.node_store()) {
        // Marked first: after a repair that is cut short here the wallet asks for it again.
        for (key, value) in FIND_AGAIN {
            db.set_meta(key, value)?;
        }
        db.set_meta(NODE_USELESS, "0")?;
        let aside = config.data_dir.join(format!("node.damaged-{at}"));
        fs::rename(config.node_dir(), aside)?;
    }
    Ok(db)
}

fn says_yes(db: &WalletDb, key: &str) -> bool {
    db.meta(key)
        .ok()
        .flatten()
        .is_some_and(|value| value == "1")
}

/// Moves a folder that is there out of the way, never deleting it, and back again when `make` fails.
fn replace_folder<T>(
    data_dir: &Path,
    make: impl FnOnce() -> Result<T, OpenError>,
) -> Result<T, OpenError> {
    let old = set_aside(data_dir)?;
    make().inspect_err(|_| {
        // Only what `make` just wrote is in the way now.
        let _ = fs::remove_dir_all(data_dir);
        put_back(old, data_dir);
    })
}

/// Puts a folder that was set aside earlier in place of the one that is there. When `open` fails both go back.
fn bring_back<T>(
    data_dir: &Path,
    earlier: &Path,
    open: impl FnOnce() -> Result<T, OpenError>,
) -> Result<T, OpenError> {
    let old = set_aside(data_dir)?;
    // An empty folder may still be there, which some systems do not replace.
    let _ = fs::remove_dir(data_dir);
    if let Err(error) = fs::rename(earlier, data_dir) {
        put_back(old, data_dir);
        return Err(error.into());
    }
    open().inspect_err(|_| {
        if fs::rename(data_dir, earlier).is_ok() {
            put_back(old, data_dir);
        }
    })
}

/// Where the folder went, if there was one with something in it.
fn set_aside(data_dir: &Path) -> io::Result<Option<PathBuf>> {
    let empty = fs::read_dir(data_dir).is_ok_and(|mut entries| entries.next().is_none());
    if !data_dir.exists() || empty {
        return Ok(None);
    }
    let beside = (unix_now()..)
        .map(|at| set_aside_name(data_dir, at))
        .find(|beside| !beside.exists())
        .unwrap_or_default();
    fs::rename(data_dir, &beside)?;
    Ok(Some(beside))
}

fn put_back(old: Option<PathBuf>, data_dir: &Path) {
    let Some(old) = old else { return };
    if let Err(error) = fs::rename(&old, data_dir) {
        audit_event(
            "OLD_WALLET_NOT_MOVED_BACK",
            json!({"error": error.to_string()}),
        );
    }
}

/// A node that breaks after this time starts a new count.
const RAN_WELL: Duration = Duration::from_secs(10 * 60);

/// An old copy of the data makes the node crash whenever it meets the provider.
const CRASHES_OF_USELESS_DATA: u32 = 5;

/// Why the wallet's loop ended.
enum End {
    Quit,
    Broken(Broken),
}

/// Lives on the wallet's thread.
struct Runner {
    config: EngineConfig,
    words: Mnemonic,
    db: Arc<WalletDb>,
    prices: Arc<dyn PriceSource>,
    parts: Parts,
    inbox: mpsc::Receiver<Command>,
    phases: watch::Sender<Phase>,
    snapshots: watch::Sender<WalletSnapshot>,
    notices: broadcast::Sender<Notice>,
    node: RunningNode,
}

impl Runner {
    fn run(self) {
        // Also when this thread panics, so the screen never shows a dead wallet as running.
        let _stopped = StoppedAtTheEnd(self.phases.clone());
        let _prices = self.keep_prices_fresh();
        let (mut breaks, mut crashes) = (0, 0);
        while let Some(node) = self.start() {
            let started = Instant::now();
            let end = self.run_until_broken(&node);
            let wait = match end {
                Ok(End::Quit) => None,
                Ok(End::Broken(why)) => {
                    let ran = started.elapsed();
                    breaks = breaks_in_a_row(breaks, ran);
                    crashes = match why {
                        Broken::Crashed => breaks_in_a_row(crashes, ran),
                        Broken::NotSaved => 0,
                    };
                    if crashes >= CRASHES_OF_USELESS_DATA {
                        self.needs_repair("the node crashes every time");
                        None
                    } else {
                        Some(self.say_broken(why, breaks))
                    }
                }
                // The records were fine before the node broke, so this is the same full disk.
                Err(StoreError::Sqlite(_)) if breaks > 0 => {
                    breaks += 1;
                    Some(self.say_broken(Broken::NotSaved, breaks))
                }
                Err(error) => {
                    audit_event("WALLET_FAILED", json!({"error": error.to_string()}));
                    self.phases.send_replace(Phase::Failed {
                        reason: error.to_string(),
                    });
                    None
                }
            };
            self.set_node(None);
            // What it knows is on the disk or lost, so the next one starts from there.
            node.stop();
            if !wait.is_some_and(|seconds| self.pause(seconds)) {
                return;
            }
        }
    }

    /// A node that broke can also panic when it is asked something.
    fn run_until_broken(&self, node: &Arc<dyn Lightning>) -> Result<End, StoreError> {
        let run = catch_unwind(AssertUnwindSafe(|| self.run_wallet(node)));
        run.unwrap_or_else(|panic| match node.broken() {
            Some(why) => Ok(End::Broken(why)),
            None => resume_unwind(panic),
        })
    }

    /// Returns the seconds until the next start.
    fn say_broken(&self, why: Broken, breaks: u32) -> u64 {
        let seconds = start_wait(breaks);
        audit_event(
            "NODE_BROKE",
            json!({"why": format!("{why:?}"), "in_a_row": breaks, "seconds": seconds}),
        );
        self.phases.send_replace(Phase::Broken { why, seconds });
        if breaks == 1 {
            let _ = self.notices.send(Notice::NodeBroke { why });
        }
        seconds
    }

    /// Waits before the next start. False when the user quits first.
    fn pause(&self, seconds: u64) -> bool {
        let next = Instant::now() + self.parts.timing.retry_unit * seconds as u32;
        loop {
            match self
                .inbox
                .recv_timeout(next.saturating_duration_since(Instant::now()))
            {
                // Dropped, which tells whoever asked that the wallet is not running.
                Ok(Command::Run(_)) => (),
                Err(RecvTimeoutError::Timeout) => break,
                Ok(Command::Quit) | Err(RecvTimeoutError::Disconnected) => return false,
            }
        }
        self.phases.send_replace(Phase::Starting);
        true
    }

    fn is_useless(&self, cause: Cause) -> bool {
        match cause {
            Cause::Network => false,
            Cause::Computer => is_damaged(&self.config.node_store()),
            Cause::Data => true,
        }
    }

    /// Only the user can decide on a repair, because it ends the account.
    fn needs_repair(&self, error: &str) {
        audit_event("NODE_DATA_DAMAGED", json!({"error": error}));
        if let Err(error) = self.db.set_meta(NODE_USELESS, "1") {
            audit_event("NODE_DATA_NOT_MARKED", json!({"error": error.to_string()}));
        }
        self.phases.send_replace(Phase::Damaged);
    }

    /// Tries one explorer after the other until the node runs. None when the user quits first.
    fn start(&self) -> Option<Arc<dyn Lightning>> {
        let scan = says_yes(&self.db, SCAN_CHAIN);
        let mut failures = 0;
        for chain_url in self.config.chain_urls.iter().cycle() {
            let error = match (self.parts.factory)(&self.config, chain_url, &self.words, scan) {
                Ok(node) => return Some(node),
                Err(error) if self.is_useless(error.cause) => {
                    self.needs_repair(&error.reason);
                    return None;
                }
                Err(error) => error,
            };
            let (reason, local) = (error.reason, error.cause != Cause::Network);
            failures += 1;
            let seconds = start_wait(failures);
            audit_event(
                "NODE_NOT_STARTED",
                json!({"explorer": chain_url, "error": reason, "seconds": seconds}),
            );
            self.phases.send_replace(Phase::Retrying {
                reason,
                local,
                seconds,
            });
            if !self.pause(seconds) {
                return None;
            }
        }
        None
    }

    fn run_wallet(&self, node: &Arc<dyn Lightning>) -> Result<End, StoreError> {
        let mut wallet = Wallet::new(
            node.clone(),
            self.db.clone(),
            self.prices.clone(),
            Arc::new(unix_now),
            self.config.lsp.node_id.to_string(),
        )?;
        self.db.set_meta(SCAN_CHAIN, "0")?;
        let _connection = keep_connected(node.clone());
        let mut chain = ChainWatch::start(node.clone(), (self.parts.explorer)(&self.config));
        self.set_node(Some(node.clone()));
        self.phases.send_replace(Phase::Running);
        let (mut ticked, mut published): (Option<Instant>, Option<Instant>) = (None, None);
        let due = |last: Option<Instant>, every| last.is_none_or(|last| last.elapsed() >= every);
        let mut more = true;
        let mut steady = Steady::default();
        loop {
            if let Some(why) = node.broken() {
                return Ok(End::Broken(why));
            }
            let wait = if more {
                Duration::ZERO
            } else {
                self.parts.timing.idle
            };
            let asked = match self.inbox.recv_timeout(wait) {
                Ok(Command::Run(question)) => {
                    question(&mut wallet);
                    if wallet.has_ended() {
                        return Ok(End::Quit);
                    }
                    true
                }
                Err(RecvTimeoutError::Timeout) => false,
                Ok(Command::Quit) | Err(RecvTimeoutError::Disconnected) => return Ok(End::Quit),
            };
            more = wallet.handle_events() > 0;
            if chain.step(&mut wallet, self.parts.timing.chain) {
                published = None;
            }
            if due(ticked, self.parts.timing.tick) {
                wallet.tick();
                ticked = Some(Instant::now());
                published = None;
            }
            for notice in wallet.take_notices() {
                // An error only means that nobody listens.
                let _ = self.notices.send(notice);
            }
            if asked || more || due(published, self.parts.timing.snapshot) {
                let shown = self.publish(&wallet, &mut steady);
                published = shown.then(Instant::now);
            }
        }
    }

    /// False when the balance has to stay as it is for a moment before it is shown.
    fn publish(&self, wallet: &Wallet, steady: &mut Steady) -> bool {
        match wallet.snapshot() {
            Ok(snapshot) => {
                let shown = self.snapshots.borrow().total_sats;
                if !steady.accepts(shown, snapshot.total_sats, Instant::now()) {
                    return false;
                }
                if let Err(error) = snapshot.remember(&self.db) {
                    audit_event("SNAPSHOT_NOT_SAVED", json!({"error": error.to_string()}));
                }
                self.snapshots.send_if_modified(|shown| {
                    let changed = *shown != snapshot;
                    *shown = snapshot;
                    changed
                });
            }
            Err(error) => audit_event("SNAPSHOT_FAILED", json!({"error": error.to_string()})),
        }
        true
    }

    fn set_node(&self, node: Option<Arc<dyn Lightning>>) {
        *self.node.lock().unwrap_or_else(|error| error.into_inner()) = node;
    }

    /// Until the wallet runs and publishes itself, a new price goes straight to the screen.
    fn keep_prices_fresh(&self) -> mpsc::Sender<()> {
        let (prices, phases, snapshots) = (
            self.prices.clone(),
            self.phases.clone(),
            self.snapshots.clone(),
        );
        repeat("wallet-price", move || {
            let wait = prices.refresh();
            if let Some(usd) = prices
                .trusted()
                .filter(|_| *phases.borrow() != Phase::Running)
            {
                snapshots
                    .send_modify(|shown| shown.price = Some(ShownPrice { usd, trusted: true }));
            }
            wait
        })
    }
}

/// Asks the block explorers on a thread of its own, one round at a time.
struct ChainWatch {
    rounds: mpsc::Sender<(Questions, bool)>,
    answers: mpsc::Receiver<Answers>,
    waiting: bool,
    asked: Option<Instant>,
}

impl ChainWatch {
    fn start(node: Arc<dyn Lightning>, explorer: Arc<dyn Explorer>) -> Self {
        let (rounds, inbox) = mpsc::channel::<(Questions, bool)>();
        let (reply, answers) = mpsc::channel();
        let work = move || {
            for (questions, sync) in inbox {
                if sync {
                    if let Err(error) = node.sync() {
                        audit_event("CHAIN_NOT_READ", json!({"error": error}));
                    }
                }
                if reply.send(explorer.ask(&questions)).is_err() {
                    return;
                }
            }
        };
        if let Err(error) = thread::Builder::new()
            .name("wallet-chain".to_string())
            .spawn(work)
        {
            audit_event(
                "THREAD_NOT_STARTED",
                json!({"name": "wallet-chain", "error": error.to_string()}),
            );
        }
        Self {
            rounds,
            answers,
            waiting: false,
            asked: None,
        }
    }

    /// Hands over what came back and starts the next round when it is time. True when the wallet learned something.
    fn step(&mut self, wallet: &mut Wallet, every: Duration) -> bool {
        let mut learned = false;
        if let Ok(answers) = self.answers.try_recv() {
            self.waiting = false;
            learned = true;
            wallet.learn_from_the_chain(answers);
        }
        if self.waiting {
            return learned;
        }
        let now = wallet.take_look_now();
        if now || self.asked.is_none_or(|asked| asked.elapsed() >= every) {
            match wallet.chain_questions() {
                Ok(questions) => self.waiting = self.rounds.send((questions, now)).is_ok(),
                Err(error) => audit_event("CHAIN_NOT_ASKED", json!({"error": error.to_string()})),
            }
            self.asked = Some(Instant::now());
        }
        learned
    }
}

fn keep_connected(node: Arc<dyn Lightning>) -> mpsc::Sender<()> {
    repeat("wallet-lsp", move || {
        if !node.lsp_connected() {
            if let Err(error) = node.connect_lsp() {
                audit_event("LSP_NOT_CONNECTED", json!({"error": error}));
            }
        }
        // A call that was under way outlives the first goodbye.
        Duration::from_secs(if node.forget_earlier_lsps() { 5 } else { 60 })
    })
}

/// Repeats `work` on its own thread, after the wait it returns, until the sender is dropped.
fn repeat(name: &str, work: impl Fn() -> Duration + Send + 'static) -> mpsc::Sender<()> {
    let (alive, stopped) = mpsc::channel();
    let looped = move || while stopped.recv_timeout(work()) == Err(RecvTimeoutError::Timeout) {};
    if let Err(error) = thread::Builder::new().name(name.to_string()).spawn(looped) {
        audit_event(
            "THREAD_NOT_STARTED",
            json!({"name": name, "error": error.to_string()}),
        );
    }
    alive
}

const STEADY: Duration = Duration::from_millis(100);

/// The node moves money between its lists in several steps, so a total in between is not shown.
#[derive(Default)]
struct Steady(Option<(u64, Instant)>);

impl Steady {
    fn accepts(&mut self, shown: u64, new: u64, now: Instant) -> bool {
        let same = self.0.filter(|(seen, _)| *seen == new);
        let stayed = same.is_some_and(|(_, since)| now - since >= STEADY);
        if new == shown || stayed {
            self.0 = None;
            return true;
        }
        self.0 = same.or(Some((new, now)));
        false
    }
}

struct StoppedAtTheEnd(watch::Sender<Phase>);

impl Drop for StoppedAtTheEnd {
    fn drop(&mut self) {
        self.0.send_if_modified(|phase| {
            let ended = !matches!(phase, Phase::Failed { .. } | Phase::Damaged);
            if ended {
                *phase = Phase::Stopped;
            }
            ended
        });
    }
}

/// How often the node broke in a row, after it `ran` this long.
fn breaks_in_a_row(before: u32, ran: Duration) -> u32 {
    if ran >= RAN_WELL {
        1
    } else {
        before + 1
    }
}

/// Units of time before the next start: 1, 2, 4 … 60.
fn start_wait(failures: u32) -> u64 {
    (1u64 << failures.clamp(1, 7).saturating_sub(1)).min(60)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::explorer::Sight;
    use crate::fake::{lsp_channel, FakeExplorer, FakeNode, ADDRESS, LSP, OTHER_LSP};
    use crate::node::{NodeEvent, OnchainView};
    use crate::price::ManualPrice;
    use crate::seed::{KeyStoreError, MemoryKeyStore};
    use crate::wallet::{OpenBlock, OpenOffer, PaidFrom};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    const WORDS: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
    const OTHER: &str =
        "legal winner thank year wave sausage worth useful legal winner thank yellow";

    /// A keychain that can be switched off.
    #[derive(Default)]
    struct Keys {
        inner: MemoryKeyStore,
        broken: AtomicBool,
    }

    impl KeyStore for Keys {
        fn load(&self, account: &str) -> Result<Option<Vec<u8>>, KeyStoreError> {
            self.inner.load(account)
        }
        fn save(&self, account: &str, key: &[u8]) -> Result<(), KeyStoreError> {
            if self.broken.load(Ordering::Relaxed) {
                return Err(KeyStoreError("locked".to_string()));
            }
            self.inner.save(account, key)
        }

        fn remove(&self, account: &str) -> Result<(), KeyStoreError> {
            self.inner.remove(account)
        }
    }

    struct Home {
        folder: tempfile::TempDir,
        keys: Arc<Keys>,
        price: Arc<ManualPrice>,
        node: Arc<FakeNode>,
        explorer: Arc<FakeExplorer>,
        /// The explorers that were tried, and how many of the next starts fail.
        tried: Arc<Mutex<Vec<String>>>,
        failures: Arc<Mutex<usize>>,
        fails_with: Arc<Mutex<Option<StartError>>>,
        /// What each start was made with.
        used: Arc<Mutex<Vec<EngineConfig>>>,
    }

    impl Home {
        fn new() -> Self {
            let node = Arc::new(FakeNode::default());
            node.with(|state| {
                state.lsp_connected = true;
                state.channels.push(lsp_channel(200_000, 500_000));
            });
            Self {
                folder: tempfile::tempdir().unwrap(),
                keys: Arc::default(),
                price: Arc::new(ManualPrice::new(100_000.0)),
                node,
                explorer: Arc::default(),
                tried: Arc::default(),
                failures: Arc::default(),
                fails_with: Arc::default(),
                used: Arc::default(),
            }
        }

        fn data_dir(&self) -> PathBuf {
            self.folder.path().join("wallet")
        }

        fn open(&self, mode: OpenMode) -> Result<WalletHandle, OpenError> {
            let mut config = EngineConfig::standard(self.data_dir());
            config.chain_urls = vec!["first".to_string(), "second".to_string()];
            config.lsp.node_id = LSP.parse().unwrap();
            let (node, tried, failures) =
                (self.node.clone(), self.tried.clone(), self.failures.clone());
            let (used, explorer) = (self.used.clone(), self.explorer.clone());
            let fails_with = self.fails_with.clone();
            let factory = move |config: &EngineConfig,
                                url: &str,
                                _: &Mnemonic,
                                _: bool|
                  -> Result<Arc<dyn Lightning>, StartError> {
                if is_damaged(&config.node_store()) {
                    let reason = "no data".to_string();
                    return Err(StartError {
                        reason,
                        cause: Cause::Computer,
                    });
                }
                used.lock().unwrap().push(config.clone());
                tried.lock().unwrap().push(url.to_string());
                let mut failures = failures.lock().unwrap();
                if *failures > 0 {
                    *failures -= 1;
                    let error = fails_with.lock().unwrap().clone();
                    return Err(error.unwrap_or_else(no_answer));
                }
                Ok(node.clone())
            };
            let timing = Timing {
                retry_unit: Duration::from_millis(20),
                ..Timing::default()
            };
            Engine::open_with(
                config,
                mode,
                self.keys.clone(),
                self.price.clone(),
                Parts {
                    factory: Box::new(factory),
                    explorer: Box::new(move |_| explorer.clone()),
                    timing,
                },
            )
        }

        fn running(&self) -> WalletHandle {
            let wallet = self.open(OpenMode::Create).unwrap();
            until(|| *wallet.phase().borrow() == Phase::Running);
            until(|| wallet.snapshot().borrow().channel.is_some());
            wallet
        }

        fn folders(&self) -> Vec<String> {
            let entries = std::fs::read_dir(self.folder.path()).unwrap();
            let mut names: Vec<_> = entries
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        }
    }

    fn no_answer() -> StartError {
        StartError {
            reason: "no answer".to_string(),
            cause: Cause::Network,
        }
    }

    static GARBAGE: [u8; 20_000] = [7; 20_000];

    fn files(folder: &Path, start: &str) -> Vec<Vec<u8>> {
        let entries = std::fs::read_dir(folder)
            .unwrap()
            .map(|entry| entry.unwrap());
        entries
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(start))
            .map(|entry| std::fs::read(entry.path()).unwrap())
            .collect()
    }

    fn asks_provider(home: &Home) -> bool {
        until(|| !home.explorer.asked.lock().unwrap().is_empty());
        let asked = std::mem::take(&mut *home.explorer.asked.lock().unwrap());
        asked.iter().any(|questions| questions.provider.is_some())
    }

    /// Gives up only on what hangs: a slow disk may need most of a minute.
    fn until(done: impl Fn() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(
                start.elapsed() < Duration::from_secs(120),
                "it never happened"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn wait<T>(answer: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(answer)
    }

    #[test]
    fn a_command_is_answered_while_events_flow() {
        let home = Home::new();
        let wallet = home.running();
        let mut notices = wallet.notices();
        for index in 0..60 {
            home.node.push(NodeEvent::PaymentReceived {
                payment_id: format!("p{index}"),
                amount_msat: 1_000,
                records: vec![],
            });
        }
        let start = Instant::now();
        let made = wait(wallet.invoice(Asked::Sats(1_000))).unwrap();
        assert_eq!(
            (made.text.as_str(), made.first_payment),
            ("invoice for 1000000", false)
        );
        assert!(start.elapsed() < Duration::from_secs(60), "it hangs");
        until(|| home.node.state.lock().unwrap().events.is_empty());
        until(|| wallet.payments(1_000).unwrap().len() == 60);
        assert_eq!(
            notices.try_recv().unwrap(),
            Notice::PaymentReceived { sats: 1 }
        );
    }

    #[test]
    fn the_settings_see_the_account_and_the_node() {
        let home = Home::new();
        let wallet = home.open(OpenMode::Create).unwrap();
        assert_eq!(wallet.network(), Network::Bitcoin);
        assert!(!wallet.own_lsp());
        until(|| wallet.snapshot().borrow().channel.is_some());
        let channel = wallet.snapshot().borrow().channel.clone().unwrap();
        assert_eq!(
            (channel.capacity_sats, channel.reserve_sats),
            (700_000, 1_000)
        );
        assert_eq!(channel.channel_id, "aa".repeat(32));
        assert_eq!(channel.funding.unwrap().txid, "f0".repeat(32));
        assert_eq!(wallet.node_id(), Some(home.node.node_id()));
        assert!(wallet.quit());
        assert_eq!(wallet.node_id(), None);
        // Before the node answers, only the last balance is known.
        let books = WalletDb::open(&home.data_dir()).unwrap();
        let channel = WalletSnapshot::before_start(&books, None)
            .unwrap()
            .channel
            .unwrap();
        assert_eq!(
            (channel.capacity_sats, channel.reserve_sats, channel.funding),
            (0, 0, None)
        );
    }

    #[test]
    fn the_whole_balance_and_the_price_show_before_the_node_is_up() {
        for with_account in [true, false] {
            let home = Home::new();
            home.node.with(|state| {
                state.onchain = OnchainView {
                    total_sats: 80_000,
                    spendable_sats: 80_000,
                };
                if !with_account {
                    state.channels.clear();
                }
            });
            let total = if with_account { 280_000 } else { 80_000 };
            let wallet = home.open(OpenMode::Create).unwrap();
            until(|| wallet.snapshot().borrow().total_sats == total);
            assert!(wallet.quit());
            let db = WalletDb::open(&home.data_dir()).unwrap();
            let shown = WalletSnapshot::before_start(&db, None).unwrap();
            assert_eq!(shown.total_sats, total);
            let last = ShownPrice {
                usd: 100_000.0,
                trusted: false,
            };
            assert_eq!(shown.price, Some(last));
        }
    }

    fn other_lsp() -> LspPeer {
        LspPeer::parse(OTHER_LSP, "lsp.example.com:9735").unwrap()
    }

    /// A running wallet without an account.
    fn without_account(home: &Home) -> WalletHandle {
        home.node.with(|state| state.channels.clear());
        let wallet = home.open(OpenMode::Create).unwrap();
        until(|| *wallet.phase().borrow() == Phase::Running);
        wallet
    }

    #[test]
    fn another_lsp_is_used_from_the_next_start_on() {
        let home = Home::new();
        let wallet = without_account(&home);
        let standard = wallet.lsp().clone();
        assert_eq!(wait(wallet.change_lsp(Some(other_lsp()))), Ok(()));
        // Nothing can start with the old one any more.
        until(|| *wallet.phase().borrow() == Phase::Stopped);
        assert_eq!(
            wait(wallet.change_lsp(None)),
            Err(LspRefusal::NotRunning),
            "it has ended"
        );
        assert!(wallet.quit());
        let wallet = home.open(OpenMode::Existing).unwrap();
        until(|| *wallet.phase().borrow() == Phase::Running);
        assert_eq!((wallet.lsp(), wallet.own_lsp()), (&other_lsp(), true));
        let used = home.used.lock().unwrap().last().cloned().unwrap();
        assert_eq!((used.lsp, used.lsp_url), (other_lsp(), None));
        assert_eq!(wait(wallet.change_lsp(None)), Ok(()));
        assert!(wallet.quit());
        let wallet = home.open(OpenMode::Existing).unwrap();
        assert_eq!((wallet.lsp(), wallet.own_lsp()), (&standard, false));
        until(|| *wallet.phase().borrow() == Phase::Running);
        let used = home.used.lock().unwrap().last().cloned().unwrap();
        assert!(used.lsp_url.is_some());
        // The standard one typed in by hand is still the standard one.
        assert_eq!(wait(wallet.change_lsp(Some(standard))), Ok(()));
        assert!(wallet.quit());
        assert!(!home.open(OpenMode::Existing).unwrap().own_lsp());
    }

    #[test]
    fn another_wallet_starts_with_the_standard_lsp() {
        let home = Home::new();
        let wallet = without_account(&home);
        let words = wallet.words().unwrap();
        wait(wallet.change_lsp(Some(other_lsp()))).unwrap();
        wallet.quit();
        let wallet = home.open(OpenMode::Restore(WORDS.to_string())).unwrap();
        assert!(!wallet.own_lsp());
        wallet.quit();
        let wallet = home.open(OpenMode::Restore(words)).unwrap();
        assert!(wallet.own_lsp(), "the earlier wallet keeps its own");
    }

    #[test]
    fn the_lsp_stays_while_something_depends_on_it() {
        let home = Home::new();
        let wallet = home.running();
        let change = |wallet: &WalletHandle| wait(wallet.change_lsp(Some(other_lsp())));
        assert_eq!(change(&wallet), Err(LspRefusal::AccountOpen));
        assert!(wallet.quit());

        let home = Home::new();
        let wallet = without_account(&home);
        home.node.with(|state| state.unreachable = true);
        assert_eq!(change(&wallet), Err(LspRefusal::NoAnswer));
        home.node.with(|state| state.unreachable = false);
        let own = LspPeer {
            node_id: home.node.node_id().parse().unwrap(),
            ..other_lsp()
        };
        assert_eq!(wait(wallet.change_lsp(Some(own))), Err(LspRefusal::OwnKey));
        assert!(
            wait(wallet.invoice(Asked::Sats(20_000)))
                .unwrap()
                .first_payment
        );
        assert_eq!(
            change(&wallet),
            Err(LspRefusal::InvoiceOpen { minutes: 15 })
        );
        assert_eq!(*wallet.phase().borrow(), Phase::Running);
        assert!(wallet.quit());
        assert_eq!(change(&wallet), Err(LspRefusal::NotRunning));
        assert!(!home.open(OpenMode::Existing).unwrap().own_lsp());
    }

    #[test]
    fn an_account_that_opens_while_the_new_lsp_is_asked_keeps_the_old_one() {
        let home = Home::new();
        let wallet = without_account(&home);
        home.node
            .with(|state| state.opens_when_asked = Some(lsp_channel(200_000, 500_000)));
        assert_eq!(
            wait(wallet.change_lsp(Some(other_lsp()))),
            Err(LspRefusal::AccountOpen)
        );
        assert_eq!(*wallet.phase().borrow(), Phase::Running);
        assert!(!wallet.own_lsp());
    }

    #[test]
    fn a_backup_is_remembered() {
        let home = Home::new();
        let wallet = home.running();
        assert!(!wallet.snapshot().borrow().backed_up);
        wallet.words_backed_up().unwrap();
        until(|| wallet.snapshot().borrow().backed_up);
        wallet.quit();
        let wallet = home.open(OpenMode::Existing).unwrap();
        assert!(
            wallet.snapshot().borrow().backed_up,
            "also before the node runs"
        );
        wallet.quit();
        // Whoever restores a wallet has its words.
        let wallet = home.open(OpenMode::Restore(OTHER.to_string())).unwrap();
        assert!(wallet.snapshot().borrow().backed_up);
    }

    #[test]
    fn no_file_of_the_wallet_holds_its_words() {
        let home = Home::new();
        let wallet = home.running();
        // Another test may have taken the audit log over.
        fs::write(home.data_dir().join("audit_log.txt"), "opened").unwrap();
        assert_eq!(wallet.log_files(), [home.data_dir().join("audit_log.txt")]);
        let node_log = home.data_dir().join("node").join("ldk_node.log");
        fs::create_dir_all(node_log.parent().unwrap()).unwrap();
        fs::write(&node_log, "started").unwrap();
        assert_eq!(wallet.log_files().last(), Some(&node_log));
        let words = wallet.words().unwrap();
        wallet.quit();
        let mut folders = vec![home.folder.path().to_path_buf()];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    folders.push(path);
                } else {
                    let text = String::from_utf8_lossy(&fs::read(&path).unwrap()).into_owned();
                    assert!(!text.contains(&words), "{}", path.display());
                }
            }
        }
    }

    #[test]
    fn a_trade_goes_through_the_handle() {
        let home = Home::new();
        let wallet = home.running();
        let refused = wait(wallet.place_trade(Side::Buy, 1_000, 100_000.0));
        assert!(refused.is_err(), "there are no dollars to sell yet");
        wait(wallet.place_trade(Side::Sell, 1_000, 100_000.0)).unwrap();
        assert_eq!(wallet.trades(10).unwrap().len(), 1);
        until(|| wallet.snapshot().borrow().open_trade.is_some());
    }

    #[test]
    fn a_send_goes_through_the_handle() {
        let home = Home::new();
        let wallet = home.running();
        let to = Destination::Offer {
            text: "offer".to_string(),
            msat: None,
            expires_at: None,
        };
        assert_eq!(wait(wallet.max_send_sats(to.clone())), 196_980);
        let review = wait(wallet.review_send(to, Some(1_000))).unwrap();
        assert_eq!(wait(wallet.send(review)), Ok("offer-1".to_string()));
        assert_eq!(wallet.destination("hello"), Err(SendRefusal::Unreadable));
    }

    #[test]
    fn the_chain_is_asked_away_from_the_wallets_thread() {
        let home = Home::new();
        let slow = home.explorer.gate.lock().unwrap();
        let wallet = home.running();
        home.node.with(|state| {
            state.channels.clear();
            state.height = 900;
            state.onchain = OnchainView {
                total_sats: 50_000,
                spendable_sats: 50_000,
            };
        });
        until(|| home.explorer.asked.lock().unwrap().len() == 1);
        let to = Destination::Onchain {
            address: ADDRESS.to_string(),
            sats: None,
        };
        // The explorers have not answered, and the wallet works all the same.
        let review = wait(wallet.review_send(to, Some(10_000))).unwrap();
        assert_eq!(wait(wallet.send(review)), Ok("tx-1".to_string()));
        let seen = Sight::Confirmed { height: 898 };
        home.explorer.answers.lock().unwrap().txs = [("tx-1".to_string(), seen)].into();
        drop(slow);
        // A send looks again at once, and has the node read the chain first.
        until(|| wallet.payments(1).unwrap()[0].status == "completed");
        assert_eq!(home.node.state.lock().unwrap().syncs, 1);
        let asked = home.explorer.asked.lock().unwrap();
        assert_eq!(asked[1].txs, ["tx-1".to_string()].into());
    }

    #[test]
    fn a_first_invoice_holds_back_an_opening_until_it_expires() {
        let home = Home::new();
        home.node.with(|state| {
            state.channels.clear();
            state.height = 900;
            state.onchain = OnchainView {
                total_sats: 100_000,
                spendable_sats: 100_000,
            };
        });
        let wallet = home.open(OpenMode::Create).unwrap();
        let offer = || wallet.snapshot().borrow().clone().open_offer;
        until(|| matches!(offer(), OpenOffer::Available { .. }));
        wait(wallet.invoice(Asked::Sats(20_000))).unwrap();
        let block = OpenBlock::InvoiceOpen { minutes: 15 };
        until(|| offer() == OpenOffer::Blocked(block));
    }

    #[test]
    fn a_sleeping_lsp_is_woken_before_a_trade() {
        let home = Home::new();
        home.node.with(|state| {
            state.channels[0].usable = false;
            state.lsp_connected = false;
        });
        let wallet = home.running();
        home.node
            .with(|state| state.connecting_wakes_the_lsp = true);
        wait(wallet.place_trade(Side::Sell, 1_000, 100_000.0)).unwrap();
        assert!(home.node.state.lock().unwrap().connects > 0);
    }

    #[test]
    fn a_move_and_an_agreed_close_wake_the_lsp_first() {
        let home = Home::new();
        let sleep = |asleep: bool| {
            home.node.with(|state| {
                state.lsp_connected = !asleep;
                state.connecting_wakes_the_lsp = true;
                state.channels[0].usable = !asleep;
            })
        };
        let wallet = home.running();
        home.node.with(|state| {
            state.onchain = OnchainView {
                total_sats: 50_000,
                spendable_sats: 50_000,
            }
        });
        sleep(true);
        wait(wallet.move_in()).unwrap();
        assert_eq!(home.node.state.lock().unwrap().moves_in, 1);
        assert_eq!(
            wait(wallet.review_close()),
            Err(CloseRefusal::Moving),
            "one thing at a time"
        );
        wallet.quit();

        let home = Home::new();
        let wallet = home.running();
        home.node.with(|state| {
            state.lsp_connected = false;
            state.connecting_wakes_the_lsp = true;
            state.channels[0].usable = false;
        });
        let review = wait(wallet.review_close()).unwrap();
        assert!(!review.alone);
        wait(wallet.close_account(review.alone)).unwrap();
        assert_eq!(home.node.state.lock().unwrap().closes, [false]);
        wallet.quit();
    }

    #[test]
    fn an_account_opens_through_the_handle() {
        let home = Home::new();
        home.node.with(|state| {
            state.channels.clear();
            state.lsp_connected = false;
            state.connecting_wakes_the_lsp = true;
            state.onchain = OnchainView {
                total_sats: 100_000,
                spendable_sats: 100_000,
            };
        });
        home.explorer.answers.lock().unwrap().fee_rate = Some(50.0);
        let wallet = home.open(OpenMode::Create).unwrap();
        until(|| {
            // The fee is that of the explorer, not the one used until it answers.
            matches!(
                wallet.snapshot().borrow().open_offer,
                OpenOffer::Available { fee_sats, .. } if fee_sats > 5_000
            )
        });
        let connects = || home.node.state.lock().unwrap().connects;
        until(|| connects() > 0);
        home.node.with(|state| state.lsp_connected = false);
        let before = connects();
        wait(wallet.open_account(100_000)).unwrap();
        assert_eq!(connects(), before + 1);
        assert_eq!(home.node.state.lock().unwrap().opens, 1);
        assert_eq!(wait(wallet.cancel_opening()), Err(OpenRefusal::TooLate));
        wallet.quit();
    }

    #[test]
    fn a_new_total_is_shown_once_it_stayed_for_a_moment() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut steady = Steady::default();
        assert!(steady.accepts(100, 100, at(0)));
        assert!(!steady.accepts(100, 0, at(10)));
        assert!(steady.accepts(100, 100, at(20)), "it was only a flicker");
        assert!(!steady.accepts(100, 0, at(30)));
        assert!(!steady.accepts(100, 90, at(120)));
        assert!(!steady.accepts(100, 90, at(180)));
        assert!(steady.accepts(100, 90, at(220)));
    }

    #[test]
    fn quit_stops_the_node_once() {
        let home = Home::new();
        let wallet = home.running();
        assert!(wallet.quit());
        assert_eq!(*wallet.phase().borrow(), Phase::Stopped);
        assert!(wallet.quit());
        drop(wallet);
        assert_eq!(home.node.state.lock().unwrap().stops, 1);
        // The folder is free again.
        home.open(OpenMode::Existing).unwrap().quit();
    }

    #[test]
    fn dropping_the_handle_stops_the_node_too() {
        let home = Home::new();
        drop(home.running());
        until(|| home.node.state.lock().unwrap().stops == 1);
    }

    #[test]
    fn a_node_that_broke_is_started_again() {
        for (why, panics) in [
            (Broken::NotSaved, false),
            (Broken::Crashed, false),
            (Broken::NotSaved, true),
        ] {
            let home = Home::new();
            let wallet = home.running();
            let mut notices = wallet.notices();
            home.node.with(|state| {
                state.broken = Some(why);
                state.panics = panics;
            });
            until(
                || matches!(&*wallet.phase().borrow(), Phase::Broken { why: shown, seconds } if *shown == why && *seconds >= 4),
            );
            assert!(wait(wallet.place_trade(Side::Sell, 1_000, 100_000.0)).is_err());
            home.node.with(|state| {
                state.broken = None;
                state.panics = false;
            });
            until(|| *wallet.phase().borrow() == Phase::Running);
            wait(wallet.place_trade(Side::Sell, 1_000, 100_000.0)).unwrap();
            let starts = home.tried.lock().unwrap().len();
            assert!(starts >= 4, "{starts}");
            assert_eq!(home.node.state.lock().unwrap().stops, starts - 1);
            assert_eq!(notices.try_recv(), Ok(Notice::NodeBroke { why }));
            assert!(notices.try_recv().is_err(), "said once, not at every try");
            assert!(wallet.quit());
        }
    }

    /// The same full disk holds the wallet's own records.
    #[test]
    fn a_disk_that_stays_full_is_tried_again() {
        let home = Home::new();
        let wallet = home.running();
        let other = rusqlite::Connection::open(home.data_dir().join("wallet.db")).unwrap();
        for event in ["INSERT", "UPDATE"] {
            let full = format!("CREATE TRIGGER full_{event} BEFORE {event} ON meta BEGIN SELECT RAISE(ABORT, 'full'); END;");
            other.execute_batch(&full).unwrap();
        }
        home.node
            .with(|state| state.broken = Some(Broken::NotSaved));
        let waits = |at_least: u64| matches!(&*wallet.phase().borrow(), Phase::Broken { why: Broken::NotSaved, seconds } if *seconds >= at_least);
        until(|| waits(1));
        home.node.with(|state| state.broken = None);
        until(|| waits(8));
        other
            .execute_batch("DROP TRIGGER full_INSERT; DROP TRIGGER full_UPDATE;")
            .unwrap();
        until(|| *wallet.phase().borrow() == Phase::Running);
        assert!(wallet.quit());
    }

    #[test]
    fn a_broken_wallet_can_be_closed_while_it_waits() {
        let home = Home::new();
        let wallet = home.running();
        home.node
            .with(|state| state.broken = Some(Broken::NotSaved));
        until(
            || matches!(&*wallet.phase().borrow(), Phase::Broken { seconds, .. } if *seconds >= 8),
        );
        assert!(wallet.quit());
        assert_eq!(*wallet.phase().borrow(), Phase::Stopped);
    }

    #[test]
    fn a_node_that_ran_well_starts_a_new_count() {
        assert_eq!(breaks_in_a_row(0, Duration::from_secs(1)), 1);
        assert_eq!(breaks_in_a_row(3, Duration::from_secs(1)), 4);
        assert_eq!(breaks_in_a_row(3, Duration::from_secs(600)), 1);
    }

    #[test]
    fn a_failed_start_retries_with_the_next_explorer() {
        let home = Home::new();
        *home.failures.lock().unwrap() = 3;
        let wallet = home.open(OpenMode::Create).unwrap();
        until(
            || matches!(&*wallet.phase().borrow(), Phase::Retrying { reason, .. } if reason == "no answer"),
        );
        until(|| *wallet.phase().borrow() == Phase::Running);
        assert_eq!(
            *home.tried.lock().unwrap(),
            ["first", "second", "first", "second"]
        );
    }

    #[test]
    fn the_waits_between_starts_grow_to_a_minute() {
        assert_eq!([1, 2, 3, 6, 7, 50].map(start_wait), [1, 2, 4, 32, 60, 60]);
    }

    #[test]
    fn a_wallet_that_cannot_start_can_be_quit_and_refuses_requests() {
        let home = Home::new();
        *home.failures.lock().unwrap() = usize::MAX;
        let wallet = home.open(OpenMode::Create).unwrap();
        until(|| home.tried.lock().unwrap().len() > 6);
        assert_eq!(
            wait(wallet.place_trade(Side::Sell, 1_000, 100_000.0)),
            Err(TradeRefusal::LspOffline)
        );
        assert_eq!(wait(wallet.address()), Err(ReceiveRefusal::NotMade));
        let review = SendReview {
            to: Destination::Offer {
                text: "offer".to_string(),
                msat: None,
                expires_at: None,
            },
            msat: 1_000,
            from: PaidFrom::Lightning,
            fee_msat: 1_000,
            from_usd: 0.0,
        };
        assert_eq!(
            wait(wallet.send(review)),
            Err(SendRefusal::LspOffline),
            "nothing was sent for sure"
        );
        let start = Instant::now();
        assert!(wallet.quit());
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "it waits for the node"
        );
        assert_eq!(home.node.state.lock().unwrap().stops, 0);
    }

    #[test]
    fn the_last_balance_shows_while_the_node_starts() {
        let home = Home::new();
        let wallet = home.running();
        until(|| wallet.snapshot().borrow().total_sats == 200_000);
        wallet.quit();
        *home.failures.lock().unwrap() = usize::MAX;
        let wallet = home.open(OpenMode::Existing).unwrap();
        assert_eq!(wallet.snapshot().borrow().total_sats, 200_000);
    }

    #[test]
    fn a_second_copy_is_refused() {
        let home = Home::new();
        let _wallet = home.running();
        assert!(matches!(
            home.open(OpenMode::Existing),
            Err(OpenError::Lock(LockError::AlreadyOpen))
        ));
    }

    #[test]
    fn a_new_wallet_never_replaces_one_that_is_there() {
        let home = Home::new();
        // An empty folder is not a wallet.
        std::fs::create_dir_all(home.data_dir()).unwrap();
        assert!(matches!(
            home.open(OpenMode::Existing),
            Err(OpenError::Seed(SeedError::NoWallet))
        ));
        let wallet = home.running();
        let words = wallet.words().unwrap();
        wallet.quit();
        assert!(matches!(
            home.open(OpenMode::Create),
            Err(OpenError::Seed(SeedError::AlreadyExists))
        ));
        assert_eq!(
            home.open(OpenMode::Existing).unwrap().words().unwrap(),
            words
        );
    }

    #[test]
    fn restoring_keeps_the_old_wallet_beside_the_new_one() {
        let home = Home::new();
        home.running().quit();
        let wallet = home.open(OpenMode::Restore(WORDS.to_uppercase())).unwrap();
        assert_eq!(wallet.words().unwrap(), WORDS);
        assert!(wallet.payments(1).unwrap().is_empty());
        wallet.quit();
        let folders = home.folders();
        assert_eq!(folders.len(), 3, "{folders:?}");
        assert!(folders[1].starts_with("wallet-old-"));
        assert!(home
            .folder
            .path()
            .join(&folders[1])
            .join("seed.json")
            .exists());
    }

    #[test]
    fn restoring_an_earlier_wallet_brings_its_own_folder_back() {
        let home = Home::new();
        let first = home.running();
        let words = first.words().unwrap();
        first.quit();
        std::fs::create_dir_all(home.data_dir().join("node")).unwrap();
        std::fs::write(home.data_dir().join("node").join("channel"), "1").unwrap();
        let books = home.open(OpenMode::Existing).unwrap();
        let before = books.snapshot().borrow().total_sats;
        books.quit();
        home.open(OpenMode::Restore(WORDS.to_string()))
            .unwrap()
            .quit();
        assert!(!home.data_dir().join("node").exists());

        let back = home.open(OpenMode::Restore(words.clone())).unwrap();
        assert_eq!(back.words().unwrap(), words);
        assert_eq!(back.snapshot().borrow().total_sats, before);
        assert!(home.data_dir().join("node").join("channel").exists());
        back.quit();
        // Now the other one waits beside it, and nothing was copied.
        assert_eq!(home.folders().len(), 3, "{:?}", home.folders());
        let other = home.open(OpenMode::Restore(WORDS.to_string())).unwrap();
        assert_eq!(other.words().unwrap(), WORDS);
        other.quit();
        assert_eq!(home.folders().len(), 3, "{:?}", home.folders());
    }

    #[test]
    fn an_earlier_wallet_that_cannot_be_opened_stays_where_it_was() {
        let mut home = Home::new();
        let first = home.running();
        let words = first.words().unwrap();
        first.quit();
        home.open(OpenMode::Restore(WORDS.to_string()))
            .unwrap()
            .quit();
        let before = home.folders();
        // The keychain lost every key and takes no new one.
        let keys = std::mem::take(&mut home.keys);
        home.keys.broken.store(true, Ordering::Relaxed);
        assert!(matches!(
            home.open(OpenMode::Restore(words.clone())),
            Err(OpenError::Seed(SeedError::KeyStoreUnavailable(_)))
        ));
        assert_eq!(home.folders(), before);
        home.keys = keys;
        let wallet = home.open(OpenMode::Existing).unwrap();
        assert_eq!(wallet.words().unwrap(), WORDS);
        wallet.quit();
        assert_eq!(
            home.open(OpenMode::Restore(words.clone()))
                .unwrap()
                .words()
                .unwrap(),
            words
        );
    }

    #[test]
    fn restoring_the_words_that_are_there_keeps_the_channel() {
        let home = Home::new();
        home.open(OpenMode::Restore(WORDS.to_string()))
            .unwrap()
            .quit();
        std::fs::create_dir_all(home.data_dir().join("node")).unwrap();
        home.open(OpenMode::Restore(WORDS.to_string()))
            .unwrap()
            .quit();
        assert!(home.data_dir().join("node").exists());
        assert_eq!(home.folders(), ["wallet", "wallet.lock"]);
    }

    #[test]
    fn restoring_after_the_keychain_lost_its_key_keeps_the_channel() {
        let mut home = Home::new();
        home.open(OpenMode::Restore(WORDS.to_string()))
            .unwrap()
            .quit();
        std::fs::create_dir_all(home.data_dir().join("node")).unwrap();
        home.keys = Arc::default();
        assert!(matches!(
            home.open(OpenMode::Existing),
            Err(OpenError::Seed(SeedError::KeyMissing))
        ));
        home.open(OpenMode::Restore(WORDS.to_string()))
            .unwrap()
            .quit();
        assert!(home.data_dir().join("node").exists());
        assert_eq!(home.folders(), ["wallet", "wallet.lock"]);
        assert_eq!(
            home.open(OpenMode::Existing).unwrap().words().unwrap(),
            WORDS
        );
    }

    #[test]
    fn a_restore_that_fails_leaves_the_old_wallet_in_place() {
        let home = Home::new();
        home.open(OpenMode::Restore(WORDS.to_string()))
            .unwrap()
            .quit();
        let bad = home.open(OpenMode::Restore("abandon abandon".to_string()));
        assert!(matches!(bad, Err(OpenError::Seed(SeedError::BadWords))));
        home.keys.broken.store(true, Ordering::Relaxed);
        let locked = home.open(OpenMode::Restore(OTHER.to_string()));
        assert!(matches!(
            locked,
            Err(OpenError::Seed(SeedError::KeyStoreUnavailable(_)))
        ));
        assert_eq!(home.folders(), ["wallet", "wallet.lock"]);
        assert_eq!(
            home.open(OpenMode::Existing).unwrap().words().unwrap(),
            WORDS
        );
    }

    #[test]
    fn a_restored_wallet_scans_the_chain_until_it_started_once() {
        let home = Home::new();
        let scans: Arc<Mutex<Vec<bool>>> = Arc::default();
        let open = |mode, fail: bool| {
            let (node, scans) = (home.node.clone(), scans.clone());
            let explorer = home.explorer.clone();
            let factory = move |_: &EngineConfig,
                                _: &str,
                                _: &Mnemonic,
                                scan: bool|
                  -> Result<Arc<dyn Lightning>, StartError> {
                scans.lock().unwrap().push(scan);
                if fail {
                    Err(no_answer())
                } else {
                    Ok(node.clone())
                }
            };
            let config = EngineConfig::standard(home.data_dir());
            Engine::open_with(
                config,
                mode,
                home.keys.clone(),
                home.price.clone(),
                Parts {
                    factory: Box::new(factory),
                    explorer: Box::new(move |_| explorer.clone()),
                    timing: Timing::default(),
                },
            )
            .unwrap()
        };
        let wallet = open(OpenMode::Restore(WORDS.to_string()), true);
        until(|| scans.lock().unwrap().len() == 1);
        wallet.quit();
        for expected in [true, false] {
            let wallet = open(OpenMode::Existing, false);
            until(|| *wallet.phase().borrow() == Phase::Running);
            wallet.quit();
            assert_eq!(scans.lock().unwrap().last(), Some(&expected));
        }
    }

    #[test]
    fn only_a_restored_wallet_asks_the_provider_for_its_channels() {
        for (mode, asks) in [
            (OpenMode::Create, false),
            (OpenMode::Restore(WORDS.to_string()), true),
        ] {
            let home = Home::new();
            let wallet = home.open(mode).unwrap();
            until(|| !home.explorer.asked.lock().unwrap().is_empty());
            let first = home.explorer.asked.lock().unwrap()[0].clone();
            assert_eq!(first.provider.is_some(), asks);
            wallet.quit();
        }
    }

    #[test]
    fn the_books_of_other_words_stop_the_wallet_with_a_reason() {
        let home = Home::new();
        home.running().quit();
        WalletDb::open(&home.data_dir())
            .unwrap()
            .set_meta("node_id", "02someone")
            .unwrap();
        let wallet = home.open(OpenMode::Existing).unwrap();
        until(|| matches!(&*wallet.phase().borrow(), Phase::Failed { .. }));
        until(|| home.node.state.lock().unwrap().stops == 2);
        assert!(wallet.quit());
        assert!(matches!(&*wallet.phase().borrow(), Phase::Failed { .. }));
    }

    #[test]
    fn damaged_records_are_set_aside_and_the_provider_is_asked() {
        for mode in [OpenMode::Repair, OpenMode::Restore(WORDS.to_string())] {
            let home = Home::new();
            home.open(OpenMode::Restore(WORDS.to_string()))
                .unwrap()
                .quit();
            let db = home.data_dir().join("wallet.db");
            for end in ["-wal", "-shm"] {
                let _ = std::fs::remove_file(home.data_dir().join(format!("wallet.db{end}")));
            }
            std::fs::write(&db, GARBAGE).unwrap();
            home.explorer.asked.lock().unwrap().clear();
            assert!(matches!(
                home.open(OpenMode::Existing),
                Err(OpenError::Store(StoreError::Damaged))
            ));
            assert_eq!(
                std::fs::read(&db).unwrap(),
                GARBAGE,
                "looking changes nothing"
            );

            let wallet = home.open(mode).unwrap();
            until(|| wallet.snapshot().borrow().channel.is_some());
            assert_eq!(wallet.words().unwrap(), WORDS);
            assert!(asks_provider(&home));
            wallet.quit();
            assert_eq!(files(&home.data_dir(), "wallet.db.damaged-"), [GARBAGE]);
            assert_eq!(home.folders(), ["wallet", "wallet.lock"]);
        }
    }

    #[test]
    fn damage_deep_in_the_records_is_found_too() {
        let home = Home::new();
        home.running().quit();
        let db = home.data_dir().join("wallet.db");
        let mut bytes = std::fs::read(&db).unwrap();
        bytes[4_096..].fill(7);
        std::fs::write(&db, bytes).unwrap();
        assert!(matches!(
            home.open(OpenMode::Existing),
            Err(OpenError::Store(StoreError::Damaged))
        ));
    }

    #[test]
    fn damaged_node_data_is_set_aside_and_the_books_stay() {
        let home = Home::new();
        home.running().quit();
        let node = home.data_dir().join("node");
        std::fs::create_dir_all(&node).unwrap();
        std::fs::write(node.join("ldk_node_data.sqlite"), GARBAGE).unwrap();
        home.explorer.asked.lock().unwrap().clear();
        let wallet = home.open(OpenMode::Existing).unwrap();
        until(|| *wallet.phase().borrow() == Phase::Damaged);
        assert!(wallet.quit());
        assert_eq!(*wallet.phase().borrow(), Phase::Damaged);

        let wallet = home.open(OpenMode::Repair).unwrap();
        until(|| *wallet.phase().borrow() == Phase::Running);
        assert!(asks_provider(&home));
        wallet.quit();
        assert!(!node.exists());
        let aside = std::fs::read_dir(home.data_dir()).unwrap();
        let aside = aside.map(|entry| entry.unwrap().path());
        let aside: Vec<_> = aside
            .filter(|path| path.to_string_lossy().contains("node.damaged-"))
            .collect();
        assert_eq!(files(&aside[0], "ldk_node_data"), [GARBAGE]);
        let db = WalletDb::open(&home.data_dir()).unwrap();
        assert!(db.books().unwrap().is_some());
    }

    /// The names of the node's folders that were set aside.
    fn nodes_aside(home: &Home) -> usize {
        let entries = std::fs::read_dir(home.data_dir()).unwrap();
        let names = entries.map(|entry| entry.unwrap().file_name());
        names
            .filter(|name| name.to_string_lossy().starts_with("node.damaged-"))
            .count()
    }

    /// SQLite finds nothing wrong with these: data that makes no sense, and an old copy that crashes the node every time.
    #[test]
    fn node_data_that_never_works_can_be_repaired() {
        for crashes in [false, true] {
            for mode in [OpenMode::Repair, OpenMode::Restore(WORDS.to_string())] {
                let home = Home::new();
                home.open(OpenMode::Restore(WORDS.to_string()))
                    .unwrap()
                    .quit();
                let node = home.data_dir().join("node");
                std::fs::create_dir_all(&node).unwrap();
                std::fs::write(node.join("old"), "").unwrap();
                if crashes {
                    home.node.with(|state| state.broken = Some(Broken::Crashed));
                } else {
                    *home.failures.lock().unwrap() = 1;
                    let reason = "no sense".to_string();
                    let cause = Cause::Data;
                    *home.fails_with.lock().unwrap() = Some(StartError { reason, cause });
                }
                let wallet = home.open(OpenMode::Existing).unwrap();
                until(|| *wallet.phase().borrow() == Phase::Damaged);
                assert!(wallet.quit());
                assert_eq!(nodes_aside(&home), 0, "only the user decides that");

                home.node.with(|state| state.broken = None);
                home.explorer.asked.lock().unwrap().clear();
                let wallet = home.open(mode).unwrap();
                until(|| *wallet.phase().borrow() == Phase::Running);
                assert!(asks_provider(&home));
                wallet.quit();
                assert_eq!(nodes_aside(&home), 1);
                home.open(OpenMode::Repair).unwrap().quit();
                assert_eq!(nodes_aside(&home), 1, "once is enough");
            }
        }
    }

    /// Later it worked, so nothing is set aside any more.
    #[test]
    fn node_data_that_works_again_is_kept() {
        let home = Home::new();
        home.running().quit();
        std::fs::create_dir_all(home.data_dir().join("node")).unwrap();
        home.node.with(|state| state.broken = Some(Broken::Crashed));
        let wallet = home.open(OpenMode::Existing).unwrap();
        until(|| *wallet.phase().borrow() == Phase::Damaged);
        wallet.quit();
        home.node.with(|state| state.broken = None);
        let wallet = home.open(OpenMode::Existing).unwrap();
        until(|| *wallet.phase().borrow() == Phase::Running);
        wallet.quit();
        home.open(OpenMode::Repair).unwrap().quit();
        assert_eq!(nodes_aside(&home), 0);
    }

    #[test]
    fn a_full_disk_is_no_reason_for_a_repair() {
        let home = Home::new();
        home.running().quit();
        *home.failures.lock().unwrap() = 8;
        let (reason, cause) = ("no space".to_string(), Cause::Computer);
        *home.fails_with.lock().unwrap() = Some(StartError { reason, cause });
        let wallet = home.open(OpenMode::Existing).unwrap();
        until(
            || matches!(&*wallet.phase().borrow(), Phase::Retrying { local: true, seconds, .. } if *seconds >= 8),
        );
        until(|| *wallet.phase().borrow() == Phase::Running);
        wallet.quit();

        let wallet = home.open(OpenMode::Existing).unwrap();
        until(|| *wallet.phase().borrow() == Phase::Running);
        home.node
            .with(|state| state.broken = Some(Broken::NotSaved));
        until(
            || matches!(&*wallet.phase().borrow(), Phase::Broken { seconds, .. } if *seconds >= 32),
        );
        wallet.quit();
    }

    #[test]
    fn a_repair_leaves_good_data_alone() {
        let home = Home::new();
        home.running().quit();
        let wallet = home.open(OpenMode::Repair).unwrap();
        assert!(!asks_provider(&home));
        assert!(wallet.snapshot().borrow().channel.is_some());
        wallet.quit();
        assert!(files(&home.data_dir(), "wallet.db.damaged-").is_empty());
    }

    #[test]
    fn a_restore_that_was_cut_short_still_asks_the_provider() {
        let home = Home::new();
        let vault = SeedVault::new(home.data_dir(), home.keys.clone());
        vault.import(WORDS).unwrap();
        let wallet = home.open(OpenMode::Existing).unwrap();
        assert!(asks_provider(&home));
        wallet.quit();
    }
}
